//! Position query handler.

use axum::{
    extract::{Extension, Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use edr_protocol::{
    coverage_json::CovJsonParameter,
    parameters::Unit,
    queries::{DateTimeQuery, TemporalInterpolationMethod},
    responses::ExceptionResponse,
    CoverageCollection, CoverageJson, EdrFeatureCollection, ParsedCoords,
    PositionQuery as ParsedPositionQuery,
};
use futures::StreamExt;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

use crate::availability::ModelAvailability;
use crate::cache_policy::{impl_time_selectors, TimeSelectors};
use crate::config::build_level_string;
use crate::content_negotiation::{check_png_not_supported, negotiate_format, OutputFormat};
use crate::handlers::forecast_params::{
    validate_not_observation_data, ForecastParams, ForecastQueryStrategy,
};
use crate::handlers::run_selection::{self, SeriesSpan};
use crate::limits::ResponseSizeEstimate;
use crate::metrics::{
    extract_client_ip, extract_user_agent, format_from_output, EndpointType, FormatType, Timer,
};
use crate::state::AppState;
use crate::temporal_interpolation::{
    calculate_weight, expand_interval_bounded, find_bracketing_times,
    interpolate_parameter_in_time, parse_iso8601_duration,
};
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

/// Query parameters for position endpoint.
#[derive(Debug, Deserialize)]
pub struct PositionQueryParams {
    /// Coordinates as WKT POINT or lon,lat. Required parameter.
    pub coords: Option<String>,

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

    /// Temporal interpolation method (none, nearest, linear).
    /// Defaults to "none" (no interpolation).
    pub interpolation: Option<String>,

    /// Step interval for generating times within a datetime range.
    /// Specified as an ISO 8601 duration (e.g., PT10M for 10 minutes, PT1H for 1 hour).
    /// Only used when datetime is an interval and interpolation is enabled.
    pub step: Option<String>,

    /// Model run time (ISO8601). Required if forecast-hour is specified.
    /// Only applicable to forecast models (GFS, HRRR, etc.), not observation data.
    pub run: Option<String>,

    /// Forecast hour(s) from the model run.
    /// Formats: single (6), list (0,6,12), range (0/24), range+step (0/24/6).
    /// Requires 'run' to be specified.
    #[serde(rename = "forecast-hour")]
    pub forecast_hour: Option<String>,

    /// `true`: answer a forecast time series from the newest run PER VALID TIME (several runs
    /// stitched together) instead of from one run. See `handlers::run_selection`.
    #[serde(rename = "stitch-runs")]
    pub stitch_runs: Option<String>,
}

impl_time_selectors!(PositionQueryParams);

/// How many instants of a single-run series are re-read from the run at once, when a newer
/// run answered them in the one-query listing (see `run_series_values`).
const RUN_SERIES_REREAD_CONCURRENCY: usize = 4;

/// Whether the point a series listing returned for `instant` has to be read again from `run`
/// itself: the listing answers with the newest run per valid time (and the nearest valid time),
/// which is the wanted dataset only when it is this run's, at this instant.
pub fn needs_run_reread(
    point: Result<&grid_processor::PointValue, &grid_processor::GridProcessorError>,
    run: DateTime<Utc>,
    instant: DateTime<Utc>,
) -> bool {
    match point {
        Ok(point) => {
            point.time != run
                || point
                    .forecast_hour
                    .is_some_and(|h| run + chrono::Duration::hours(h as i64) != instant)
        }
        Err(_) => true,
    }
}

/// One forecast parameter's value at every one of `instants`, all read from the run `run`
/// (`base_query` is the parameter's query with its level; its time is set here).
///
/// The one-catalog-query listing (`read_forecast_point_series`) is used first: wherever `run`
/// is the newest run for the instant, which is most of a series answered from the newest
/// covering run, that IS the run's dataset. The instants a newer run answered are read again
/// from `run` exactly; an instant `run` has no dataset for is a null.
async fn run_series_values(
    grid_data: &grid_processor::GridDataService,
    base_query: grid_processor::DatasetQuery,
    run: DateTime<Utc>,
    instants: &[DateTime<Utc>],
    (lon, lat): (f64, f64),
) -> SeriesValues {
    let mut results = grid_data
        .read_forecast_point_series(
            &base_query.model,
            &base_query.parameter,
            base_query.level.as_deref(),
            instants,
            lon,
            lat,
        )
        .await;
    let again: Vec<usize> = results
        .iter()
        .zip(instants)
        .enumerate()
        .filter(|(_, (result, instant))| needs_run_reread(result.as_ref(), run, **instant))
        .map(|(index, _)| index)
        .collect();
    // (collected first: a stream over a borrowing closure is not `Send` enough for a handler)
    let jobs: Vec<_> = again
        .iter()
        .map(|index| {
            let query = base_query.clone().in_instance(run, Some(instants[*index]));
            async move { grid_data.read_point(&query, lon, lat).await }
        })
        .collect();
    let reread: Vec<_> = futures::stream::iter(jobs)
        .buffered(RUN_SERIES_REREAD_CONCURRENCY)
        .collect()
        .await;
    for (index, result) in again.into_iter().zip(reread) {
        if let Some(slot) = results.get_mut(index) {
            *slot = result;
        }
    }
    series_values(
        &base_query.model,
        &base_query.parameter,
        (lon, lat),
        instants,
        results,
        false,
    )
}

/// How many distinct grids a point series reads at once. Each read blocks a runtime worker for
/// the S3 fetch and chunk decode, so this is a bound on the workers one request can occupy.
const SERIES_READ_CONCURRENCY: usize = 8;

/// How many parameters of one forecast series request are resolved at the same time. Each is
/// one catalog query plus its reads, which wait on the grid service's shared read permits; the
/// catalog pool is small.
const FORECAST_SERIES_PARAM_CONCURRENCY: usize = 4;

/// The value of one parameter at each instant of a series, and the unit of the first grid that
/// answered.
type SeriesValues = (HashMap<DateTime<Utc>, Option<f32>>, String);

/// Turn the results of a series read (one per element of `instants`, in order) into
/// `SeriesValues`.
///
/// A failed read is a null at that instant. For observation data that is normal (an hour this
/// parameter has no grid for) and logged quietly; for forecast data it means the parameter has no
/// usable dataset at all, or a read failed, and is worth a warning.
fn series_values(
    model: &str,
    param_name: &str,
    (lon, lat): (f64, f64),
    instants: &[DateTime<Utc>],
    results: Vec<grid_processor::Result<grid_processor::PointValue>>,
    is_observation: bool,
) -> SeriesValues {
    let mut values = HashMap::with_capacity(instants.len());
    let mut units = String::new();
    for (instant, result) in instants.iter().zip(results) {
        let value = match result {
            Ok(point_value) => {
                if units.is_empty() {
                    units = point_value.units.clone();
                }
                value_at_instant(&point_value, *instant, is_observation)
            }
            Err(e) => {
                if is_observation {
                    tracing::debug!(
                        "No {}/{} value at ({}, {}) for time {}: {}",
                        model,
                        param_name,
                        lon,
                        lat,
                        instant,
                        e
                    );
                } else {
                    tracing::warn!(
                        "Failed to query {}/{} at ({}, {}) for time {}: {}",
                        model,
                        param_name,
                        lon,
                        lat,
                        instant,
                        e
                    );
                }
                None
            }
        };
        values.insert(*instant, value);
    }
    (values, units)
}

/// The value a point read found for the instant `requested`, or `None` if the grid that
/// answered belongs to a different instant.
///
/// `GridDataService` resolves a time through `find_by_time`, which returns the NEAREST grid
/// with no tolerance. A series asks every parameter for every time any parameter has, so a
/// parameter with no grid at some hour (QPE_01H when neither the Pass2 nor the Pass1 file
/// for that hour exists yet) would repeat a neighbouring hour's value under this hour's
/// timestamp, and a repeated rainfall total reads as real rain. For observation data a
/// grid's `time` is its valid time, so a mismatch means exactly that. Forecast data is left
/// alone: there `time` is the run's reference time, not the valid time.
fn value_at_instant(
    point: &grid_processor::PointValue,
    requested: chrono::DateTime<chrono::Utc>,
    is_observation: bool,
) -> Option<f32> {
    if is_observation && (point.time - requested).num_seconds().abs() > 1 {
        return None;
    }
    point.value
}

/// One forecast parameter's value at every one of `instants` (see `series_values`), read with
/// `read_forecast_point_series`.
async fn forecast_series_values(
    grid_data: &grid_processor::GridDataService,
    model: &str,
    param_name: &str,
    level: Option<String>,
    instants: &[DateTime<Utc>],
    (lon, lat): (f64, f64),
) -> SeriesValues {
    let results = grid_data
        .read_forecast_point_series(model, param_name, level.as_deref(), instants, lon, lat)
        .await;
    series_values(model, param_name, (lon, lat), instants, results, false)
}

/// How the value at one requested instant of a series is obtained.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QueryStrategy {
    /// The collection holds this instant: read it
    Exact(DateTime<Utc>),
    /// Blend the values at (before, after) with this weight
    Interpolate(DateTime<Utc>, DateTime<Utc>, f64),
    /// Use this neighbouring instant's value
    Nearest(DateTime<Utc>),
    /// The collection does not hold the instant and no interpolation was asked for: the value
    /// is null
    Unavailable,
}

/// How to answer each of `target_times`: exactly ONE entry per requested instant, in order.
///
/// The response's `t` axis is `target_times` and each parameter's range has one value per plan
/// entry, so the two stay aligned whatever the catalog holds. An instant that is not in
/// `available_times` (sorted ascending) is `Unavailable` (a null) unless `method` says to
/// interpolate; it is never dropped, which used to shift every later value one place towards
/// the start of the axis.
pub fn plan_time_queries(
    target_times: &[DateTime<Utc>],
    available_times: &[DateTime<Utc>],
    method: TemporalInterpolationMethod,
) -> Vec<(DateTime<Utc>, QueryStrategy)> {
    let mut query_plan = Vec::with_capacity(target_times.len());

    for target_time in target_times {
        let strategy = if available_times.contains(target_time) {
            // Exact match - no interpolation needed
            QueryStrategy::Exact(*target_time)
        } else if method.requires_interpolation() {
            let (before, after) = find_bracketing_times(*target_time, available_times);

            match method {
                TemporalInterpolationMethod::Linear => match (before, after) {
                    (Some(before_time), Some(after_time)) => QueryStrategy::Interpolate(
                        before_time,
                        after_time,
                        calculate_weight(before_time, after_time, *target_time),
                    ),
                    // Edge case: target outside range, use nearest
                    (Some(nearest), None) | (None, Some(nearest)) => {
                        QueryStrategy::Nearest(nearest)
                    }
                    (None, None) => QueryStrategy::Unavailable,
                },
                TemporalInterpolationMethod::Nearest => match (before, after) {
                    (Some(before_time), Some(after_time)) => {
                        let dist_before = (*target_time - before_time).num_seconds().abs();
                        let dist_after = (after_time - *target_time).num_seconds().abs();
                        QueryStrategy::Nearest(if dist_before <= dist_after {
                            before_time
                        } else {
                            after_time
                        })
                    }
                    (Some(nearest), None) | (None, Some(nearest)) => {
                        QueryStrategy::Nearest(nearest)
                    }
                    // no instants at all: there is no nearest one (this indexed
                    // `available_times[0]` and panicked on an empty list)
                    (None, None) => QueryStrategy::Unavailable,
                },
                TemporalInterpolationMethod::None => QueryStrategy::Exact(*target_time),
            }
        } else {
            QueryStrategy::Unavailable
        };
        query_plan.push((*target_time, strategy));
    }
    query_plan
}

/// [`plan_time_queries`] for a request answered from ONE run, whose valid times are
/// `run_times` (ascending): an instant before the run's first time or after its last is
/// `Unavailable` (null) whatever the interpolation method. A run says nothing about those
/// instants; the stitched plan's "outside the range: use the nearest" would repeat the run's
/// first value under every earlier instant of the request.
pub fn plan_time_queries_in_run(
    target_times: &[DateTime<Utc>],
    run_times: &[DateTime<Utc>],
    method: TemporalInterpolationMethod,
) -> Vec<(DateTime<Utc>, QueryStrategy)> {
    let (first, last) = (run_times.first().copied(), run_times.last().copied());
    plan_time_queries(target_times, run_times, method)
        .into_iter()
        .map(|(target, strategy)| {
            let inside = matches!((first, last), (Some(first), Some(last)) if target >= first && target <= last);
            (
                target,
                if inside {
                    strategy
                } else {
                    QueryStrategy::Unavailable
                },
            )
        })
        .collect()
}

/// Why a position query cannot be answered in one response, or `None` when it can.
///
/// A position response is ONE of: a time series at one point and level, a vertical profile at
/// one point and instant, several points (MULTIPOINT) at one instant and level. Any two of
/// "several points", "several instants", "several levels" together used to be answered with
/// the first instant and/or level only.
pub fn unsupported_position_combination(
    several_points: bool,
    several_instants: bool,
    several_levels: bool,
) -> Option<&'static str> {
    match (several_points, several_instants, several_levels) {
        (true, true, _) => Some(
            "A MULTIPOINT position query returns one instant per request, but datetime selects \
             several. Give a single instant, or ask for each point's time series separately.",
        ),
        (true, false, true) => Some(
            "A MULTIPOINT position query returns one vertical level per request, but z selects \
             several. Give a single level, or ask for each point's vertical profile separately.",
        ),
        (false, true, true) => Some(
            "A position query returns either a time series at one level or a vertical profile \
             at one instant, but both datetime and z select several values. Give a single \
             instant or a single level.",
        ),
        _ => None,
    }
}

/// GET /edr/collections/:collection_id/position
pub async fn position_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<PositionQueryParams>,
    headers: HeaderMap,
) -> Response {
    // Use latest instance
    position_query(state, collection_id, None, params, headers).await
}

/// GET /edr/collections/:collection_id/instances/:instance_id/position
pub async fn instance_position_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((collection_id, instance_id)): Path<(String, String)>,
    Query(params): Query<PositionQueryParams>,
    headers: HeaderMap,
) -> Response {
    position_query(state, collection_id, Some(instance_id), params, headers).await
}

async fn position_query(
    state: Arc<AppState>,
    collection_id: String,
    instance_id: Option<String>,
    params: PositionQueryParams,
    headers: HeaderMap,
) -> Response {
    // Start timing
    let timer = Timer::start();
    let client_ip = extract_client_ip(&headers);
    let user_agent = extract_user_agent(&headers);

    // Whether this query named its time decides how long a CDN may keep the
    // response. See cache_policy.
    let cache_control = params
        .requested_time(instance_id.as_deref())
        .cache_control(300);

    // Debug: log the Accept header
    if let Some(accept) = headers.get(header::ACCEPT) {
        tracing::debug!("Position query Accept header: {:?}", accept);
    } else {
        tracing::debug!("Position query: No Accept header present");
    }

    // Negotiate output format based on Accept header and f parameter
    let output_format = match negotiate_format(&headers, params.f.as_deref()) {
        Ok(format) => format,
        Err(response) => {
            tracing::debug!("Format negotiation failed");
            // Record error metrics
            state
                .metrics
                .record_request(
                    EndpointType::Position,
                    Some(&collection_id),
                    &[],
                    FormatType::CoverageJson,
                    timer.elapsed_us(),
                    false,
                    client_ip.as_deref(),
                    user_agent.as_deref(),
                )
                .await;
            return response;
        }
    };

    // PNG output is not supported for position queries
    if let Some(response) = check_png_not_supported(output_format, "position") {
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

    // Return 404 if model has no data
    let Some(availability) = availability else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!(
                "Collection {} has no available data",
                collection_id
            )),
        );
    };

    // Get available parameters (filter to only those with data)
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
    // (observation_data flag is set in ModelEdrConfig)
    let is_observation_model = model_config.create_query("dummy").observation_data;
    if let Err(e) = validate_not_observation_data(&forecast_params, is_observation_model) {
        return error_response(StatusCode::BAD_REQUEST, e);
    }

    // Determine forecast query strategy
    let forecast_strategy = forecast_params.strategy();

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

    // Parse coordinates - supports both POINT and MULTIPOINT
    let parsed_coords = match ParsedPositionQuery::parse_coords_multi(coords_str) {
        Ok(coords) => coords,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ExceptionResponse::bad_request(format!("Invalid coordinates: {}", e)),
            );
        }
    };

    // Extract points - single point or multiple points
    let points: Vec<(f64, f64)> = match &parsed_coords {
        ParsedCoords::Single(lon, lat) => vec![(*lon, *lat)],
        ParsedCoords::Multi(pts) => {
            if pts.is_empty() {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request("MULTIPOINT must contain at least one point"),
                );
            }
            pts.clone()
        }
    };

    let is_multipoint = points.len() > 1;
    let (lon, lat) = points[0]; // Use first point for single-point calculations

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

    // Parse datetime - now supports lists and intervals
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
    if let Err(why) = super::lon_lat_crs_only("position", params.crs.as_deref()) {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Parse parameter names
    let requested_params = params
        .parameter_name
        .as_ref()
        .map(|p| ParsedPositionQuery::parse_parameter_names(p))
        .unwrap_or_default();

    // Determine which parameters to query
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

    // Parse interpolation method
    let interpolation_method = if let Some(ref interp_str) = params.interpolation {
        match TemporalInterpolationMethod::parse(interp_str) {
            Ok(method) => method,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!(
                        "Invalid interpolation parameter: {}",
                        e
                    )),
                );
            }
        }
    } else {
        TemporalInterpolationMethod::None
    };

    // Parse step duration if provided
    let step_duration = if let Some(ref step_str) = params.step {
        match parse_iso8601_duration(step_str) {
            Some(duration) => Some(duration),
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(format!(
                        "Invalid step parameter '{}'. Expected ISO 8601 duration (e.g., PT10M, PT1H)",
                        step_str
                    )),
                );
            }
        }
    } else {
        None
    };

    // Fetch available times and temporal extent from catalog. A catalog failure is not "this
    // collection holds no instants": answering from an empty list would turn every requested
    // instant into a null (or, before WX-082, index the empty list and panic the task).
    let model_name = &model_config.model;
    let model_run_times = match state
        .catalog
        .get_model_run_valid_times(model_name, &params_to_query)
        .await
    {
        Ok(times) => times,
        Err(e) => {
            tracing::error!("Failed to list the valid times of {}: {}", model_name, e);
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ExceptionResponse::service_unavailable(
                    "The catalog could not be queried for this collection's times; try again",
                ),
            );
        }
    };

    // Every instant any run holds: what an explicit instant is checked against and what
    // interpolation brackets with.
    let mut available_times: Vec<DateTime<Utc>> =
        model_run_times.iter().map(|(_, valid)| *valid).collect();
    available_times.sort_unstable();
    available_times.dedup();

    // The instants a datetime INTERVAL expands to. For forecast data not every instant any run
    // holds, but one run's cadence at a time (`stitch_valid_times`): NBM's long runs step 3 h in
    // the tail on different phases than the others, and the union of them alternates 1 h and 2 h,
    // with the instants no run has this parameter at answered by a neighbour's value.
    // A request that names one run keeps that run's own instants.
    let instance_run = instance_id
        .as_deref()
        .and_then(|id| chrono::DateTime::parse_from_rfc3339(id).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    // Which run answers (see `run_selection` for the rules). A run the request names, by the
    // instance path or by `run`, is the only run read ...
    let named_run = match run_selection::named_run(instance_run, forecast_params.run) {
        Ok(run) => run,
        Err(why) => {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
        }
    };
    let run_times = run_selection::valid_times_by_run(&model_run_times);
    if let Some(run) = forecast_params.run {
        if !run_times.contains_key(&run) {
            return error_response(
                StatusCode::NOT_FOUND,
                ExceptionResponse::not_found(
                    run_selection::RunHoursError::NoSuchRun(run).to_string(),
                ),
            );
        }
    }
    // ... and a forecast time series that names none is answered from ONE run, the newest that
    // covers the request, unless the request asks for runs stitched per valid time.
    let stitch_runs = params
        .stitch_runs
        .as_deref()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1"));
    let series_run = if is_observation_model || named_run.is_some() || stitch_runs {
        None
    } else {
        datetime_query
            .as_ref()
            .filter(|dq| dq.is_multi_time())
            .and_then(|dq| run_selection::series_run(&run_times, &SeriesSpan::of(dq)))
    };
    let answering_run = named_run.or(series_run);

    let axis_times = if is_observation_model {
        available_times.clone()
    } else if let Some(run) = answering_run {
        run_times.get(&run).cloned().unwrap_or_default()
    } else {
        storage::stitch_valid_times(&model_run_times)
    };
    let available_time_strings: Vec<String> = axis_times
        .iter()
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .collect();

    // Get temporal extent from catalog for validation
    let temporal_extent = state
        .catalog
        .get_model_temporal_extent(model_name)
        .await
        .ok()
        .flatten();

    // Get the list of target times (times user wants in the response)
    let mut target_times: Vec<DateTime<Utc>> = Vec::new();

    // `run` with `forecast-hour` selects those hours of the run, and `run` alone every hour
    // it holds: ALL of them, as a series (only the first used to be answered, and from the
    // newest run rather than the one named). `run` with `datetime` and no `forecast-hour`
    // leaves the selection to `datetime`, among the run's own times.
    let use_forecast_hours = match &forecast_strategy {
        ForecastQueryStrategy::StrictRunHours { .. } => true,
        ForecastQueryStrategy::AllHoursForRun(_) => datetime_query.is_none(),
        ForecastQueryStrategy::UseDatetime => false,
    };
    if let (true, Some(run)) = (use_forecast_hours, forecast_params.run) {
        let available_hours = match state.catalog.get_run_forecast_hours(model_name, run).await {
            Ok(h) => h,
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error(format!(
                        "Failed to get forecast hours for run: {}",
                        e
                    )),
                );
            }
        };
        target_times = match run_selection::run_hour_times(
            run,
            forecast_params.forecast_hour.as_ref(),
            &available_hours,
        ) {
            Ok(times) => times,
            Err(e @ run_selection::RunHoursError::NoSuchRun(_)) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    ExceptionResponse::not_found(e.to_string()),
                );
            }
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(e.to_string()),
                );
            }
        };
    }

    // If not using forecast hours, use datetime parameter
    if !use_forecast_hours {
        if let Some(ref dq) = datetime_query {
            // Check if we need to generate times with step parameter
            if dq.is_interval()
                && step_duration.is_some()
                && interpolation_method.requires_interpolation()
            {
                // Generate times at step intervals within the datetime range
                let interval_bounds = dq.to_vec();
                if interval_bounds.len() == 2 {
                    let start = DateTime::parse_from_rfc3339(&interval_bounds[0])
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok();
                    let end = DateTime::parse_from_rfc3339(&interval_bounds[1])
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok();

                    if let (Some(start), Some(end)) = (start, end) {
                        // Validate times are within temporal extent
                        if let Some((extent_start, extent_end)) = temporal_extent {
                            if start < extent_start || end > extent_end {
                                return error_response(
                                StatusCode::BAD_REQUEST,
                                ExceptionResponse::bad_request(format!(
                                    "Requested datetime range {}/{} exceeds collection temporal extent {}/{}",
                                    interval_bounds[0], interval_bounds[1],
                                    extent_start.format("%Y-%m-%dT%H:%M:%SZ"),
                                    extent_end.format("%Y-%m-%dT%H:%M:%SZ")
                                )),
                            );
                            }
                        }

                        target_times = match expand_interval_bounded(
                            start,
                            end,
                            step_duration.unwrap(),
                            model_config.limits.max_time_steps,
                        ) {
                            Ok(times) => times,
                            Err(e) => {
                                return error_response(
                                    StatusCode::BAD_REQUEST,
                                    ExceptionResponse::bad_request(e.to_string()),
                                );
                            }
                        };
                    } else {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            ExceptionResponse::bad_request("Invalid datetime interval format"),
                        );
                    }
                } else {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        ExceptionResponse::bad_request(
                            "Step parameter requires a datetime interval with start and end",
                        ),
                    );
                }
            } else if dq.is_interval() {
                // Standard interval expansion without step
                let expanded = dq.expand_against_available_times(&available_time_strings);
                target_times = expanded
                    .iter()
                    .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                    .collect();
            } else {
                // Instant or list - parse directly
                let time_vec = dq.to_vec();
                target_times = time_vec
                    .iter()
                    .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                    .collect();
            }
        }
    } // End of !use_forecast_hours block

    // A `datetime` that selects no instant at all (an interval with nothing in it) is not "no
    // datetime": answering it with the latest data would be wrong-time weather under HTTP 200.
    if !use_forecast_hours && datetime_query.is_some() && target_times.is_empty() {
        return super::no_data_for_datetime(
            &collection_id,
            params.datetime.as_deref().unwrap_or_default(),
        );
    }

    // One plan entry per requested instant, in request order: the response's `t` axis is
    // `target_times`, and every parameter gets exactly one value per entry.
    // A request answered from one run is planned against that run's own times, so that an
    // instant is "held" (and interpolation brackets) within the run.
    let query_plan = if answering_run.is_some() {
        plan_time_queries_in_run(&target_times, &axis_times, interpolation_method)
    } else {
        plan_time_queries(&target_times, &available_times, interpolation_method)
    };

    // Legacy time_strings for compatibility with existing code
    let time_strings: Vec<String> = target_times
        .iter()
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .collect();

    // Check response size limits
    let num_levels = z_values.as_ref().map(|v| v.len()).unwrap_or(1);
    let num_times = if time_strings.is_empty() {
        1
    } else {
        time_strings.len()
    };
    let estimate = ResponseSizeEstimate::for_position(params_to_query.len(), num_times, num_levels);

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
    // The run every read of this request is pinned to: the instance, the `run` parameter, or
    // the one run chosen for a series.
    let reference_time = reference_time.or(answering_run);

    // Determine if this is a multi-z query (VerticalProfile)
    let is_multi_z = z_values.as_ref().map(|v| v.len() > 1).unwrap_or(false);
    let z_val = z_values.as_ref().and_then(|v| v.first().copied());

    // Determine if this is a multi-time query (PointSeries) or single time (Point)
    let is_multi_time = if use_forecast_hours {
        // several hours of a run are a series (this looked at `datetime` only, so
        // `forecast-hour=0,6,12` took the single-time branch and answered the first hour)
        target_times.len() > 1
    } else {
        datetime_query
            .as_ref()
            .map(|dq| dq.is_multi_time())
            .unwrap_or(false)
    };

    // What one position response can hold: a time series at one point and level (PointSeries),
    // a vertical profile at one point and instant, or several points at one instant and level.
    // The other combinations were answered with the FIRST instant / level only, under a domain
    // that listed them all (or, for MULTIPOINT, silently).
    let several_instants = is_multi_time && target_times.len() > 1;
    if let Some(why) = unsupported_position_combination(is_multipoint, several_instants, is_multi_z)
    {
        return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(why));
    }

    // Parse time strings to DateTime<Utc>
    let parsed_times: Vec<DateTime<Utc>> = time_strings
        .iter()
        .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .collect();

    // A single requested instant is answered by the NEAREST instant the collection holds
    // (`at_valid_time` has no tolerance). Resolve it here, so that the query is for that instant
    // and the response's `t` IS that instant, not the one asked for; an instant outside the
    // data is a 404 instead of the first or last grid on disk under the requested time.
    // Not for an instance (read at exactly the requested time or not at all) nor for
    // run + forecast-hour (the times come from the run itself).
    let (time_strings, parsed_times) = match (is_multi_time, reference_time, parsed_times.first()) {
        (false, None, Some(requested)) if !use_forecast_hours => {
            match super::nearest_valid_time(*requested, &available_times) {
                Some(actual) => (vec![super::rfc3339_z(actual)], vec![actual]),
                None => {
                    return super::no_data_for_datetime(
                        &collection_id,
                        params.datetime.as_deref().unwrap_or_default(),
                    );
                }
            }
        }
        _ => (time_strings, parsed_times),
    };

    // Handle MULTIPOINT - return CoverageCollection with one Coverage per point
    if is_multipoint {
        let mut collection = CoverageCollection::new();
        let datetime_str = time_strings.first().cloned();

        for (pt_lon, pt_lat) in &points {
            let mut point_coverage =
                CoverageJson::point(*pt_lon, *pt_lat, datetime_str.clone(), z_val);

            // Query each parameter for this point
            for param_name in &params_to_query {
                let param_def = collection_def
                    .parameters
                    .iter()
                    .find(|p| p.name == *param_name);

                let level_str = build_level_string(&collection_def.level_filter, param_def, z_val);

                // Build the DatasetQuery using the appropriate type (forecast vs observation)
                let mut query = model_config.create_query(param_name);

                if let Some(level) = &level_str {
                    query = query.at_level(level);
                }

                query = query.in_run_at(reference_time, parsed_times.first().copied());

                match state
                    .grid_data_service
                    .read_point(&query, *pt_lon, *pt_lat)
                    .await
                {
                    Ok(point_value) => {
                        let unit = Unit::from_symbol(&point_value.units);
                        let cov_param = CovJsonParameter::new(param_name).with_unit(unit);

                        if let Some(val) = point_value.value {
                            point_coverage =
                                point_coverage.with_parameter(param_name, cov_param, val);
                        } else {
                            point_coverage =
                                point_coverage.with_parameter_null(param_name, cov_param);
                        }
                    }
                    Err(_) => {
                        let cov_param = CovJsonParameter::new(param_name);
                        point_coverage = point_coverage.with_parameter_null(param_name, cov_param);
                    }
                }
            }

            collection = collection.with_coverage(point_coverage);
        }

        // Serialize based on requested format
        let (json, content_type) = match output_format {
            OutputFormat::GeoJson => {
                let geojson = EdrFeatureCollection::from(&collection);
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
            OutputFormat::CoverageJson => match serde_json::to_string_pretty(&collection) {
                Ok(j) => (j, output_format.content_type()),
                Err(e) => {
                    tracing::error!("Failed to serialize CoverageCollection: {}", e);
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

        // Record successful MULTIPOINT request metrics
        state
            .metrics
            .record_request(
                EndpointType::Position,
                Some(&collection_id),
                &params_to_query,
                format_from_output(&output_format),
                timer.elapsed_us(),
                true,
                client_ip.as_deref(),
                user_agent.as_deref(),
            )
            .await;

        // Record geographic locations for each point
        for (pt_lon, pt_lat) in &points {
            state
                .metrics
                .record_point_query(*pt_lon, *pt_lat, &collection_id)
                .await;
        }

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, cache_control)
            .body(json.into())
            .unwrap();
    }

    // Build CoverageJSON response - Point, PointSeries, or VerticalProfile
    let mut coverage = if is_multi_z {
        // VerticalProfile: multiple z levels at a single point
        let datetime_str = time_strings.first().cloned();
        CoverageJson::vertical_profile(lon, lat, datetime_str, z_values.clone().unwrap_or_default())
    } else if is_multi_time && !time_strings.is_empty() {
        CoverageJson::point_series(lon, lat, time_strings.clone(), z_val)
    } else {
        let datetime_str = time_strings.first().cloned();
        CoverageJson::point(lon, lat, datetime_str, z_val)
    };

    // Every instant a time series needs a value for (the plan's own, plus the neighbours it
    // interpolates between), once, oldest first. The same for every parameter.
    let mut series_instants: Vec<DateTime<Utc>> = Vec::new();
    for (_target_time, strategy) in &query_plan {
        match strategy {
            QueryStrategy::Exact(t) | QueryStrategy::Nearest(t) => series_instants.push(*t),
            QueryStrategy::Interpolate(before, after, _) => {
                series_instants.push(*before);
                series_instants.push(*after);
            }
            QueryStrategy::Unavailable => {}
        }
    }
    series_instants.sort();
    series_instants.dedup();

    // Forecast series (GFS, HRRR, ...): resolve every parameter's whole curve up front. The loop
    // below used to ask for each step of each parameter in turn, one Postgres round trip and one
    // blocking S3 read after another: a 16 day GFS curve of four parameters is 836 of each.
    // `read_forecast_point_series` answers each parameter with ONE catalog query and reads its
    // grids concurrently, returning what the per-step lookups returned (nearest valid time,
    // newest run on ties). The parameters run at the same time, bounded; the grid service's own
    // permits bound the reads of all requests together. Output order is the loop's, not
    // completion order. Instance queries (`reference_time`) keep the per-step path: their "which
    // dataset" rule is not simply "the one valid at this instant". Vertical profiles (multi-z)
    // are answered at a single time by the loop's multi-z branch and never use a series; the
    // `!is_multi_z` test only keeps this from reading curves nobody uses.
    let mut forecast_series: HashMap<String, SeriesValues> = HashMap::new();
    if is_multi_time
        && !parsed_times.is_empty()
        && !is_multi_z
        && !is_observation_model
        && series_instants.len() > 1
    {
        // A repeated `parameter-name` is resolved once and answered at each of its places.
        let mut distinct: Vec<&String> = Vec::new();
        for param_name in &params_to_query {
            if !distinct.contains(&param_name) {
                distinct.push(param_name);
            }
        }
        let jobs: Vec<_> = distinct
            .iter()
            .map(|param_name| {
                let param_def = collection_def
                    .parameters
                    .iter()
                    .find(|p| p.name == **param_name);
                let level = build_level_string(&collection_def.level_filter, param_def, z_val);
                let mut base_query = model_config.create_query(param_name);
                if let Some(level) = &level {
                    base_query = base_query.at_level(level);
                }
                let series_instants = &series_instants;
                let grid_data = &state.grid_data_service;
                let model = &model_config.model;
                async move {
                    match reference_time {
                        // one run: every instant from that run
                        Some(run) => {
                            run_series_values(
                                grid_data,
                                base_query,
                                run,
                                series_instants,
                                (lon, lat),
                            )
                            .await
                        }
                        // runs stitched: the newest run per valid time
                        None => {
                            forecast_series_values(
                                grid_data,
                                model,
                                param_name,
                                level,
                                series_instants,
                                (lon, lat),
                            )
                            .await
                        }
                    }
                }
            })
            .collect();
        let resolved: Vec<_> = futures::stream::iter(jobs)
            .buffered(FORECAST_SERIES_PARAM_CONCURRENCY)
            .collect()
            .await;
        forecast_series = distinct.into_iter().cloned().zip(resolved).collect();
    }

    // For each parameter, query the data
    for param_name in &params_to_query {
        // Find the parameter definition in the collection to get level info
        let param_def = collection_def
            .parameters
            .iter()
            .find(|p| p.name == *param_name);

        // Handle multi-z queries (VerticalProfile)
        if is_multi_z {
            let z_vals = z_values.as_ref().unwrap();
            let mut values: Vec<Option<f32>> = Vec::with_capacity(z_vals.len());
            let mut units_str = String::new();

            for z in z_vals {
                // Build the level string for this z value
                let level_str =
                    build_level_string(&collection_def.level_filter, param_def, Some(*z));

                // Build the DatasetQuery using the appropriate type (forecast vs observation)
                let mut query = model_config.create_query(param_name);

                if let Some(level) = &level_str {
                    query = query.at_level(level);
                }

                query = query.in_run_at(reference_time, parsed_times.first().copied());

                // Query the data for this z level
                match state.grid_data_service.read_point(&query, lon, lat).await {
                    Ok(point_value) => {
                        if units_str.is_empty() {
                            units_str = point_value.units.clone();
                        }
                        values.push(point_value.value);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to query {}/{} at ({}, {}) for z={}: {}",
                            model_config.model,
                            param_name,
                            lon,
                            lat,
                            z,
                            e
                        );
                        values.push(None);
                    }
                }
            }

            // Add the vertical profile data
            let unit = Unit::from_symbol(&units_str);
            let cov_param = CovJsonParameter::new(param_name).with_unit(unit);
            coverage = coverage.with_vertical_profile_data(param_name, cov_param, values);
            continue;
        }

        // Build the level string for catalog lookup
        let level_str = build_level_string(&collection_def.level_filter, param_def, z_val);

        if is_multi_time && !parsed_times.is_empty() {
            // Multi-time query: query each time and build an array
            let mut values: Vec<Option<f32>> = Vec::with_capacity(query_plan.len());
            let mut units_str = String::new();

            // Cache for queried values to avoid duplicate queries when interpolating
            let mut value_cache: HashMap<DateTime<Utc>, Option<f32>> = HashMap::new();

            // Forecast series: already resolved above, for all parameters at once.
            if let Some((values_by_instant, units)) = forecast_series.get(param_name).cloned() {
                value_cache = values_by_instant;
                units_str = units;
            }

            // Observation series (QPE, radar, satellite): resolve every needed instant with ONE
            // catalog query and read the grids concurrently, filling the cache so the loop below
            // never touches the catalog. The loop used to ask for each step in turn: for a 72 h
            // QPE curve that was 72 sequential Postgres round trips and 72 sequential blocking
            // grid reads (0.4-0.6 s warm, 1-10 s cold, 19.8 s straight after a restart).
            // Instance queries (`reference_time`) keep the per-step path: their "which dataset"
            // rule is not simply "the one valid at this instant".
            if is_observation_model && reference_time.is_none() && series_instants.len() > 1 {
                let results = state
                    .grid_data_service
                    .read_point_series(
                        &model_config.model,
                        param_name,
                        level_str.as_deref(),
                        &series_instants,
                        lon,
                        lat,
                        SERIES_READ_CONCURRENCY,
                    )
                    .await;
                (value_cache, units_str) = series_values(
                    &model_config.model,
                    param_name,
                    (lon, lat),
                    &series_instants,
                    results,
                    true,
                );
            }

            for (_target_time, strategy) in &query_plan {
                let interpolated_value: Option<f32> = match strategy {
                    // Not an instant the collection holds: null at its place on the axis
                    QueryStrategy::Unavailable => None,
                    QueryStrategy::Exact(query_time) | QueryStrategy::Nearest(query_time) => {
                        // Check cache first
                        if let Some(cached_val) = value_cache.get(query_time) {
                            *cached_val
                        } else {
                            // Build the DatasetQuery
                            let mut query = model_config.create_query(param_name);

                            if let Some(level) = &level_str {
                                query = query.at_level(level);
                            }

                            query = query.in_run_at(reference_time, Some(*query_time));

                            // Query the data
                            let result =
                                match state.grid_data_service.read_point(&query, lon, lat).await {
                                    Ok(point_value) => {
                                        if units_str.is_empty() {
                                            units_str = point_value.units.clone();
                                        }
                                        value_at_instant(
                                            &point_value,
                                            *query_time,
                                            is_observation_model,
                                        )
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Failed to query {}/{} at ({}, {}) for time {}: {}",
                                            model_config.model,
                                            param_name,
                                            lon,
                                            lat,
                                            query_time,
                                            e
                                        );
                                        None
                                    }
                                };

                            // Cache the result
                            value_cache.insert(*query_time, result);
                            result
                        }
                    }
                    QueryStrategy::Interpolate(before_time, after_time, weight) => {
                        // Query before and after times
                        let before_val = if let Some(cached) = value_cache.get(before_time) {
                            *cached
                        } else {
                            let mut query = model_config.create_query(param_name);

                            if let Some(level) = &level_str {
                                query = query.at_level(level);
                            }

                            query = query.in_run_at(reference_time, Some(*before_time));

                            let result =
                                match state.grid_data_service.read_point(&query, lon, lat).await {
                                    Ok(point_value) => {
                                        if units_str.is_empty() {
                                            units_str = point_value.units.clone();
                                        }
                                        value_at_instant(
                                            &point_value,
                                            *before_time,
                                            is_observation_model,
                                        )
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Failed to query {}/{} at ({}, {}) for time {}: {}",
                                            model_config.model,
                                            param_name,
                                            lon,
                                            lat,
                                            before_time,
                                            e
                                        );
                                        None
                                    }
                                };

                            value_cache.insert(*before_time, result);
                            result
                        };

                        let after_val = if let Some(cached) = value_cache.get(after_time) {
                            *cached
                        } else {
                            let mut query = model_config.create_query(param_name);

                            if let Some(level) = &level_str {
                                query = query.at_level(level);
                            }

                            query = query.in_run_at(reference_time, Some(*after_time));

                            let result =
                                match state.grid_data_service.read_point(&query, lon, lat).await {
                                    Ok(point_value) => {
                                        if units_str.is_empty() {
                                            units_str = point_value.units.clone();
                                        }
                                        value_at_instant(
                                            &point_value,
                                            *after_time,
                                            is_observation_model,
                                        )
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Failed to query {}/{} at ({}, {}) for time {}: {}",
                                            model_config.model,
                                            param_name,
                                            lon,
                                            lat,
                                            after_time,
                                            e
                                        );
                                        None
                                    }
                                };

                            value_cache.insert(*after_time, result);
                            result
                        };

                        // Interpolate between the two steps the way this parameter allows:
                        // directions as unit vectors, category codes and period quantities
                        // not blended, the rest linearly; a missing step gives null (WX-089).
                        interpolate_parameter_in_time(param_name, before_val, after_val, *weight)
                    }
                };

                values.push(interpolated_value);
            }

            // Add the time series data
            let unit = Unit::from_symbol(&units_str);
            let cov_param = CovJsonParameter::new(param_name).with_unit(unit);
            coverage = coverage.with_time_series(param_name, cov_param, values);
        } else {
            // Single time query (original behavior)
            // Build the DatasetQuery using the appropriate type (forecast vs observation)
            let mut query = model_config.create_query(param_name);

            if let Some(level) = &level_str {
                query = query.at_level(level);
            }

            query = query.in_run_at(reference_time, parsed_times.first().copied());

            // Query the actual data
            match state.grid_data_service.read_point(&query, lon, lat).await {
                Ok(point_value) => {
                    let unit = Unit::from_symbol(&point_value.units);
                    let cov_param = CovJsonParameter::new(param_name).with_unit(unit);

                    // An observation grid of another instant (this parameter has none at the
                    // resolved one) is not this instant's value
                    let value = match parsed_times.first() {
                        Some(instant) => {
                            value_at_instant(&point_value, *instant, is_observation_model)
                        }
                        None => point_value.value,
                    };

                    if let Some(val) = value {
                        coverage = coverage.with_parameter(param_name, cov_param, val);
                    } else {
                        // No data at this point (outside grid or fill value)
                        tracing::debug!(
                            "No data value at ({}, {}) for {}/{}",
                            lon,
                            lat,
                            model_config.model,
                            param_name
                        );
                        let cov_param = CovJsonParameter::new(param_name)
                            .with_unit(Unit::from_symbol(&point_value.units));
                        coverage = coverage.with_parameter_null(param_name, cov_param);
                    }
                }
                Err(e) => {
                    // Log the error but continue with other parameters
                    tracing::warn!(
                        "Failed to query {}/{} at ({}, {}): {}",
                        model_config.model,
                        param_name,
                        lon,
                        lat,
                        e
                    );
                    // Add parameter with null value
                    let cov_param = CovJsonParameter::new(param_name);
                    coverage = coverage.with_parameter_null(param_name, cov_param);
                }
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
        OutputFormat::CoverageJson => match serde_json::to_value(&coverage)
            .map(|body| match reference_time {
                Some(run) if !is_observation_model => run_selection::with_reference_time(body, run),
                _ => body,
            })
            .and_then(|body| serde_json::to_string_pretty(&body))
        {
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
            EndpointType::Position,
            Some(&collection_id),
            &params_to_query,
            format_from_output(&output_format),
            timer.elapsed_us(),
            true,
            client_ip.as_deref(),
            user_agent.as_deref(),
        )
        .await;

    // Record geographic location for heatmap
    state
        .metrics
        .record_point_query(lon, lat, &collection_id)
        .await;

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control);
    // Which run the values are from: one run, or (only when asked for) several stitched.
    if !is_observation_model {
        if let Some(run) = reference_time {
            response = response.header(REFERENCE_TIME_HEADER, run_selection::rfc3339(run));
        } else if is_multi_time && stitch_runs {
            response = response.header(REFERENCE_TIME_HEADER, "stitched");
        }
    }
    response.body(json.into()).unwrap()
}

/// Response header naming the model run (reference time) a forecast answer was read from.
pub const REFERENCE_TIME_HEADER: &str = "X-EDR-Reference-Time";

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
    use edr_protocol::PositionQuery;

    #[test]
    fn test_parse_wkt_point() {
        let (lon, lat) = PositionQuery::parse_coords("POINT(-97.5 35.2)").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_simple_coords() {
        let (lon, lat) = PositionQuery::parse_coords("-97.5,35.2").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_invalid_coords() {
        let result = PositionQuery::parse_coords("invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_z_single() {
        let z = PositionQuery::parse_z("850").unwrap();
        assert_eq!(z, vec![850.0]);
    }

    #[test]
    fn test_parse_z_multiple() {
        let z = PositionQuery::parse_z("850,700,500").unwrap();
        assert_eq!(z, vec![850.0, 700.0, 500.0]);
    }

    #[test]
    fn test_parse_datetime() {
        let dt = DateTimeQuery::parse("2024-12-29T12:00:00Z").unwrap();
        assert!(matches!(dt, DateTimeQuery::Instant(_)));
    }

    #[test]
    fn test_parse_datetime_interval() {
        let dt = DateTimeQuery::parse("2024-12-29T00:00:00Z/2024-12-29T23:59:59Z").unwrap();
        assert!(matches!(dt, DateTimeQuery::Interval { .. }));
    }

    #[test]
    fn test_parse_datetime_list() {
        let dt =
            DateTimeQuery::parse("2024-12-29T12:00:00Z,2024-12-29T13:00:00Z,2024-12-29T14:00:00Z")
                .unwrap();
        assert!(matches!(dt, DateTimeQuery::List(_)));
        assert!(dt.is_multi_time());
        assert_eq!(dt.len(), 3);
    }

    #[test]
    fn test_coverage_json_creation() {
        let coverage = CoverageJson::point(
            -97.5,
            35.2,
            Some("2024-12-29T12:00:00Z".to_string()),
            Some(2.0),
        );

        let json = serde_json::to_string(&coverage).unwrap();
        assert!(json.contains("\"type\":\"Coverage\""));
        assert!(json.contains("\"domainType\":\"Point\""));
    }

    #[test]
    fn test_point_series_coverage_json_creation() {
        let times = vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
            "2024-12-29T14:00:00Z".to_string(),
        ];

        let coverage = CoverageJson::point_series(-97.5, 35.2, times, Some(2.0));

        let json = serde_json::to_string(&coverage).unwrap();
        assert!(json.contains("\"type\":\"Coverage\""));
        assert!(json.contains("\"domainType\":\"PointSeries\""));
    }

    #[test]
    fn test_datetime_to_vec() {
        let dt =
            DateTimeQuery::parse("2024-12-29T12:00:00Z,2024-12-29T13:00:00Z,2024-12-29T14:00:00Z")
                .unwrap();

        let times = dt.to_vec();
        assert_eq!(times.len(), 3);
        assert_eq!(times[0], "2024-12-29T12:00:00Z");
        assert_eq!(times[1], "2024-12-29T13:00:00Z");
        assert_eq!(times[2], "2024-12-29T14:00:00Z");
    }
    // ------------------------------------------------------------------
    // value_at_instant: never answer an hour with a neighbouring hour's grid
    // ------------------------------------------------------------------

    fn point(time: DateTime<Utc>, value: Option<f32>) -> grid_processor::PointValue {
        grid_processor::PointValue {
            value,
            units: "mm".into(),
            model: "mrms-qpe".into(),
            parameter: "QPE_01H".into(),
            level: "0 m above MSL".into(),
            time,
            forecast_hour: Some(0),
        }
    }

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 10, 9, h, m, s).unwrap()
    }

    #[test]
    fn an_observation_grid_for_the_requested_instant_is_used() {
        assert_eq!(
            value_at_instant(&point(t(23, 0, 0), Some(1.5)), t(23, 0, 0), true),
            Some(1.5)
        );
        // a real zero is a value, not a gap
        assert_eq!(
            value_at_instant(&point(t(23, 0, 0), Some(0.0)), t(23, 0, 0), true),
            Some(0.0)
        );
        // a grid whose cell is no-data stays no-data
        assert_eq!(
            value_at_instant(&point(t(23, 0, 0), None), t(23, 0, 0), true),
            None
        );
    }

    #[test]
    fn a_neighbouring_hours_grid_is_not_passed_off_as_the_requested_hour() {
        // The catalog returned the 23:00 grid for a 00:00 request (nearest, no tolerance).
        let found = point(t(23, 0, 0), Some(1.5));
        assert_eq!(value_at_instant(&found, t(23, 59, 0), true), None);
        let next_day = {
            use chrono::TimeZone;
            Utc.with_ymd_and_hms(2026, 10, 10, 0, 0, 0).unwrap()
        };
        assert_eq!(value_at_instant(&found, next_day, true), None);
        // earlier and later neighbours alike
        assert_eq!(
            value_at_instant(&point(t(23, 0, 0), Some(1.5)), t(22, 0, 0), true),
            None
        );
    }

    #[test]
    fn sub_second_representation_differences_are_tolerated_but_two_seconds_are_not() {
        let found = point(t(15, 0, 0), Some(0.4));
        assert_eq!(value_at_instant(&found, t(15, 0, 1), true), Some(0.4));
        assert_eq!(value_at_instant(&found, t(15, 0, 2), true), None);
    }

    #[test]
    fn forecast_data_is_left_alone_because_its_time_is_the_run_not_the_valid_time() {
        // For a forecast grid `time` is the model run's reference time; valid time = run + hour.
        let found = point(t(12, 0, 0), Some(280.0));
        assert_eq!(value_at_instant(&found, t(18, 0, 0), false), Some(280.0));
    }

    // ---- WX-062: one value per instant of the t axis ----

    #[test]
    fn an_instant_the_collection_lacks_is_a_null_at_its_own_place_not_a_shift() {
        let available = [t(0, 0, 0), t(1, 0, 0), t(2, 0, 0)];
        let requested = [t(0, 0, 0), t(0, 30, 0), t(2, 0, 0)];
        let plan = plan_time_queries(&requested, &available, TemporalInterpolationMethod::None);
        assert_eq!(
            plan,
            vec![
                (t(0, 0, 0), QueryStrategy::Exact(t(0, 0, 0))),
                (t(0, 30, 0), QueryStrategy::Unavailable),
                (t(2, 0, 0), QueryStrategy::Exact(t(2, 0, 0))),
            ]
        );
    }

    #[test]
    fn the_plan_has_one_entry_per_requested_instant_for_every_method() {
        let available = [t(1, 0, 0), t(2, 0, 0)];
        // before the data, on a step, between steps, after the data
        let requested = [t(0, 0, 0), t(1, 0, 0), t(1, 15, 0), t(5, 0, 0)];
        for method in [
            TemporalInterpolationMethod::None,
            TemporalInterpolationMethod::Nearest,
            TemporalInterpolationMethod::Linear,
        ] {
            let plan = plan_time_queries(&requested, &available, method);
            let axis: Vec<_> = plan.iter().map(|(target, _)| *target).collect();
            assert_eq!(axis, requested, "{method:?}");
        }
        let linear = plan_time_queries(&requested, &available, TemporalInterpolationMethod::Linear);
        assert_eq!(linear[0].1, QueryStrategy::Nearest(t(1, 0, 0)));
        assert_eq!(
            linear[2].1,
            QueryStrategy::Interpolate(t(1, 0, 0), t(2, 0, 0), 0.25)
        );
        // nothing to interpolate from: nulls, still one per instant
        let empty = plan_time_queries(&requested, &[], TemporalInterpolationMethod::Linear);
        assert!(empty.iter().all(|(_, s)| *s == QueryStrategy::Unavailable));
        assert_eq!(empty.len(), requested.len());
    }

    // ---- WX-065 ----

    #[test]
    fn only_one_of_points_instants_levels_may_be_several() {
        let ok = |p, t, z| unsupported_position_combination(p, t, z).is_none();
        assert!(ok(false, false, false)); // Point
        assert!(ok(false, true, false)); // PointSeries
        assert!(ok(false, false, true)); // VerticalProfile
        assert!(ok(true, false, false)); // MULTIPOINT at one instant and level
        assert!(!ok(true, true, false));
        assert!(!ok(true, false, true));
        assert!(!ok(true, true, true));
        assert!(!ok(false, true, true));
    }

    // ---- WX-082 ----

    #[test]
    fn interpolation_nearest_with_no_instants_is_nulls_not_a_panic() {
        let requested = [t(0, 0, 0), t(1, 0, 0)];
        let plan = plan_time_queries(&requested, &[], TemporalInterpolationMethod::Nearest);
        assert_eq!(
            plan,
            vec![
                (t(0, 0, 0), QueryStrategy::Unavailable),
                (t(1, 0, 0), QueryStrategy::Unavailable),
            ]
        );
        // with instants, outside the range on either side: the end instant
        let available = [t(3, 0, 0), t(4, 0, 0)];
        let plan = plan_time_queries(
            &[t(1, 0, 0), t(9, 0, 0), t(3, 20, 0)],
            &available,
            TemporalInterpolationMethod::Nearest,
        );
        assert_eq!(plan[0].1, QueryStrategy::Nearest(t(3, 0, 0)));
        assert_eq!(plan[1].1, QueryStrategy::Nearest(t(4, 0, 0)));
        assert_eq!(plan[2].1, QueryStrategy::Nearest(t(3, 0, 0)));
    }

    // ---- WX-078 / WX-084: one run answers ----

    #[test]
    fn a_single_run_plan_is_null_outside_the_run_and_interpolates_inside_it() {
        // the run holds 03:00..06:00 hourly; the request runs from 01:00 to 07:00
        let run_times = [t(3, 0, 0), t(4, 0, 0), t(5, 0, 0), t(6, 0, 0)];
        let targets = [
            t(1, 0, 0),
            t(2, 30, 0),
            t(3, 0, 0),
            t(4, 30, 0),
            t(6, 0, 0),
            t(7, 0, 0),
        ];
        for method in [
            TemporalInterpolationMethod::Linear,
            TemporalInterpolationMethod::Nearest,
        ] {
            let plan = plan_time_queries_in_run(&targets, &run_times, method);
            assert_eq!(plan.len(), targets.len());
            // before the run's reference time: null, not its first value repeated
            assert_eq!(plan[0].1, QueryStrategy::Unavailable, "{method:?}");
            assert_eq!(plan[1].1, QueryStrategy::Unavailable, "{method:?}");
            assert_eq!(plan[2].1, QueryStrategy::Exact(t(3, 0, 0)));
            assert_ne!(plan[3].1, QueryStrategy::Unavailable);
            assert_eq!(plan[4].1, QueryStrategy::Exact(t(6, 0, 0)));
            // beyond its last hour: null
            assert_eq!(plan[5].1, QueryStrategy::Unavailable, "{method:?}");
        }
        let linear =
            plan_time_queries_in_run(&targets, &run_times, TemporalInterpolationMethod::Linear);
        assert_eq!(
            linear[3].1,
            QueryStrategy::Interpolate(t(4, 0, 0), t(5, 0, 0), 0.5)
        );
        // a run with no times at all answers nothing
        let empty = plan_time_queries_in_run(&targets, &[], TemporalInterpolationMethod::Linear);
        assert!(empty.iter().all(|(_, s)| *s == QueryStrategy::Unavailable));
    }

    #[test]
    fn a_listed_point_is_kept_only_if_it_is_the_runs_own_at_that_instant() {
        let run = t(0, 0, 0);
        let point = |reference: DateTime<Utc>, hour: Option<u32>| grid_processor::PointValue {
            value: Some(1.0),
            units: "K".to_string(),
            model: "hrrr".to_string(),
            parameter: "TMP".to_string(),
            level: "2 m above ground".to_string(),
            time: reference,
            forecast_hour: hour,
        };
        // the run's own dataset at that instant: keep
        assert!(!needs_run_reread(Ok(&point(run, Some(3))), run, t(3, 0, 0)));
        // a newer run answered the instant: read it from the run asked for
        assert!(needs_run_reread(
            Ok(&point(t(2, 0, 0), Some(1))),
            run,
            t(3, 0, 0)
        ));
        // the run's dataset of a neighbouring hour (the listing takes the nearest): read again
        assert!(needs_run_reread(Ok(&point(run, Some(2))), run, t(3, 0, 0)));
        // nothing listed
        let err = grid_processor::GridProcessorError::NotFound("none".to_string());
        assert!(needs_run_reread(Err(&err), run, t(3, 0, 0)));
    }
}
