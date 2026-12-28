//! Corridor query handler.
//!
//! Returns data along and around a path defined by the coords parameter.
//! A corridor is a volumetric region around a trajectory path with specified
//! width (horizontal) and optional height (vertical) dimensions.
//!
//! The response is a CoverageCollection containing multiple trajectories:
//! - The centerline trajectory
//! - Offset trajectories on either side (perpendicular to the path direction)
//!
//! Per OGC EDR spec, corridor queries require:
//! - coords: LINESTRING, LINESTRINGZ, LINESTRINGM, LINESTRINGZM or MULTI* variants
//! - corridor-width: Total width of corridor (trajectory is center)
//! - width-units: Units for width (km, mi, m, nm)
//!
//! Optional parameters:
//! - corridor-height: Total height of corridor (defaults to 0 for 2D corridor)
//! - height-units: Units for height (defaults to "m")
//!
//! **The corridor is NOT sampled vertically** (WX-076): whatever `corridor-height` is, each
//! waypoint is read at ONE level (its own Z, else the `z` parameter, else the parameter's
//! default level). The response says so and names the level(s) it holds: the
//! `X-EDR-Corridor-Level` header and a top-level `corridorVertical` member of the body, see
//! [`corridor_vertical`].
//!
//! The Z coordinate (in LINESTRINGZ/LINESTRINGZM) represents height.
//! The M coordinate (in LINESTRINGM/LINESTRINGZM) represents Unix epoch time.
//!
//! Error conditions (HTTP 400):
//! - Missing required parameters (coords, corridor-width, width-units)
//! - coords=LINESTRINGZ with z parameter (conflict)
//! - coords=LINESTRINGM with datetime parameter (conflict)
//! - coords=LINESTRINGZM with z or datetime parameter (conflict)
//! - Invalid unit values not in collection metadata

use axum::{
    extract::{Extension, Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, TimeZone, Utc};
use edr_protocol::{
    coverage_json::{CovJsonParameter, CoverageCollection},
    parameters::Unit,
    queries::DateTimeQuery,
    responses::ExceptionResponse,
    CoverageJson, DistanceUnit, EdrFeatureCollection, PositionQuery, TrajectoryQuery, VerticalUnit,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::availability::ModelAvailability;
use crate::cache_policy::{impl_time_selectors, TimeSelectors};
use crate::config::build_level_string;
use crate::content_negotiation::{check_png_not_supported, negotiate_format, OutputFormat};
use crate::handlers::forecast_params::{validate_not_observation_data, ForecastParams};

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
use crate::limits::{check_corridor_length, ResponseSizeEstimate};
use crate::metrics::{
    extract_client_ip, extract_user_agent, format_from_output, EndpointType, Timer,
};
use crate::state::AppState;
use crate::validation::validate_z_against_vertical_extent;

/// Query parameters for corridor endpoint.
#[derive(Debug, Deserialize)]
pub struct CorridorQueryParams {
    /// Coordinates as WKT LINESTRING or MULTILINESTRING. Required parameter.
    pub coords: Option<String>,

    /// Corridor width value. Required parameter.
    #[serde(rename = "corridor-width")]
    pub corridor_width: Option<String>,

    /// Units for corridor width (km, mi, m, nm). Required parameter.
    #[serde(rename = "width-units")]
    pub width_units: Option<String>,

    /// Corridor height value. Required parameter.
    #[serde(rename = "corridor-height")]
    pub corridor_height: Option<String>,

    /// Units for corridor height (m, km, hPa, mb, Pa). Required parameter.
    #[serde(rename = "height-units")]
    pub height_units: Option<String>,

    /// Vertical level(s) - only valid if coords doesn't include Z.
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
    // TODO: Stretch goal - resolution parameters
    // /// Number of positions across corridor width.
    // #[serde(rename = "resolution-x")]
    // pub resolution_x: Option<String>,
    //
    // /// Number of positions along trajectory path.
    // #[serde(rename = "resolution-y")]
    // pub resolution_y: Option<String>,
    //
    // /// Number of positions through corridor height.
    // #[serde(rename = "resolution-z")]
    // pub resolution_z: Option<String>,
}

// `run` is validated but the newest run is queried, so it does not pin the time
// for caching (see cache_policy).
impl_time_selectors!(CorridorQueryParams, ignores_run);

/// Supported width units for corridor queries.
const SUPPORTED_WIDTH_UNITS: &[&str] = &["km", "m", "mi", "nm"];

/// Supported height units for corridor queries.
const SUPPORTED_HEIGHT_UNITS: &[&str] = &["m", "km", "hPa", "mb", "Pa"];

/// Default number of cross-section samples across the corridor width.
/// This creates 3 trajectories: left edge, centerline, right edge.
const DEFAULT_RESOLUTION_X: usize = 3;

/// Earth radius in kilometers for distance calculations.
const EARTH_RADIUS_KM: f64 = 6371.0;

/// Initial great-circle bearing (forward azimuth) from point 1 to point 2, in radians,
/// clockwise from true north: 0 = north, π/2 = east, ±π = south, -π/2 = west.
///
/// Standard formula on the sphere,
/// `atan2(sin Δλ · cos φ2, cos φ1 · sin φ2 − sin φ1 · cos φ2 · cos Δλ)`;
/// within ~0.1° of the WGS84 geodesic azimuth (pyproj) for the legs a route is made of.
fn calculate_bearing(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    let lon1_rad = lon1.to_radians();
    let lat1_rad = lat1.to_radians();
    let lon2_rad = lon2.to_radians();
    let lat2_rad = lat2.to_radians();

    let d_lon = lon2_rad - lon1_rad;

    // east component, north component
    let y = d_lon.sin() * lat2_rad.cos();
    let x = lat1_rad.cos() * lat2_rad.sin() - lat1_rad.sin() * lat2_rad.cos() * d_lon.cos();

    y.atan2(x)
}

/// Bearing of travel on ARRIVAL at point 2 coming from point 1 along the great circle, in
/// radians clockwise from north. On a long or high-latitude leg this differs from the initial
/// bearing at point 1 (a great circle is not a line of constant bearing); it is the reverse of
/// the bearing from point 2 back to point 1.
fn arrival_bearing(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    calculate_bearing(lon2, lat2, lon1, lat1) + std::f64::consts::PI
}

/// Calculate a point at a given distance and bearing from a starting point.
/// Uses the haversine formula for spherical Earth approximation.
fn destination_point(lon: f64, lat: f64, bearing_rad: f64, distance_km: f64) -> (f64, f64) {
    let lat_rad = lat.to_radians();
    let lon_rad = lon.to_radians();

    let angular_dist = distance_km / EARTH_RADIUS_KM;

    let lat2 = (lat_rad.sin() * angular_dist.cos()
        + lat_rad.cos() * angular_dist.sin() * bearing_rad.cos())
    .asin();

    let lon2 = lon_rad
        + (bearing_rad.sin() * angular_dist.sin() * lat_rad.cos())
            .atan2(angular_dist.cos() - lat_rad.sin() * lat2.sin());

    (lon2.to_degrees(), lat2.to_degrees())
}

/// Calculate perpendicular offset points for a waypoint on a trajectory.
/// Returns (left_offset_point, right_offset_point): the points `offset_km` to the left and to
/// the right of the direction of travel, measured along the great circle perpendicular to the
/// route's bearing at the waypoint (the mean of the incoming and outgoing bearings at a turn).
fn calculate_perpendicular_offsets(
    prev_lon: Option<f64>,
    prev_lat: Option<f64>,
    lon: f64,
    lat: f64,
    next_lon: Option<f64>,
    next_lat: Option<f64>,
    offset_km: f64,
) -> ((f64, f64), (f64, f64)) {
    // Calculate the bearing at this point
    let bearing = if let (Some(next_lon), Some(next_lat)) = (next_lon, next_lat) {
        if let (Some(prev_lon), Some(prev_lat)) = (prev_lon, prev_lat) {
            // Average of incoming and outgoing bearings
            let b1 = arrival_bearing(prev_lon, prev_lat, lon, lat);
            let b2 = calculate_bearing(lon, lat, next_lon, next_lat);
            // Average the bearings (handling wrap-around)
            let sin_avg = (b1.sin() + b2.sin()) / 2.0;
            let cos_avg = (b1.cos() + b2.cos()) / 2.0;
            sin_avg.atan2(cos_avg)
        } else {
            // First point: use bearing to next
            calculate_bearing(lon, lat, next_lon, next_lat)
        }
    } else if let (Some(prev_lon), Some(prev_lat)) = (prev_lon, prev_lat) {
        // Last point: use bearing from previous
        arrival_bearing(prev_lon, prev_lat, lon, lat)
    } else {
        // Single point: no direction of travel; treat it as heading north (edges west/east)
        0.0
    };

    // Perpendicular bearings. Bearings grow clockwise, so the left-hand side of the direction
    // of travel is bearing - 90 degrees and the right-hand side is bearing + 90 degrees.
    let left_bearing = bearing - std::f64::consts::FRAC_PI_2;
    let right_bearing = bearing + std::f64::consts::FRAC_PI_2;

    let left = destination_point(lon, lat, left_bearing, offset_km);
    let right = destination_point(lon, lat, right_bearing, offset_km);

    (left, right)
}

/// GET /edr/collections/:collection_id/corridor
pub async fn corridor_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<CorridorQueryParams>,
    headers: HeaderMap,
) -> Response {
    // Use latest instance
    corridor_query(state, collection_id, None, params, headers).await
}

/// GET /edr/collections/:collection_id/instances/:instance_id/corridor
pub async fn instance_corridor_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((collection_id, instance_id)): Path<(String, String)>,
    Query(params): Query<CorridorQueryParams>,
    headers: HeaderMap,
) -> Response {
    corridor_query(state, collection_id, Some(instance_id), params, headers).await
}

async fn corridor_query(
    state: Arc<AppState>,
    collection_id: String,
    instance_id: Option<String>,
    params: CorridorQueryParams,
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

    // Negotiate output format based on Accept header and f parameter
    let output_format = match negotiate_format(&headers, params.f.as_deref()) {
        Ok(format) => format,
        Err(response) => {
            return response;
        }
    };

    // PNG output is not supported for corridor queries
    if let Some(response) = check_png_not_supported(output_format, "corridor") {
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

    // ===== Validate Required Parameters =====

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

    // Check for required corridor-width parameter
    let corridor_width_str = match &params.corridor_width {
        Some(w) if !w.trim().is_empty() => w.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("Missing required parameter: corridor-width"),
            );
        }
    };

    // Check for required width-units parameter
    let width_units_str = match &params.width_units {
        Some(u) if !u.trim().is_empty() => u.as_str(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request("Missing required parameter: width-units"),
            );
        }
    };

    // corridor-height is optional - default to 0 if not provided (2D corridor)
    let corridor_height_str = params
        .corridor_height
        .as_ref()
        .map(|h| h.as_str())
        .filter(|h| !h.trim().is_empty())
        .unwrap_or("0");

    // height-units is optional - default to "m" if not provided
    let height_units_str = params
        .height_units
        .as_ref()
        .map(|u| u.as_str())
        .filter(|u| !u.trim().is_empty())
        .unwrap_or("m");

    // ===== Parse and Validate Units =====

    // Validate width-units is in supported list
    if !SUPPORTED_WIDTH_UNITS
        .iter()
        .any(|u| u.eq_ignore_ascii_case(width_units_str))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Invalid width-units '{}'. Supported units: {}",
                width_units_str,
                SUPPORTED_WIDTH_UNITS.join(", ")
            )),
        );
    }

    // Validate height-units is in supported list
    if !SUPPORTED_HEIGHT_UNITS
        .iter()
        .any(|u| u.eq_ignore_ascii_case(height_units_str))
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Invalid height-units '{}'. Supported units: {}",
                height_units_str,
                SUPPORTED_HEIGHT_UNITS.join(", ")
            )),
        );
    }

    // Parse width units
    let width_units = match DistanceUnit::parse(width_units_str) {
        Ok(u) => u,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid width-units: {}", e)),
            );
        }
    };

    // Parse height units
    let _height_units = match VerticalUnit::parse(height_units_str) {
        Ok(u) => u,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid height-units: {}", e)),
            );
        }
    };

    // ===== Parse Corridor Dimensions =====

    let corridor_width = match parse_corridor_dimension("corridor-width", corridor_width_str, false)
    {
        Ok(width) => width,
        Err(why) => {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
        }
    };

    // The corridor is sampled on its centre line and its two edges at ONE level per waypoint:
    // there is no vertical sampling. Any corridor-height is accepted (owner decision, WX-076;
    // it was a 400 for a while, and silently ignored before that) and the response states
    // the level(s) it actually holds: see `corridor_vertical`.
    let corridor_height =
        match parse_corridor_dimension("corridor-height", corridor_height_str, true) {
            Ok(height) => height,
            Err(why) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(why),
                );
            }
        };

    // `crs`: only lon/lat is answered here (it was ignored: EPSG:3857 got lon/lat back)
    if let Err(why) = super::lon_lat_crs_only("corridor", params.crs.as_deref()) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // ===== Parse Coordinates =====

    // Parse the corridor coordinates (reuse trajectory parsing)
    let parsed_trajectory = match TrajectoryQuery::parse_coords(coords_str) {
        Ok(t) => t,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!(
                    "Invalid coordinates: {}. Expected LINESTRING, LINESTRINGZ, LINESTRINGM, LINESTRINGZM, or MULTI* variant.",
                    e
                )),
            );
        }
    };

    let line_type = parsed_trajectory.line_type;
    let waypoints = parsed_trajectory.waypoints;

    if waypoints.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request("Corridor must contain at least one waypoint"),
        );
    }

    if let Err(limit_err) = check_corridor_length(&model_config.limits, &waypoints) {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(limit_err.to_string()),
        );
    }

    // ===== Check for Coordinate/Parameter Conflicts =====

    // Check for conflicting z parameter when coords already has Z
    if line_type.has_z() && params.z.is_some() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(
                "Cannot specify 'z' parameter when coords contains Z coordinates (LINESTRINGZ/LINESTRINGZM). \
                 Use either embedded Z coordinates or the z query parameter, not both."
            ),
        );
    }

    // Validate embedded Z coordinates against collection's vertical extent
    if line_type.has_z() {
        let embedded_z_values: Vec<f64> = waypoints.iter().filter_map(|wp| wp.z).collect();
        if let Err(e) = validate_z_against_vertical_extent(&embedded_z_values, collection_def) {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(e));
        }
    }

    // Check for conflicting datetime parameter when coords already has M
    if line_type.has_m() && params.datetime.is_some() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(
                "Cannot specify 'datetime' parameter when coords contains M coordinates (LINESTRINGM/LINESTRINGZM). \
                 Use either embedded M coordinates or the datetime query parameter, not both."
            ),
        );
    }

    // ===== Parse Optional Parameters =====

    // Parse vertical levels (only if not embedded in coords)
    let z_values = if line_type.has_z() {
        // Z values are embedded in each waypoint
        None
    } else if let Some(ref z) = params.z {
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

    // ===== Check Response Size Limits =====

    let num_waypoints = waypoints.len();
    let num_levels = z_values.as_ref().map(|v| v.len()).unwrap_or(1);
    let num_times = if time_strings.is_empty() {
        1
    } else {
        time_strings.len()
    };

    // Use trajectory estimate for corridor (same structure)
    let estimate = ResponseSizeEstimate::for_trajectory(
        params_to_query.len(),
        num_waypoints,
        num_times,
        num_levels,
    );

    if let Err(limit_err) = estimate.check_limits(&model_config.limits) {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ExceptionResponse::payload_too_large(limit_err.to_string()),
        );
    }

    // ===== Parse Instance ID =====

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

    // ===== Build CoverageJSON CoverageCollection Response =====
    //
    // A corridor query returns a CoverageCollection with multiple trajectories:
    // - Left edge trajectory (offset perpendicular to path)
    // - Centerline trajectory (the original path)
    // - Right edge trajectory (offset perpendicular to path)
    //
    // Each coverage contains the same parameters sampled at different positions.

    // Calculate corridor half-width for offset trajectories
    let half_width_km = width_units.to_kilometers(corridor_width) / 2.0;

    // Z values - either from embedded coords or from z parameter
    let z_axis: Option<Vec<f64>> = if line_type.has_z() {
        Some(waypoints.iter().filter_map(|wp| wp.z).collect())
    } else {
        z_values.clone()
    };

    // A `datetime` that selects no instant at all is not "no datetime" (latest data)
    if datetime_query.is_some() && time_strings.is_empty() {
        return super::no_data_for_datetime(
            &collection_id,
            params.datetime.as_deref().unwrap_or_default(),
        );
    }
    // One instant and one level for the whole corridor (or one per waypoint, from M / Z):
    // several used to be written on the domain while only the first was read.
    if let Some(why) = super::single_slice_only(
        "corridor",
        time_strings.len(),
        z_values.as_ref().map_or(1, Vec::len),
    ) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // The instant each waypoint is asked at: its own M, or the one `datetime`, or none (the
    // newest data).
    let datetime_instant: Option<DateTime<Utc>> = time_strings
        .first()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let requested_times =
        match waypoint_request_times(&waypoints, line_type.has_m(), datetime_instant) {
            Ok(times) => times,
            Err(why) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(why),
                );
            }
        };

    // A time is answered by the NEAREST dataset with no bound, so each requested instant is
    // resolved against the instants the collection holds first (as /trajectory does): the read
    // is made for, and the response labelled with, the instant the data is valid at, and an
    // instant with nothing near is not answered with the first or last grid on disk under the
    // requested time. An instance is read at exactly the requested time or not at all.
    let resolved_times: Vec<Option<DateTime<Utc>>> =
        if reference_time.is_some() || requested_times.iter().all(Option::is_none) {
            requested_times.clone()
        } else {
            let mut held: Vec<DateTime<Utc>> = match state
                .catalog
                .get_model_run_valid_times(&model_config.model, &params_to_query)
                .await
            {
                Ok(times) => times.into_iter().map(|(_, valid)| valid).collect(),
                Err(e) => {
                    tracing::error!("Failed to list the valid times of the collection: {}", e);
                    return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    ExceptionResponse::service_unavailable(
                        "The catalog could not be queried for this collection's times; try again",
                    ),
                );
                }
            };
            held.sort_unstable();
            held.dedup();
            requested_times
                .iter()
                .map(|requested| requested.and_then(|t| super::nearest_valid_time(t, &held)))
                .collect()
        };
    // One `datetime` for the whole corridor that the collection has nothing near: no data.
    // (With M, a waypoint outside the data is a null at that waypoint instead.)
    if !line_type.has_m()
        && datetime_instant.is_some()
        && resolved_times.iter().all(Option::is_none)
    {
        return super::no_data_for_datetime(
            &collection_id,
            params.datetime.as_deref().unwrap_or_default(),
        );
    }
    let has_time = requested_times.iter().any(Option::is_some);
    let time_labels = waypoint_time_labels(&resolved_times, &requested_times, line_type.has_m());

    // The level each waypoint is read at: its own Z (LINESTRINGZ / ZM), else the one `z`.
    // (The level was built once, from the FIRST waypoint's Z.)
    let waypoint_levels =
        super::trajectory::waypoint_levels(&waypoints, line_type.has_z(), z_values.as_deref());
    let query_z_value = waypoint_levels.first().copied().flatten();

    // Generate offset trajectories (left edge, centerline, right edge)
    // Each trajectory is a list of (lon, lat) points
    let mut trajectories: Vec<Vec<(f64, f64)>> = Vec::with_capacity(DEFAULT_RESOLUTION_X);

    // Calculate left edge, centerline, and right edge coordinates
    let mut left_coords: Vec<(f64, f64)> = Vec::with_capacity(waypoints.len());
    let mut center_coords: Vec<(f64, f64)> = Vec::with_capacity(waypoints.len());
    let mut right_coords: Vec<(f64, f64)> = Vec::with_capacity(waypoints.len());

    for (i, wp) in waypoints.iter().enumerate() {
        let prev = if i > 0 {
            (Some(waypoints[i - 1].lon), Some(waypoints[i - 1].lat))
        } else {
            (None, None)
        };
        let next = if i < waypoints.len() - 1 {
            (Some(waypoints[i + 1].lon), Some(waypoints[i + 1].lat))
        } else {
            (None, None)
        };

        let (left, right) = calculate_perpendicular_offsets(
            prev.0,
            prev.1,
            wp.lon,
            wp.lat,
            next.0,
            next.1,
            half_width_km,
        );

        left_coords.push(left);
        center_coords.push((wp.lon, wp.lat));
        right_coords.push(right);
    }

    trajectories.push(left_coords);
    trajectories.push(center_coords);
    trajectories.push(right_coords);

    // Build shared parameter definitions (used by all coverages)
    let mut shared_params: std::collections::HashMap<String, CovJsonParameter> =
        std::collections::HashMap::new();

    // The ranges are read first: with no time asked for, the `t` of the domains is the valid
    // time of the data that was read (a Trajectory domain needs t: 21-069r2 9.10.7).
    let mut read_valid_time: Option<DateTime<Utc>> = None;
    // per trajectory (left, centre, right): each parameter's values along it
    let mut ranges: Vec<Vec<(String, Vec<Option<f32>>)>> = vec![Vec::new(); trajectories.len()];
    // per parameter: the level(s) its values were read at
    let mut levels_by_parameter: CorridorLevels = CorridorLevels::new();

    for param_name in &params_to_query {
        let param_def = collection_def
            .parameters
            .iter()
            .find(|p| p.name == *param_name);

        let level_str = build_level_string(&collection_def.level_filter, param_def, query_z_value);

        // Build the DatasetQuery using the appropriate type (forecast vs observation)
        let mut query = model_config.create_query(param_name);
        if let Some(level) = &level_str {
            query = query.at_level(level);
        }
        // the first instant that resolved, for the units lookup
        query = query.in_run_at(
            reference_time,
            resolved_times.iter().flatten().next().copied(),
        );

        let metadata = state.grid_data_service.get_metadata(&query).await.ok();
        let units_str = metadata
            .as_ref()
            .map(|m| m.units.clone())
            .unwrap_or_default();

        let unit = Unit::from_symbol(&units_str);
        let cov_param = CovJsonParameter::new(param_name).with_unit(unit);
        shared_params.insert(param_name.clone(), cov_param);

        // The level of each waypoint of a LINESTRINGZ / ZM (its own Z); the shared level
        // otherwise.
        let own_levels: Vec<Option<String>> = waypoint_levels
            .iter()
            .map(|z| {
                build_level_string(&collection_def.level_filter, param_def, *z)
                    .filter(|_| line_type.has_z())
            })
            .collect();
        levels_by_parameter.insert(
            param_name.clone(),
            levels_read(level_str.as_deref(), &own_levels),
        );

        // The query of each waypoint: at its own level and at the instant resolved for it. A
        // waypoint whose instant the collection has nothing near is not read (null).
        let waypoint_queries: Vec<Option<grid_processor::DatasetQuery>> = resolved_times
            .iter()
            .zip(&own_levels)
            .map(|(at, level)| {
                let query = match level {
                    Some(level) => query.clone().at_level(level),
                    None => query.clone(),
                };
                match at {
                    Some(dt) => Some(query.in_run_at(reference_time, Some(*dt))),
                    // no time asked for at all: the newest data
                    None if !has_time => Some(query),
                    None => None,
                }
            })
            .collect();

        for (traj_coords, traj_ranges) in trajectories.iter().zip(ranges.iter_mut()) {
            let mut values: Vec<Option<f32>> = Vec::with_capacity(traj_coords.len());
            for ((lon, lat), wp_query) in traj_coords.iter().zip(&waypoint_queries) {
                let value = match wp_query {
                    None => None,
                    Some(wp_query) => match state
                        .grid_data_service
                        .read_point(wp_query, *lon, *lat)
                        .await
                    {
                        Ok(point_value) => {
                            if read_valid_time.is_none() {
                                read_valid_time =
                                    Some(super::trajectory::valid_time_of(&point_value));
                            }
                            point_value.value.filter(|v| !v.is_nan())
                        }
                        Err(e) => {
                            tracing::debug!(
                                "Failed to sample {} at ({}, {}): {}",
                                param_name,
                                lon,
                                lat,
                                e
                            );
                            None
                        }
                    },
                };
                values.push(value);
            }
            traj_ranges.push((param_name.clone(), values));
        }
    }

    // No time asked for: the newest data, whose valid time is the corridor's `t`. Nothing read
    // at all (no dataset for any parameter): there is no data and no time for the domain.
    let t_values: Vec<String> = match (time_labels, read_valid_time) {
        (Some(labels), _) => labels,
        (None, Some(valid)) => vec![super::rfc3339_z(valid)],
        (None, None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                ExceptionResponse::not_found(format!(
                    "Collection {} holds no data for the requested parameters",
                    collection_id
                )),
            );
        }
    };

    // Create a coverage for each trajectory (left, center, right)
    let mut coverages: Vec<CoverageJson> = Vec::with_capacity(trajectories.len());
    for (traj_coords, traj_ranges) in trajectories.iter().zip(ranges) {
        let x_values: Vec<f64> = traj_coords.iter().map(|(lon, _)| *lon).collect();
        let y_values: Vec<f64> = traj_coords.iter().map(|(_, lat)| *lat).collect();

        let mut coverage = CoverageJson {
            type_: edr_protocol::coverage_json::CoverageType::Coverage,
            domain: edr_protocol::Domain::trajectory(
                x_values,
                y_values,
                Some(t_values.clone()),
                z_axis.clone(),
            ),
            parameters: None, // Parameters defined at collection level
            ranges: Some(std::collections::HashMap::new()),
        };
        if let Some(ref mut coverage_ranges) = coverage.ranges {
            for (param_name, values) in traj_ranges {
                coverage_ranges.insert(
                    param_name,
                    edr_protocol::coverage_json::NdArray::with_missing(
                        values,
                        vec![traj_coords.len()],
                        vec!["composite".to_string()],
                    ),
                );
            }
        }
        coverages.push(coverage);
    }

    // Build the CoverageCollection with Trajectory domain type
    let mut collection = CoverageCollection::new()
        .with_domain_type(edr_protocol::coverage_json::DomainType::Trajectory)
        .with_parameters(shared_params);

    // Add all coverages
    for cov in coverages {
        collection = collection.with_coverage(cov);
    }

    // What the answer holds vertically: the level(s) read, never a sampled height
    let vertical = corridor_vertical(corridor_height, height_units_str, &levels_by_parameter);
    let level_header = corridor_level_header(&levels_by_parameter);

    // Serialize response based on requested format
    let serialized = match output_format {
        OutputFormat::GeoJson => serde_json::to_value(EdrFeatureCollection::from(&collection)),
        OutputFormat::CoverageJson => serde_json::to_value(&collection),
        OutputFormat::Png => {
            // PNG is rejected earlier in check_png_not_supported, this should never be reached
            unreachable!("PNG format should have been rejected earlier")
        }
    };
    let content_type = output_format.content_type();
    let json = match serialized
        .map(|body| with_corridor_vertical(body, vertical))
        .and_then(|body| serde_json::to_string_pretty(&body))
    {
        Ok(json) => json,
        Err(e) => {
            tracing::error!("Failed to serialize corridor response: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to serialize response"),
            );
        }
    };

    // Record successful request metrics
    state
        .metrics
        .record_request(
            EndpointType::Corridor,
            Some(&collection_id),
            &params_to_query,
            format_from_output(&output_format),
            timer.elapsed_us(),
            true,
            client_ip.as_deref(),
            user_agent.as_deref(),
        )
        .await;

    // Whether this query named its time decides how long a CDN may keep the
    // response. A LINESTRING M query carries its times in the coordinates. See
    // cache_policy.
    let cache_control = params
        .requested_time(instance_id.as_deref())
        .with_embedded_times(line_type.has_m())
        .cache_control(300);

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control);
    // level names are ASCII ("850 mb", "2 m above ground"); one that is not is left to the body
    if let Ok(value) = header::HeaderValue::from_str(&level_header) {
        response = response.header(CORRIDOR_LEVEL_HEADER, value);
    }
    response.body(json.into()).unwrap()
}

fn error_response(status: StatusCode, exc: ExceptionResponse) -> Response {
    let json = serde_json::to_string(&exc).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(json.into())
        .unwrap()
}

/// A `corridor-width` / `corridor-height` value: a finite number, positive (or zero when
/// `zero_allowed`). `NaN` and `inf` parse as f64 and passed the old `v > 0.0` test (`inf`) or
/// reached the geometry as an unbounded offset.
pub fn parse_corridor_dimension(name: &str, text: &str, zero_allowed: bool) -> Result<f64, String> {
    let value: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("Invalid {name} '{text}'. Expected a number."))?;
    if !value.is_finite() {
        return Err(format!(
            "Invalid {name} '{text}'. Expected a finite number."
        ));
    }
    if value < 0.0 || (value == 0.0 && !zero_allowed) {
        return Err(if zero_allowed {
            format!("{name} must be a non-negative number")
        } else {
            format!("{name} must be a positive number")
        });
    }
    Ok(value)
}

/// Response header naming the level(s) a corridor answer holds (in the CORS expose list).
pub const CORRIDOR_LEVEL_HEADER: &str = "x-edr-corridor-level";

/// What a level is called when the request named none (no `z`, no Z in the coordinates): the
/// parameter is read at the level the collection holds it at by default.
pub const DEFAULT_LEVEL_NAME: &str = "default";

/// Per parameter, the distinct levels its values were read at, in waypoint order.
pub type CorridorLevels = std::collections::BTreeMap<String, Vec<String>>;

/// The distinct levels one parameter is read at along the corridor, in waypoint order:
/// each waypoint's own level where it has one (LINESTRINGZ / ZM), the `shared` level (the
/// `z` parameter or the parameter's configured level) elsewhere, `default` when neither.
pub fn levels_read(shared: Option<&str>, own: &[Option<String>]) -> Vec<String> {
    let mut levels: Vec<String> = Vec::new();
    let mut note = |level: Option<&str>| {
        let level = level.unwrap_or(DEFAULT_LEVEL_NAME);
        if !levels.iter().any(|known| known == level) {
            levels.push(level.to_string());
        }
    };
    if own.is_empty() {
        note(shared);
    }
    for level in own {
        note(level.as_deref().or(shared));
    }
    levels
}

/// The `corridorVertical` member of a corridor response: the corridor is not sampled
/// vertically, so the answer says what was asked for and which level(s) the values are at.
///
/// ```json
/// { "sampled": false,
///   "requestedHeight": 500.0, "heightUnits": "m",
///   "levels": { "TMP": ["850 mb"] },
///   "note": "..." }
/// ```
pub fn corridor_vertical(
    corridor_height: f64,
    height_units: &str,
    levels: &CorridorLevels,
) -> serde_json::Value {
    serde_json::json!({
        "sampled": false,
        "requestedHeight": corridor_height,
        "heightUnits": height_units,
        "levels": levels,
        "note": "The corridor is not sampled vertically: corridor-height does not change the \
                 answer. Every value is at the single level named here for its parameter \
                 (one per waypoint for a LINESTRINGZ, in waypoint order).",
    })
}

/// The `X-EDR-Corridor-Level` value: the distinct levels of the whole answer, comma
/// separated (one entry when every parameter is at the same level, the usual case).
pub fn corridor_level_header(levels: &CorridorLevels) -> String {
    let mut distinct: Vec<&str> = Vec::new();
    for level in levels.values().flatten() {
        if !distinct.contains(&level.as_str()) {
            distinct.push(level);
        }
    }
    distinct.join(", ")
}

/// Add the `corridorVertical` member to a serialised CoverageJSON / GeoJSON body (both
/// formats allow members of their own).
pub fn with_corridor_vertical(
    mut body: serde_json::Value,
    vertical: serde_json::Value,
) -> serde_json::Value {
    if let Some(object) = body.as_object_mut() {
        object.insert("corridorVertical".to_string(), vertical);
    }
    body
}

/// The instant each waypoint is asked at: its own M (Unix seconds) for a LINESTRINGM / ZM,
/// otherwise the one `datetime` instant for all of them (or none: the newest data).
pub fn waypoint_request_times(
    waypoints: &[edr_protocol::TrajectoryWaypoint],
    has_m: bool,
    datetime_instant: Option<DateTime<Utc>>,
) -> Result<Vec<Option<DateTime<Utc>>>, String> {
    waypoints
        .iter()
        .map(|waypoint| {
            if !has_m {
                return Ok(datetime_instant);
            }
            waypoint
                .m
                .and_then(|epoch| Utc.timestamp_opt(epoch, 0).single())
                .map(Some)
                .ok_or_else(|| {
                    "Every waypoint of a LINESTRINGM / LINESTRINGZM needs an M value in Unix \
                     seconds"
                        .to_string()
                })
        })
        .collect()
}

/// The `t` of the corridor's domains when a time was asked for: the instant each waypoint's
/// value is valid at (the resolved one; where the collection has nothing for a waypoint's M,
/// the M itself, over a null). One per waypoint with M; the one instant with `datetime`;
/// `None` when no time was asked for (the caller then uses the valid time of what it read).
pub fn waypoint_time_labels(
    resolved: &[Option<DateTime<Utc>>],
    requested: &[Option<DateTime<Utc>>],
    has_m: bool,
) -> Option<Vec<String>> {
    let label = |i: usize| -> Option<String> {
        resolved
            .get(i)
            .copied()
            .flatten()
            .or(requested.get(i).copied().flatten())
            .map(super::rfc3339_z)
    };
    if has_m {
        (0..resolved.len()).map(label).collect()
    } else {
        label(0).map(|t| vec![t])
    }
}

#[cfg(test)]
mod tests {
    // ---- wave 2: WX-066 / WX-068 / WX-071 / WX-076 / WX-080 for /corridor ----

    #[test]
    fn corridor_dimensions_must_be_finite_numbers() {
        assert_eq!(
            parse_corridor_dimension("corridor-width", " 10 ", false),
            Ok(10.0)
        );
        assert_eq!(
            parse_corridor_dimension("corridor-height", "0", true),
            Ok(0.0)
        );
        for bad in [
            "NaN", "nan", "inf", "-inf", "infinity", "1e999", "abc", "", "-1",
        ] {
            assert!(
                parse_corridor_dimension("corridor-width", bad, false).is_err(),
                "{bad}"
            );
            assert!(
                parse_corridor_dimension("corridor-height", bad, true).is_err(),
                "{bad}"
            );
        }
        // zero is a width nobody can sample
        assert!(parse_corridor_dimension("corridor-width", "0", false).is_err());
    }

    /// WX-076 (owner decision 2026-12-27): any corridor-height is accepted, nothing is
    /// sampled vertically, and the response names the level(s) it holds.
    #[test]
    fn a_corridor_with_a_height_is_answered_at_the_single_level_and_says_so() {
        // any finite, non-negative height parses; there is no refusal step after it
        for height in ["0", "500", "1e6", "0.5"] {
            assert!(
                parse_corridor_dimension("corridor-height", height, true).is_ok(),
                "{height}"
            );
        }

        // LINESTRING + z (or neither): one level for every waypoint
        assert_eq!(levels_read(Some("850 mb"), &[None, None]), vec!["850 mb"]);
        assert_eq!(levels_read(None, &[None, None]), vec![DEFAULT_LEVEL_NAME]);
        assert_eq!(levels_read(Some("surface"), &[]), vec!["surface"]);
        // LINESTRINGZ: each waypoint's own level, distinct, in waypoint order
        assert_eq!(
            levels_read(
                Some("850 mb"),
                &[
                    Some("850 mb".to_string()),
                    Some("500 mb".to_string()),
                    Some("850 mb".to_string()),
                    None
                ]
            ),
            vec!["850 mb", "500 mb"]
        );

        let mut levels = CorridorLevels::new();
        levels.insert("TMP".to_string(), vec!["850 mb".to_string()]);
        levels.insert("UGRD".to_string(), vec!["850 mb".to_string()]);
        assert_eq!(corridor_level_header(&levels), "850 mb");
        levels.insert("PRMSL".to_string(), vec!["mean sea level".to_string()]);
        assert_eq!(corridor_level_header(&levels), "mean sea level, 850 mb");

        let vertical = corridor_vertical(500.0, "m", &levels);
        assert_eq!(vertical["sampled"], false);
        assert_eq!(vertical["requestedHeight"], 500.0);
        assert_eq!(vertical["heightUnits"], "m");
        assert_eq!(vertical["levels"]["TMP"], serde_json::json!(["850 mb"]));
        assert!(vertical["note"]
            .as_str()
            .unwrap()
            .contains("not sampled vertically"));

        let body = serde_json::json!({"type": "CoverageCollection", "coverages": []});
        let body = with_corridor_vertical(body, vertical);
        assert_eq!(body["type"], "CoverageCollection");
        assert_eq!(
            body["corridorVertical"]["levels"]["PRMSL"][0],
            "mean sea level"
        );
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    #[test]
    fn each_waypoint_is_asked_at_its_own_m_or_the_one_datetime() {
        let line = TrajectoryQuery::parse_coords(&format!(
            "LINESTRINGM(-100 40 {}, -99 41 {})",
            at(6).timestamp(),
            at(9).timestamp()
        ))
        .unwrap();
        assert_eq!(
            waypoint_request_times(&line.waypoints, true, None),
            Ok(vec![Some(at(6)), Some(at(9))])
        );
        let plain = TrajectoryQuery::parse_coords("LINESTRING(-100 40, -99 41)").unwrap();
        assert_eq!(
            waypoint_request_times(&plain.waypoints, false, Some(at(12))),
            Ok(vec![Some(at(12)), Some(at(12))])
        );
        assert_eq!(
            waypoint_request_times(&plain.waypoints, false, None),
            Ok(vec![None, None])
        );
        // a line said to have M whose waypoints have none
        assert!(waypoint_request_times(&plain.waypoints, true, None).is_err());
    }

    #[test]
    fn the_domain_time_is_the_instant_the_data_is_valid_at() {
        // datetime 06:20 resolved to the 06:00 step: t says 06:00, once
        assert_eq!(
            waypoint_time_labels(
                &[Some(at(6)), Some(at(6))],
                &[Some(at(7)), Some(at(7))],
                false
            ),
            Some(vec!["2026-12-26T06:00:00Z".to_string()])
        );
        // M per waypoint: one label each; a waypoint with nothing near keeps its own M (over
        // a null value)
        assert_eq!(
            waypoint_time_labels(&[Some(at(6)), None], &[Some(at(6)), Some(at(23))], true),
            Some(vec![
                "2026-12-26T06:00:00Z".to_string(),
                "2026-12-26T23:00:00Z".to_string()
            ])
        );
        // no time asked for: the caller labels with the valid time of what it read
        assert_eq!(
            waypoint_time_labels(&[None, None], &[None, None], false),
            None
        );
    }

    #[test]
    fn each_waypoint_of_a_linestringz_corridor_has_its_own_level() {
        let line = TrajectoryQuery::parse_coords("LINESTRINGZ(-100 40 850, -99 41 500)").unwrap();
        assert_eq!(
            crate::handlers::trajectory::waypoint_levels(&line.waypoints, true, None),
            vec![Some(850.0), Some(500.0)]
        );
    }

    use super::*;

    #[test]
    fn test_supported_width_units() {
        assert!(SUPPORTED_WIDTH_UNITS.contains(&"km"));
        assert!(SUPPORTED_WIDTH_UNITS.contains(&"m"));
        assert!(SUPPORTED_WIDTH_UNITS.contains(&"mi"));
        assert!(SUPPORTED_WIDTH_UNITS.contains(&"nm"));
    }

    #[test]
    fn test_supported_height_units() {
        assert!(SUPPORTED_HEIGHT_UNITS.contains(&"m"));
        assert!(SUPPORTED_HEIGHT_UNITS.contains(&"km"));
        assert!(SUPPORTED_HEIGHT_UNITS.contains(&"hPa"));
        assert!(SUPPORTED_HEIGHT_UNITS.contains(&"mb"));
        assert!(SUPPORTED_HEIGHT_UNITS.contains(&"Pa"));
    }

    #[test]
    fn test_width_unit_validation() {
        assert!(SUPPORTED_WIDTH_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("KM")));
        assert!(SUPPORTED_WIDTH_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("Km")));
        assert!(!SUPPORTED_WIDTH_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("hPa")));
    }

    #[test]
    fn test_height_unit_validation() {
        assert!(SUPPORTED_HEIGHT_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("HPA")));
        assert!(SUPPORTED_HEIGHT_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("MB")));
        assert!(!SUPPORTED_HEIGHT_UNITS
            .iter()
            .any(|u| u.eq_ignore_ascii_case("nm")));
    }

    // ==================== calculate_bearing tests ====================
    //
    // calculate_bearing is the initial great-circle bearing, clockwise from north. Reference
    // azimuths are pyproj.Geod(ellps="WGS84").inv forward azimuths
    // (.verification/scratch/fix-edr-met/corridor_refs.py); the sphere is within ~0.15 degrees.

    fn bearing_deg(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
        calculate_bearing(lon1, lat1, lon2, lat2)
            .to_degrees()
            .rem_euclid(360.0)
    }

    #[test]
    fn test_calculate_bearing_cardinal_directions() {
        assert!(bearing_deg(0.0, 0.0, 0.0, 10.0).abs() < 1e-9, "north");
        assert!(
            (bearing_deg(0.0, 0.0, 1.0, 0.0) - 90.0).abs() < 1e-9,
            "east"
        );
        assert!(
            (bearing_deg(0.0, 0.0, 0.0, -10.0) - 180.0).abs() < 1e-9,
            "south"
        );
        assert!(
            (bearing_deg(0.0, 0.0, -1.0, 0.0) - 270.0).abs() < 1e-9,
            "west"
        );
    }

    #[test]
    fn test_calculate_bearing_matches_pyproj() {
        // (lon1, lat1, lon2, lat2, WGS84 forward azimuth)
        let cases = [
            (-100.0, 39.0, -99.0, 39.0, 89.685),     // due east, Kansas
            (-100.0, 39.0, -100.0, 40.0, 0.0),       // due north
            (-99.0, 39.0, -100.0, 39.0, 270.315),    // due west
            (-100.0, 40.0, -100.0, 39.0, 180.0),     // due south
            (-100.0, 39.0, -99.0, 40.0, 37.449),     // north-east
            (-104.67, 39.86, -87.90, 41.98, 75.090), // DEN -> ORD
            (179.5, -17.0, -179.5, -17.0, 90.146),   // across the antimeridian
            (20.0, 70.0, 25.0, 71.0, 56.751),        // high latitude
        ];
        for (lon1, lat1, lon2, lat2, want) in cases {
            let got = bearing_deg(lon1, lat1, lon2, lat2);
            let diff = (got - want + 180.0).rem_euclid(360.0) - 180.0;
            assert!(
                diff.abs() < 0.15,
                "({lon1},{lat1})->({lon2},{lat2}): bearing {got:.3}, pyproj {want:.3}"
            );
        }
    }

    #[test]
    fn test_calculate_bearing_returns_finite() {
        // Degenerate cases should all return finite values
        assert!(calculate_bearing(0.0, 0.0, 0.0, 0.0).is_finite());
        assert!(calculate_bearing(-180.0, 0.0, 180.0, 0.0).is_finite());
        assert!(calculate_bearing(0.0, -90.0, 0.0, 90.0).is_finite());
    }

    #[test]
    fn test_calculate_bearing_reverse_is_opposite_on_a_meridian() {
        let forward = bearing_deg(10.0, 45.0, 10.0, 50.0);
        let back = bearing_deg(10.0, 50.0, 10.0, 45.0);
        assert!((forward - 0.0).abs() < 1e-9 && (back - 180.0).abs() < 1e-9);
    }

    // ==================== destination_point tests ====================

    #[test]
    fn test_destination_point_zero_distance() {
        // Zero distance should return the same point
        let (lon, lat) = destination_point(10.0, 50.0, 0.0, 0.0);
        assert!((lon - 10.0).abs() < 1e-6);
        assert!((lat - 50.0).abs() < 1e-6);
    }

    #[test]
    fn test_destination_point_north() {
        // Moving 111.195 km north (1 degree at equator) from equator
        let (lon, lat) = destination_point(0.0, 0.0, 0.0, 111.195);
        assert!(lon.abs() < 0.01, "Longitude should stay ~0, got {}", lon);
        assert!(
            (lat - 1.0).abs() < 0.1,
            "Latitude should increase by ~1 degree, got {}",
            lat
        );
    }

    #[test]
    fn test_destination_point_east() {
        // Moving east at equator (bearing = π/2)
        let (lon, lat) = destination_point(0.0, 0.0, std::f64::consts::FRAC_PI_2, 111.195);
        assert!(
            (lon - 1.0).abs() < 0.1,
            "Longitude should increase by ~1 degree, got {}",
            lon
        );
        assert!(lat.abs() < 0.01, "Latitude should stay ~0, got {}", lat);
    }

    #[test]
    fn test_destination_point_south() {
        // Moving south (bearing = π)
        let (lon, lat) = destination_point(0.0, 45.0, std::f64::consts::PI, 111.195);
        assert!(lon.abs() < 0.1, "Longitude should stay ~0, got {}", lon);
        assert!(lat < 45.0, "Latitude should decrease from 45, got {}", lat);
    }

    #[test]
    fn test_destination_point_returns_valid_coordinates() {
        // Test that result is within valid coordinate ranges
        let (lon, lat) = destination_point(-100.0, 40.0, 0.5, 500.0);
        assert!(
            lon >= -180.0 && lon <= 180.0,
            "Longitude out of range: {}",
            lon
        );
        assert!(
            lat >= -90.0 && lat <= 90.0,
            "Latitude out of range: {}",
            lat
        );
    }

    // ==================== calculate_perpendicular_offsets tests ====================
    //
    // Reference edge points are pyproj.Geod(ellps="WGS84").fwd(start, azimuth -/+ 90, 25 km)
    // (.verification/scratch/fix-edr-met/corridor_refs.py). The handler works on a sphere of
    // radius 6371 km, which puts a 25 km offset within 140 m of the ellipsoidal one.

    /// Great-circle distance in km on the handler's sphere.
    fn dist_km(a: (f64, f64), b: (f64, f64)) -> f64 {
        let (lon1, lat1, lon2, lat2) = (
            a.0.to_radians(),
            a.1.to_radians(),
            b.0.to_radians(),
            b.1.to_radians(),
        );
        let h = ((lat2 - lat1) / 2.0).sin().powi(2)
            + lat1.cos() * lat2.cos() * ((lon2 - lon1) / 2.0).sin().powi(2);
        2.0 * EARTH_RADIUS_KM * h.sqrt().asin()
    }

    /// Distance in km of `p` from the great circle through `a` towards `b`; positive to the
    /// right of the direction of travel, negative to the left.
    fn cross_track_km(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
        let d13 = dist_km(a, p) / EARTH_RADIUS_KM;
        let t13 = calculate_bearing(a.0, a.1, p.0, p.1);
        let t12 = calculate_bearing(a.0, a.1, b.0, b.1);
        (d13.sin() * (t13 - t12).sin()).asin() * EARTH_RADIUS_KM
    }

    #[test]
    fn test_perpendicular_offsets_match_pyproj_edges() {
        // (start, next, pyproj left edge, pyproj right edge) for a 50 km wide corridor
        let cases = [
            // due east, Kansas: the old formula put both edges 0.1 km from the centreline
            (
                (-100.0, 39.0),
                (-99.0, 39.0),
                (-100.00159, 39.22519),
                (-99.99842, 38.77481),
            ),
            // due north
            (
                (-100.0, 39.0),
                (-100.0, 40.0),
                (-100.28859, 38.99964),
                (-99.71141, 38.99964),
            ),
            // due west
            (
                (-99.0, 39.0),
                (-100.0, 39.0),
                (-99.00158, 38.77481),
                (-98.99841, 39.22519),
            ),
            // due south
            (
                (-100.0, 40.0),
                (-100.0, 39.0),
                (-99.70724, 39.99963),
                (-100.29276, 39.99963),
            ),
            // north-east
            (
                (-100.0, 39.0),
                (-99.0, 40.0),
                (-100.22956, 39.13670),
                (-99.77133, 38.86284),
            ),
            // DEN -> ORD
            (
                (-104.67, 39.86),
                (-87.90, 41.98),
                (-104.74542, 40.07755),
                (-104.59506, 39.64239),
            ),
            // across the antimeridian, heading east
            (
                (179.5, -17.0),
                (-179.5, -17.0),
                (179.50060, -16.77410),
                (179.49940, -17.22590),
            ),
            // high latitude
            (
                (20.0, 70.0),
                (25.0, 71.0),
                (19.63780, 70.18704),
                (20.35575, 69.81223),
            ),
        ];
        for (start, next, want_left, want_right) in cases {
            let (left, right) = calculate_perpendicular_offsets(
                None,
                None,
                start.0,
                start.1,
                Some(next.0),
                Some(next.1),
                25.0,
            );
            assert!(
                dist_km(left, want_left) < 0.2,
                "{start:?}->{next:?}: left edge {left:?} is {:.3} km from pyproj's {want_left:?}",
                dist_km(left, want_left)
            );
            assert!(
                dist_km(right, want_right) < 0.2,
                "{start:?}->{next:?}: right edge {right:?} is {:.3} km from pyproj's {want_right:?}",
                dist_km(right, want_right)
            );
            // each edge is the half width off the track, on its own side
            let (xl, xr) = (
                cross_track_km(left, start, next),
                cross_track_km(right, start, next),
            );
            assert!((xl + 25.0).abs() < 0.05, "{start:?}->{next:?}: left {xl}");
            assert!((xr - 25.0).abs() < 0.05, "{start:?}->{next:?}: right {xr}");
        }
    }

    #[test]
    fn test_perpendicular_offsets_single_point() {
        // No direction of travel: treated as heading north, so left is west and right is east
        let ((left_lon, left_lat), (right_lon, right_lat)) =
            calculate_perpendicular_offsets(None, None, 0.0, 0.0, None, None, 10.0);
        assert!(left_lat.abs() < 1e-6 && right_lat.abs() < 1e-6);
        assert!(left_lon < 0.0 && right_lon > 0.0);
        assert!((dist_km((left_lon, left_lat), (0.0, 0.0)) - 10.0).abs() < 1e-6);
    }

    #[test]
    fn test_perpendicular_offsets_last_point_uses_the_incoming_leg() {
        // Heading north into the last point: left is west, right is east
        let (left, right) =
            calculate_perpendicular_offsets(Some(0.0), Some(-1.0), 0.0, 0.0, None, None, 10.0);
        assert!(left.0 < 0.0 && right.0 > 0.0, "{left:?} {right:?}");
        assert!(left.1.abs() < 1e-6 && right.1.abs() < 1e-6);
        // Heading east into the last point: left is north, right is south
        let (left, right) =
            calculate_perpendicular_offsets(Some(-1.0), Some(0.0), 0.0, 0.0, None, None, 10.0);
        assert!(left.1 > 0.0 && right.1 < 0.0, "{left:?} {right:?}");
        assert!(left.0.abs() < 1e-6 && right.0.abs() < 1e-6);
    }

    #[test]
    fn test_perpendicular_offsets_at_a_turn_bisect_the_angle() {
        // north then east: the mean bearing is north-east, so left is to the north-west
        let (left, right) = calculate_perpendicular_offsets(
            Some(0.0),
            Some(-1.0),
            0.0,
            0.0,
            Some(1.0),
            Some(0.0),
            10.0,
        );
        assert!(left.0 < 0.0 && left.1 > 0.0, "left {left:?}");
        assert!(right.0 > 0.0 && right.1 < 0.0, "right {right:?}");
        assert!((left.0 + left.1).abs() < 1e-3 && (right.0 + right.1).abs() < 1e-3);
        assert!((dist_km(left, (0.0, 0.0)) - 10.0).abs() < 1e-6);
        assert!((dist_km(right, (0.0, 0.0)) - 10.0).abs() < 1e-6);
    }

    /// The three sampled trajectories of an east-west corridor are three parallel lines, not
    /// three samples of the centreline shifted fore and aft (F-MET-11).
    #[test]
    fn test_east_west_corridor_edges_are_off_the_centreline() {
        let route = [(-100.0, 39.0), (-99.0, 39.0), (-98.0, 39.0)];
        for i in 0..route.len() {
            let prev = (i > 0).then(|| route[i - 1]);
            let next = (i + 1 < route.len()).then(|| route[i + 1]);
            let (left, right) = calculate_perpendicular_offsets(
                prev.map(|p| p.0),
                prev.map(|p| p.1),
                route[i].0,
                route[i].1,
                next.map(|p| p.0),
                next.map(|p| p.1),
                25.0,
            );
            // 25 km is ~0.225 degrees of latitude; longitude barely moves
            assert!(
                (left.1 - 39.225).abs() < 0.01,
                "waypoint {i}: left {left:?}"
            );
            assert!(
                (right.1 - 38.775).abs() < 0.01,
                "waypoint {i}: right {right:?}"
            );
            assert!((left.0 - route[i].0).abs() < 0.01 && (right.0 - route[i].0).abs() < 0.01);
        }
    }

    #[test]
    fn test_perpendicular_offsets_zero_distance() {
        // Zero offset should return the same point
        let ((left_lon, left_lat), (right_lon, right_lat)) =
            calculate_perpendicular_offsets(None, None, 10.0, 50.0, None, None, 0.0);

        assert!((left_lon - 10.0).abs() < 1e-6);
        assert!((left_lat - 50.0).abs() < 1e-6);
        assert!((right_lon - 10.0).abs() < 1e-6);
        assert!((right_lat - 50.0).abs() < 1e-6);
    }
}
