//! Observation query handlers for point observation data (METAR, TAF, etc.).
//!
//! These handlers query PostgreSQL directly for station-based observations,
//! rather than gridded data from MinIO/Zarr.
//!
//! Supported EDR endpoints:
//! - GET /collections/{id}/locations - List all stations
//! - GET /collections/{id}/locations/{locationId} - Get observations at station
//! - GET /collections/{id}/radius - Get observations within radius
//! - GET /collections/{id}/area - Get observations within bounding box
//!
//! For TAF (PointForecast) collections, responses include forecast periods
//! with change indicators (FM, BECMG, TEMPO).

use axum::{
    extract::{Extension, Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Duration, Utc};
use edr_protocol::{
    locations::{LocationGeometry, LocationProperties},
    responses::ExceptionResponse,
    types::Link,
    LocationFeature, LocationFeatureCollection,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use storage::observations::{Location, Observation, ObservationQuery, TafForecastWithPeriods};

use crate::cache_policy::{RequestedTime, TimeSelection};
use crate::state::AppState;

/// Query parameters for observation locations list.
#[derive(Debug, Deserialize, Default)]
pub struct ObsLocationsListParams {
    /// Output format.
    pub f: Option<String>,
    /// Page size (default [`DEFAULT_STATION_PAGE`], at most [`MAX_STATION_PAGE`]).
    pub limit: Option<i64>,
    /// Index of the first station of the page in the (id-ordered) matched list.
    pub offset: Option<i64>,
    /// Only stations inside `west,south,east,north` (lon/lat degrees; west > east crosses the
    /// antimeridian).
    pub bbox: Option<String>,
    /// Filter by observation source
    pub source: Option<String>,
}

/// Stations per page of a station list when `limit` is not given.
pub const DEFAULT_STATION_PAGE: usize = 1000;
/// The largest page a client may ask for; a larger `limit` is served as this.
pub const MAX_STATION_PAGE: usize = 10_000;

/// One page of a station list.
#[derive(Debug, PartialEq)]
pub struct StationPage<T> {
    /// The stations of this page
    pub items: Vec<T>,
    /// Stations matching the filter, over all pages
    pub number_matched: usize,
    /// The page size applied
    pub limit: usize,
    /// Index of the first item in the matched list
    pub offset: usize,
    /// `offset` of the next page, when there is one
    pub next_offset: Option<usize>,
    /// `offset` of the previous page, when there is one
    pub prev_offset: Option<usize>,
}

/// The `bbox`, `limit` and `offset` of a station-list request, validated.
///
/// `limit` must be at least 1 (larger than [`MAX_STATION_PAGE`] is served as that, as OGC API
/// Features allows); `offset` must not be negative.
pub fn station_list_window(
    bbox: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<(Option<edr_protocol::queries::BboxQuery>, usize, usize), String> {
    let bbox = match bbox.map(str::trim).filter(|b| !b.is_empty()) {
        Some(text) => Some(
            edr_protocol::queries::BboxQuery::parse(text)
                .map_err(|e| format!("Invalid bbox '{text}': {e}"))?,
        ),
        None => None,
    };
    let limit = match limit {
        None => DEFAULT_STATION_PAGE,
        Some(n) if n < 1 => return Err(format!("Invalid limit {n}: must be at least 1")),
        Some(n) => (n as u64).min(MAX_STATION_PAGE as u64) as usize,
    };
    let offset = match offset {
        None => 0,
        Some(n) if n < 0 => return Err(format!("Invalid offset {n}: must not be negative")),
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
    };
    Ok((bbox, limit, offset))
}

/// Whether a station at (`lon`, `lat`) is inside `bbox`, edges included. `west > east` is a box
/// across the antimeridian.
pub fn bbox_contains(bbox: &edr_protocol::queries::BboxQuery, lon: f64, lat: f64) -> bool {
    if !(bbox.south..=bbox.north).contains(&lat) {
        return false;
    }
    if bbox.west <= bbox.east {
        (bbox.west..=bbox.east).contains(&lon)
    } else {
        lon >= bbox.west || lon <= bbox.east
    }
}

/// The page `offset..offset + limit` of the stations inside `bbox`, in the order given (the
/// catalog returns them ordered by id, so pages are stable). Nothing is silently cut off:
/// `number_matched` counts every match and `next_offset` says where the rest starts.
pub fn page_of_stations<T>(
    stations: Vec<T>,
    lon_lat: impl Fn(&T) -> (f64, f64),
    bbox: Option<&edr_protocol::queries::BboxQuery>,
    limit: usize,
    offset: usize,
) -> StationPage<T> {
    let matched: Vec<T> = stations
        .into_iter()
        .filter(|station| {
            bbox.is_none_or(|bbox| {
                let (lon, lat) = lon_lat(station);
                bbox_contains(bbox, lon, lat)
            })
        })
        .collect();
    let number_matched = matched.len();
    let end = offset.saturating_add(limit).min(number_matched);
    let items: Vec<T> = matched.into_iter().skip(offset).take(limit).collect();
    StationPage {
        items,
        number_matched,
        limit,
        offset,
        next_offset: (end < number_matched).then_some(end),
        prev_offset: (offset > 0).then(|| offset.saturating_sub(limit)),
    }
}

/// `self`, `next` and `prev` links of a station-list page (OGC API - Features paging: a client
/// follows `next` until there is none).
pub fn station_page_links<T>(
    base_url: &str,
    collection_id: &str,
    params: &ObsLocationsListParams,
    page: &StationPage<T>,
) -> Vec<Link> {
    let href = |offset: usize| {
        let mut url = format!(
            "{}/collections/{}/locations?limit={}&offset={}",
            base_url, collection_id, page.limit, offset
        );
        if let Some(bbox) = params
            .bbox
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            url.push_str("&bbox=");
            url.push_str(&bbox.replace(' ', ""));
        }
        for (key, value) in [("source", &params.source), ("f", &params.f)] {
            if let Some(value) = value {
                if value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.+/".contains(c))
                {
                    url.push_str(&format!("&{key}={value}"));
                }
            }
        }
        url
    };
    let mut links = vec![Link::new(href(page.offset), "self").with_type("application/geo+json")];
    if let Some(next) = page.next_offset {
        links.push(Link::new(href(next), "next").with_type("application/geo+json"));
    }
    if let Some(prev) = page.prev_offset {
        links.push(Link::new(href(prev), "prev").with_type("application/geo+json"));
    }
    links
}

/// Query parameters for observation location data query.
#[derive(Debug, Deserialize)]
pub struct ObsLocationQueryParams {
    /// Datetime instant or interval.
    pub datetime: Option<String>,
    /// Parameter name(s) to retrieve.
    #[serde(rename = "parameter-name")]
    pub parameter_name: Option<String>,
    /// Output format.
    pub f: Option<String>,
    /// Maximum number of observations to return.
    pub limit: Option<i64>,
}

/// Query parameters for radius query.
#[derive(Debug, Deserialize)]
pub struct ObsRadiusQueryParams {
    /// Center point as "POINT(lon lat)" WKT.
    pub coords: String,
    /// Search radius (with units, e.g., "100km" or "50mi").
    pub within: Option<String>,
    /// Unit of a bare `within` number: km (default), mi, m, nm.
    #[serde(rename = "within-units")]
    pub within_units: Option<String>,
    /// Datetime instant or interval.
    pub datetime: Option<String>,
    /// Parameter name(s) to retrieve.
    #[serde(rename = "parameter-name")]
    pub parameter_name: Option<String>,
    /// Output format.
    pub f: Option<String>,
    /// Maximum number of results.
    pub limit: Option<i64>,
}

/// Query parameters for area query.
#[derive(Debug, Deserialize)]
pub struct ObsAreaQueryParams {
    /// Bounding box or polygon as WKT.
    pub coords: String,
    /// Datetime instant or interval.
    pub datetime: Option<String>,
    /// Parameter name(s) to retrieve.
    #[serde(rename = "parameter-name")]
    pub parameter_name: Option<String>,
    /// Output format.
    pub f: Option<String>,
    /// Maximum number of results.
    pub limit: Option<i64>,
}

/// GeoJSON response for observation data.
#[derive(Debug, Serialize)]
pub struct ObservationFeatureCollection {
    #[serde(rename = "type")]
    pub collection_type: String,
    pub features: Vec<ObservationFeature>,
    #[serde(rename = "numberReturned")]
    pub number_returned: usize,
    #[serde(rename = "timeStamp")]
    pub timestamp: String,
}

/// Single observation as a GeoJSON Feature.
#[derive(Debug, Serialize)]
pub struct ObservationFeature {
    #[serde(rename = "type")]
    pub feature_type: String,
    pub id: String,
    pub geometry: LocationGeometry,
    pub properties: ObservationProperties,
}

/// Properties of an observation feature.
#[derive(Debug, Serialize)]
pub struct ObservationProperties {
    pub location_id: String,
    pub name: Option<String>,
    pub obs_time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_k: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dewpoint_k: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_direction_deg: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_speed_ms: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_gust_ms: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility_m: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub altimeter_pa: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sea_level_pressure_pa: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wave_height_m: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dominant_wave_period_s: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_wave_period_s: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_wave_direction_deg: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub water_temp_k: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tide_m: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub water_column_height_m: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flight_category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
}

// =============================================================================
// TAF (Terminal Aerodrome Forecast) Response Types
// =============================================================================

/// GeoJSON response for TAF forecast data.
#[derive(Debug, Serialize)]
pub struct TafFeatureCollection {
    #[serde(rename = "type")]
    pub collection_type: String,
    pub features: Vec<TafFeature>,
    #[serde(rename = "numberReturned")]
    pub number_returned: usize,
    #[serde(rename = "timeStamp")]
    pub timestamp: String,
}

/// Single TAF as a GeoJSON Feature.
#[derive(Debug, Serialize)]
pub struct TafFeature {
    #[serde(rename = "type")]
    pub feature_type: String,
    pub id: String,
    pub geometry: LocationGeometry,
    pub properties: TafProperties,
}

/// Properties of a TAF feature.
#[derive(Debug, Serialize)]
pub struct TafProperties {
    pub location_id: String,
    pub name: Option<String>,
    pub issue_time: String,
    pub valid_from: String,
    pub valid_to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_taf: Option<String>,
    pub periods: Vec<TafPeriodProperties>,
}

/// A single TAF forecast period.
#[derive(Debug, Serialize)]
pub struct TafPeriodProperties {
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probability: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_direction_deg: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_speed_ms: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_gust_ms: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility_m: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wx_string: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_layers: Option<serde_json::Value>,
}

/// GET /edr/collections/:collection_id/locations (for point data collections)
///
/// Returns stations that have recent observations (METAR) or forecasts (TAF).
pub async fn obs_locations_list_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<ObsLocationsListParams>,
    _headers: HeaderMap,
) -> Response {
    let config = state.edr_config.read().await;

    // Find the collection and verify it's a point data type
    let Some((model_config, _collection_def)) = config.find_collection(&collection_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!("Collection not found: {}", collection_id)),
        );
    };

    if !model_config.data_type.is_point_data() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Collection {} is not a point data collection",
                collection_id
            )),
        );
    }

    let (bbox, limit, offset) =
        match station_list_window(params.bbox.as_deref(), params.limit, params.offset) {
            Ok(window) => window,
            Err(message) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ExceptionResponse::bad_request(message),
                )
            }
        };

    // Get locations based on data type
    let locations = if model_config.data_type.is_point_forecast() {
        // TAF: Get locations with TAF forecasts
        match state.observation_catalog.get_locations_with_tafs().await {
            Ok(locs) => locs,
            Err(e) => {
                tracing::error!("Failed to get TAF locations: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to query locations"),
                );
            }
        }
    } else {
        // Point observations: Get locations with recent observations
        let source = model_config
            .observation_source
            .clone()
            .or(params.source.clone())
            .unwrap_or_else(|| "metar".to_string());

        let recency_hours = model_config.locations_recency_hours.unwrap_or(2) as i64;
        let since = Some(Utc::now() - Duration::hours(recency_hours));
        match state
            .observation_catalog
            .get_locations_with_observations(&source, since)
            .await
        {
            Ok(locs) => locs,
            Err(e) => {
                tracing::error!("Failed to get observation locations: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to query locations"),
                );
            }
        }
    };

    // The page asked for: stations inside `bbox`, `limit` of them from `offset`. (The list used
    // to be cut at 1000 stations in id order with nothing saying so: WX-085.)
    let page = page_of_stations(
        locations,
        |loc| (loc.lon, loc.lat),
        bbox.as_ref(),
        limit,
        offset,
    );
    let links = station_page_links(&state.base_url, &collection_id, &params, &page);

    // Convert to GeoJSON FeatureCollection
    let features: Vec<LocationFeature> = page
        .items
        .iter()
        .map(|loc| location_to_feature(loc, &state.base_url, &collection_id))
        .collect();

    let fc = LocationFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        features,
        number_returned: Some(page.items.len()),
        number_matched: Some(page.number_matched),
        links: Some(links),
    };

    let json = match serde_json::to_string_pretty(&fc) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("Failed to serialize locations: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to serialize response"),
            );
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/geo+json")
        .header(header::CACHE_CONTROL, "max-age=60")
        .body(json.into())
        .unwrap()
}

/// GET /edr/collections/:collection_id/locations/:location_id (for point data collections)
///
/// Returns observations (METAR) or forecasts (TAF) at a specific station.
pub async fn obs_location_query_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((collection_id, location_id)): Path<(String, String)>,
    Query(params): Query<ObsLocationQueryParams>,
    _headers: HeaderMap,
) -> Response {
    let config = state.edr_config.read().await;

    // Find the collection
    let Some((model_config, _collection_def)) = config.find_collection(&collection_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!("Collection not found: {}", collection_id)),
        );
    };

    if !model_config.data_type.is_point_data() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Collection {} is not a point data collection",
                collection_id
            )),
        );
    }

    // Get the location
    let location = match state.observation_catalog.get_location(&location_id).await {
        Ok(Some(loc)) => loc,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                ExceptionResponse::not_found(format!("Location not found: {}", location_id)),
            );
        }
        Err(e) => {
            tracing::error!("Failed to get location: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to query location"),
            );
        }
    };

    // Handle TAF vs METAR
    if model_config.data_type.is_point_forecast() {
        // TAF: Get latest TAF for this location
        let taf = match state.observation_catalog.get_latest_taf(&location_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    ExceptionResponse::not_found(format!(
                        "No TAF found for location: {}",
                        location_id
                    )),
                );
            }
            Err(e) => {
                tracing::error!("Failed to get TAF: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to query TAF"),
                );
            }
        };

        // Check for text/plain format request (raw TAF text)
        let wants_text = params
            .f
            .as_ref()
            .map(|f| f == "text" || f == "text/plain")
            .unwrap_or(false);

        if wants_text {
            // Return raw TAF text
            let raw_text = taf
                .forecast
                .raw_taf
                .clone()
                .unwrap_or_else(|| format!("TAF {} (no raw text available)", location_id));

            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .header(header::CACHE_CONTROL, taf_cache_control())
                .body(raw_text.into())
                .unwrap();
        }

        // Convert to GeoJSON (default format)
        let fc = taf_to_geojson(&location, &taf);

        let json = match serde_json::to_string_pretty(&fc) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize TAF: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to serialize response"),
                );
            }
        };

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/geo+json")
            .header(header::CACHE_CONTROL, taf_cache_control())
            .body(json.into())
            .unwrap();
    }

    // Point observations: Get observations at location
    let recency_hours = model_config.locations_recency_hours.unwrap_or(2) as i64;
    let (start_time, end_time) = parse_datetime_range(&params.datetime, recency_hours);

    let query = ObservationQuery {
        location_id: Some(location_id.clone()),
        source: model_config.observation_source.clone(),
        sources: None,
        start_time,
        end_time,
        limit: params.limit.or(Some(100)),
    };

    let observations = match state.observation_catalog.get_observations(&query).await {
        Ok(obs) => obs,
        Err(e) => {
            tracing::error!("Failed to get observations: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to query observations"),
            );
        }
    };

    // Convert to GeoJSON
    let fc = observations_to_geojson(&location, &observations);

    let json = match serde_json::to_string_pretty(&fc) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("Failed to serialize observations: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to serialize response"),
            );
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/geo+json")
        .header(
            header::CACHE_CONTROL,
            RequestedTime::new(params.datetime.as_deref(), None, None).cache_control(60),
        )
        .body(json.into())
        .unwrap()
}

/// GET /edr/collections/:collection_id/radius (for point data collections)
///
/// Returns observations (METAR) or forecasts (TAF) within a radius of a point.
pub async fn obs_radius_query_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<ObsRadiusQueryParams>,
    _headers: HeaderMap,
) -> Response {
    let config = state.edr_config.read().await;

    // Find the collection
    let Some((model_config, _collection_def)) = config.find_collection(&collection_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!("Collection not found: {}", collection_id)),
        );
    };

    if !model_config.data_type.is_point_data() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Collection {} is not a point data collection",
                collection_id
            )),
        );
    }

    // Parse coordinates (POINT(lon lat))
    let (lon, lat) = match parse_point_wkt(&params.coords) {
        Ok(coords) => coords,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(e));
        }
    };

    // Parse radius (default 100km)
    let radius_m = match parse_radius(&params.within, params.within_units.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(e));
        }
    };

    // Handle TAF vs METAR
    if model_config.data_type.is_point_forecast() {
        // TAF: Get latest TAFs in radius
        let tafs = match state
            .observation_catalog
            .get_latest_tafs_in_radius(lon, lat, radius_m, params.limit.or(Some(100)))
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("Failed to get TAFs in radius: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to query TAFs"),
                );
            }
        };

        let fc = tafs_to_geojson(&tafs);

        let json = match serde_json::to_string_pretty(&fc) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize TAFs: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to serialize response"),
                );
            }
        };

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/geo+json")
            .header(header::CACHE_CONTROL, taf_cache_control())
            .body(json.into())
            .unwrap();
    }

    // Point observations: Get observations in radius
    let recency_hours = model_config.locations_recency_hours.unwrap_or(2) as i64;
    let (start_time, end_time) = parse_datetime_range(&params.datetime, recency_hours);

    let observations = match state
        .observation_catalog
        .get_observations_in_radius(
            lon,
            lat,
            radius_m,
            model_config.observation_source.as_deref(),
            start_time,
            end_time,
            params.limit.or(Some(100)),
        )
        .await
    {
        Ok(obs) => obs,
        Err(e) => {
            tracing::error!("Failed to get observations in radius: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to query observations"),
            );
        }
    };

    let fc = radius_observations_to_geojson(&observations, lon, lat, radius_m);

    let json = match serde_json::to_string_pretty(&fc) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("Failed to serialize observations: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to serialize response"),
            );
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/geo+json")
        .header(
            header::CACHE_CONTROL,
            RequestedTime::new(params.datetime.as_deref(), None, None).cache_control(60),
        )
        .body(json.into())
        .unwrap()
}

/// GET /edr/collections/:collection_id/area (for point data collections)
///
/// Returns observations (METAR) or forecasts (TAF) within a bounding box.
pub async fn obs_area_query_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(collection_id): Path<String>,
    Query(params): Query<ObsAreaQueryParams>,
    _headers: HeaderMap,
) -> Response {
    let config = state.edr_config.read().await;

    // Find the collection
    let Some((model_config, _collection_def)) = config.find_collection(&collection_id) else {
        return error_response(
            StatusCode::NOT_FOUND,
            ExceptionResponse::not_found(format!("Collection not found: {}", collection_id)),
        );
    };

    if !model_config.data_type.is_point_data() {
        return error_response(
            StatusCode::BAD_REQUEST,
            ExceptionResponse::bad_request(format!(
                "Collection {} is not a point data collection",
                collection_id
            )),
        );
    }

    // Parse bbox from coords (BBOX format or POLYGON WKT)
    let bbox = match parse_bbox(&params.coords) {
        Ok(b) => b,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, ExceptionResponse::bad_request(e));
        }
    };

    // Handle TAF vs METAR
    if model_config.data_type.is_point_forecast() {
        // TAF: Get latest TAFs in bbox
        let tafs = match state
            .observation_catalog
            .get_latest_tafs_in_bbox(bbox.0, bbox.1, bbox.2, bbox.3, params.limit.or(Some(100)))
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("Failed to get TAFs in bbox: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to query TAFs"),
                );
            }
        };

        let fc = tafs_to_geojson(&tafs);

        let json = match serde_json::to_string_pretty(&fc) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize TAFs: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ExceptionResponse::internal_error("Failed to serialize response"),
                );
            }
        };

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/geo+json")
            .header(header::CACHE_CONTROL, taf_cache_control())
            .body(json.into())
            .unwrap();
    }

    // Point observations: Get observations in bbox
    let recency_hours = model_config.locations_recency_hours.unwrap_or(2) as i64;
    let (start_time, end_time) = parse_datetime_range(&params.datetime, recency_hours);

    // Get locations in bbox
    let locations = match state
        .observation_catalog
        .get_locations_in_bbox(bbox.0, bbox.1, bbox.2, bbox.3)
        .await
    {
        Ok(locs) => locs,
        Err(e) => {
            tracing::error!("Failed to get locations in bbox: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to query locations"),
            );
        }
    };

    // Apply limit
    let limit = params.limit.unwrap_or(1000) as usize;
    let locations: Vec<_> = locations.into_iter().take(limit).collect();

    // Get latest observation for each location
    let mut features = Vec::new();
    for loc in &locations {
        let query = ObservationQuery {
            location_id: Some(loc.id.clone()),
            source: model_config.observation_source.clone(),
            sources: None,
            start_time,
            end_time,
            limit: Some(1),
        };

        if let Ok(obs) = state.observation_catalog.get_observations(&query).await {
            if let Some(ob) = obs.first() {
                features.push(observation_to_feature(loc, ob));
            }
        }
    }

    let fc = ObservationFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        number_returned: features.len(),
        features,
        timestamp: Utc::now().to_rfc3339(),
    };

    let json = match serde_json::to_string_pretty(&fc) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("Failed to serialize observations: {}", e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ExceptionResponse::internal_error("Failed to serialize response"),
            );
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/geo+json")
        .header(
            header::CACHE_CONTROL,
            RequestedTime::new(params.datetime.as_deref(), None, None).cache_control(60),
        )
        .body(json.into())
        .unwrap()
}

// ============================================================================
// Helper Functions
// ============================================================================

/// `Cache-Control` for TAF responses. A TAF query returns the newest issued TAF
/// and has no time selector, so it is always "latest": a new or amended TAF must
/// not be hidden behind a 5-minute CDN copy. See `cache_policy`.
fn taf_cache_control() -> String {
    TimeSelection::Latest.cache_control(300)
}

fn error_response(status: StatusCode, exc: ExceptionResponse) -> Response {
    let json = serde_json::to_string(&exc).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(json.into())
        .unwrap()
}

fn location_to_feature(loc: &Location, base_url: &str, collection_id: &str) -> LocationFeature {
    let uri_id = format!(
        "{}/collections/{}/locations/{}",
        base_url, collection_id, loc.id
    );

    let mut extra = HashMap::new();
    if let Some(ref lt) = loc.location_type {
        extra.insert("type".to_string(), serde_json::Value::String(lt.clone()));
    }
    if let Some(ref country) = loc.country {
        extra.insert(
            "country".to_string(),
            serde_json::Value::String(country.clone()),
        );
    }
    if let Some(elev) = loc.elevation_m {
        extra.insert(
            "elevation_m".to_string(),
            serde_json::Value::Number(serde_json::Number::from_f64(elev as f64).unwrap()),
        );
    }

    LocationFeature {
        feature_type: "Feature".to_string(),
        id: uri_id,
        geometry: LocationGeometry {
            geometry_type: "Point".to_string(),
            coordinates: vec![loc.lon, loc.lat],
        },
        properties: LocationProperties {
            name: loc.name.clone(),
            description: loc.description.clone(),
            datetime: None,
            extra,
        },
    }
}

fn observation_to_feature(loc: &Location, obs: &Observation) -> ObservationFeature {
    ObservationFeature {
        feature_type: "Feature".to_string(),
        id: format!("{}:{}", obs.location_id, obs.obs_time.to_rfc3339()),
        geometry: LocationGeometry {
            geometry_type: "Point".to_string(),
            coordinates: vec![loc.lon, loc.lat],
        },
        properties: ObservationProperties {
            location_id: obs.location_id.clone(),
            name: Some(loc.name.clone()),
            obs_time: obs.obs_time.to_rfc3339(),
            temperature_k: obs.temperature_k,
            dewpoint_k: obs.dewpoint_k,
            wind_direction_deg: obs.wind_direction_deg,
            wind_speed_ms: obs.wind_speed_ms,
            wind_gust_ms: obs.wind_gust_ms,
            visibility_m: obs.visibility_m,
            altimeter_pa: obs.altimeter_pa,
            sea_level_pressure_pa: obs.sea_level_pressure_pa,
            wave_height_m: obs.wave_height_m,
            dominant_wave_period_s: obs.dominant_wave_period_s,
            average_wave_period_s: obs.average_wave_period_s,
            mean_wave_direction_deg: obs.mean_wave_direction_deg,
            water_temp_k: obs.water_temp_k,
            tide_m: obs.tide_m,
            water_column_height_m: obs.water_column_height_m,
            flight_category: obs.flight_category.clone(),
            raw_text: obs.raw_text.clone(),
        },
    }
}

fn observations_to_geojson(
    loc: &Location,
    observations: &[Observation],
) -> ObservationFeatureCollection {
    let features: Vec<ObservationFeature> = observations
        .iter()
        .map(|obs| observation_to_feature(loc, obs))
        .collect();

    ObservationFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        number_returned: features.len(),
        features,
        timestamp: Utc::now().to_rfc3339(),
    }
}

fn radius_observations_to_geojson(
    observations: &[(Location, Observation)],
    _center_lon: f64,
    _center_lat: f64,
    _radius_m: f64,
) -> ObservationFeatureCollection {
    let features: Vec<ObservationFeature> = observations
        .iter()
        .map(|(loc, obs)| observation_to_feature(loc, obs))
        .collect();

    ObservationFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        number_returned: features.len(),
        features,
        timestamp: Utc::now().to_rfc3339(),
    }
}

// =============================================================================
// TAF Helper Functions
// =============================================================================

/// Convert a TAF forecast to a GeoJSON Feature.
fn taf_to_feature(loc: &Location, taf: &TafForecastWithPeriods) -> TafFeature {
    let periods: Vec<TafPeriodProperties> = taf
        .periods
        .iter()
        .map(|p| TafPeriodProperties {
            from: p.period_from.to_rfc3339(),
            to: p.period_to.to_rfc3339(),
            change_type: p.change_indicator.clone(),
            probability: p.probability,
            wind_direction_deg: p.wind_direction_deg,
            wind_speed_ms: p.wind_speed_ms,
            wind_gust_ms: p.wind_gust_ms,
            visibility_m: p.visibility_m,
            wx_string: p.wx_string.clone(),
            cloud_layers: p.cloud_layers.clone(),
        })
        .collect();

    TafFeature {
        feature_type: "Feature".to_string(),
        id: format!(
            "{}:{}",
            taf.forecast.location_id,
            taf.forecast.issue_time.to_rfc3339()
        ),
        geometry: LocationGeometry {
            geometry_type: "Point".to_string(),
            coordinates: vec![loc.lon, loc.lat],
        },
        properties: TafProperties {
            location_id: taf.forecast.location_id.clone(),
            name: Some(loc.name.clone()),
            issue_time: taf.forecast.issue_time.to_rfc3339(),
            valid_from: taf.forecast.valid_from.to_rfc3339(),
            valid_to: taf.forecast.valid_to.to_rfc3339(),
            raw_taf: taf.forecast.raw_taf.clone(),
            periods,
        },
    }
}

/// Convert a single TAF to a GeoJSON FeatureCollection.
fn taf_to_geojson(loc: &Location, taf: &TafForecastWithPeriods) -> TafFeatureCollection {
    let feature = taf_to_feature(loc, taf);

    TafFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        number_returned: 1,
        features: vec![feature],
        timestamp: Utc::now().to_rfc3339(),
    }
}

/// Convert multiple TAFs to a GeoJSON FeatureCollection.
fn tafs_to_geojson(tafs: &[(Location, TafForecastWithPeriods)]) -> TafFeatureCollection {
    let features: Vec<TafFeature> = tafs
        .iter()
        .map(|(loc, taf)| taf_to_feature(loc, taf))
        .collect();

    TafFeatureCollection {
        collection_type: "FeatureCollection".to_string(),
        number_returned: features.len(),
        features,
        timestamp: Utc::now().to_rfc3339(),
    }
}

/// Parse a POINT(lon lat) WKT string.
fn parse_point_wkt(coords: &str) -> Result<(f64, f64), String> {
    let coords = coords.trim();

    // Handle "POINT(lon lat)" format
    if coords.to_uppercase().starts_with("POINT") {
        let inner = coords
            .trim_start_matches(|c: char| !c.is_ascii_digit() && c != '-' && c != '.')
            .trim_end_matches(')');

        let parts: Vec<&str> = inner.split_whitespace().collect();
        if parts.len() >= 2 {
            let lon: f64 = parts[0]
                .parse()
                .map_err(|_| "Invalid longitude".to_string())?;
            let lat: f64 = parts[1]
                .parse()
                .map_err(|_| "Invalid latitude".to_string())?;
            return Ok((lon, lat));
        }
    }

    // Handle "lon,lat" format
    let parts: Vec<&str> = coords.split(',').collect();
    if parts.len() >= 2 {
        let lon: f64 = parts[0]
            .trim()
            .parse()
            .map_err(|_| "Invalid longitude".to_string())?;
        let lat: f64 = parts[1]
            .trim()
            .parse()
            .map_err(|_| "Invalid latitude".to_string())?;
        return Ok((lon, lat));
    }

    Err("Invalid coordinates format. Use POINT(lon lat) or lon,lat".to_string())
}

/// Parse a search radius into metres.
///
/// `within` is a number, optionally with its unit attached ("100km", "50mi", "5000m",
/// "30nm"); a bare number is in `within-units` (km, mi, m, nm), kilometres when that is absent.
/// `within-units` used to be dropped on the way here, so `within=5000&within-units=m` searched
/// 5000 km. An unknown unit is an error, not kilometres.
pub(crate) fn parse_radius(within: &Option<String>, units: Option<&str>) -> Result<f64, String> {
    let default_radius_m = 100_000.0; // 100 km default

    let Some(within) = within else {
        return Ok(default_radius_m);
    };

    let within = within.trim().to_lowercase();
    let units = units.map(|u| u.trim().to_lowercase());

    // a unit attached to the number wins; "km" and "nm" before "m"
    let (number, unit) = ["km", "nm", "mi", "m"]
        .iter()
        .find_map(|suffix| within.strip_suffix(suffix).map(|n| (n.trim(), *suffix)))
        .unwrap_or((within.as_str(), units.as_deref().unwrap_or("km")));

    let metres_per_unit = match unit {
        "km" => 1000.0,
        "mi" => 1609.34,
        "nm" => 1852.0,
        "m" => 1.0,
        other => {
            return Err(format!(
                "Unknown within-units '{}'. Use km, mi, m or nm",
                other
            ));
        }
    };
    let number: f64 = number
        .parse()
        .map_err(|_| "Invalid radius value".to_string())?;
    if !number.is_finite() || number <= 0.0 {
        return Err("The radius must be a positive number".to_string());
    }
    Ok(number * metres_per_unit)
}

/// Parse a bbox from coords parameter.
/// Supports: "minLon,minLat,maxLon,maxLat" or BBOX WKT.
fn parse_bbox(coords: &str) -> Result<(f64, f64, f64, f64), String> {
    let coords = coords.trim();

    // Handle comma-separated format
    let parts: Vec<&str> = coords.split(',').collect();
    if parts.len() >= 4 {
        let min_lon: f64 = parts[0]
            .trim()
            .parse()
            .map_err(|_| "Invalid min longitude".to_string())?;
        let min_lat: f64 = parts[1]
            .trim()
            .parse()
            .map_err(|_| "Invalid min latitude".to_string())?;
        let max_lon: f64 = parts[2]
            .trim()
            .parse()
            .map_err(|_| "Invalid max longitude".to_string())?;
        let max_lat: f64 = parts[3]
            .trim()
            .parse()
            .map_err(|_| "Invalid max latitude".to_string())?;
        return Ok((min_lon, min_lat, max_lon, max_lat));
    }

    Err("Invalid bbox format. Use minLon,minLat,maxLon,maxLat".to_string())
}

/// Parse datetime parameter into start/end times.
///
/// `default_recency_hours` controls the default lookback window when no datetime
/// is specified. Defaults to 2 hours (suitable for METAR). Set higher for sources
/// with longer data latency (e.g., 12 for DART, 6 for NDBC).
fn parse_datetime_range(
    datetime: &Option<String>,
    default_recency_hours: i64,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let Some(dt) = datetime else {
        let end = Utc::now();
        let start = end - Duration::hours(default_recency_hours);
        return (Some(start), Some(end));
    };

    // Handle interval (start/end)
    if dt.contains('/') {
        let parts: Vec<&str> = dt.split('/').collect();
        if parts.len() == 2 {
            let start = DateTime::parse_from_rfc3339(parts[0])
                .ok()
                .map(|t| t.with_timezone(&Utc));
            let end = if parts[1] == ".." {
                Some(Utc::now())
            } else {
                DateTime::parse_from_rfc3339(parts[1])
                    .ok()
                    .map(|t| t.with_timezone(&Utc))
            };
            return (start, end);
        }
    }

    // Handle single instant
    if let Ok(instant) = DateTime::parse_from_rfc3339(dt) {
        let instant = instant.with_timezone(&Utc);
        // Return observations within 1 hour of the instant
        return (
            Some(instant - Duration::minutes(30)),
            Some(instant + Duration::minutes(30)),
        );
    }

    // Fallback
    let end = Utc::now();
    let start = end - Duration::hours(default_recency_hours);
    (Some(start), Some(end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_point_wkt() {
        assert_eq!(parse_point_wkt("POINT(-73.7 40.6)").unwrap(), (-73.7, 40.6));
        assert_eq!(
            parse_point_wkt("POINT( -73.7 40.6 )").unwrap(),
            (-73.7, 40.6)
        );
        assert_eq!(parse_point_wkt("-73.7,40.6").unwrap(), (-73.7, 40.6));
    }

    #[test]
    fn test_parse_radius() {
        let r = |within: &str, units: Option<&str>| parse_radius(&Some(within.to_string()), units);
        assert_eq!(r("100km", None).unwrap(), 100_000.0);
        assert_eq!(r("50mi", None).unwrap(), 50.0 * 1609.34);
        assert_eq!(r("5000m", None).unwrap(), 5000.0);
        assert_eq!(r("100", None).unwrap(), 100_000.0);
        assert_eq!(parse_radius(&None, None).unwrap(), 100_000.0);
        assert_eq!(parse_radius(&None, Some("m")).unwrap(), 100_000.0);
    }

    // ---- WX-077 ----

    #[test]
    fn within_units_gives_the_unit_of_a_bare_number() {
        let r = |within: &str, units: Option<&str>| parse_radius(&Some(within.to_string()), units);
        // was 5000 km
        assert_eq!(r("5000", Some("m")).unwrap(), 5000.0);
        assert_eq!(r("50", Some("mi")).unwrap(), 50.0 * 1609.34);
        assert_eq!(r("30", Some("nm")).unwrap(), 30.0 * 1852.0);
        assert_eq!(r("30", Some(" KM ")).unwrap(), 30_000.0);
        assert_eq!(r("30nm", None).unwrap(), 30.0 * 1852.0);
        // a unit attached to the number wins over within-units
        assert_eq!(r("10km", Some("m")).unwrap(), 10_000.0);
        assert!(r("10", Some("furlongs"))
            .unwrap_err()
            .contains("within-units"));
        for bad in ["abc", "-5", "0", "nan", "inf"] {
            assert!(r(bad, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_parse_bbox() {
        let bbox = parse_bbox("-100,30,-90,40").unwrap();
        assert_eq!(bbox, (-100.0, 30.0, -90.0, 40.0));
    }

    // ---- WX-085: the station list honours bbox and is paged, never silently cut ----

    /// 2500 stations in id order, like the catalog returns them: (id, lon, lat).
    fn many_stations() -> Vec<(String, f64, f64)> {
        (0..2500)
            .map(|i| {
                (
                    format!("K{i:04}"),
                    -125.0 + (i % 50) as f64,
                    25.0 + (i / 50) as f64 * 0.5,
                )
            })
            .collect()
    }

    fn page(
        bbox: Option<&str>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> StationPage<(String, f64, f64)> {
        let (bbox, limit, offset) = station_list_window(bbox, limit, offset).unwrap();
        page_of_stations(
            many_stations(),
            |s| (s.1, s.2),
            bbox.as_ref(),
            limit,
            offset,
        )
    }

    #[test]
    fn the_default_page_says_there_is_more_instead_of_silently_stopping_at_1000() {
        let first = page(None, None, None);
        assert_eq!(first.items.len(), DEFAULT_STATION_PAGE);
        assert_eq!(first.number_matched, 2500);
        assert_eq!(first.next_offset, Some(1000));
        assert_eq!(first.prev_offset, None);
    }

    #[test]
    fn following_next_visits_every_station_exactly_once() {
        let mut seen = Vec::new();
        let mut offset = Some(0usize);
        let mut pages = 0;
        while let Some(at) = offset {
            let p = page(None, Some(700), Some(at as i64));
            seen.extend(p.items.iter().map(|s| s.0.clone()));
            offset = p.next_offset;
            pages += 1;
            assert!(pages < 10);
        }
        let all: Vec<String> = many_stations().into_iter().map(|s| s.0).collect();
        assert_eq!(seen, all);
        assert_eq!(pages, 4);
        // the last page links back
        assert_eq!(page(None, Some(700), Some(2100)).prev_offset, Some(1400));
        // an offset past the end is an empty page, not an error
        let past = page(None, Some(700), Some(9000));
        assert!(past.items.is_empty());
        assert_eq!(past.next_offset, None);
    }

    #[test]
    fn bbox_keeps_only_the_stations_inside_it() {
        let p = page(Some("-105.5,39,-104.5,40.2"), None, None);
        assert!(!p.items.is_empty());
        assert_eq!(p.items.len(), p.number_matched);
        assert!(p.next_offset.is_none());
        for (_, lon, lat) in &p.items {
            assert!((-105.5..=-104.5).contains(lon) && (39.0..=40.2).contains(lat));
        }
        let expected = many_stations()
            .into_iter()
            .filter(|s| (-105.5..=-104.5).contains(&s.1) && (39.0..=40.2).contains(&s.2))
            .count();
        assert_eq!(p.number_matched, expected);
        // the six-value form is accepted, its vertical bounds ignored
        assert_eq!(
            page(Some("-105.5,39,0,-104.5,40.2,9000"), None, None).number_matched,
            expected
        );
    }

    #[test]
    fn a_bbox_across_the_antimeridian_matches_both_sides() {
        let bbox = edr_protocol::queries::BboxQuery::parse("170,50,-170,60").unwrap();
        assert!(bbox_contains(&bbox, 179.0, 52.0)); // Shemya side
        assert!(bbox_contains(&bbox, -176.6, 51.9)); // Adak
        assert!(!bbox_contains(&bbox, -150.0, 55.0));
        assert!(!bbox_contains(&bbox, 0.0, 55.0));
        assert!(!bbox_contains(&bbox, 179.0, 61.0));
    }

    #[test]
    fn bad_paging_parameters_are_refused_and_a_huge_limit_is_capped() {
        assert!(station_list_window(None, Some(0), None).is_err());
        assert!(station_list_window(None, Some(-5), None).is_err());
        assert!(station_list_window(None, None, Some(-1)).is_err());
        assert!(station_list_window(Some("1,2,3"), None, None).is_err());
        assert!(station_list_window(Some("a,b,c,d"), None, None).is_err());
        assert!(station_list_window(Some("nan,0,1,1"), None, None).is_err());
        let (_, limit, _) = station_list_window(None, Some(i64::MAX), None).unwrap();
        assert_eq!(limit, MAX_STATION_PAGE);
        // an empty bbox parameter is no filter
        assert!(station_list_window(Some(" "), None, None)
            .unwrap()
            .0
            .is_none());
    }

    #[test]
    fn page_links_carry_the_filter_to_the_next_page() {
        let params = ObsLocationsListParams {
            bbox: Some("-130,20,-60,55".to_string()),
            limit: Some(1000),
            ..Default::default()
        };
        let p = page(params.bbox.as_deref(), params.limit, None);
        let links = station_page_links("https://x.test/edr", "metar", &params, &p);
        let rel = |r: &str| links.iter().find(|l| l.rel == r).map(|l| l.href.clone());
        assert_eq!(
            rel("next").unwrap(),
            "https://x.test/edr/collections/metar/locations?limit=1000&offset=1000&bbox=-130,20,-60,55"
        );
        assert!(rel("self").unwrap().contains("offset=0"));
        assert!(rel("prev").is_none());
        // the last page has no `next`
        let last = page(params.bbox.as_deref(), params.limit, Some(2000));
        let links = station_page_links("https://x.test/edr", "metar", &params, &last);
        assert!(links.iter().all(|l| l.rel != "next"));
        assert!(links
            .iter()
            .any(|l| l.rel == "prev" && l.href.contains("offset=1000")));
    }
}
