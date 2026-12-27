//! Cube query handler.
//!
//! The cube query returns a 3D data cube defined by bbox and z parameters.
//! Per OGC EDR spec (Requirement A.28):
//! - bbox is REQUIRED
//! - z is REQUIRED
//! - Returns CoverageCollection with one Coverage per z-level

use axum::{
    extract::{Extension, Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use edr_protocol::{
    coverage_json::{
        CovJsonParameter, CoverageCollection, CoverageJson, CoverageType, Domain, DomainType,
        NdArray, ReferenceSystem, ReferenceSystemConnection, VerticalCoordinateSystem,
    },
    parameters::Unit,
    queries::{BboxQuery, DateTimeQuery},
    responses::ExceptionResponse,
    EdrFeatureCollection,
};
use grid_processor::{
    AreaData, AreaReadOptions, BoundingBox, DatasetQuery, GridProcessorError, GridRegion, RowOrigin,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

use crate::availability::ModelAvailability;
use crate::cache_policy::{impl_time_selectors, TimeSelectors};
use crate::config::{build_level_string, LevelValue};
use crate::content_negotiation::{check_png_not_supported, negotiate_format, OutputFormat};
use crate::handlers::forecast_params::{validate_not_observation_data, ForecastParams};
use crate::handlers::RegionGeometry;
use crate::limits::ResponseSizeEstimate;
use crate::metrics::{
    extract_client_ip, extract_user_agent, format_from_output, EndpointType, Timer,
};
use crate::state::AppState;
use crate::validation::validate_z_against_vertical_extent;

/// Filter collection parameters to only those with available data.
fn filter_available_parameters(
    collection_def: &crate::config::CollectionDefinition,
    availability: &ModelAvailability,
) -> Vec<String> {
    collection_def
        .parameters
        .iter()
        .filter(|p| availability.has_parameter(&p.name))
        .map(|p| p.name.clone())
        .collect()
}

/// WKT representation for EPSG:4326
const WGS84_WKT: &str = r#"GEOGCS["Unknown", DATUM["Unknown", SPHEROID["WGS_1984", 6378137.0, 298.257223563]], PRIMEM["Greenwich",0], UNIT["degree", 0.017453], AXIS["Lon", EAST], AXIS["Lat", NORTH]]"#;

/// Query parameters for cube endpoint.
#[derive(Debug, Deserialize)]
pub struct CubeQueryParams {
    /// Bounding box as west,south,east,north. REQUIRED.
    pub bbox: Option<String>,

    /// Vertical level(s). REQUIRED.
    pub z: Option<String>,

    /// Datetime instant or interval.
    pub datetime: Option<String>,

    /// Parameter name(s) to retrieve.
    #[serde(rename = "parameter-name")]
    pub parameter_name: Option<String>,

    /// Number of grid points along x-axis (0 = native resolution).
    #[serde(rename = "resolution-x")]
    pub resolution_x: Option<u32>,

    /// Number of grid points along y-axis (0 = native resolution).
    #[serde(rename = "resolution-y")]
    pub resolution_y: Option<u32>,

    /// Coordinate reference system.
    pub crs: Option<String>,

    /// Output format.
    pub f: Option<String>,

    /// Model run time (ISO8601). Required if forecast-hour is specified.
    /// Only applicable to forecast models (GFS, HRRR, etc.), not observation data.
    pub run: Option<String>,

    /// Forecast hour(s) from the model run.
    /// Formats: single (6), list (0,6,12), range (0/24), range+step (0/24/6).
    /// Requires 'run' to be specified.
    #[serde(rename = "forecast-hour")]
    pub forecast_hour: Option<String>,
}

// `run` is validated but the newest run is queried, so it does not pin the time
// for caching (see cache_policy).
impl_time_selectors!(CubeQueryParams, ignores_run);

/// GET /edr/collections/:collection_id/cube
pub async fn cube_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<CubeQueryParams>,
    headers: HeaderMap,
) -> Response {
    cube_query(state, collection_id, None, params, headers).await
}

/// GET /edr/collections/:collection_id/instances/:instance_id/cube
pub async fn instance_cube_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((collection_id, instance_id)): Path<(String, String)>,
    Query(params): Query<CubeQueryParams>,
    headers: HeaderMap,
) -> Response {
    cube_query(state, collection_id, Some(instance_id), params, headers).await
}

async fn cube_query(
    state: Arc<AppState>,
    collection_id: String,
    instance_id: Option<String>,
    params: CubeQueryParams,
    headers: HeaderMap,
) -> Response {
    // `run` names the run like the instance path does, and a single `forecast-hour` is that
    // run's instant (WX-078): both used to be validated and then ignored.
    let mut params = params;
    let instance_id = match super::forecast_params::run_as_instance(
        instance_id,
        params.run.as_deref(),
        params.forecast_hour.as_deref(),
        &mut params.datetime,
    ) {
        Ok(instance_id) => instance_id,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e),
    };
    // Start timing and extract client info
    let timer = Timer::start();
    let client_ip = extract_client_ip(&headers);
    let user_agent = extract_user_agent(&headers);

    // Whether this query named its time decides how long a CDN may keep the
    // response. See cache_policy.
    let cache_control = params
        .requested_time(instance_id.as_deref())
        .cache_control(300);

    // Negotiate output format based on Accept header and f parameter
    let output_format = match negotiate_format(&headers, params.f.as_deref()) {
        Ok(format) => format,
        Err(response) => {
            return response;
        }
    };

    // PNG output is not supported for cube queries (which return volumetric data)
    if let Some(response) = check_png_not_supported(output_format, "cube") {
        return response;
    }

    let config = state.edr_config.read().await;

    // Find the collection
    let Some((model_config, collection_def)) = config.find_collection(&collection_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!("Collection not found: {}", collection_id)),
        );
    };

    // Get availability for this model
    let availability = state
        .availability_cache
        .get_model_availability(&state.catalog, &model_config.model)
        .await;

    let Some(availability) = availability else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!(
                "Collection {} has no available data",
                collection_id
            )),
        );
    };

    let available_params = filter_available_parameters(collection_def, &availability);

    if available_params.is_empty() {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!(
                "Collection {} has no parameters with available data",
                collection_id
            )),
        );
    }

    // Parse and validate forecast parameters (run, forecast-hour)
    let forecast_params =
        match ForecastParams::parse(params.run.as_deref(), params.forecast_hour.as_deref()) {
            Ok(fp) => fp,
            Err(e) => {
                return error_response(StatusCode::BAD_REQUEST, e);
            }
        };

    // Validate that forecast params are not used with observation data
    let is_observation_model = model_config.create_query("dummy").observation_data;
    if let Err(e) = validate_not_observation_data(&forecast_params, is_observation_model) {
        return error_response(StatusCode::BAD_REQUEST, e);
    }

    // Determine forecast query strategy
    let _forecast_strategy = forecast_params.strategy();

    // Check if this collection supports cube queries (requires numeric vertical levels)
    let has_vertical_levels = collection_def
        .parameters
        .iter()
        .any(|p| p.levels.iter().any(|l| matches!(l, LevelValue::Numeric(_))));

    if !has_vertical_levels {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Collection '{}' does not support cube queries. Cube queries require collections with numeric vertical levels (e.g., pressure levels). Use the area query instead.",
                collection_id
            )),
        );
    }

    // Check for required bbox parameter (OGC EDR Requirement A.28.D/F)
    let bbox_str = match &params.bbox {
        Some(b) if !b.trim().is_empty() => b.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(
                    "Missing required parameter: bbox. Cube queries require a bounding box.",
                ),
            );
        }
    };

    // Parse bbox (four values, or six with a vertical range: A.38 rc-bbox-definition)
    let (bbox, bbox_z) = match BboxQuery::parse_with_z(bbox_str) {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid bbox parameter: {}", e)),
            );
        }
    };

    // Check for required z parameter (OGC EDR Requirement A.28.G/H). The vertical bounds of a
    // six-value bbox are a z range when `z` itself is not given.
    let bbox_z_range = bbox_z.map(|(min, max)| format!("{}/{}", min, max));
    let z_str = match (&params.z, &bbox_z_range) {
        (Some(z), _) if !z.trim().is_empty() => z.as_str(),
        (_, Some(range)) => range.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(
                    "Missing required parameter: z. Cube queries require vertical level(s).",
                ),
            );
        }
    };

    // Parse vertical levels
    let z_values = match crate::validation::resolve_z(z_str, collection_def) {
        Ok(values) => {
            // Validate z values against collection's vertical extent
            if let Err(e) = validate_z_against_vertical_extent(&values, collection_def) {
                return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(e));
            }
            values
        }
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid z parameter: {}", e)),
            );
        }
    };

    if z_values.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request("z parameter must contain at least one level"),
        );
    }

    // Check area size limit
    let area_sq_degrees = bbox.area_sq_degrees();
    let max_area = model_config.limits.max_area_sq_degrees.unwrap_or(100.0);
    if area_sq_degrees > max_area {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(format!(
                "Area too large: {:.2} sq degrees exceeds limit of {:.2}",
                area_sq_degrees, max_area
            )),
        );
    }

    // Parse datetime
    let datetime_query = if let Some(ref dt) = params.datetime {
        match DateTimeQuery::parse(dt) {
            Ok(dt) => Some(dt),
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!("Invalid datetime: {}", e)),
                );
            }
        }
    } else {
        None
    };

    // `crs` was read by /area only: here an unsupported value, or EPSG:3857, was silently
    // answered in the default CRS (19-086r6 A.49 B: crs SHALL be one of the listed values)
    if let Err(why) = super::lon_lat_crs_only("cube", params.crs.as_deref()) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Parse parameter names
    let requested_params = params
        .parameter_name
        .as_ref()
        .map(|p| edr_protocol::PositionQuery::parse_parameter_names(p))
        .unwrap_or_default();

    // Determine which parameters to query (filtered by availability)
    let params_to_query: Vec<_> = if requested_params.is_empty() {
        // Return all available parameters
        available_params.clone()
    } else {
        // Validate requested parameters exist and have data
        for param in &requested_params {
            if !available_params.contains(param) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!(
                        "Parameter '{}' not available in collection. Available: {:?}",
                        param, available_params
                    )),
                );
            }
        }
        requested_params
    };

    // Get the list of times to query
    let time_strings: Vec<String> = if let Some(ref dq) = datetime_query {
        if dq.is_interval() {
            // This collection's parameters' instants, not the model's
            let available_times =
                super::interval_time_strings(&state.catalog, &model_config.model, &params_to_query)
                    .await;

            dq.expand_against_available_times(&available_times)
        } else {
            dq.to_vec()
        }
    } else {
        Vec::new()
    };

    // A `datetime` that selects no instant at all is not "no datetime" (latest data)
    if datetime_query.is_some() && time_strings.is_empty() {
        return super::no_data_for_datetime(
            &collection_id,
            params.datetime.as_deref().unwrap_or_default(),
        );
    }

    // A cube is several levels at ONE instant (one coverage per level): only the first instant
    // of a list or interval was ever read
    if let Some(why) = super::single_slice_only("cube", time_strings.len(), 1) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Check response size limits
    let num_times = if time_strings.is_empty() {
        1
    } else {
        time_strings.len()
    };

    let resolution = 0.05; // Conservative estimate
    let estimate = ResponseSizeEstimate::for_area(
        params_to_query.len(),
        num_times,
        z_values.len(),
        area_sq_degrees,
        resolution,
    );

    if let Err(limit_err) = estimate.check_limits(&model_config.limits) {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(limit_err.to_string()),
        );
    }

    // Parse instance_id if provided
    let reference_time = if let Some(ref id) = instance_id {
        match chrono::DateTime::parse_from_rfc3339(id) {
            Ok(dt) => {
                let ref_time = dt.with_timezone(&chrono::Utc);

                // Validate instance exists
                let model_name = &model_config.model;
                match state.catalog.get_model_runs_with_counts(model_name).await {
                    Ok(runs) => {
                        let run_exists = runs.iter().any(|(rt, _)| *rt == ref_time);
                        if !run_exists {
                            return error_response(
                                StatusCode::NOT_FOUND,
                                ExceptionResponse::not_found(format!(
                                    "Instance not found: {} for collection {}",
                                    id, collection_id
                                )),
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to validate instance: {}", e);
                    }
                }

                Some(ref_time)
            }
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!("Invalid instance ID format: {}", id)),
                );
            }
        }
    } else {
        None
    };

    // Parse time strings to DateTime<Utc>
    let parsed_times: Vec<DateTime<Utc>> = time_strings
        .iter()
        .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .collect();

    let query_time = parsed_times.first().copied();

    // Determine grid resolution
    // Use a reasonable default max grid cells (100x100 = 10000)
    let max_grid_cells = 10000_usize;
    let (res_x, res_y) = calculate_resolution(&params, &bbox, max_grid_cells);

    // Build grid bounding box. A box across the antimeridian is west > east; the grid readers
    // take it in extended notation (east beyond 180), not inverted.
    let grid_east = if bbox.west > bbox.east {
        bbox.east + 360.0
    } else {
        bbox.east
    };
    let grid_bbox = BoundingBox::new(bbox.west, bbox.south, grid_east, bbox.north);

    // Determine vertical CRS type based on collection
    let level_type = &collection_def.level_filter.level_type;
    let is_isobaric = level_type == "isobaric" || level_type.contains("pressure");

    // Build shared parameters for the collection
    let mut shared_params: HashMap<String, CovJsonParameter> = HashMap::new();
    for param_name in &params_to_query {
        let param_def = collection_def
            .parameters
            .iter()
            .find(|p| p.name == *param_name);

        let cov_param = if let Some(pd) = param_def {
            CovJsonParameter::new(&pd.name)
        } else {
            CovJsonParameter::new(param_name)
        };

        shared_params.insert(param_name.clone(), cov_param);
    }

    // Build referencing for the collection
    let referencing = build_cube_referencing(is_isobaric);

    // Build a Coverage for each z-level
    let mut coverages: Vec<CoverageJson> = Vec::new();

    for z_val in &z_values {
        // Filter parameters to only those that exist at this z level
        let params_at_level: Vec<_> = params_to_query
            .iter()
            .filter(|param_name| {
                let param_def = collection_def
                    .parameters
                    .iter()
                    .find(|p| p.name == **param_name);

                // Check if this parameter exists at the current z level
                if let Some(pd) = param_def {
                    pd.levels.iter().any(|l| match l {
                        LevelValue::Numeric(n) => (*n - z_val).abs() < 0.001,
                        LevelValue::Named(_) => true, // Named levels match any z
                    })
                } else {
                    true // If no param definition, include it
                }
            })
            .cloned()
            .collect();

        // Skip this z level if no parameters exist at it
        if params_at_level.is_empty() {
            tracing::debug!("No parameters at z={}, skipping coverage", z_val);
            continue;
        }

        // Read every parameter of this level, cut to the request box. `read_region` does NOT
        // return the box: a lat/lon grid comes back with a 2-cell buffer, a projected grid or a
        // 0-360 grid crossed at the prime meridian comes back WHOLE. `read_cube_cells` reads as
        // /area does and keeps only the cells inside the box, with their real coordinates.
        let mut reads: Vec<(String, Option<CubeCells>)> = Vec::new();
        for param_name in &params_at_level {
            let param_def = collection_def
                .parameters
                .iter()
                .find(|p| p.name == *param_name);

            let level_str =
                build_level_string(&collection_def.level_filter, param_def, Some(*z_val));

            // Build the DatasetQuery using the appropriate type (forecast vs observation)
            let mut query = model_config.create_query(param_name);
            if let Some(level) = &level_str {
                query = query.at_level(level);
            }
            query = query.in_run_at(reference_time, query_time);

            match read_cube_cells(&state, &query, &grid_bbox, &model_config.model).await {
                Ok((units_str, region, geometry, valid_time)) => {
                    // Update shared parameter with units if we have them
                    if !units_str.is_empty() {
                        if let Some(shared_param) = shared_params.get_mut(param_name) {
                            if shared_param.unit.is_none() {
                                *shared_param = shared_param
                                    .clone()
                                    .with_unit(Unit::from_symbol(&units_str));
                            }
                        }
                    }
                    reads.push((param_name.clone(), Some((region, geometry, valid_time))));
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to query {}/{} at z={}: {}",
                        model_config.model,
                        param_name,
                        z_val,
                        e
                    );
                    reads.push((param_name.clone(), None));
                }
            }
        }

        // The grid of this level: the first parameter that has cells inside the box
        let Some((grid, geometry, valid_time)) = reads
            .iter()
            .filter_map(|(_, read)| read.as_ref())
            .find(|(region, _, _)| region.width > 0 && region.height > 0)
        else {
            tracing::warn!("No data inside the bbox at z={}, skipping coverage", z_val);
            continue;
        };

        // A datetime resolves to the NEAREST dataset with no bound: an instant the collection
        // has nothing near is a 404, not its first or last grid.
        if let (Some(requested), None) = (query_time, reference_time) {
            if !super::datetime_is_answerable(
                &state.catalog,
                &model_config.model,
                &params_to_query,
                requested,
                *valid_time,
            )
            .await
            {
                return super::no_data_for_datetime(
                    &collection_id,
                    params.datetime.as_deref().unwrap_or_default(),
                );
            }
        }

        // Output grid: what was asked for, else the grid's own cells (never more than the cap)
        let (out_width, out_height) = if res_x > 0 && res_y > 0 {
            (res_x as usize, res_y as usize)
        } else {
            cap_cells(grid.width, grid.height, max_grid_cells)
        };

        // The size limit again, with the real output size (the check before the read guessed
        // the cell count from an assumed 0.05 degree resolution)
        let sized = ResponseSizeEstimate::for_grid(
            params_to_query.len(),
            1,
            z_values.len(),
            out_width,
            out_height,
        );
        if let Err(limit_err) = sized.check_limits(&model_config.limits) {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ExceptionResponse::payload_too_large(limit_err.to_string()),
            );
        }

        // Build domain with Regular axes (start/stop/num format) from the cells themselves:
        // first cell centre, last cell centre, count. `t` is the valid time of the dataset that
        // was read: the instant the values are for, not the requested one (nearest dataset).
        // Always written, with or without `datetime`: every range names a `t` axis, which
        // without `datetime` the domain did not have (21-069r2 9.11).
        let t_value = Some(super::rfc3339_z(*valid_time));
        let ((x_start, x_stop), (y_start, y_stop)) =
            cube_axis_ends(grid, *geometry, out_width, out_height);

        let domain = Domain::cube_grid(
            x_start,
            x_stop,
            out_width,
            y_start,
            y_stop,
            out_height,
            t_value.clone(),
            *z_val,
        );

        // Build ranges for each parameter at this level
        let mut ranges: HashMap<String, NdArray> = HashMap::new();

        for (param_name, read) in &reads {
            // Shape: [t, y, x, z] per the IBL example
            let shape = vec![1, out_height, out_width, 1];
            let axis_names = vec![
                "t".to_string(),
                "y".to_string(),
                "x".to_string(),
                "z".to_string(),
            ];
            let values = match read {
                Some((param_region, _, _)) if param_region.width > 0 && param_region.height > 0 => {
                    resample_grid(
                        &param_region.data,
                        param_region.width,
                        param_region.height,
                        out_width,
                        out_height,
                    )
                }
                // unreadable, or nothing inside the box: nulls
                _ => vec![None; out_height * out_width],
            };
            ranges.insert(
                param_name.clone(),
                NdArray::with_missing(values, shape, axis_names),
            );
        }

        // Create coverage for this z-level
        let coverage = CoverageJson {
            type_: CoverageType::Coverage,
            domain,
            parameters: None, // Parameters are at collection level
            ranges: Some(ranges),
        };

        coverages.push(coverage);
    }

    // Build the CoverageCollection
    let collection = CoverageCollection::new()
        .with_domain_type(DomainType::Grid)
        .with_parameters(shared_params)
        .with_referencing(referencing);

    // Add all coverages
    let mut final_collection = collection;
    for cov in coverages {
        final_collection = final_collection.with_coverage(cov);
    }

    // Serialize response based on requested format
    let (json, content_type) = match output_format {
        OutputFormat::GeoJson => {
            let geojson = EdrFeatureCollection::from(&final_collection);
            match serde_json::to_string_pretty(&geojson) {
                Ok(j) => (j, output_format.content_type()),
                Err(e) => {
                    tracing::error!("Failed to serialize GeoJSON: {}", e);
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        ExceptionResponse::internal_error("Failed to serialize response"),
                    );
                }
            }
        }
        OutputFormat::CoverageJson => match serde_json::to_string_pretty(&final_collection) {
            Ok(j) => (j, output_format.content_type()),
            Err(e) => {
                tracing::error!("Failed to serialize CoverageJSON: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to serialize response"),
                );
            }
        },
        OutputFormat::Png => {
            // PNG is rejected earlier in check_png_not_supported, this should never be reached
            unreachable!("PNG format should have been rejected earlier")
        }
    };

    // Record successful request metrics
    state
        .metrics
        .record_request(
            EndpointType::Cube,
            Some(&collection_id),
            &params_to_query,
            format_from_output(&output_format),
            timer.elapsed_us(),
            true,
            client_ip.as_deref(),
            user_agent.as_deref(),
        )
        .await;

    // Record geographic extent for heatmap
    state
        .metrics
        .record_query_extent(
            bbox.west,
            bbox.south,
            bbox.east,
            bbox.north,
            "cube",
            &collection_id,
        )
        .await;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .body(json.into())
        .unwrap()
}

/// Build referencing for cube response.
fn build_cube_referencing(is_isobaric: bool) -> Vec<ReferenceSystemConnection> {
    let refs = vec![
        // Geographic CRS for x/y
        ReferenceSystemConnection {
            coordinates: vec!["y".to_string(), "x".to_string()],
            system: ReferenceSystem::geographic_with_wkt(
                "http://www.opengis.net/def/crs/EPSG/0/4326",
                WGS84_WKT,
            ),
        },
        // Vertical CRS for z
        ReferenceSystemConnection {
            coordinates: vec!["z".to_string()],
            system: if is_isobaric {
                ReferenceSystem::vertical_with_cs(VerticalCoordinateSystem::isobaric())
            } else {
                ReferenceSystem::vertical_with_cs(VerticalCoordinateSystem::height_above_ground())
            },
        },
        // Temporal CRS for t
        ReferenceSystemConnection {
            coordinates: vec!["t".to_string()],
            system: ReferenceSystem::temporal_gregorian(),
        },
    ];

    refs
}

/// Calculate output resolution based on params and limits.
fn calculate_resolution(
    params: &CubeQueryParams,
    bbox: &BboxQuery,
    max_cells: usize,
) -> (u32, u32) {
    let res_x = params.resolution_x.unwrap_or(0);
    let res_y = params.resolution_y.unwrap_or(0);

    if res_x == 0 && res_y == 0 {
        // Use native resolution (return 0,0 to signal this)
        return (0, 0);
    }

    // If only one dimension specified, calculate the other to maintain aspect ratio
    let bbox_width = (bbox.east - bbox.west).abs();
    let bbox_height = (bbox.north - bbox.south).abs();
    let aspect = bbox_width / bbox_height;

    let (out_x, out_y) = if res_x > 0 && res_y > 0 {
        (res_x, res_y)
    } else if res_x > 0 {
        let y = (res_x as f64 / aspect).round() as u32;
        (res_x, y.max(1))
    } else {
        let x = (res_y as f64 * aspect).round() as u32;
        (x.max(1), res_y)
    };

    // Ensure we don't exceed max cells
    let total = out_x as usize * out_y as usize;
    if total > max_cells {
        let scale = (max_cells as f64 / total as f64).sqrt();
        let new_x = (out_x as f64 * scale).round() as u32;
        let new_y = (out_y as f64 * scale).round() as u32;
        (new_x.max(1), new_y.max(1))
    } else {
        (out_x, out_y)
    }
}

/// The cells of one parameter at one level, where they are, and the valid time of the dataset
/// they were read from.
type CubeCells = (GridRegion, RegionGeometry, DateTime<Utc>);

/// One parameter's cells for a cube, cut to the request box: its units, the cells and where
/// they are.
///
/// Read as /area reads: a projected grid (HRRR, NBM) only where the box is and sampled onto the
/// box at the grid's own spacing, a 0-360 grid cut at the prime meridian, a lat/lon grid as it
/// is stored. Whatever came back is then cut to the cells whose centres are inside the box
/// ([`crop_to_box`]), so the reader's interpolation buffer (or a whole domain) is never
/// labelled as the box.
async fn read_cube_cells(
    state: &AppState,
    query: &DatasetQuery,
    bbox: &BoundingBox,
    model: &str,
) -> Result<(String, GridRegion, RegionGeometry, DateTime<Utc>), GridProcessorError> {
    let read = state
        .grid_data_service
        .read_area(
            query,
            bbox,
            AreaReadOptions {
                output_size: None,
                crop: Some(*bbox),
            },
        )
        .await?;
    let (region, geometry) = match read.data {
        AreaData::Window(window) => {
            let (width, height) = window.cells;
            (
                window.resample(bbox, width.max(1), height.max(1)),
                RegionGeometry::resampled(),
            )
        }
        // nothing of the dataset is in the box
        AreaData::Region(region) if region.width == 0 || region.height == 0 => {
            (region, RegionGeometry::resampled())
        }
        AreaData::Region(region) => super::area::into_geographic(
            region,
            read.metadata.projection,
            read.metadata.row_origin,
            model,
            &query.parameter,
            bbox,
        ),
    };
    Ok((
        read.metadata.units,
        crop_to_box(&region, geometry, bbox),
        geometry,
        read.valid_time,
    ))
}

/// The cells of `region` whose centres are inside `bbox` (edges included), as a region with the
/// same registration and row order. Empty (0 x 0) when none is.
///
/// Each column is matched to the box by its own whole turn (0 or +-360 degrees), and the
/// result's longitudes are in the box's convention. So a region of a 0-360 grid answers a
/// -180..180 box and the other way round, and a box across the antimeridian (in extended
/// notation, e.g. 170..190) over a -180..180 grid takes the columns of BOTH sides, the eastern
/// ones first (one turn for the whole region kept one side only). Columns that do not join up
/// (a regional grid that does not go round the globe) are not stitched: the longest contiguous
/// run is kept.
pub fn crop_to_box(
    region: &GridRegion,
    geometry: RegionGeometry,
    bbox: &BoundingBox,
) -> GridRegion {
    let empty = || GridRegion::new(vec![], 0, 0, *bbox, region.resolution);
    if region.width == 0 || region.height == 0 {
        return empty();
    }
    let (res_x, res_y) = region.resolution;
    // a hair of slack so a cell exactly on the edge of the box is in whatever the rounding
    let (eps_x, eps_y) = (res_x * 1e-6, res_y * 1e-6);

    // (longitude in the box's convention, source column) of every column inside the box
    let mut cols: Vec<(f64, usize)> = (0..region.width)
        .filter_map(|i| {
            let lon = geometry.lon_of(region, i);
            [0.0, 360.0, -360.0]
                .into_iter()
                .map(|turn| lon + turn)
                .find(|lon| *lon >= bbox.min_lon - eps_x && *lon <= bbox.max_lon + eps_x)
                .map(|lon| (lon, i))
        })
        .collect();
    cols.sort_by(|a, b| a.0.total_cmp(&b.0));
    let cols = longest_contiguous_run(cols, res_x);

    let rows: Vec<usize> = (0..region.height)
        .filter(|&j| {
            let lat = geometry.lat_of(region, j);
            lat >= bbox.min_lat - eps_y && lat <= bbox.max_lat + eps_y
        })
        .collect();
    let (Some(&(lon0, col0)), Some(&row0)) = (cols.first(), rows.first()) else {
        return empty();
    };
    let (width, height) = (cols.len(), rows.len());

    let mut data = Vec::with_capacity(width * height);
    for row in row0..row0 + height {
        let start = row * region.width;
        data.extend(cols.iter().map(|(_, col)| region.data[start + col]));
    }

    // the same registration, moved to the first kept column / row (and by that column's turn)
    let turn = lon0 - geometry.lon_of(region, col0);
    let min_lon = region.bbox.min_lon + col0 as f64 * res_x + turn;
    let (min_lat, max_lat) = match geometry.row_origin {
        RowOrigin::North => {
            let max_lat = region.bbox.max_lat - row0 as f64 * res_y;
            (max_lat - height as f64 * res_y, max_lat)
        }
        RowOrigin::South => {
            let min_lat = region.bbox.min_lat + row0 as f64 * res_y;
            (min_lat, min_lat + height as f64 * res_y)
        }
    };
    GridRegion::new(
        data,
        width,
        height,
        BoundingBox::new(min_lon, min_lat, min_lon + width as f64 * res_x, max_lat),
        region.resolution,
    )
}

/// Of columns sorted by longitude, the longest run in which each is one grid step after the
/// one before (the first such run of several equally long). A column at the same longitude as
/// the one before (the repeated +-180 column of a grid that holds both) is dropped.
fn longest_contiguous_run(cols: Vec<(f64, usize)>, step: f64) -> Vec<(f64, usize)> {
    let mut best: Vec<(f64, usize)> = Vec::new();
    let mut run: Vec<(f64, usize)> = Vec::new();
    for col in cols {
        match run.last() {
            Some(last) if col.0 - last.0 < step * 0.5 => continue,
            Some(last) if col.0 - last.0 > step * 1.5 => {
                if run.len() > best.len() {
                    best = std::mem::take(&mut run);
                } else {
                    run.clear();
                }
            }
            _ => {}
        }
        run.push(col);
    }
    if run.len() > best.len() {
        best = run;
    }
    best
}

/// The ends of the Regular x and y axes (`start`, `stop`) of a cube made of `region`'s cells
/// sampled to `out_width` x `out_height`: the centres of the first and last cells, which is where
/// [`resample_grid`] takes the first and last samples from. One sample: `stop == start`.
pub fn cube_axis_ends(
    region: &GridRegion,
    geometry: RegionGeometry,
    out_width: usize,
    out_height: usize,
) -> ((f64, f64), (f64, f64)) {
    let x_start = geometry.lon_of(region, 0);
    let y_start = geometry.lat_of(region, 0);
    let x_stop = if out_width > 1 {
        geometry.lon_of(region, region.width.saturating_sub(1))
    } else {
        x_start
    };
    let y_stop = if out_height > 1 {
        geometry.lat_of(region, region.height.saturating_sub(1))
    } else {
        y_start
    };
    ((x_start, x_stop), (y_start, y_stop))
}

/// `width` x `height`, scaled down (keeping the shape) to at most `max_cells` cells.
fn cap_cells(width: usize, height: usize, max_cells: usize) -> (usize, usize) {
    let total = width * height;
    if total <= max_cells {
        return (width, height);
    }
    let scale = (max_cells as f64 / total as f64).sqrt();
    let height = ((height as f64 * scale).floor() as usize).max(1);
    let width = ((width as f64 * scale).floor() as usize).max(1);
    // a very long, thin box: the short side cannot go below 1, so the long one gives way
    let width = width.min((max_cells / height).max(1));
    (width, height.min((max_cells / width).max(1)))
}

/// Resample grid data to a new resolution using nearest neighbor: sample `i` of `dst_width` is
/// the source cell nearest to the `i`-th of `dst_width` points spread evenly from the first
/// source column to the last (so the two grids share their first and last cells). An empty
/// source gives nulls.
fn resample_grid(
    data: &[f32],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> Vec<Option<f32>> {
    if src_width == 0 || src_height == 0 {
        return vec![None; dst_width * dst_height];
    }
    let mut result = Vec::with_capacity(dst_width * dst_height);

    for dst_y in 0..dst_height {
        for dst_x in 0..dst_width {
            // Map destination coords to source coords
            let src_x = (dst_x as f64 * (src_width - 1) as f64
                / dst_width.saturating_sub(1).max(1) as f64)
                .round() as usize;
            let src_y = (dst_y as f64 * (src_height - 1) as f64
                / dst_height.saturating_sub(1).max(1) as f64)
                .round() as usize;

            let src_x = src_x.min(src_width - 1);
            let src_y = src_y.min(src_height - 1);

            let idx = src_y * src_width + src_x;
            let value = data[idx];

            if value.is_nan() {
                result.push(None);
            } else {
                result.push(Some(value));
            }
        }
    }

    result
}

fn error_response(status: StatusCode, exc: ExceptionResponse) -> Response {
    let json = serde_json::to_string(&exc).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(json.into())
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_resolution_native() {
        let params = CubeQueryParams {
            bbox: Some("-100,35,-95,40".to_string()),
            z: Some("850".to_string()),
            datetime: None,
            parameter_name: None,
            resolution_x: None,
            resolution_y: None,
            crs: None,
            f: None,
            run: None,
            forecast_hour: None,
        };
        let bbox = BboxQuery::parse("-100,35,-95,40").unwrap();

        let (x, y) = calculate_resolution(&params, &bbox, 10000);
        assert_eq!(x, 0);
        assert_eq!(y, 0);
    }

    #[test]
    fn test_calculate_resolution_specified() {
        let params = CubeQueryParams {
            bbox: Some("-100,35,-95,40".to_string()),
            z: Some("850".to_string()),
            datetime: None,
            parameter_name: None,
            resolution_x: Some(10),
            resolution_y: Some(10),
            crs: None,
            f: None,
            run: None,
            forecast_hour: None,
        };
        let bbox = BboxQuery::parse("-100,35,-95,40").unwrap();

        let (x, y) = calculate_resolution(&params, &bbox, 10000);
        assert_eq!(x, 10);
        assert_eq!(y, 10);
    }

    #[test]
    fn test_calculate_resolution_exceeds_limit() {
        let params = CubeQueryParams {
            bbox: Some("-100,35,-95,40".to_string()),
            z: Some("850".to_string()),
            datetime: None,
            parameter_name: None,
            resolution_x: Some(200),
            resolution_y: Some(200),
            crs: None,
            f: None,
            run: None,
            forecast_hour: None,
        };
        let bbox = BboxQuery::parse("-100,35,-95,40").unwrap();

        let (x, y) = calculate_resolution(&params, &bbox, 1000);
        // Should be scaled down - the algorithm scales by sqrt, so we expect roughly sqrt(1000/40000) * 200 = ~31
        // Allow some tolerance since we use max(1) and rounding
        assert!(x < 200 && y < 200);
        assert!(x > 0 && y > 0);
    }

    #[test]
    fn test_resample_grid() {
        let data = vec![1.0, 2.0, 3.0, 4.0]; // 2x2 grid
        let result = resample_grid(&data, 2, 2, 4, 4);

        assert_eq!(result.len(), 16);
        // Corners should match original values
        assert_eq!(result[0], Some(1.0)); // top-left
        assert_eq!(result[3], Some(2.0)); // top-right
        assert_eq!(result[12], Some(3.0)); // bottom-left
        assert_eq!(result[15], Some(4.0)); // bottom-right
    }

    #[test]
    fn test_resample_grid_with_nan() {
        let data = vec![1.0, f32::NAN, 3.0, 4.0];
        let result = resample_grid(&data, 2, 2, 2, 2);

        assert_eq!(result[0], Some(1.0));
        assert_eq!(result[1], None); // NaN becomes None
        assert_eq!(result[2], Some(3.0));
        assert_eq!(result[3], Some(4.0));
    }

    // ---- WX-064 ----

    #[test]
    fn resampling_an_empty_region_is_nulls_not_a_panic() {
        // a box outside the data: `src_width - 1` used to underflow
        assert_eq!(resample_grid(&[], 0, 0, 3, 2), vec![None; 6]);
        // and a 1 x 1 output of a real region is its first cell
        assert_eq!(
            resample_grid(&[1.0, 2.0, 3.0, 4.0], 2, 2, 1, 1),
            vec![Some(1.0)]
        );
    }

    #[test]
    fn native_resolution_is_capped_like_a_requested_one() {
        assert_eq!(cap_cells(40, 20, 10_000), (40, 20));
        // an HRRR-sized box: scaled down, same shape, under the cap
        let (w, h) = cap_cells(1799, 1059, 10_000);
        assert!(w * h <= 10_000 && w * h > 9_000, "{w}x{h}");
        assert!((w as f64 / h as f64 - 1799.0 / 1059.0).abs() < 0.05);
        assert_eq!(cap_cells(100_000, 1, 10_000), (10_000, 1));
        assert_eq!(cap_cells(1, 100_000, 10_000), (1, 10_000));
    }
}
