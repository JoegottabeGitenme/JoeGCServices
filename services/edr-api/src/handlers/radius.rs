//! Radius query handler.
//!
//! Returns data within a defined radius of a specified coordinate point.
//! Per OGC EDR spec, radius queries require:
//! - coords: POINT or MULTIPOINT (center of circle)
//! - within: radius value (e.g., "100")
//! - within-units: unit for radius (km, mi, m, nm)

use axum::{
    extract::{Extension, Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use edr_protocol::{
    coverage_json::CovJsonParameter, parameters::Unit, queries::DateTimeQuery,
    responses::ExceptionResponse, CoverageJson, DistanceUnit, EdrFeatureCollection, ParsedCoords,
    PositionQuery, RadiusQuery,
};
use grid_processor::{
    AreaData, AreaReadOptions, BoundingBox, DatasetQuery, GridDataService, GridProcessorError,
    GridRegion, NativeWindow,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::availability::ModelAvailability;
use crate::cache_policy::{impl_time_selectors, TimeSelectors};
use crate::config::build_level_string;
use crate::content_negotiation::{check_png_not_supported, negotiate_format, OutputFormat};
use crate::handlers::forecast_params::{validate_not_observation_data, ForecastParams};
use crate::handlers::observations::{obs_radius_query_handler, ObsRadiusQueryParams};
use crate::handlers::{CellRegistration, RegionGeometry};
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

/// Query parameters for radius endpoint.
#[derive(Debug, Deserialize)]
pub struct RadiusQueryParams {
    /// Coordinates as WKT POINT or MULTIPOINT. Required parameter.
    pub coords: Option<String>,

    /// Radius value. Required parameter.
    pub within: Option<String>,

    /// Distance units for the within parameter. Required parameter.
    #[serde(rename = "within-units")]
    pub within_units: Option<String>,

    /// Vertical level(s).
    pub z: Option<String>,

    /// Datetime instant or interval.
    pub datetime: Option<String>,

    /// Parameter name(s) to retrieve.
    #[serde(rename = "parameter-name")]
    pub parameter_name: Option<String>,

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

    /// Backing collections to sample (populated-places collection only).
    pub collections: Option<String>,

    /// Minimum population filter (populated-places collection only).
    #[serde(rename = "min-population")]
    pub min_population: Option<i64>,

    /// linear-features-only: `?conditions=latest` merges trail-physics
    /// output into each feature's properties. See
    /// `linear_features::TrailRadiusParams::conditions`.
    pub conditions: Option<String>,

    /// Feature collections (trails, storm events) and point-observation
    /// collections: maximum features returned. Ignored by gridded collections.
    pub limit: Option<i64>,

    /// linear-features-only: `feature_class` filter (e.g. `mtb_trail`).
    pub class: Option<String>,

    /// lightning-only: server-relative time window, an ISO-8601 duration
    /// (e.g. `PT10M`). See `lightning` module docs.
    pub window: Option<String>,

    /// lightning-only: change-feed cursor -- only flashes with `id` greater than this.
    pub after: Option<i64>,

    /// lightning-only: `goes-east` (default), `goes-west` or `both`.
    pub satellite: Option<String>,
}

// `run` is validated but the newest run is queried, so it does not pin the time
// for caching (see cache_policy).
impl_time_selectors!(RadiusQueryParams, ignores_run);

// The `*_params` functions below translate this generic struct into each
// backend's own. They are separate pure functions (not inline struct literals
// in the handler) so a dropped field is caught by a unit test: before
// Session 14 every arm hardcoded `limit: None` -- and the struct had no
// `limit`/`class` fields at all, so serde silently discarded them from the
// query string. `?limit=3` returned the 1000 default.

fn trail_radius_params(
    p: &RadiusQueryParams,
) -> crate::handlers::linear_features::TrailRadiusParams {
    crate::handlers::linear_features::TrailRadiusParams {
        coords: p.coords.clone(),
        within: p.within.clone(),
        within_units: p.within_units.clone(),
        limit: p.limit,
        class: p.class.clone(),
        f: p.f.clone(),
        conditions: p.conditions.clone(),
    }
}

fn lightning_radius_params(
    p: &RadiusQueryParams,
) -> crate::handlers::lightning::LightningRadiusParams {
    crate::handlers::lightning::LightningRadiusParams {
        coords: p.coords.clone(),
        within: p.within.clone(),
        within_units: p.within_units.clone(),
        datetime: p.datetime.clone(),
        window: p.window.clone(),
        after: p.after,
        satellite: p.satellite.clone(),
        limit: p.limit,
        f: p.f.clone(),
    }
}

fn storm_radius_params(p: &RadiusQueryParams) -> crate::handlers::storm_events::StormRadiusParams {
    crate::handlers::storm_events::StormRadiusParams {
        coords: p.coords.clone(),
        within: p.within.clone(),
        within_units: p.within_units.clone(),
        datetime: p.datetime.clone(),
        limit: p.limit,
        f: p.f.clone(),
    }
}

fn obs_radius_params(p: &RadiusQueryParams) -> ObsRadiusQueryParams {
    ObsRadiusQueryParams {
        coords: p.coords.clone().unwrap_or_default(),
        within: p.within.clone(),
        within_units: p.within_units.clone(),
        datetime: p.datetime.clone(),
        parameter_name: p.parameter_name.clone(),
        f: p.f.clone(),
        limit: p.limit,
    }
}

/// GET /edr/collections/:collection_id/radius
///
/// For point observation collections (METAR, TAF, etc.), dispatches to observation handler.
pub async fn radius_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<RadiusQueryParams>,
    headers: HeaderMap,
) -> Response {
    // Check if this is a point data collection (METAR observations or TAF forecasts)
    // or a feature collection (storm events: hail/wind/tornado).
    {
        let config = state.edr_config.read().await;
        if let Some((model_config, _)) = config.find_collection(&collection_id) {
            if model_config.data_type.is_populated_places() {
                let pop_params = crate::handlers::locations::PopulatedForecastParams {
                    coords: params.coords.clone(),
                    collections: params.collections.clone(),
                    datetime: params.datetime.clone(),
                    within: params.within.clone(),
                    within_units: params.within_units.clone(),
                    min_population: params.min_population,
                    limit: None,
                    f: params.f.clone(),
                };
                drop(config);
                return crate::handlers::locations::populated_radius_handler(
                    Extension(state.clone()),
                    Path(collection_id),
                    Query(pop_params),
                )
                .await;
            }
            if model_config.data_type.is_feature_data() {
                if model_config.observation_source.as_deref() == Some("lightning") {
                    let lightning_params = lightning_radius_params(&params);
                    drop(config);
                    return crate::handlers::lightning::lightning_radius_handler(
                        Extension(state.clone()),
                        Path(collection_id),
                        Query(lightning_params),
                    )
                    .await;
                }
                if model_config.observation_source.as_deref() == Some("linear_features") {
                    let trail_params = trail_radius_params(&params);
                    drop(config);
                    return crate::handlers::linear_features::trail_radius_handler(
                        Extension(state.clone()),
                        Path(collection_id),
                        Query(trail_params),
                    )
                    .await;
                }
                let storm_params = storm_radius_params(&params);
                drop(config);
                return crate::handlers::storm_events::storm_radius_handler(
                    Extension(state.clone()),
                    Path(collection_id),
                    Query(storm_params),
                )
                .await;
            }
            if model_config.data_type.is_point_data() {
                // Convert the coords to format observation handler expects
                let obs_params = obs_radius_params(&params);
                return obs_radius_query_handler(
                    Extension(state.clone()),
                    Path(collection_id),
                    Query(obs_params),
                    headers,
                )
                .await;
            }
        }
    }

    // Use latest instance
    radius_query(state, collection_id, None, params, headers).await
}

/// GET /edr/collections/:collection_id/instances/:instance_id/radius
pub async fn instance_radius_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((collection_id, instance_id)): Path<(String, String)>,
    Query(params): Query<RadiusQueryParams>,
    headers: HeaderMap,
) -> Response {
    radius_query(state, collection_id, Some(instance_id), params, headers).await
}

async fn radius_query(
    state: Arc<AppState>,
    collection_id: String,
    instance_id: Option<String>,
    params: RadiusQueryParams,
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

    // PNG output is not supported for radius queries
    if let Some(response) = check_png_not_supported(output_format, "radius") {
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

    // Check for required coords parameter
    let coords_str = match &params.coords {
        Some(c) if !c.trim().is_empty() => c.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("Missing required parameter: coords"),
            );
        }
    };

    // Check for required within parameter
    let within_str = match &params.within {
        Some(w) if !w.trim().is_empty() => w.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("Missing required parameter: within"),
            );
        }
    };

    // Check for required within-units parameter
    let within_units_str = match &params.within_units {
        Some(u) if !u.trim().is_empty() => u.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("Missing required parameter: within-units"),
            );
        }
    };

    // Parse the radius value
    let within_value = match RadiusQuery::parse_within(within_str) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid within parameter: {}", e)),
            );
        }
    };

    // Parse the distance units
    let distance_unit = match DistanceUnit::parse(within_units_str) {
        Ok(u) => u,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid within-units parameter: {}", e)),
            );
        }
    };

    // Parse coordinates - supports both POINT and MULTIPOINT
    let parsed_coords = match PositionQuery::parse_coords_multi(coords_str) {
        Ok(c) => c,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!(
                    "Invalid coordinates: {}. Expected POINT or MULTIPOINT.",
                    e
                )),
            );
        }
    };

    // Extract center points for processing
    let center_points: Vec<(f64, f64)> = match &parsed_coords {
        ParsedCoords::Single(lon, lat) => vec![(*lon, *lat)],
        ParsedCoords::Multi(points) => points.clone(),
    };

    // Create RadiusQuery objects for each center point
    let radius_queries: Vec<RadiusQuery> = center_points
        .iter()
        .map(|(lon, lat)| RadiusQuery::new(*lon, *lat, within_value, distance_unit))
        .collect();

    // Check radius size limit
    let radius_km = distance_unit.to_kilometers(within_value);
    let max_radius_km = model_config.limits.max_radius_km.unwrap_or(500.0);
    if radius_km > max_radius_km {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(format!(
                "Radius too large: {:.2} km exceeds limit of {:.2} km",
                radius_km, max_radius_km
            )),
        );
    }

    // Parse vertical levels
    let z_values = if let Some(ref z) = params.z {
        match crate::validation::resolve_z(z, collection_def) {
            Ok(values) => {
                // Validate z values against collection's vertical extent
                if let Err(e) = validate_z_against_vertical_extent(&values, collection_def) {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        ExceptionResponse::bad_request(e),
                    );
                }
                Some(values)
            }
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!("Invalid z parameter: {}", e)),
                );
            }
        }
    } else {
        None
    };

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
    if let Err(why) = super::lon_lat_crs_only("radius", params.crs.as_deref()) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Parse parameter names
    let requested_params = params
        .parameter_name
        .as_ref()
        .map(|p| PositionQuery::parse_parameter_names(p))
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

    // For radius query, we compute the union bounding box of all circles
    let union_bbox = compute_union_bbox(&radius_queries);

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

    // Check response size limits
    let num_levels = z_values.as_ref().map(|v| v.len()).unwrap_or(1);
    let num_times = if time_strings.is_empty() {
        1
    } else {
        time_strings.len()
    };

    // Conservative resolution estimate for grid points
    let resolution = 0.05;

    let estimate = ResponseSizeEstimate::for_radius(
        params_to_query.len(),
        num_times,
        num_levels,
        radius_km,
        resolution,
    );

    if let Err(limit_err) = estimate.check_limits(&model_config.limits) {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(limit_err.to_string()),
        );
    }

    // Parse instance_id if provided and validate it exists
    let reference_time = if let Some(ref id) = instance_id {
        match chrono::DateTime::parse_from_rfc3339(id) {
            Ok(dt) => {
                let ref_time = dt.with_timezone(&chrono::Utc);

                // Validate that this instance actually exists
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
                        // Continue anyway - the query will fail if instance doesn't exist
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

    // For multi-z queries, we include all z values in the domain
    let is_multi_z = z_values.as_ref().map(|v| v.len() > 1).unwrap_or(false);
    let z_val = z_values.as_ref().and_then(|v| v.first().copied());

    // One instant and one level per response: the rest was never read, only listed
    if let Some(why) = super::single_slice_only(
        "radius",
        time_strings.len(),
        z_values.as_ref().map_or(1, Vec::len),
    ) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Parse time strings to DateTime<Utc>
    let parsed_times: Vec<DateTime<Utc>> = time_strings
        .iter()
        .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .collect();

    // Use the first time for the query (or None for latest)
    let query_time = parsed_times.first().copied();

    // Query the grid data for the first parameter to get grid coordinates
    let first_param = match params_to_query.first() {
        Some(p) => p,
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("No parameters specified"),
            );
        }
    };

    // Find the parameter definition
    let param_def = collection_def
        .parameters
        .iter()
        .find(|p| p.name == *first_param);

    // Build the level string
    let level_str = build_level_string(&collection_def.level_filter, param_def, z_val);

    // Build the DatasetQuery using the appropriate type (forecast vs observation)
    let mut query = model_config.create_query(first_param);

    if let Some(level) = &level_str {
        query = query.at_level(level);
    }

    query = query.in_run_at(reference_time, query_time);

    // Read the region using the union bounding box
    let grid_bbox = BoundingBox::new(
        union_bbox.west,
        union_bbox.south,
        union_bbox.east,
        union_bbox.north,
    );

    let (region, geometry, valid_time) =
        match read_circle_region(&state.grid_data_service, &query, &grid_bbox).await {
            Ok(r) => r,
            Err(e) => {
                return handle_grid_read_error(e, "read region");
            }
        };

    // A datetime resolves to the NEAREST dataset with no bound: an instant the collection has
    // nothing near is a 404, not its first or last grid (and the `t` below is the dataset's own
    // valid time, not the requested instant).
    if let (Some(requested), None) = (query_time, reference_time) {
        if !super::datetime_is_answerable(
            &state.catalog,
            &model_config.model,
            &params_to_query,
            requested,
            valid_time,
        )
        .await
        {
            return super::no_data_for_datetime(
                &collection_id,
                params.datetime.as_deref().unwrap_or_default(),
            );
        }
    }

    // Build x and y coordinate arrays: where each cell really is (see `RegionGeometry`)
    let (x_values, y_values) = geometry.axes(&region);

    // The size limit again, now that the grid's real size is known (the check before the read
    // guessed the cell count from an assumed 0.05 degree resolution)
    let sized =
        ResponseSizeEstimate::for_grid(params_to_query.len(), 1, 1, region.width, region.height);
    if let Err(limit_err) = sized.check_limits(&model_config.limits) {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(limit_err.to_string()),
        );
    }

    // Build the time axis: the valid time of the dataset that was read (the instant the values
    // are for), not the requested instant and not every instant of a list or interval
    let t_values = query_time.map(|_| vec![super::rfc3339_z(valid_time)]);

    // Build z axis - include all requested z values
    let z_axis = if is_multi_z {
        z_values.clone()
    } else {
        z_val.map(|z| vec![z])
    };

    // Create CoverageJSON with Grid domain
    let mut coverage = CoverageJson {
        type_: edr_protocol::coverage_json::CoverageType::Coverage,
        domain: edr_protocol::Domain::grid(x_values.clone(), y_values.clone(), t_values, z_axis),
        parameters: Some(std::collections::HashMap::new()),
        ranges: Some(std::collections::HashMap::new()),
    };

    // For each parameter, query the data and add to coverage
    for param_name in &params_to_query {
        // Find the parameter definition
        let param_def = collection_def
            .parameters
            .iter()
            .find(|p| p.name == *param_name);

        // Build the level string
        let level_str = build_level_string(&collection_def.level_filter, param_def, z_val);

        // Build the DatasetQuery using the appropriate type (forecast vs observation)
        let mut query = model_config.create_query(param_name);

        if let Some(level) = &level_str {
            query = query.at_level(level);
        }

        query = query.in_run_at(reference_time, query_time);

        // Get metadata for units
        let metadata = state.grid_data_service.get_metadata(&query).await.ok();
        let units_str = metadata
            .as_ref()
            .map(|m| m.units.clone())
            .unwrap_or_default();

        // Read the region for this parameter
        match read_circle_region(&state.grid_data_service, &query, &grid_bbox).await {
            Ok((param_region, param_geometry, _)) => {
                // Apply radius mask - set values outside all circles to null
                // Uses Haversine distance for accurate distance calculation
                let values = mask_to_circles(&param_region, param_geometry, &radius_queries);

                let unit = Unit::from_symbol(&units_str);
                let cov_param = CovJsonParameter::new(param_name).with_unit(unit);

                // Add the parameter and data
                let shape = vec![y_values.len(), x_values.len()];
                let axis_names = vec!["y".to_string(), "x".to_string()];

                coverage = coverage.with_parameter_array_nullable(
                    param_name, cov_param, values, shape, axis_names,
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to query {}/{}: {}",
                    model_config.model,
                    param_name,
                    e
                );
                // Add parameter with null values
                let cov_param = CovJsonParameter::new(param_name);
                let null_values: Vec<Option<f32>> = vec![None; y_values.len() * x_values.len()];
                let shape = vec![y_values.len(), x_values.len()];
                let axis_names = vec!["y".to_string(), "x".to_string()];

                coverage = coverage.with_parameter_array_nullable(
                    param_name,
                    cov_param,
                    null_values,
                    shape,
                    axis_names,
                );
            }
        }
    }

    // Serialize response based on requested format
    let (json, content_type) = match output_format {
        OutputFormat::GeoJson => {
            let geojson = EdrFeatureCollection::from(&coverage);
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
        OutputFormat::CoverageJson => match serde_json::to_string_pretty(&coverage) {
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
            EndpointType::Radius,
            Some(&collection_id),
            &params_to_query,
            format_from_output(&output_format),
            timer.elapsed_us(),
            true,
            client_ip.as_deref(),
            user_agent.as_deref(),
        )
        .await;

    // Record geographic extent for heatmap (use union bbox of all radius queries)
    let union_bbox = compute_union_bbox(&radius_queries);
    state
        .metrics
        .record_query_extent(
            union_bbox.west,
            union_bbox.south,
            union_bbox.east,
            union_bbox.north,
            "radius",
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

/// The cells around a radius query as a regular longitude/latitude grid whose cell centres are
/// where the cell is: what the handler masks with the circle and reports as axes.
///
/// A lat/lon grid is its own regular grid, read for `bbox`. A projected grid (HRRR, NBM) is not:
/// its rows and columns are in metres on the projection, and its whole-grid read has the extent of
/// the dataset but no regular lon/lat spacing, so computing a cell's longitude and latitude as
/// `min + (i + 0.5) * resolution` put every cell kilometres from where it is (a 2 km circle on a
/// cell's centre found other cells, or none). Read just the cells the box needs and sample them
/// onto a lattice of native spacing (see [`lattice_over`]).
///
/// The second value says where the cells are relative to the region's bbox: a lat/lon read sits
/// on its grid points, a resampled lattice is cell-edge registered ([`RegionGeometry`]).
async fn read_circle_region(
    service: &GridDataService,
    query: &DatasetQuery,
    bbox: &BoundingBox,
) -> Result<(GridRegion, RegionGeometry, DateTime<Utc>), GridProcessorError> {
    let read = service
        .read_area(
            query,
            bbox,
            AreaReadOptions {
                output_size: None,
                crop: Some(*bbox),
            },
        )
        .await?;
    let valid_time = read.valid_time;
    let (region, geometry) = match read.data {
        // A lat/lon grid as stored. (A projected grid that could not be windowed comes back
        // whole and has no regular lon/lat spacing at all; it keeps the old cell-edge reading.)
        AreaData::Region(region) if !read.metadata.projection.requires_projection_transform() => (
            region,
            RegionGeometry {
                registration: CellRegistration::GridPoint,
                row_origin: read.metadata.row_origin,
            },
        ),
        AreaData::Region(region) => (region, RegionGeometry::resampled()),
        AreaData::Window(window) => (lattice_over(&window, bbox), RegionGeometry::resampled()),
    };
    Ok((region, geometry, valid_time))
}

/// The cells of `region` inside any of the circles (`None` elsewhere, and where there is no
/// data), in the row order of `region`. A cell is where `geometry` says it is.
pub fn mask_to_circles(
    region: &GridRegion,
    geometry: RegionGeometry,
    circles: &[RadiusQuery],
) -> Vec<Option<f32>> {
    region
        .data
        .iter()
        .enumerate()
        .map(|(idx, &value)| {
            let lon = geometry.lon_of(region, idx % region.width);
            let lat = geometry.lat_of(region, idx / region.width);
            // Check if point is inside any of the radius circles (union)
            let inside_any = circles.iter().any(|rq| rq.contains_point(lon, lat));
            (inside_any && !value.is_nan()).then_some(value)
        })
        .collect()
}

/// Sample the cells of a projected grid onto a lon/lat lattice centred on the middle of `bbox`
/// whose spacing is that of the grid's own cells there, an odd number of them across each way, so
/// that the middle of `bbox` -- the centre of a circle -- is a lattice point, and a circle smaller
/// than a cell still holds one.
///
/// A multi-circle query is centred on the middle of the union of its circles, not on a circle.
fn lattice_over(window: &NativeWindow, bbox: &BoundingBox) -> GridRegion {
    let (cells_x, cells_y) = window.cells;
    let (step_lon, step_lat) = (
        bbox.width() / cells_x as f64,
        bbox.height() / cells_y as f64,
    );
    // round up to odd
    let (nx, ny) = (cells_x | 1, cells_y | 1);
    let (mid_lon, mid_lat) = bbox.center();
    let (half_lon, half_lat) = (nx as f64 * step_lon / 2.0, ny as f64 * step_lat / 2.0);
    window.resample(
        &BoundingBox::new(
            mid_lon - half_lon,
            mid_lat - half_lat,
            mid_lon + half_lon,
            mid_lat + half_lat,
        ),
        nx,
        ny,
    )
}

/// Compute the union bounding box for multiple radius queries.
fn compute_union_bbox(radius_queries: &[RadiusQuery]) -> edr_protocol::BboxQuery {
    let mut west = f64::MAX;
    let mut south = f64::MAX;
    let mut east = f64::MIN;
    let mut north = f64::MIN;

    for rq in radius_queries {
        let bbox = rq.bounding_box();
        west = west.min(bbox.west);
        south = south.min(bbox.south);
        east = east.max(bbox.east);
        north = north.max(bbox.north);
    }

    edr_protocol::BboxQuery {
        west,
        south,
        east,
        north,
    }
}

fn error_response(status: StatusCode, exc: ExceptionResponse) -> Response {
    let json = serde_json::to_string(&exc).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(json.into())
        .unwrap()
}

/// Handle a GridProcessorError from a read_region/read_point call, returning
/// an appropriate HTTP response. DataUnavailable errors get a 404 instead of 500.
fn handle_grid_read_error(e: GridProcessorError, context: &str) -> Response {
    if e.is_data_unavailable() {
        tracing::warn!("Data unavailable during {}: {}", context, e);
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!(
                "No data currently available. The data may not have been ingested yet \
                 or may have expired. Details: {}",
                e
            )),
        );
    }
    if matches!(e, GridProcessorError::NotFound(_)) {
        tracing::warn!("Dataset not found during {}: {}", context, e);
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(e.to_string()),
        );
    }
    tracing::error!("Failed to {}: {}", context, e);
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        ExceptionResponse::internal_error(format!("Failed to {}: {}", context, e)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_distance_unit_parsing() {
        assert!(DistanceUnit::parse("km").is_ok());
        assert!(DistanceUnit::parse("mi").is_ok());
        assert!(DistanceUnit::parse("m").is_ok());
        assert!(DistanceUnit::parse("nm").is_ok());
        assert!(DistanceUnit::parse("invalid").is_err());
    }

    #[test]
    fn test_radius_query_creation() {
        let rq = RadiusQuery::new(-97.5, 35.2, 100.0, DistanceUnit::Kilometers);
        assert_eq!(rq.center_lon, -97.5);
        assert_eq!(rq.center_lat, 35.2);
        assert!((rq.radius_km() - 100.0).abs() < 0.01);
    }

    #[test]
    fn test_compute_union_bbox() {
        let queries = vec![
            RadiusQuery::new(-100.0, 35.0, 50.0, DistanceUnit::Kilometers),
            RadiusQuery::new(-95.0, 40.0, 50.0, DistanceUnit::Kilometers),
        ];

        let bbox = compute_union_bbox(&queries);

        // The union should encompass both circles
        assert!(bbox.west < -100.0);
        assert!(bbox.east > -95.0);
        assert!(bbox.south < 35.0);
        assert!(bbox.north > 40.0);
    }

    #[test]
    fn test_radius_contains_point() {
        let rq = RadiusQuery::new(-97.5, 35.5, 100.0, DistanceUnit::Kilometers);

        // Center should be inside
        assert!(rq.contains_point(-97.5, 35.5));

        // Point far away should be outside
        assert!(!rq.contains_point(-90.0, 35.5));
    }

    // ---- Session 14: limit/class were silently dropped by this dispatcher ----

    fn parse(qs: &str) -> RadiusQueryParams {
        let uri: axum::http::Uri = format!("/radius?{}", qs).parse().unwrap();
        Query::<RadiusQueryParams>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn limit_and_class_survive_real_query_string_parsing() {
        // Before the fix RadiusQueryParams had no such fields, so serde dropped
        // them from the query string and `?limit=3` returned the 1000 default.
        let p =
            parse("coords=POINT(-105.2%2039.7)&within=5&within-units=km&limit=3&class=mtb_trail");
        assert_eq!(p.limit, Some(3));
        assert_eq!(p.class.as_deref(), Some("mtb_trail"));
    }

    #[test]
    fn omitted_limit_and_class_stay_none() {
        let p = parse("coords=POINT(-105.2%2039.7)&within=5&within-units=km");
        assert_eq!(p.limit, None);
        assert_eq!(p.class, None);
    }

    #[test]
    fn trail_translation_threads_every_field_including_limit_and_class() {
        let p = parse("coords=POINT(-105.2%2039.7)&within=5&within-units=km&limit=3&class=mtb_trail&conditions=latest&f=geojson");
        let t = trail_radius_params(&p);
        assert_eq!(t.limit, Some(3));
        assert_eq!(t.class.as_deref(), Some("mtb_trail"));
        assert_eq!(t.conditions.as_deref(), Some("latest"));
        assert_eq!(t.within.as_deref(), Some("5"));
        assert_eq!(t.within_units.as_deref(), Some("km"));
        assert_eq!(t.coords.as_deref(), Some("POINT(-105.2 39.7)"));
        assert_eq!(t.f.as_deref(), Some("geojson"));
    }

    #[test]
    fn storm_and_observation_translations_thread_limit() {
        // Same bug class: both arms hardcoded `limit: None`.
        let p = parse("coords=POINT(-97%2035)&within=50&within-units=km&limit=7&datetime=2026-01-01T00:00:00Z");
        assert_eq!(storm_radius_params(&p).limit, Some(7));
        assert_eq!(
            storm_radius_params(&p).datetime.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(obs_radius_params(&p).limit, Some(7));
    }

    #[test]
    fn lightning_translation_threads_every_field() {
        let p = parse("coords=POINT(-105.2%2039.7)&within=30&within-units=km&datetime=2026-10-07T20:00:00Z/..&limit=9&window=PT30M&after=7&satellite=both");
        let l = lightning_radius_params(&p);
        assert_eq!(l.coords.as_deref(), Some("POINT(-105.2 39.7)"));
        assert_eq!(
            (l.within.as_deref(), l.within_units.as_deref()),
            (Some("30"), Some("km"))
        );
        assert_eq!(l.datetime.as_deref(), Some("2026-10-07T20:00:00Z/.."));
        assert_eq!(
            (
                l.limit,
                l.window.as_deref(),
                l.after,
                l.satellite.as_deref()
            ),
            (Some(9), Some("PT30M"), Some(7), Some("both"))
        );
    }
}
