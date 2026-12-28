//! WMTS (Web Map Tile Service) request handlers.
//!
//! This module handles WMTS 1.0.0 protocol requests:
//! - GetCapabilities: Returns service metadata and available layers
//! - GetTile: Returns rendered tile images
//!
//! Supports multiple access patterns:
//! - KVP (Key-Value Pair): Standard query parameter format
//! - RESTful: URL path-based format
//! - XYZ: Simplified tile URL format for web mapping libraries

use axum::{
    extract::{Extension, Path, Query, RawQuery},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, error, info, instrument};

use wms_common::{cache_control::TimeSelection, tile::wgs84_tile_to_latlon_bounds, TileCoord};

use super::common::{
    convert_png_to_jpeg, convert_png_to_webp, get_valid_styles_from_file, layers_message,
    match_advertised_time, parse_iso8601_timestamp, parse_layer_names, resolve_capabilities_filter,
    wmts_exception, wmts_exception_with_locator, CapabilitiesDoc, DimensionParams,
    WmtsDimensionParams, OBSERVATION_TIME_TOLERANCE_SECS,
};
use crate::layer_config::LayerConfigRegistry;
use crate::model_config::ModelDimensionRegistry;
use crate::public_url::{fill_base_url, public_base_url, BASE_URL_PLACEHOLDER};
use crate::rendering::pool::{PoolError, RenderPool, SingleFlight};
use crate::state::AppState;
use crate::tile_version::{
    resolve_latest_version, tile_cache_keys, wind_barb_components, AvailabilityMemo,
    ResolvedTileDims, TileCacheKeys, TileCachePlan, TimeMatch,
};
use storage::ParameterAvailability;
use wms_protocol::xml_escape;

// ============================================================================
// WMTS Parameters (case-insensitive parsing per OGC spec)
// ============================================================================

/// WMTS KVP parameters parsed with case-insensitive key matching
/// per OGC Web Services Common 1.1.0 (OGC 06-121r3) Section 11.5.2
#[derive(Debug, Default)]
pub struct WmtsKvpParams {
    pub service: Option<String>,
    pub request: Option<String>,
    /// `VERSION` (GetTile).
    pub version: Option<String>,
    /// `AcceptVersions` (GetCapabilities, OWS Common 1.1 7.3.2).
    pub accept_versions: Option<String>,
    pub layer: Option<String>,
    /// Not a WMTS KVP parameter: accepted on GetCapabilities only, as the
    /// plural spelling of the vendor `layer` filter (same as WMS `layers`).
    pub layers: Option<String>,
    pub style: Option<String>,
    pub tile_matrix_set: Option<String>,
    pub tile_matrix: Option<String>,
    pub tile_row: Option<u32>,
    pub tile_col: Option<u32>,
    pub format: Option<String>,
    pub time: Option<String>,
    pub run: Option<String>,
    pub forecast: Option<String>,
    pub elevation: Option<String>,
}

impl WmtsKvpParams {
    /// Parse query string with case-insensitive parameter names
    /// per OGC Web Services Common 1.1.0 (OGC 06-121r3) Section 11.5.2
    pub fn from_query_string(query: &str) -> Self {
        let mut params = Self::default();
        let map: HashMap<String, String> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                // Names and values are both percent-encoded (RFC 3986 2.1: any
                // octet may be escaped, hex digits in either case); names are
                // then matched case-insensitively.
                (
                    decode_query_component(key).to_uppercase(),
                    decode_query_component(value),
                )
            })
            .collect();

        params.service = map.get("SERVICE").cloned();
        params.request = map.get("REQUEST").cloned();
        params.version = map.get("VERSION").cloned();
        params.accept_versions = map.get("ACCEPTVERSIONS").cloned();
        params.layer = map.get("LAYER").cloned();
        params.layers = map.get("LAYERS").cloned();
        params.style = map.get("STYLE").cloned();
        params.tile_matrix_set = map.get("TILEMATRIXSET").cloned();
        params.tile_matrix = map.get("TILEMATRIX").cloned();
        params.tile_row = map.get("TILEROW").and_then(|v| v.parse().ok());
        params.tile_col = map.get("TILECOL").and_then(|v| v.parse().ok());
        params.format = map.get("FORMAT").cloned();
        // A WMTS dimension is requested under its identifier (WMTS 1.0.0
        // 7.2.2.1). The WMS spelling `DIM_<name>` is accepted as well.
        let dimension = |name: &str| {
            map.get(name)
                .or_else(|| map.get(&format!("DIM_{name}")))
                .cloned()
        };
        params.time = dimension("TIME");
        params.run = dimension("RUN");
        params.forecast = dimension("FORECAST");
        params.elevation = dimension("ELEVATION");
        params
    }
}

/// Decode one name or value of a URL query string
/// (`application/x-www-form-urlencoded`, the encoding of OGC KVP requests):
/// `+` is a space and `%XX` is the octet `XX`, with the hex digits in either
/// case (RFC 3986 section 2.1). A `%` that is not followed by two hex digits is
/// kept literally, and octets that are not valid UTF-8 become U+FFFD, the same
/// leniency as the `form_urlencoded` crate behind axum's `Query` (used by the
/// WMS route).
fn decode_query_component(raw: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        (byte as char).to_digit(16).map(|d| d as u8)
    }

    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let escaped = bytes
                    .get(i + 1)
                    .zip(bytes.get(i + 2))
                    .and_then(|(&hi, &lo)| Some(hex(hi)? << 4 | hex(lo)?));
                match escaped {
                    Some(octet) => {
                        out.push(octet);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ============================================================================
// WMTS Handler Entry Points
// ============================================================================

/// The WMTS version this service implements.
const WMTS_VERSION: &str = "1.0.0";

/// A request for a version this service does not implement.
#[derive(Debug, PartialEq, Eq)]
struct VersionError {
    code: &'static str,
    locator: &'static str,
    message: String,
}

/// Version rules of a WMTS KVP request (they used not to be checked at all, so
/// `VERSION=2.0.0` was answered as 1.0.0).
///
/// - GetCapabilities: `AcceptVersions` is a list in order of preference (OWS
///   Common 1.1 7.3.2); if it does not contain a version the server
///   implements the answer is `VersionNegotiationFailed`. Without it the
///   server answers with its own version. A stray `VERSION` is ignored, as the
///   standard defines none for this operation and clients commonly send one.
/// - Any other operation: `VERSION`, if sent, must be `1.0.0`
///   (`InvalidParameterValue`). A missing `VERSION` stays accepted: hand-built
///   tile URLs routinely omit it.
fn check_wmts_version(
    request: &str,
    version: Option<&str>,
    accept_versions: Option<&str>,
) -> Result<(), VersionError> {
    if request.eq_ignore_ascii_case("GetCapabilities") {
        match accept_versions {
            Some(list) if !list.split(',').any(|v| v.trim() == WMTS_VERSION) => Err(VersionError {
                code: "VersionNegotiationFailed",
                locator: "acceptversions",
                message: format!(
                    "None of the versions in AcceptVersions '{}' is supported. Supported: {}",
                    list, WMTS_VERSION
                ),
            }),
            _ => Ok(()),
        }
    } else {
        match version {
            Some(v) if v.trim() != WMTS_VERSION => Err(VersionError {
                code: "InvalidParameterValue",
                locator: "version",
                message: format!(
                    "VERSION '{}' is not supported. Supported: {}",
                    v, WMTS_VERSION
                ),
            }),
            _ => Ok(()),
        }
    }
}

/// WMTS KVP (Key-Value Pair) handler with case-insensitive parameter parsing
#[instrument(skip(state, headers))]
pub async fn wmts_kvp_handler(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    // Parse query string with case-insensitive parameter names per OGC spec
    let params = raw_query
        .as_ref()
        .map(|q| WmtsKvpParams::from_query_string(q))
        .unwrap_or_default();

    // Validate SERVICE parameter - required for all WMTS requests
    match params.service.as_deref() {
        None => {
            return wmts_exception_with_locator(
                "MissingParameterValue",
                "SERVICE parameter is required",
                Some("service"),
                StatusCode::BAD_REQUEST,
            );
        }
        Some(s) if !s.eq_ignore_ascii_case("WMTS") => {
            return wmts_exception_with_locator(
                "InvalidParameterValue",
                &format!("SERVICE must be WMTS, got '{}'", s),
                Some("service"),
                StatusCode::BAD_REQUEST,
            );
        }
        _ => {}
    }

    // Validate REQUEST parameter
    let request = match params.request.as_deref() {
        None => {
            return wmts_exception_with_locator(
                "MissingParameterValue",
                "REQUEST parameter is required",
                Some("request"),
                StatusCode::BAD_REQUEST,
            );
        }
        Some(r) => r,
    };

    if let Err(e) = check_wmts_version(
        request,
        params.version.as_deref(),
        params.accept_versions.as_deref(),
    ) {
        return wmts_exception_with_locator(
            e.code,
            &e.message,
            Some(e.locator),
            StatusCode::BAD_REQUEST,
        );
    }

    match request.to_uppercase().as_str() {
        // An operation the standard defines and this server does not offer
        // (no layer advertises an InfoFormat): OperationNotSupported, which
        // OWS Common 1.1 Table 25 pairs with HTTP 501, not a bad REQUEST value.
        "GETFEATUREINFO" => wmts_exception_with_locator(
            "OperationNotSupported",
            "GetFeatureInfo is not supported by this WMTS. Use WMS GetFeatureInfo.",
            Some("GetFeatureInfo"),
            StatusCode::NOT_IMPLEMENTED,
        ),
        "GETCAPABILITIES" => {
            // The advertised endpoints follow PUBLIC_BASE_URL, else the
            // request's Forwarded / X-Forwarded-* / Host headers.
            let base_url = public_base_url(&headers);
            wmts_get_capabilities(state, &params, &base_url).await
        }
        "GETTILE" => {
            // Validate required LAYER parameter
            let layer = match params.layer.as_deref() {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "LAYER parameter is required",
                        Some("layer"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(l) => l.to_string(),
            };

            // Validate required STYLE parameter
            let style = match params.style.as_deref() {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "STYLE parameter is required",
                        Some("style"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(s) => s.to_string(),
            };

            // Validate required FORMAT parameter
            let format = match params.format.as_deref() {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "FORMAT parameter is required",
                        Some("format"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(f) => f,
            };
            if format != "image/png" && format != "image/jpeg" && format != "image/webp" {
                return wmts_exception_with_locator(
                    "InvalidParameterValue",
                    &format!("FORMAT '{}' is not supported. Supported formats: image/png, image/jpeg, image/webp", format),
                    Some("format"),
                    StatusCode::BAD_REQUEST,
                );
            }

            // Validate required TILEMATRIXSET parameter
            let tile_matrix_set = match params.tile_matrix_set.as_deref() {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "TILEMATRIXSET parameter is required",
                        Some("tilematrixset"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(tms) => tms,
            };
            if tile_matrix_set != "WebMercatorQuad" && tile_matrix_set != "WorldCRS84Quad" {
                return wmts_exception_with_locator(
                    "InvalidParameterValue",
                    &format!("TILEMATRIXSET '{}' is not supported. Supported: WebMercatorQuad, WorldCRS84Quad", tile_matrix_set),
                    Some("tilematrixset"),
                    StatusCode::BAD_REQUEST,
                );
            }

            // Validate required TILEMATRIX parameter
            let tile_matrix = match params.tile_matrix.as_deref() {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "TILEMATRIX parameter is required",
                        Some("tilematrix"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(tm) => tm,
            };
            let z: u32 = match tile_matrix.parse() {
                Ok(z) => z,
                Err(_) => {
                    return wmts_exception_with_locator(
                        "InvalidParameterValue",
                        &format!("TILEMATRIX '{}' is not a valid integer", tile_matrix),
                        Some("tilematrix"),
                        StatusCode::BAD_REQUEST,
                    );
                }
            };

            // Validate required TILEROW parameter
            let tile_row = match params.tile_row {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "TILEROW parameter is required",
                        Some("tilerow"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(tr) => tr,
            };

            // Validate required TILECOL parameter
            let tile_col = match params.tile_col {
                None => {
                    return wmts_exception_with_locator(
                        "MissingParameterValue",
                        "TILECOL parameter is required",
                        Some("tilecol"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(tc) => tc,
            };

            // Validate TILEMATRIX (zoom level) and TILEROW / TILECOL against the
            // matrix: the same check the REST and XYZ routes make.
            if let Err(e) =
                validate_tile_index(tile_matrix_set, MAX_TILE_MATRIX, z, tile_col, tile_row)
            {
                return e.into_response();
            }

            let dimensions = match request_tile_dimensions(
                &state,
                &layer,
                DimensionParams {
                    time: params.time.clone(),
                    run: params.run.clone(),
                    forecast: params.forecast.clone(),
                    elevation: params.elevation.clone(),
                },
            )
            .await
            {
                Ok(dimensions) => dimensions,
                Err(e) => return e.into_response(),
            };

            wmts_get_tile(
                state,
                &layer,
                &style,
                tile_matrix_set,
                z,
                tile_col,
                tile_row,
                dimensions,
                format,
            )
            .await
        }
        _ => wmts_exception_with_locator(
            "InvalidParameterValue",
            &format!(
                "REQUEST '{}' is not supported. Supported: GetCapabilities, GetTile",
                request
            ),
            Some("request"),
            StatusCode::BAD_REQUEST,
        ),
    }
}

/// WMTS RESTful URL handler
#[instrument(skip(state))]
pub async fn wmts_rest_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path(path): Path<String>,
    Query(params): Query<WmtsDimensionParams>,
) -> Response {
    let RestTilePath {
        layer,
        style,
        tile_matrix_set,
        z,
        row,
        col,
        format,
    } = match parse_rest_tile_path(&path) {
        Ok(parsed) => parsed,
        Err(e) => return e.into_response(),
    };

    // Validate TileMatrixSet
    if tile_matrix_set != "WebMercatorQuad" && tile_matrix_set != "WorldCRS84Quad" {
        return wmts_exception(
            "InvalidParameterValue",
            &format!(
                "TileMatrixSet '{}' is not supported. Supported: WebMercatorQuad, WorldCRS84Quad",
                tile_matrix_set
            ),
            StatusCode::BAD_REQUEST,
        );
    }

    // Same matrix / row / column bounds as the KVP route. Before the bbox is
    // computed and before any cache key is built.
    if let Err(e) = validate_tile_index(tile_matrix_set, MAX_TILE_MATRIX, z, col, row) {
        return e.into_response();
    }

    let dimensions = match request_tile_dimensions(
        &state,
        layer,
        DimensionParams {
            time: params.time,
            run: params.run,
            forecast: params.forecast,
            elevation: params.elevation,
        },
    )
    .await
    {
        Ok(dimensions) => dimensions,
        Err(e) => return e.into_response(),
    };

    // The format is the one the URL's extension names, i.e. the `format` of the
    // ResourceURL template the client used.
    wmts_get_tile(
        state,
        layer,
        style,
        tile_matrix_set,
        z,
        col,
        row,
        dimensions,
        format,
    )
    .await
}

// ============================================================================
// Request dimensions (one implementation for the KVP, REST and XYZ routes)
// ============================================================================

/// A dimension value the request names, or `None` when it is absent, empty or
/// one of the keywords that mean "the server picks" (`default`, `latest`,
/// `current`): those are never validated against the catalog.
fn named_dimension(value: Option<&str>) -> Option<&str> {
    value.filter(|v| {
        !v.is_empty()
            && !v.eq_ignore_ascii_case("latest")
            && !v.eq_ignore_ascii_case("current")
            && !super::common::is_default_dimension_value(v)
    })
}

/// A tile request rejected for one of its dimension values.
#[derive(Debug, PartialEq, Eq)]
struct TileDimensionError {
    /// The WMTS parameter at fault (exception `locator`).
    locator: &'static str,
    message: String,
}

impl TileDimensionError {
    fn into_response(self) -> Response {
        wmts_exception_with_locator(
            "InvalidParameterValue",
            &self.message,
            Some(self.locator),
            StatusCode::BAD_REQUEST,
        )
    }
}

/// The dimensions of a tile request, resolved to what is rendered and keyed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TileDimensions {
    /// `FORECAST` (forecast models).
    forecast_hour: Option<u32>,
    /// `TIME` (observation models): the advertised time the request matched.
    observation_time: Option<chrono::DateTime<chrono::Utc>>,
    /// `RUN` (forecast models): the model run to draw; `None` is the newest
    /// run that has the forecast hour.
    run: Option<chrono::DateTime<chrono::Utc>>,
    /// `ELEVATION` as the catalog spells it; `None` is the layer's default.
    elevation: Option<String>,
    /// Whether `observation_time` is the requested `TIME` itself, the nearest
    /// advertised time, or unchecked. Decides how long the answer may be
    /// cached (`tile_version::TimeMatch`).
    time_match: TimeMatch,
}

/// Resolve and validate the dimension parameters of a tile request for
/// `layer` (of `model`), the same way for every route.
///
/// Always: values that cannot be read are an error (`FORECAST=six`,
/// `RUN=yesterday`, `TIME=2026-12-01`), not a silent fall-back to the default
/// ([`DimensionParams::validate_for_layer`], shared with WMS). `default` (and
/// `latest` / `current` for a time) select the default. Dimensions the layer
/// does not have are ignored.
///
/// With the layer's `availability`: a value must be one the capabilities
/// advertise.
/// - `ELEVATION`: an advertised level (case-insensitive, `_` for a space);
///   resolved to the catalog's spelling, which is what the data lookup and the
///   cache key need.
/// - `FORECAST`: an advertised hour.
/// - `RUN`: an advertised run, compared as instants. It then selects the
///   dataset; it used to be validated and ignored.
/// - `TIME` (observation layers): within
///   [`OBSERVATION_TIME_TOLERANCE_SECS`] of an advertised time, and resolved
///   to that time. The catalog lookup takes the nearest scan however far away
///   it is, so an unbounded TIME drew some other scan with HTTP 200.
///   `time_match` says whether the request named that time exactly; without
///   an availability to check against it is [`TimeMatch::Unverified`].
fn resolve_tile_dimensions(
    layer: &str,
    model: &str,
    registry: &ModelDimensionRegistry,
    requested: &DimensionParams,
    availability: Option<&ParameterAvailability>,
) -> Result<TileDimensions, TileDimensionError> {
    if let Err(e) = requested.validate_for_layer(model, registry) {
        let locator = if e.message.starts_with("TIME") {
            "time"
        } else if e.message.starts_with("RUN") {
            "run"
        } else {
            "forecast"
        };
        return Err(TileDimensionError {
            locator,
            message: e.message,
        });
    }

    let (forecast_hour, observation_time, run) = requested.parse_for_layer(model, registry);
    let mut dimensions = TileDimensions {
        forecast_hour,
        observation_time,
        run,
        elevation: named_dimension(requested.elevation.as_deref()).map(str::to_string),
        time_match: if observation_time.is_some() {
            TimeMatch::Unverified
        } else {
            TimeMatch::Exact
        },
    };
    let Some(availability) = availability else {
        return Ok(dimensions);
    };

    if let Some(elevation) = dimensions.elevation.as_deref() {
        if !availability.levels.is_empty() {
            let normalized = elevation.replace('_', " ");
            let level = availability
                .levels
                .iter()
                .find(|l| l.eq_ignore_ascii_case(&normalized) || l.eq_ignore_ascii_case(elevation));
            match level {
                Some(level) => dimensions.elevation = Some(level.clone()),
                None => {
                    return Err(TileDimensionError {
                        locator: "elevation",
                        message: format!(
                            "ELEVATION '{}' is not valid for layer '{}'. Valid values: {}",
                            elevation,
                            layer,
                            availability.levels.join(", ")
                        ),
                    })
                }
            }
        }
    }

    if let Some(hour) = dimensions.forecast_hour {
        let advertised =
            i32::try_from(hour).is_ok_and(|hour| availability.forecast_hours.contains(&hour));
        if !availability.forecast_hours.is_empty() && !advertised {
            return Err(TileDimensionError {
                locator: "forecast",
                message: format!(
                    "FORECAST '{}' is not valid for layer '{}'. Valid values: {:?}",
                    hour, layer, availability.forecast_hours
                ),
            });
        }
    }

    if let Some(requested_run) = dimensions.run {
        let advertised = availability
            .times
            .iter()
            .filter_map(|t| parse_iso8601_timestamp(t))
            .any(|t| t == requested_run);
        if !availability.times.is_empty() && !advertised {
            return Err(TileDimensionError {
                locator: "run",
                message: format!(
                    "RUN '{}' is not valid for layer '{}'",
                    requested_run.format("%Y-%m-%dT%H:%M:%SZ"),
                    layer
                ),
            });
        }
    }

    if let Some(requested_time) = dimensions.observation_time {
        if !availability.times.is_empty() {
            match match_advertised_time(
                requested_time,
                &availability.times,
                OBSERVATION_TIME_TOLERANCE_SECS,
            ) {
                Some(advertised) => {
                    dimensions.observation_time = Some(advertised);
                    dimensions.time_match = if advertised == requested_time {
                        TimeMatch::Exact
                    } else {
                        TimeMatch::Snapped
                    };
                }
                None => {
                    return Err(TileDimensionError {
                        locator: "time",
                        message: format!(
                            "TIME '{}' is not valid for layer '{}' and no time within {} seconds of it is available",
                            requested_time.format("%Y-%m-%dT%H:%M:%SZ"),
                            layer,
                            OBSERVATION_TIME_TOLERANCE_SECS
                        ),
                    })
                }
            }
        }
    }

    Ok(dimensions)
}

/// [`resolve_tile_dimensions`] for a request: fetches the layer's availability
/// when (and only when) the request names a dimension value.
///
/// No catalog access at all for a request that names no dimension (the usual
/// map tile) or whose values are malformed, and a per-layer memo
/// ([`AvailabilityMemo`]) for the others, so a tile that is in the cache is
/// not held up by an aggregate query per request. The memo is refreshed before
/// a value is rejected (a scan or run newer than the memo).
async fn request_tile_dimensions(
    state: &AppState,
    layer: &str,
    requested: DimensionParams,
) -> Result<TileDimensions, TileDimensionError> {
    let registry = &state.model_dimensions;
    let model = layer.split('_').next().unwrap_or("");
    // Syntax first; this is also the whole answer when nothing is named.
    let unchecked = resolve_tile_dimensions(layer, model, registry, &requested, None)?;
    let names_a_dimension = [
        &requested.time,
        &requested.run,
        &requested.forecast,
        &requested.elevation,
    ]
    .into_iter()
    .any(|value| named_dimension(value.as_deref()).is_some());
    if !names_a_dimension {
        return Ok(unchecked);
    }

    // The catalog parameter whose datasets carry the layer's dimensions: the
    // configured spelling of the parameter (mixed case for some NetCDF
    // sources), or the first component of a composite layer.
    let requested_parameter = layer
        .split('_')
        .skip(1)
        .collect::<Vec<_>>()
        .join("_")
        .to_uppercase();
    let parameter = if requested_parameter == crate::tile_version::WIND_BARBS_PARAMETER {
        wind_barb_components(model)[0].to_string()
    } else {
        state
            .layer_configs
            .read()
            .await
            .get_layer_by_param(model, &requested_parameter)
            .map(|layer| layer.parameter.clone())
            .unwrap_or(requested_parameter)
    };

    let availability = AvailabilityMemo::global()
        .get(
            model,
            &parameter,
            |availability| {
                resolve_tile_dimensions(layer, model, registry, &requested, Some(availability))
                    .is_ok()
            },
            || state.catalog.get_parameter_availability(model, &parameter),
        )
        .await;
    resolve_tile_dimensions(layer, model, registry, &requested, availability.as_deref())
}

/// The variables of the RESTful tile `ResourceURL` template, in the order the
/// capabilities document advertises them.
#[derive(Debug, PartialEq, Eq)]
struct RestTilePath<'a> {
    layer: &'a str,
    style: &'a str,
    tile_matrix_set: &'a str,
    /// `{TileMatrix}`
    z: u32,
    /// `{TileRow}` (y)
    row: u32,
    /// `{TileCol}` (x)
    col: u32,
    /// MIME type named by the file extension: the `format` of the
    /// `ResourceURL` whose template the request was built from.
    format: &'static str,
}

/// Why a RESTful / XYZ tile path was rejected.
#[derive(Debug, PartialEq, Eq)]
enum TilePathError {
    /// Too few path segments.
    Malformed,
    /// The file extension names no format this service produces.
    UnsupportedExtension(String),
    /// A matrix, row or column segment is not a non-negative integer.
    /// (`what` is the WMTS parameter name, for the exception locator.)
    NotAnInteger { what: &'static str, value: String },
}

impl TilePathError {
    fn into_response(self) -> Response {
        match self {
            TilePathError::Malformed => wmts_exception(
                "InvalidParameterValue",
                "Invalid path",
                StatusCode::BAD_REQUEST,
            ),
            TilePathError::UnsupportedExtension(ext) => wmts_exception_with_locator(
                "InvalidParameterValue",
                &format!(
                    "Tile extension '.{}' is not supported. Supported: .png, .jpg, .webp",
                    ext
                ),
                Some("format"),
                StatusCode::BAD_REQUEST,
            ),
            TilePathError::NotAnInteger { what, value } => wmts_exception_with_locator(
                "InvalidParameterValue",
                &format!("{} '{}' is not a valid integer", what, value),
                Some(&what.to_lowercase()),
                StatusCode::BAD_REQUEST,
            ),
        }
    }
}

/// Parse one matrix / row / column path segment. A value that is not an
/// integer is an error; it used to become tile 0 silently.
fn parse_tile_index(what: &'static str, value: &str) -> Result<u32, TilePathError> {
    value.parse().map_err(|_| TilePathError::NotAnInteger {
        what,
        value: value.to_string(),
    })
}

/// Largest TileMatrix (zoom) of both matrix sets, on every route: what
/// GetCapabilities advertises, and what KVP, REST and XYZ accept. It is the
/// last level of `wms_common::tile::web_mercator_tile_matrix_set` /
/// `wgs84_tile_matrix_set`.
///
/// KVP and REST used to stop at 18 (the advertised range) while the XYZ route
/// served 0-22, so the same tile existed under one URL form and was an error
/// under the others.
const MAX_TILE_MATRIX: u32 = 22;

/// A tile index outside its matrix.
#[derive(Debug, PartialEq, Eq)]
enum TileIndexError {
    Matrix { z: u32, max: u32 },
    Row { row: u32, z: u32, max: u32 },
    Col { col: u32, z: u32, max: u32 },
}

impl TileIndexError {
    fn into_response(self) -> Response {
        let (message, locator) = match self {
            TileIndexError::Matrix { z, max } => (
                format!("TILEMATRIX '{}' is out of range. Valid range: 0-{}", z, max),
                "tilematrix",
            ),
            TileIndexError::Row { row, z, max } => (
                format!(
                    "TILEROW '{}' is out of range for TILEMATRIX '{}'. Valid range: 0-{}",
                    row, z, max
                ),
                "tilerow",
            ),
            TileIndexError::Col { col, z, max } => (
                format!(
                    "TILECOL '{}' is out of range for TILEMATRIX '{}'. Valid range: 0-{}",
                    col, z, max
                ),
                "tilecol",
            ),
        };
        // WMTS 1.0.0 Table 23: TileOutOfRange is for a TileRow / TileCol outside
        // the matrix. A TileMatrix the set does not have is an invalid value
        // of that parameter.
        let code = if locator == "tilematrix" {
            "InvalidParameterValue"
        } else {
            "TileOutOfRange"
        };
        wmts_exception_with_locator(code, &message, Some(locator), StatusCode::BAD_REQUEST)
    }
}

/// Check a tile index against its matrix, for every tile route (KVP, REST,
/// XYZ): `z <= max_zoom`, and row / column inside the matrix
/// (`WorldCRS84Quad` is `2^(z+1) x 2^z` tiles, `WebMercatorQuad` `2^z x 2^z`).
///
/// It has to run before anything is derived from the index: an unchecked `z`
/// overflows `2u32.pow(z + 1)` in the tile-bounds maths, and an unchecked row
/// or column renders an off-world bbox and writes a cache entry for it, one
/// per distinct value a client cares to send.
fn validate_tile_index(
    tile_matrix_set: &str,
    max_zoom: u32,
    z: u32,
    col: u32,
    row: u32,
) -> Result<(), TileIndexError> {
    if z > max_zoom {
        return Err(TileIndexError::Matrix { z, max: max_zoom });
    }
    // z <= 22 here (MAX_TILE_MATRIX), so the shifts cannot overflow
    let rows = 1u32 << z;
    let cols = if tile_matrix_set == "WorldCRS84Quad" {
        rows << 1
    } else {
        rows
    };
    if row >= rows {
        return Err(TileIndexError::Row {
            row,
            z,
            max: rows - 1,
        });
    }
    if col >= cols {
        return Err(TileIndexError::Col {
            col,
            z,
            max: cols - 1,
        });
    }
    Ok(())
}

/// The MIME type a tile file extension stands for, per the `ResourceURL`
/// elements in GetCapabilities (`.png` image/png, `.jpg` image/jpeg, `.webp`
/// image/webp). No extension means PNG, the long-standing default of the XYZ
/// route. `None` for an extension this service does not produce.
fn tile_format_for_extension(extension: Option<&str>) -> Option<&'static str> {
    match extension.map(str::to_ascii_lowercase).as_deref() {
        None | Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some(_) => None,
    }
}

/// Split the last path segment of a tile URL (`7.png`) into the index and the
/// format its extension names.
fn split_tile_file_name(file_name: &str) -> Result<(&str, &'static str), TilePathError> {
    let (index, extension) = match file_name.rsplit_once('.') {
        Some((index, extension)) => (index, Some(extension)),
        None => (file_name, None),
    };
    let format = tile_format_for_extension(extension)
        .ok_or_else(|| TilePathError::UnsupportedExtension(extension.unwrap_or("").to_string()))?;
    Ok((index, format))
}

/// The last segment of an XYZ tile path (`{y}` or `{y}.{ext}`): the row and
/// the format the extension names.
fn parse_xyz_row(file_name: &str) -> Result<(u32, &'static str), TilePathError> {
    let (y_str, format) = split_tile_file_name(file_name)?;
    Ok((parse_tile_index("TileRow", y_str)?, format))
}

/// Parse the path below `/wmts/rest/` according to the advertised template
/// `{layer}/{Style}/{TileMatrixSet}/{TileMatrix}/{TileRow}/{TileCol}.{ext}`
/// (WMTS 1.0.0 section 10.2.1). The row comes BEFORE the column here; only the
/// separate `/tiles/{layer}/{style}/{z}/{x}/{y}` route uses the XYZ order.
fn parse_rest_tile_path(path: &str) -> Result<RestTilePath<'_>, TilePathError> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.len() < 6 {
        return Err(TilePathError::Malformed);
    }
    let (col_str, format) = split_tile_file_name(parts[5])?;
    Ok(RestTilePath {
        layer: parts[0],
        style: parts[1],
        tile_matrix_set: parts[2],
        z: parse_tile_index("TileMatrix", parts[3])?,
        row: parse_tile_index("TileRow", parts[4])?,
        col: parse_tile_index("TileCol", col_str)?,
        format,
    })
}

/// XYZ tile handler for Leaflet/OpenLayers
#[instrument(skip(state))]
pub async fn xyz_tile_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((layer, style, z, x, y)): Path<(String, String, u32, u32, String)>,
    Query(params): Query<WmtsDimensionParams>,
) -> Response {
    let (y_val, format) = match parse_xyz_row(&y) {
        Ok(parts) => parts,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = validate_tile_index("WebMercatorQuad", MAX_TILE_MATRIX, z, x, y_val) {
        return e.into_response();
    }

    // Same dimension rules as the KVP and REST routes (this route used to pass
    // any value straight through).
    let dimensions = match request_tile_dimensions(
        &state,
        &layer,
        DimensionParams {
            time: params.time,
            run: params.run,
            forecast: params.forecast,
            elevation: params.elevation,
        },
    )
    .await
    {
        Ok(dimensions) => dimensions,
        Err(e) => return e.into_response(),
    };

    // XYZ always uses WebMercatorQuad; the format follows the file extension
    wmts_get_tile(
        state,
        &layer,
        &style,
        "WebMercatorQuad",
        z,
        x,
        y_val,
        dimensions,
        format,
    )
    .await
}

// ============================================================================
// GetCapabilities
// ============================================================================

///
/// The document is built and cached with [`BASE_URL_PLACEHOLDER`] where the
/// service URL goes and filled per request, so one client's `Host` /
/// `X-Forwarded-*` headers never reach another client through the cache.
async fn wmts_get_capabilities(
    state: Arc<AppState>,
    params: &WmtsKvpParams,
    base_url: &str,
) -> Response {
    // Optional layer filter (`layer=` / `layers=`): answer for just those layers.
    // On GetCapabilities `LAYER` is not a standard parameter, so it is read
    // here only, never in GetTile. Filtered documents are cheap to build (one
    // query per layer) and are never cached, so the cache slot below stays
    // reserved for the full document.
    let requested = parse_layer_names(params.layer.as_deref(), params.layers.as_deref());
    if !requested.is_empty() {
        return wmts_get_filtered_capabilities(state, requested, base_url).await;
    }

    // Cached document, or one single-flight build (WX-061): requests arriving
    // while it is rebuilt get the previous document, or wait for that build.
    // The document is cached with the placeholder, never with a request's URL.
    let document = state
        .capabilities_cache
        .get_or_build(
            crate::capabilities_cache::CapabilitiesKind::Wmts,
            || async {
                // Only layers that have data in the catalog are advertised
                let param_availability =
                    super::common::collect_capabilities_availability(&state).await;
                let layer_configs = state.layer_configs.read().await;
                build_wmts_capabilities_xml_v2(
                    &layer_configs,
                    &param_availability,
                    &state.model_dimensions,
                    None,
                )
                .xml
            },
        )
        .await;

    wmts_capabilities_response(fill_base_url(&document.xml, base_url))
}

fn wmts_capabilities_response(xml: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(xml.into())
        .unwrap()
}

/// GetCapabilities restricted to the layers named in `layer=` / `layers=`.
///
/// Same rules as the WMS version: names are resolved against the layer config
/// only, so an unknown name fails before any database work; a configured
/// layer with no data (omitted by the full document too) also fails. WMTS has
/// no `LayerNotDefined` code, so both use `InvalidParameterValue` with
/// `locator="layer"`, matching GetTile's unknown-layer response.
async fn wmts_get_filtered_capabilities(
    state: Arc<AppState>,
    requested: Vec<String>,
    base_url: &str,
) -> Response {
    let layer_not_defined = |msg: String| {
        wmts_exception_with_locator(
            "InvalidParameterValue",
            &msg,
            Some("layer"),
            StatusCode::BAD_REQUEST,
        )
    };

    let layer_configs = state.layer_configs.read().await;

    let filter = match resolve_capabilities_filter(&layer_configs, &requested) {
        Ok(f) => f,
        Err(unknown) => return layer_not_defined(layers_message(&unknown, "is not defined")),
    };

    let mut param_availability: HashMap<String, ParameterAvailability> = HashMap::new();
    for (model_id, parameter) in &filter.lookups {
        match state
            .catalog
            .get_parameter_availability(model_id, parameter)
            .await
        {
            Ok(Some(availability)) => {
                param_availability.insert(format!("{}_{}", model_id, parameter), availability);
            }
            Ok(None) => {}
            Err(e) => {
                // Do not report a database failure as an undefined layer.
                tracing::error!(error = %e, model = %model_id, parameter = %parameter, "capabilities lookup failed");
                return wmts_exception(
                    "NoApplicableCode",
                    "Could not read layer availability.",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    let doc = build_wmts_capabilities_xml_v2(
        &layer_configs,
        &param_availability,
        &state.model_dimensions,
        Some(&filter.allowed),
    );

    let mut without_data: Vec<String> = filter
        .allowed
        .iter()
        .filter(|name| !doc.layers.contains(name))
        .cloned()
        .collect();
    if !without_data.is_empty() {
        without_data.sort();
        return layer_not_defined(layers_message(&without_data, "has no data available"));
    }

    wmts_capabilities_response(fill_base_url(&doc.xml, base_url))
}

// ============================================================================
// GetTile
// ============================================================================

/// Style file of the configured layer `model`/`parameter`, or `None` when no
/// such layer is configured. Never panics: every tile route funnels arbitrary
/// path segments into this lookup (`/tiles/x_WIND_BARBS/...`).
fn configured_style_file(
    configs: &LayerConfigRegistry,
    model: &str,
    parameter: &str,
) -> Option<String> {
    configs
        .get_layer_by_param(model, parameter)
        .map(|layer| configs.get_style_path(layer))
}

/// `max-age` for a tile whose time the request pinned and that was answered
/// from the in-memory (L1) cache. Unchanged from before the latest-time rule.
const TILE_L1_HIT_MAX_AGE_SECS: u32 = 300;

/// `max-age` for a tile whose time the request pinned and that came from Redis
/// (L2) or was just rendered. Unchanged from before the latest-time rule.
const TILE_MAX_AGE_SECS: u32 = 3600;

/// A successful tile response.
///
/// The one place a tile's `Cache-Control` is decided, so the L1, L2 and fresh
/// render paths cannot drift apart. `explicit_max_age_secs` is the TTL used
/// when the request named its time; a latest tile gets the short latest TTL
/// instead (see `wms_common::cache_control`). Body, status and CORS are the
/// same for every tile.
fn tile_response(
    body: impl Into<axum::body::Body>,
    content_type: &str,
    selection: TimeSelection,
    explicit_max_age_secs: u32,
    x_cache: &str,
) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(
            header::CACHE_CONTROL,
            selection.cache_control(explicit_max_age_secs),
        )
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header("X-Cache", x_cache)
        .body(body.into())
        .unwrap()
}

/// A cached or freshly rendered PNG tile in the format the request asked for.
///
/// PNG, the stored format and the usual request, is returned as it is: no
/// copy, no thread hop. JPEG / WebP are transcoded on the blocking pool (it is
/// CPU work, done on every hit for those formats); if that fails or the pool
/// is saturated the PNG is sent instead, as before.
async fn encode_tile(png: bytes::Bytes, format: &str) -> (bytes::Bytes, &'static str) {
    type Transcoder = fn(&[u8]) -> Result<Vec<u8>, String>;
    let (convert, content_type): (Transcoder, &'static str) = match format {
        "image/jpeg" => (convert_png_to_jpeg, "image/jpeg"),
        "image/webp" => (convert_png_to_webp, "image/webp"),
        _ => return (png, "image/png"),
    };
    let source = png.clone();
    match RenderPool::transcode()
        .run_blocking(move || convert(&source))
        .await
    {
        Ok(Ok(encoded)) => (bytes::Bytes::from(encoded), content_type),
        Ok(Err(e)) => {
            error!(error = %e, format = %format, "Failed to convert PNG tile");
            (png, "image/png")
        }
        Err(e) => {
            error!(error = ?e, format = %format, "Tile conversion did not run");
            (png, "image/png")
        }
    }
}

async fn wmts_get_tile(
    state: Arc<AppState>,
    layer: &str,
    style: &str,
    tile_matrix_set: &str,
    z: u32,
    x: u32,
    y: u32,
    dimensions: TileDimensions,
    format: &str,
) -> Response {
    use crate::metrics::Timer;

    state.metrics.record_wmts_request();
    let timer = Timer::start();

    // Parse layer name into model + parameter.
    // The initial parameter is uppercased for backward compatibility with GRIB2 models.
    // It will be resolved to the canonical case from the layer config below.
    let parts: Vec<&str> = layer.split('_').collect();
    let (model, mut parameter) = if parts.len() >= 2 {
        (parts[0], parts[1..].join("_").to_uppercase())
    } else {
        (layer, "".to_string())
    };

    // Resolve canonical parameter name from layer config.
    // The layer config lookup is case-insensitive, so "AVGSURFT" matches "AvgSurfT".
    // Using the config's parameter name ensures catalog queries match what the ingester stored
    // (important for CF-convention NetCDF data with mixed-case variable names like AvgSurfT).
    let (key_style_file, key_config_revision): (Option<String>, String) = {
        let configs = state.layer_configs.read().await;
        let style_file = match configs.get_layer_by_param(model, &parameter) {
            Some(lc) => {
                parameter = lc.parameter.clone();
                Some(configs.get_style_path(lc))
            }
            None => None,
        };
        (style_file, configs.config_revision(model).to_string())
    };
    let layer_configured = key_style_file.is_some();

    // Get effective elevation - preserve original value for data lookup
    // URL encoding uses %20 for space, which becomes a space when parsed
    // We must NOT convert spaces to underscores here - that breaks catalog lookup.
    // A request without ELEVATION is a request for the layer's default level;
    // `ResolvedTileDims` carries that to the key and to neighbour prefetch.
    let TileDimensions {
        forecast_hour,
        observation_time,
        run,
        elevation: requested_elevation,
        time_match,
    } = dimensions;
    let default_level: Option<String> = match requested_elevation {
        Some(_) => None,
        None => {
            let configs = state.layer_configs.read().await;
            configs
                .get_layer_by_param(model, &parameter)
                .and_then(|l| l.default_level())
                .map(|s| s.to_string())
        }
    };
    let resolved_dims = ResolvedTileDims::for_request(
        state.model_dimensions.is_observation(model),
        observation_time,
        run,
        forecast_hour,
        requested_elevation.as_deref(),
        default_level.as_deref(),
    )
    .with_time_match(time_match);
    let elevation = resolved_dims.elevation.as_deref();

    info!(layer = %layer, style = %style, tile_matrix_set = %tile_matrix_set, z = z, x = x, y = y, forecast_hour = ?forecast_hour, elevation = ?elevation, "GetTile request");

    // Did the request name its time, or does the server pick it ("latest")? A
    // latest tile changes when new data arrives, so its cache key must say which
    // data it was rendered from, and its Cache-Control must be short. See
    // `tile_version` for the why.
    let dims = resolved_dims.dims();

    // Resolve "latest" (or the named RUN) to the concrete dataset BEFORE
    // building the key, so new data means a new key instead of an old tile
    // served from "current", and a named run is keyed as that run. Only
    // for configured layers: an unknown layer name is rejected below without
    // touching the database, and must stay that way.
    let latest_version = if layer_configured && dims.needs_latest_lookup() {
        resolve_latest_version(
            &state.catalog,
            &state.latest_versions,
            model,
            &parameter,
            forecast_hour,
            elevation,
            run,
        )
        .await
    } else {
        None
    };

    // Selection (Cache-Control), key suffix and entry lifetime, decided in one
    // place shared with prefetch and warming. Entries whose key cannot tell old
    // data from new (no version resolved, or a TIME that could not be checked)
    // get a TTL that cannot outlive the response's max-age; a TIME that was
    // answered with the nearest scan gets the short max-age.
    let TileCachePlan {
        selection,
        dimension_suffix,
        entry_ttl,
    } = resolved_dims.cache_plan(latest_version.as_ref());

    // L1 and L2 keys, built by the function prefetch and warming use too. Both
    // tell the two TileMatrixSets apart (L1 by name, L2 by CRS code).
    let TileCacheKeys {
        l1: cache_key_str,
        l2: cache_key,
    } = tile_cache_keys(
        tile_matrix_set,
        layer,
        style,
        z,
        x,
        y,
        dimension_suffix.as_deref(),
        key_style_file.as_deref().unwrap_or(""),
        &key_config_revision,
    );

    // Get tile bounds based on TileMatrixSet
    let coord = TileCoord::new(z, x, y);
    let bbox_array = tile_latlon_bbox(tile_matrix_set, &coord);

    // Check L1 cache
    if state.optimization_config.l1_cache_enabled {
        if let Some(tile_data) = state.tile_memory_cache.get(&cache_key_str).await {
            state.metrics.record_l1_cache_hit();
            state
                .metrics
                .record_tile_request_location(&bbox_array, crate::metrics::TileCacheStatus::L1Hit);

            // PNG goes out as cached; other formats are transcoded off the
            // async workers
            let (output_data, content_type) = encode_tile(tile_data, format).await;

            return tile_response(
                output_data,
                content_type,
                selection,
                TILE_L1_HIT_MAX_AGE_SECS,
                "L1-HIT",
            );
        }
        state.metrics.record_l1_cache_miss();
    }

    // Check L2 cache. The connection lock is released before anything else is
    // done with the tile.
    let l2_hit = {
        let mut cache = state.cache.clone();
        cache.get(&cache_key).await.ok().flatten()
    };
    if let Some(cached_data) = l2_hit {
        state.metrics.record_cache_hit().await;
        state
            .metrics
            .record_tile_request_location(&bbox_array, crate::metrics::TileCacheStatus::L2Hit);

        if state.optimization_config.l1_cache_enabled {
            state
                .tile_memory_cache
                .set(&cache_key_str, cached_data.clone(), entry_ttl)
                .await;
        }

        let (output_data, content_type) = encode_tile(cached_data, format).await;
        return tile_response(
            output_data,
            content_type,
            selection,
            TILE_MAX_AGE_SECS,
            "L2-HIT",
        );
    }
    state.metrics.record_cache_miss().await;

    state
        .metrics
        .record_tile_request_location(&bbox_array, crate::metrics::TileCacheStatus::Miss);

    if parameter.is_empty() {
        return wmts_exception(
            "InvalidParameterValue",
            "Invalid layer format",
            StatusCode::BAD_REQUEST,
        );
    }

    // Validate layer exists in configuration and take its style file from the
    // same lookup. Composite WIND_BARBS layers are configured like any other
    // (every model that has them lists `<model>_WIND_BARBS`), so there is no
    // exemption: `mrms_WIND_BARBS` or `x_WIND_BARBS` is an undefined layer, not
    // a panic in a later style-file lookup.
    let style_file = {
        let configs = state.layer_configs.read().await;
        let Some(style_file) = configured_style_file(&configs, model, &parameter) else {
            return wmts_exception_with_locator(
                "InvalidParameterValue",
                &format!("Layer '{}' is not defined", layer),
                Some("layer"),
                StatusCode::BAD_REQUEST,
            );
        };

        // Validate style exists for the layer (skip for wind barbs which only use default)
        if parameter != "WIND_BARBS" {
            // Get valid styles from the layer's style configuration
            let valid_styles = get_valid_styles_from_file(&style_file);

            // Check if requested style is valid (case-insensitive)
            let style_lower = style.to_lowercase();
            let is_valid_style = style_lower == "default"
                || valid_styles.iter().any(|s| s.to_lowercase() == style_lower);

            if !is_valid_style {
                return wmts_exception_with_locator(
                    "InvalidParameterValue",
                    &format!(
                        "Style '{}' is not defined for layer '{}'. Valid styles: {}",
                        style,
                        layer,
                        valid_styles.join(", ")
                    ),
                    Some("style"),
                    StatusCode::BAD_REQUEST,
                );
            }
        }
        style_file
    };

    // Isolines are not supported for radar/satellite imagery, but ARE supported
    // for gridded forecast products like NDFD (even though NDFD uses observation-style TIME dimension)
    if parameter != "WIND_BARBS" && style == "isolines" {
        let is_imagery_model = matches!(
            model,
            "mrms" | "mrms-qpe" | "goes18" | "goes19" | "goes18-fulldisk" | "goes19-fulldisk"
        );
        if is_imagery_model {
            return wmts_exception(
                "StyleNotDefined",
                "Isolines not supported for radar/satellite imagery layers",
                StatusCode::BAD_REQUEST,
            );
        }
    }

    // Render the tile: once for all the requests missing it right now (single
    // flight on the L1 key), on the render pool, never on an async worker. The
    // flight also stores the tile in L1 and L2, and runs to completion even if
    // this request times out, so a retry is a cache hit.
    let job = TileRenderJob {
        tile: OwnedTileRender {
            model: model.to_string(),
            parameter: parameter.clone(),
            style: style.to_string(),
            style_file,
            tile_matrix_set: tile_matrix_set.to_string(),
            coord,
            dims: resolved_dims.clone(),
        },
        l1_key: cache_key_str.clone(),
        l2_key: cache_key,
        entry_ttl,
    };
    let flight_state = state.clone();
    let (outcome, led) = tile_flights()
        .run(&cache_key_str, move || {
            render_and_cache_tile(flight_state, job)
        })
        .await;
    let outcome = outcome.unwrap_or_else(|| {
        Err(TileRenderError::Failed(
            "the render task stopped unexpectedly".to_string(),
        ))
    });

    match outcome {
        Ok(png_data) => {
            // Metrics and prefetch once per render, not once per waiting request
            if led {
                let layer_type = crate::metrics::LayerType::from_layer_and_style(layer, style);
                state
                    .metrics
                    .record_render_with_type(timer.elapsed_us(), true, layer_type)
                    .await;

                // Prefetch neighbors
                if state.optimization_config.prefetch_enabled
                    && z >= state.optimization_config.prefetch_min_zoom
                    && z <= state.optimization_config.prefetch_max_zoom
                {
                    spawn_tile_prefetch(
                        state.clone(),
                        PrefetchJob {
                            layer: layer.to_string(),
                            style: style.to_string(),
                            tile_matrix_set: tile_matrix_set.to_string(),
                            dims: resolved_dims.clone(),
                        },
                        coord,
                        state.prefetch_rings,
                    );
                }
            }

            let (output_data, content_type) = encode_tile(png_data, format).await;
            tile_response(
                output_data,
                content_type,
                selection,
                TILE_MAX_AGE_SECS,
                "MISS",
            )
        }
        Err(error) => {
            if led {
                state.metrics.record_render(timer.elapsed_us(), false).await;
            }
            if !matches!(error, TileRenderError::Busy) {
                error!(layer = %layer, error = ?error, "WMTS tile rendering failed");
            }
            render_error_response(&error, run.is_some())
        }
    }
}

/// Why a tile was not rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TileRenderError {
    /// The render pool and its queue are full.
    Busy,
    /// The renderer's error message (or a note that it panicked).
    Failed(String),
}

impl std::fmt::Display for TileRenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TileRenderError::Busy => f.write_str("the render pool is at capacity"),
            TileRenderError::Failed(message) => f.write_str(message),
        }
    }
}

/// The exception a failed render is answered with.
///
/// - pool saturated: 503 with `Retry-After`, so clients and the CDN back off
///   instead of the server queueing without bound;
/// - a named RUN that is advertised but does not hold the requested forecast
///   hour / level: a dimension-value error of the request (400);
/// - anything else: 500.
fn render_error_response(error: &TileRenderError, run_named: bool) -> Response {
    match error {
        TileRenderError::Busy => {
            let mut response = wmts_exception(
                "NoApplicableCode",
                "The server is rendering at capacity. Try again shortly.",
                StatusCode::SERVICE_UNAVAILABLE,
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
            response
        }
        TileRenderError::Failed(message) if run_named && message.starts_with("No data found") => {
            wmts_exception_with_locator(
                "InvalidParameterValue",
                message,
                Some("run"),
                StatusCode::BAD_REQUEST,
            )
        }
        TileRenderError::Failed(message) => wmts_exception(
            "NoApplicableCode",
            &format!("Rendering failed: {}", message),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// Everything a tile render needs, owned, so it can run on the render pool and
/// outlive the request that started it.
#[derive(Debug, Clone)]
pub(crate) struct OwnedTileRender {
    pub model: String,
    /// Canonical parameter name from the layer config.
    pub parameter: String,
    pub style: String,
    pub style_file: String,
    pub tile_matrix_set: String,
    pub coord: TileCoord,
    pub dims: ResolvedTileDims,
}

impl OwnedTileRender {
    fn as_render(&self) -> TileRender<'_> {
        TileRender {
            model: &self.model,
            parameter: &self.parameter,
            style: &self.style,
            style_file: &self.style_file,
            tile_matrix_set: &self.tile_matrix_set,
            coord: self.coord,
            dims: &self.dims,
        }
    }
}

/// [`render_tile_png`] on the render pool: bounded in number, and with the
/// renderer's CPU work on a blocking thread instead of an async worker. Every
/// tile render (GetTile, prefetch, warming) goes through this.
pub(crate) async fn render_tile_png_pooled(
    state: Arc<AppState>,
    tile: OwnedTileRender,
) -> Result<Vec<u8>, TileRenderError> {
    let rendered = RenderPool::global()
        .run(move || async move { render_tile_png(&state, &tile.as_render()).await })
        .await;
    match rendered {
        Ok(Ok(png)) => Ok(png),
        Ok(Err(message)) => Err(TileRenderError::Failed(message)),
        Err(PoolError::Busy) => Err(TileRenderError::Busy),
        Err(PoolError::Panicked) => {
            Err(TileRenderError::Failed("the renderer panicked".to_string()))
        }
    }
}

/// One tile to render and store.
struct TileRenderJob {
    tile: OwnedTileRender,
    l1_key: String,
    l2_key: storage::CacheKey,
    entry_ttl: Option<std::time::Duration>,
}

/// The renders in progress, by L1 key.
fn tile_flights() -> &'static SingleFlight<Result<bytes::Bytes, TileRenderError>> {
    static FLIGHTS: std::sync::OnceLock<SingleFlight<Result<bytes::Bytes, TileRenderError>>> =
        std::sync::OnceLock::new();
    FLIGHTS.get_or_init(SingleFlight::default)
}

/// Render a tile and store it in L1 and L2 (always as PNG). The body of a
/// single flight.
async fn render_and_cache_tile(
    state: Arc<AppState>,
    job: TileRenderJob,
) -> Result<bytes::Bytes, TileRenderError> {
    let l1_enabled = state.optimization_config.l1_cache_enabled;
    // A flight for this key may have landed between this request's cache
    // lookups and now.
    if l1_enabled {
        if let Some(tile) = state.tile_memory_cache.get(&job.l1_key).await {
            return Ok(tile);
        }
    }

    let png = bytes::Bytes::from(render_tile_png_pooled(state.clone(), job.tile).await?);

    if l1_enabled {
        state
            .tile_memory_cache
            .set(&job.l1_key, png.clone(), job.entry_ttl)
            .await;
    }
    let (l2_data, l2_key, entry_ttl) = (png.clone(), job.l2_key, job.entry_ttl);
    tokio::spawn(async move {
        let mut cache = state.cache.clone();
        let _ = cache.set(&l2_key, &l2_data, entry_ttl).await;
    });
    Ok(png)
}

// ============================================================================
// Tile rendering shared by GetTile, neighbour prefetch and startup warming
// ============================================================================

/// Lat/lon bounds `[min_lon, min_lat, max_lon, max_lat]` of a tile in its
/// TileMatrixSet: linear for `WorldCRS84Quad`, Web Mercator otherwise. The
/// index must have passed [`validate_tile_index`].
pub(crate) fn tile_latlon_bbox(tile_matrix_set: &str, coord: &TileCoord) -> [f32; 4] {
    let bbox = if tile_matrix_set == "WorldCRS84Quad" {
        // WorldCRS84Quad uses linear lat/lon mapping
        wgs84_tile_to_latlon_bounds(coord)
    } else {
        // WebMercatorQuad uses Mercator projection
        wms_common::tile::tile_to_latlon_bounds(coord)
    };
    [
        bbox.min_x as f32,
        bbox.min_y as f32,
        bbox.max_x as f32,
        bbox.max_y as f32,
    ]
}

/// Whether a model's wind barbs are drawn from speed + direction grids (NBM,
/// NDFD) instead of U/V components. Taken from the table the cache key's
/// version token uses, so the key always names the datasets that are drawn.
fn wind_barbs_use_speed_direction(model: &str) -> bool {
    wind_barb_components(model) != ["UGRD", "VGRD"]
}

/// One tile to render: a configured layer, a style, a tile of a matrix set and
/// the resolved dimensions.
#[derive(Clone, Copy)]
pub(crate) struct TileRender<'a> {
    pub model: &'a str,
    /// Canonical parameter name from the layer config.
    pub parameter: &'a str,
    pub style: &'a str,
    /// Style file of the layer (wind barb style file for `WIND_BARBS`).
    pub style_file: &'a str,
    pub tile_matrix_set: &'a str,
    pub coord: TileCoord,
    pub dims: &'a ResolvedTileDims,
}

/// Render a 256x256 PNG tile.
///
/// GetTile, neighbour prefetch and startup warming all render through this, with
/// the same [`ResolvedTileDims`] their cache key was built from. They used to
/// carry three copies of this dispatch that had drifted apart: prefetch
/// rendered Web Mercator bounds and no level for whatever matrix set and
/// dimensions the triggering request had, and knew a different list of
/// speed/direction models.
pub(crate) async fn render_tile_png(
    state: &AppState,
    tile: &TileRender<'_>,
) -> Result<Vec<u8>, String> {
    let TileRender {
        model,
        parameter,
        style,
        style_file,
        tile_matrix_set,
        coord,
        dims,
    } = *tile;
    let bbox_array = tile_latlon_bbox(tile_matrix_set, &coord);
    let elevation = dims.elevation.as_deref();

    // No explicit style: the layer may name a default style per level
    // (`level_styles`). Resolved here, with the level actually rendered, so
    // GetTile, prefetch and warming agree; the cache keys keep the requested
    // style name and already tell the levels apart.
    let level_style: Option<String> = state
        .layer_configs
        .read()
        .await
        .get_layer_by_param(model, parameter)
        .map(|l| l.effective_style(style, elevation).to_string());
    let style = level_style.as_deref().unwrap_or(style);

    // Row spacing of the requested tile: Mercator only for WebMercatorQuad. A
    // WorldCRS84Quad tile is linear in latitude (its bbox is too), so it must
    // not be resampled or positioned with Mercator rows.
    let tile_rows = crate::rendering::RowSpacing::for_tile_matrix_set(tile_matrix_set);

    if parameter == "WIND_BARBS" {
        // Check if model uses speed/direction (WSPD/WDIR) or U/V components (UGRD/VGRD)
        // NBM and NDFD use speed/direction, most other models use U/V components
        if wind_barbs_use_speed_direction(model) {
            crate::rendering::render_wind_barbs_speed_direction(
                &state.catalog,
                &state.grid_processor_factory,
                model,
                Some(tile_rows),
                256,
                256,
                bbox_array,
                dims.observation_time,
                dims.forecast_hour,
                dims.run,
                elevation,
                Some(style_file),
                None, // Use default style
            )
            .await
        } else {
            crate::rendering::render_wind_barbs_uv(
                &state.catalog,
                &state.grid_processor_factory,
                model,
                Some(tile_rows),
                256,
                256,
                bbox_array,
                dims.forecast_hour,
                dims.run,
                elevation,
                Some(style_file),
                None, // Use default style
            )
            .await
        }
    } else if style == "isolines" {
        crate::rendering::render_isolines_tile_with_level(
            &state.catalog,
            &state.grid_processor_factory,
            model,
            parameter,
            Some(coord),
            256,
            256,
            bbox_array,
            style_file,
            "isolines",
            dims.forecast_hour,
            dims.observation_time,
            dims.run,
            elevation,
            tile_rows.is_mercator(),
        )
        .await
    } else {
        // Check if model requires full grid reads (non-geographic projection)
        let requires_full_grid = state.model_dimensions.requires_full_grid(model);
        crate::rendering::render_weather_data(
            &state.catalog,
            &state.metrics,
            model,
            parameter,
            dims.forecast_hour,
            dims.observation_time,
            dims.run,
            elevation,
            256,
            256,
            Some(bbox_array),
            style_file,
            Some(style),
            tile_rows.is_mercator(),
            &state.grid_processor_factory,
            requires_full_grid,
        )
        .await
    }
}

// ============================================================================
// Tile Prefetching
// ============================================================================

/// The tiles in the `rings` rings around `center` that exist in the matrix of
/// `tile_matrix_set` at that zoom (`WorldCRS84Quad` is twice as wide as high).
fn get_tiles_in_rings(tile_matrix_set: &str, center: &TileCoord, rings: u32) -> Vec<TileCoord> {
    let z = center.z;
    let max_row = (1i64 << z) - 1;
    let max_col = if tile_matrix_set == "WorldCRS84Quad" {
        (1i64 << (z + 1)) - 1
    } else {
        max_row
    };
    let cx = center.x as i64;
    let cy = center.y as i64;

    let capacity = if rings == 0 {
        0
    } else {
        (rings * (rings + 1) * 4) as usize
    };
    let mut tiles = Vec::with_capacity(capacity);
    let mut push = |x: i64, y: i64| {
        if x >= 0 && x <= max_col && y >= 0 && y <= max_row {
            tiles.push(TileCoord::new(z, x as u32, y as u32));
        }
    };

    for ring in 1..=rings {
        let r = ring as i64;

        for dx in -r..=r {
            push(cx + dx, cy - r);
        }

        for dy in -r + 1..=r {
            push(cx + r, cy + dy);
        }

        // Bottom row from the corner next to the right column to the bottom-left
        // corner. (It used to run from `r` down to `-r + 1`: the bottom-right
        // corner was listed twice and the bottom-left one never.)
        for dx in (-r..r).rev() {
            push(cx + dx, cy + r);
        }

        for dy in (-r + 1..r).rev() {
            push(cx - r, cy + dy);
        }
    }

    tiles
}

/// What a prefetched neighbour shares with the request that triggered it:
/// everything but the tile index. A neighbour is only worth rendering if a
/// later request for it builds the same key, so it must be the same layer,
/// style, matrix set AND dimensions (with the default level resolved).
#[derive(Debug, Clone)]
struct PrefetchJob {
    layer: String,
    style: String,
    tile_matrix_set: String,
    dims: ResolvedTileDims,
}

fn spawn_tile_prefetch(state: Arc<AppState>, job: PrefetchJob, center: TileCoord, rings: u32) {
    let neighbors = get_tiles_in_rings(&job.tile_matrix_set, &center, rings);

    debug!(layer = %job.layer, z = center.z, x = center.x, y = center.y, tiles = neighbors.len(), "Spawning prefetch");

    let mut skipped = 0usize;
    for neighbor in neighbors {
        // Take the permit BEFORE spawning. Prefetch is best effort: when every
        // permit is in use the neighbour is dropped, not queued. Queueing meant
        // one task per neighbour per cache miss (24 at two rings) with nothing
        // bounding how many piled up behind the semaphore during a burst of
        // misses; only how many rendered at once was capped.
        let permit = match state.prefetch_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let state = state.clone();
        let job = job.clone();

        tokio::spawn(async move {
            // Held for the render: bounds concurrent prefetch renders, which
            // prevents MinIO connection exhaustion when many tiles miss cache
            // simultaneously (e.g., during time slider loops).
            let _permit = permit;
            prefetch_single_tile(state, &job, neighbor).await;
        });
    }
    if skipped > 0 {
        debug!(layer = %job.layer, skipped = skipped, "Prefetch busy, neighbours skipped");
    }
}

async fn prefetch_single_tile(state: Arc<AppState>, job: &PrefetchJob, coord: TileCoord) {
    let layer = job.layer.as_str();
    let style = job.style.as_str();
    let parts: Vec<&str> = layer.split('_').collect();
    let (model, mut parameter) = if parts.len() >= 2 {
        (parts[0], parts[1..].join("_").to_uppercase())
    } else {
        return;
    };

    // Resolve canonical parameter name and style file from layer config (see
    // wmts_get_tile for details). A layer that is not configured has no style
    // to render with. Prefetch is only reached after a successful render of
    // the same layer, so this is a config reload racing the prefetch; skip the
    // tile rather than panic.
    let (style_file, config_revision) = {
        let configs = state.layer_configs.read().await;
        match configs.get_layer_by_param(model, &parameter) {
            Some(lc) => {
                parameter = lc.parameter.clone();
                (
                    configs.get_style_path(lc),
                    configs.config_revision(model).to_string(),
                )
            }
            None => return,
        }
    };

    // The neighbour's key is the key GetTile will build for it: the triggering
    // request's dimensions (default level included), matrix set and style, and
    // the version token of the dataset those dimensions resolve to.
    let dims = job.dims.dims();
    let latest_version = if dims.needs_latest_lookup() {
        resolve_latest_version(
            &state.catalog,
            &state.latest_versions,
            model,
            &parameter,
            job.dims.forecast_hour,
            job.dims.elevation.as_deref(),
            job.dims.run,
        )
        .await
    } else {
        None
    };
    let TileCachePlan {
        dimension_suffix,
        entry_ttl,
        ..
    } = job.dims.cache_plan(latest_version.as_ref());

    let TileCacheKeys {
        l1: cache_key_str,
        l2: cache_key,
    } = tile_cache_keys(
        &job.tile_matrix_set,
        layer,
        style,
        coord.z,
        coord.x,
        coord.y,
        dimension_suffix.as_deref(),
        &style_file,
        &config_revision,
    );

    {
        let mut cache = state.cache.clone();
        if let Ok(Some(_)) = cache.get(&cache_key).await {
            return;
        }
    }

    // Through the same single flight as GetTile: a request for this neighbour
    // that arrives while it is being prefetched waits for this render instead
    // of starting its own, and the tile lands in L1 as well as L2. When the
    // render pool is saturated the neighbour is simply not prefetched.
    let render = TileRenderJob {
        tile: OwnedTileRender {
            model: model.to_string(),
            parameter,
            style: style.to_string(),
            style_file,
            tile_matrix_set: job.tile_matrix_set.clone(),
            coord,
            dims: job.dims.clone(),
        },
        l1_key: cache_key_str.clone(),
        l2_key: cache_key,
        entry_ttl,
    };
    let _ = tile_flights()
        .run(&cache_key_str, move || render_and_cache_tile(state, render))
        .await;
}

// ============================================================================
// WMTS Capabilities XML Builder (Legacy - kept for reference)
// ============================================================================

fn build_tile_matrices() -> String {
    (0..=MAX_TILE_MATRIX)
        .map(|z| {
            let n = 2u32.pow(z);
            let scale = 559082264.0287178 / (n as f64);
            let max_extent = 20037508.342789244;
            format!(
                r#"      <TileMatrix>
        <ows:Identifier>{}</ows:Identifier>
        <ScaleDenominator>{}</ScaleDenominator>
        <TopLeftCorner>{} {}</TopLeftCorner>
        <TileWidth>256</TileWidth>
        <TileHeight>256</TileHeight>
        <MatrixWidth>{}</MatrixWidth>
        <MatrixHeight>{}</MatrixHeight>
      </TileMatrix>"#,
                z, scale, -max_extent, max_extent, n, n
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build TileMatrix elements for WorldCRS84Quad TileMatrixSet.
/// WorldCRS84Quad uses 2:1 aspect ratio: matrix_width = 2^(z+1), matrix_height = 2^z
///
/// Taken from `wms_common::tile::wgs84_tile_matrix_set`, the same definition
/// the served tile bounds (`wgs84_tile_to_latlon_bounds`) are tested against,
/// so the advertised ScaleDenominator cannot drift from the tiles: level 0 is
/// two 256 px tiles across 360 degrees = 0.703125 deg/px = 279541132.0143589.
fn build_wgs84_tile_matrices() -> String {
    wms_common::tile::wgs84_tile_matrix_set()
        .tile_matrices
        .iter()
        .take(MAX_TILE_MATRIX as usize + 1)
        .map(|m| {
            let (z, scale, n_cols, n_rows) = (
                &m.identifier,
                m.scale_denominator,
                m.matrix_width,
                m.matrix_height,
            );
            format!(
                r#"      <TileMatrix>
        <ows:Identifier>{}</ows:Identifier>
        <ScaleDenominator>{}</ScaleDenominator>
        <TopLeftCorner>-180.0 90.0</TopLeftCorner>
        <TileWidth>256</TileWidth>
        <TileHeight>256</TileHeight>
        <MatrixWidth>{}</MatrixWidth>
        <MatrixHeight>{}</MatrixHeight>
      </TileMatrix>"#,
                z, scale, n_cols, n_rows
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build WMTS capabilities XML from layer configs (config-driven approach).
/// Only includes layers that have data available in the catalog.
///
/// `allowed`: when `Some`, only those canonical layer names (`{model}_{PARAM}`)
/// are emitted. Component layers that a requested composite (WIND_BARBS) is
/// derived from are still read from `param_availability`, just not emitted.
fn build_wmts_capabilities_xml_v2(
    layer_configs: &LayerConfigRegistry,
    param_availability: &HashMap<String, ParameterAvailability>,
    dimension_registry: &ModelDimensionRegistry,
    allowed: Option<&std::collections::HashSet<String>>,
) -> CapabilitiesDoc {
    let mut all_layers: Vec<String> = Vec::new();
    let mut emitted: Vec<String> = Vec::new();

    for model_id in layer_configs.models() {
        let Some(model_config) = layer_configs.get_model(model_id) else {
            continue;
        };

        let is_observational = dimension_registry.is_observation(model_id);

        // Track availability for composite layer validation (e.g., WIND_BARBS)
        // Some models use UGRD/VGRD (GFS, HRRR), others use WSPD/WDIR (NDFD)
        let mut ugrd_availability: Option<&ParameterAvailability> = None;
        let mut vgrd_availability: Option<&ParameterAvailability> = None;
        let mut wspd_availability: Option<&ParameterAvailability> = None;
        let mut wdir_availability: Option<&ParameterAvailability> = None;

        for layer in &model_config.layers {
            // Skip composite layers for now - handle them after regular layers
            if layer.composite {
                continue;
            }

            let key = format!("{}_{}", model_id, layer.parameter);
            let Some(availability) = param_availability.get(&key) else {
                // No data for this layer - skip it
                continue;
            };

            // Track wind component availability for wind barbs
            match layer.parameter.as_str() {
                "UGRD" => ugrd_availability = Some(availability),
                "VGRD" => vgrd_availability = Some(availability),
                "WSPD" | "WIND" => wspd_availability = Some(availability),
                "WDIR" => wdir_availability = Some(availability),
                _ => {}
            }

            // Filtered request: component layers were tracked above (a requested
            // WIND_BARBS needs them) but are only emitted if asked for.
            if allowed.is_some_and(|a| !a.contains(&key)) {
                continue;
            }

            // Config text goes into the document escaped: a title such as
            // "Wind & Gust" or a level with '<' must not break the XML.
            let layer_id = xml_escape(&key).into_owned();
            let layer_title =
                xml_escape(&format!("{} - {}", model_config.display_name, layer.title))
                    .into_owned();

            // Build dimensions for this specific layer
            let time_dimensions = build_layer_time_dimensions_wmts(availability, is_observational);
            let elevation_dim =
                build_layer_elevation_dimension_wmts(&availability.levels, Some(layer));

            // Get styles from style file; isDefault marks the layer's
            // per-level default style for its default level
            let style_path = layer_configs.get_style_path(layer);
            let styles = super::common::get_wmts_styles_xml_for_layer(&style_path, Some(layer));

            // Build bounding box
            let (west, east, south, north) = normalize_bbox_wmts(&availability.bbox);

            // Per WMTS schema (wmtsGetCapabilities_response.xsd), Layer element order:
            // Title, Abstract, Keywords, WGS84BoundingBox, BoundingBox, Identifier, Metadata,
            // Style, Format, InfoFormat, Dimension, TileMatrixSetLink, ResourceURL
            all_layers.push(format!(
                r#"    <Layer>
      <ows:Title>{}</ows:Title>
      <ows:Identifier>{}</ows:Identifier>
      <ows:WGS84BoundingBox>
        <ows:LowerCorner>{} {}</ows:LowerCorner>
        <ows:UpperCorner>{} {}</ows:UpperCorner>
      </ows:WGS84BoundingBox>
{}
      <Format>image/png</Format>
      <Format>image/jpeg</Format>
      <Format>image/webp</Format>
{}{}
      <TileMatrixSetLink>
        <TileMatrixSet>WebMercatorQuad</TileMatrixSet>
      </TileMatrixSetLink>
      <TileMatrixSetLink>
        <TileMatrixSet>WorldCRS84Quad</TileMatrixSet>
      </TileMatrixSetLink>
      <ResourceURL format="image/png" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.png{dims}"/>
      <ResourceURL format="image/jpeg" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.jpg{dims}"/>
      <ResourceURL format="image/webp" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.webp{dims}"/>
    </Layer>"#,
                layer_title, layer_id,
                west, south, east, north,
                styles,
                time_dimensions, elevation_dim,
                layer_id, layer_id, layer_id,
                // Service URL: a placeholder, filled per request (fill_base_url)
                base = BASE_URL_PLACEHOLDER,
                // The declared dimensions, as query variables of the template
                dims = resource_url_dimension_query(is_observational, !elevation_dim.is_empty())
            ));
            emitted.push(key);
        }

        // Handle WIND_BARBS composite layer
        // Check for either UGRD/VGRD (traditional models) or WSPD/WDIR (NDFD-style models)
        // Note: WDIR may not have its own layer in the config (it's only useful combined with WSPD),
        // so we also check param_availability directly
        let wdir_key = format!("{}_WDIR", model_id);
        let wdir_from_db = param_availability.get(&wdir_key);
        let effective_wdir = wdir_availability.or(wdir_from_db);

        let wind_components: Option<(&ParameterAvailability, &ParameterAvailability)> =
            if let (Some(ugrd), Some(vgrd)) = (ugrd_availability, vgrd_availability) {
                Some((ugrd, vgrd))
            } else if let (Some(wspd), Some(wdir)) = (wspd_availability, effective_wdir) {
                Some((wspd, wdir))
            } else {
                None
            };

        let wind_barbs_name = format!("{}_WIND_BARBS", model_id);
        let wind_barbs_wanted = allowed.is_none_or(|a| a.contains(&wind_barbs_name));

        if let (Some((wind1, wind2)), true) = (wind_components, wind_barbs_wanted) {
            // Find common levels between the two wind components
            let common_levels: Vec<String> = wind1
                .levels
                .iter()
                .filter(|l| wind2.levels.contains(l))
                .cloned()
                .collect();

            // Find common times between the two wind components
            let common_times: Vec<String> = wind1
                .times
                .iter()
                .filter(|t| wind2.times.contains(t))
                .cloned()
                .collect();

            // Find common forecast hours
            let common_forecast_hours: Vec<i32> = wind1
                .forecast_hours
                .iter()
                .filter(|h| wind2.forecast_hours.contains(h))
                .copied()
                .collect();

            // Only include WIND_BARBS if there's common data
            if !common_times.is_empty() && (!common_levels.is_empty() || is_observational) {
                let wind_availability = ParameterAvailability {
                    times: common_times,
                    forecast_hours: common_forecast_hours,
                    levels: common_levels,
                    bbox: wind1.bbox.clone(),
                };

                let layer_id = xml_escape(&wind_barbs_name).into_owned();
                let time_dimensions =
                    build_layer_time_dimensions_wmts(&wind_availability, is_observational);
                let elevation_dim = build_layer_elevation_dimension_wmts(
                    &wind_availability.levels,
                    model_config.get_layer_by_parameter("WIND_BARBS"),
                );

                let (west, east, south, north) = normalize_bbox_wmts(&wind1.bbox);

                // Per WMTS schema, Dimension comes before TileMatrixSetLink
                all_layers.push(format!(
                    r#"    <Layer>
      <ows:Title>{} - Wind Barbs</ows:Title>
      <ows:Identifier>{}</ows:Identifier>
      <ows:WGS84BoundingBox>
        <ows:LowerCorner>{} {}</ows:LowerCorner>
        <ows:UpperCorner>{} {}</ows:UpperCorner>
      </ows:WGS84BoundingBox>
      <Style isDefault="true"><ows:Title>Default</ows:Title><ows:Identifier>default</ows:Identifier></Style>
      <Format>image/png</Format>
      <Format>image/jpeg</Format>
      <Format>image/webp</Format>
{}{}
      <TileMatrixSetLink><TileMatrixSet>WebMercatorQuad</TileMatrixSet></TileMatrixSetLink>
      <TileMatrixSetLink><TileMatrixSet>WorldCRS84Quad</TileMatrixSet></TileMatrixSetLink>
      <ResourceURL format="image/png" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.png{dims}"/>
      <ResourceURL format="image/jpeg" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.jpg{dims}"/>
      <ResourceURL format="image/webp" resourceType="tile" template="{base}/wmts/rest/{}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.webp{dims}"/>
    </Layer>"#,
                    xml_escape(&model_config.display_name), layer_id,
                    west, south, east, north,
                    time_dimensions, elevation_dim,
                    layer_id, layer_id, layer_id,
                    base = BASE_URL_PLACEHOLDER,
                    dims = resource_url_dimension_query(is_observational, !elevation_dim.is_empty())
                ));
                emitted.push(wind_barbs_name);
            }
        }
    }

    let layers = all_layers.join("\n");
    let webmercator_tile_matrices = build_tile_matrices();
    let wgs84_tile_matrices = build_wgs84_tile_matrices();

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Capabilities xmlns="http://www.opengis.net/wmts/1.0"
    xmlns:ows="http://www.opengis.net/ows/1.1"
    xmlns:xlink="http://www.w3.org/1999/xlink"
    xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
    xsi:schemaLocation="http://www.opengis.net/wmts/1.0 http://schemas.opengis.net/wmts/1.0/wmtsGetCapabilities_response.xsd"
    version="1.0.0">
  <ows:ServiceIdentification>
    <ows:Title>Weather WMTS Service</ows:Title>
    <ows:ServiceType>OGC WMTS</ows:ServiceType>
    <ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion>
  </ows:ServiceIdentification>
  <ows:ServiceProvider>
    <ows:ProviderName>Weather WMS Service</ows:ProviderName>
    <ows:ServiceContact/>
  </ows:ServiceProvider>
  <ows:OperationsMetadata>
    <ows:Operation name="GetCapabilities">
      <ows:DCP><ows:HTTP><ows:Get xlink:href="{base}/wmts?"/></ows:HTTP></ows:DCP>
      <ows:Constraint name="GetEncoding">
        <ows:AllowedValues>
          <ows:Value>KVP</ows:Value>
        </ows:AllowedValues>
      </ows:Constraint>
    </ows:Operation>
    <ows:Operation name="GetTile">
      <ows:DCP><ows:HTTP><ows:Get xlink:href="{base}/wmts?"/></ows:HTTP></ows:DCP>
      <ows:Constraint name="GetEncoding">
        <ows:AllowedValues>
          <ows:Value>KVP</ows:Value>
        </ows:AllowedValues>
      </ows:Constraint>
    </ows:Operation>
  </ows:OperationsMetadata>
  <Contents>
{}
    <TileMatrixSet>
      <ows:Identifier>WebMercatorQuad</ows:Identifier>
      <ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>
{}
    </TileMatrixSet>
    <TileMatrixSet>
      <ows:Identifier>WorldCRS84Quad</ows:Identifier>
      <ows:SupportedCRS>urn:ogc:def:crs:OGC:1.3:CRS84</ows:SupportedCRS>
{}
    </TileMatrixSet>
  </Contents>
</Capabilities>"#,
        layers,
        webmercator_tile_matrices,
        wgs84_tile_matrices,
        base = BASE_URL_PLACEHOLDER
    );

    CapabilitiesDoc {
        xml,
        layers: emitted,
    }
}

/// The dimension part of a RESTful `ResourceURL` template (WX-052): the
/// dimensions the layer declares, as query variables named like their
/// `<Dimension>` identifiers, e.g. `?run={run}&amp;forecast={forecast}&amp;elevation={elevation}`
/// (`?time={time}` for an observation layer). Already XML-escaped for the
/// `template` attribute. These are the query parameters the REST handler reads.
///
/// Without them a template-following client had no way to select a time or
/// level and always got the latest run at the default level. A client that
/// substitutes the advertised `<Default>` values sends `time=default` /
/// `run=default` (see [`WMTS_LATEST_DEFAULT`]), which the handlers treat as
/// "latest": such tiles keep the short "latest" Cache-Control.
fn resource_url_dimension_query(is_observational: bool, has_elevation: bool) -> String {
    let mut names: Vec<&str> = if is_observational {
        vec!["time"]
    } else {
        vec!["run", "forecast"]
    };
    if has_elevation {
        names.push("elevation");
    }
    let query = names
        .iter()
        .map(|name| format!("{name}={{{name}}}"))
        .collect::<Vec<_>>()
        .join("&amp;");
    format!("?{query}")
}

/// `<Default>` of the WMTS `time` and `run` dimensions: the keyword `default`,
/// which every tile route resolves to the newest scan / run.
///
/// It used to be the newest concrete value at the time the document was built.
/// With the dimensions in the `ResourceURL` templates, a client substituting
/// that value would pin every tile to it: long-lived tiles instead of "latest"
/// ones, and `400 RUN/TIME is not valid` from a client holding a capabilities
/// document older than the retention of that run or scan (MRMS scans rotate
/// every 2 minutes). The concrete values stay listed as `<Value>`s for clients
/// that select a time. WMS capabilities are built by a separate function
/// (`handlers::wms::build_layer_dimensions_xml`) and keep concrete defaults.
const WMTS_LATEST_DEFAULT: &str = "default";

/// Build time dimension XML for a WMTS layer based on actual data availability.
fn build_layer_time_dimensions_wmts(
    availability: &ParameterAvailability,
    is_observational: bool,
) -> String {
    if is_observational {
        let time_values = if availability.times.is_empty() {
            "        <Value>latest</Value>".to_string()
        } else {
            availability
                .times
                .iter()
                .map(|v| format!("        <Value>{}</Value>", xml_escape(&v.to_string())))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // `default` = the newest scan, whenever the tile is requested
        let default = WMTS_LATEST_DEFAULT;
        format!(
            r#"      <Dimension>
        <ows:Identifier>time</ows:Identifier>
        <Default>{}</Default>
{}
      </Dimension>"#,
            xml_escape(default),
            time_values
        )
    } else {
        let run_values = if availability.times.is_empty() {
            "        <Value>latest</Value>".to_string()
        } else {
            availability
                .times
                .iter()
                .map(|v| format!("        <Value>{}</Value>", xml_escape(&v.to_string())))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // `default` = the newest run that has the forecast hour
        let run_default = WMTS_LATEST_DEFAULT;

        let forecast_values = if availability.forecast_hours.is_empty() {
            "        <Value>0</Value>".to_string()
        } else {
            availability
                .forecast_hours
                .iter()
                .map(|v| format!("        <Value>{}</Value>", xml_escape(&v.to_string())))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let forecast_default = availability.forecast_hours.first().unwrap_or(&0);

        format!(
            r#"      <Dimension>
        <ows:Identifier>run</ows:Identifier>
        <Default>{}</Default>
{}
      </Dimension>
      <Dimension>
        <ows:Identifier>forecast</ows:Identifier>
        <Default>{}</Default>
{}
      </Dimension>"#,
            xml_escape(run_default),
            run_values,
            forecast_default,
            forecast_values
        )
    }
}

/// Build elevation dimension XML for WMTS layer.
///
/// `<Default>` is the level a request without `elevation` is really answered
/// with - the configured default level of `layer` - when the catalog holds it.
fn build_layer_elevation_dimension_wmts(
    levels: &[String],
    layer: Option<&crate::layer_config::LayerConfig>,
) -> String {
    if levels.len() <= 1 {
        return String::new();
    }

    let mut sorted = levels.to_vec();
    sorted.sort_by(|a, b| {
        let av = a.replace(" mb", "").parse::<i32>().unwrap_or(9999);
        let bv = b.replace(" mb", "").parse::<i32>().unwrap_or(9999);
        bv.cmp(&av)
    });

    let values = sorted
        .iter()
        .map(|v| format!("        <Value>{}</Value>", xml_escape(&v.to_string())))
        .collect::<Vec<_>>()
        .join("\n");
    let default = layer
        .and_then(|l| l.advertised_default_level(&sorted))
        .or(sorted.first().map(|s| s.as_str()))
        .unwrap_or("");

    format!(
        r#"
      <Dimension>
        <ows:Identifier>elevation</ows:Identifier>
        <Default>{}</Default>
{}
      </Dimension>"#,
        xml_escape(default),
        values
    )
}

/// Normalize bounding box longitude to -180/180 for WMTS.
fn normalize_bbox_wmts(bbox: &wms_common::BoundingBox) -> (f64, f64, f64, f64) {
    let (west, east) = if bbox.min_x == 0.0 && bbox.max_x == 360.0 {
        (-180.0, 180.0)
    } else {
        let w = if bbox.min_x > 180.0 {
            bbox.min_x - 360.0
        } else {
            bbox.min_x
        };
        let e = if bbox.max_x > 180.0 {
            bbox.max_x - 360.0
        } else {
            bbox.max_x
        };
        (w, e)
    };
    (west, east, bbox.min_y, bbox.max_y)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile_version::{LatestVersion, TileRequestDims};
    use wms_common::cache_control::LATEST_MAX_AGE_SECS;

    // ---- Render pool, single flight, formats (WX-058) ----

    #[tokio::test]
    async fn render_failures_map_to_503_400_and_500() {
        let busy = render_error_response(&TileRenderError::Busy, false);
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers().get(header::RETRY_AFTER).unwrap(), "1");

        let no_data = TileRenderError::Failed(
            "No data found for gfs/TMP in run 2026-12-01T00:00:00Z at hour 384".to_string(),
        );
        let resp = render_error_response(&no_data, true);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(r#"locator="run""#), "{text}");
        // without a named run the same message is the server's problem
        assert_eq!(
            render_error_response(&no_data, false).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let panicked = TileRenderError::Failed("the renderer panicked".to_string());
        assert_eq!(
            render_error_response(&panicked, true).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// The cache-hit hot path: a PNG tile is handed on as the very buffer the
    /// cache holds (no copy, no pool); JPEG / WebP are transcoded.
    #[tokio::test]
    async fn a_png_hit_is_served_from_the_cached_buffer_and_other_formats_are_transcoded() {
        let png = bytes::Bytes::from(super::super::common::generate_placeholder_image(8, 8));
        let (out, content_type) = encode_tile(png.clone(), "image/png").await;
        assert_eq!(content_type, "image/png");
        assert_eq!(out.as_ptr(), png.as_ptr(), "the PNG was copied");

        let (webp, content_type) = encode_tile(png.clone(), "image/webp").await;
        assert_eq!(content_type, "image/webp");
        assert_eq!(&webp[0..4], b"RIFF");
        let (jpeg, content_type) = encode_tile(png.clone(), "image/jpeg").await;
        assert_eq!(content_type, "image/jpeg");
        assert_eq!(&jpeg[0..2], &[0xFF, 0xD8]);
        // a tile that cannot be transcoded still goes out, as what it is
        let broken = bytes::Bytes::from_static(b"not a png");
        let (out, content_type) = encode_tile(broken.clone(), "image/webp").await;
        assert_eq!((out, content_type), (broken, "image/png"));
    }

    /// GetTile's miss path, with the real flight map and the real job
    /// plumbing but a counted render: concurrent identical misses share one
    /// result and every waiter gets the same bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_misses_for_one_tile_share_one_render() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let renders = Arc::new(AtomicUsize::new(0));
        let key = "WebMercatorQuad:test_SINGLEFLIGHT:default:3_2_1:t6.g4.s00000000";
        let mut requests = Vec::new();
        for _ in 0..12 {
            let renders = renders.clone();
            requests.push(tokio::spawn(async move {
                tile_flights()
                    .run(key, move || async move {
                        RenderPool::global()
                            .run_blocking(move || {
                                renders.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(std::time::Duration::from_millis(40));
                                bytes::Bytes::from_static(b"png")
                            })
                            .await
                            .map_err(|_| TileRenderError::Busy)
                    })
                    .await
            }));
        }
        let mut leaders = 0;
        for request in requests {
            let (outcome, led) = request.await.unwrap();
            assert_eq!(outcome, Some(Ok(bytes::Bytes::from_static(b"png"))));
            leaders += usize::from(led);
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert_eq!(leaders, 1);
    }

    // ---- VERSION / AcceptVersions / unsupported operations (WX-041) ----

    #[test]
    fn version_and_accept_versions_are_checked() {
        // GetCapabilities negotiates through AcceptVersions
        assert_eq!(check_wmts_version("GetCapabilities", None, None), Ok(()));
        assert_eq!(
            check_wmts_version("getcapabilities", None, Some("1.0.0")),
            Ok(())
        );
        assert_eq!(
            check_wmts_version("GetCapabilities", None, Some("2.0.0, 1.0.0")),
            Ok(())
        );
        let e = check_wmts_version("GetCapabilities", None, Some("2.0.0,1.1.0")).unwrap_err();
        assert_eq!(
            (e.code, e.locator),
            ("VersionNegotiationFailed", "acceptversions")
        );
        // a stray VERSION on GetCapabilities is not a WMTS parameter: ignored
        assert_eq!(
            check_wmts_version("GetCapabilities", Some("9.9.9"), None),
            Ok(())
        );

        // GetTile: VERSION must be 1.0.0 when sent
        assert_eq!(check_wmts_version("GetTile", Some("1.0.0"), None), Ok(()));
        assert_eq!(check_wmts_version("GetTile", None, None), Ok(()));
        let e = check_wmts_version("GetTile", Some("2.0.0"), None).unwrap_err();
        assert_eq!((e.code, e.locator), ("InvalidParameterValue", "version"));
        // AcceptVersions means nothing on GetTile
        assert_eq!(
            check_wmts_version("GetTile", Some("1.0.0"), Some("2.0.0")),
            Ok(())
        );

        let p = WmtsKvpParams::from_query_string("version=1.0.0&AcceptVersions=1.0.0,2.0.0");
        assert_eq!(p.version.as_deref(), Some("1.0.0"));
        assert_eq!(p.accept_versions.as_deref(), Some("1.0.0,2.0.0"));
    }

    /// GetFeatureInfo is a WMTS operation this server does not implement:
    /// OperationNotSupported / 501, not "invalid REQUEST value".
    #[test]
    fn getfeatureinfo_is_operation_not_supported() {
        let source = include_str!("wmts.rs");
        let handler = &source[source.find("pub async fn wmts_kvp_handler").unwrap()..];
        let handler = &handler[..handler.find("pub async fn wmts_rest_handler").unwrap()];
        let arm = &handler[handler.find(r#""GETFEATUREINFO" =>"#).expect("arm")..];
        let arm = &arm[..arm.find(r#""GETCAPABILITIES" =>"#).unwrap()];
        assert!(arm.contains(r#""OperationNotSupported""#));
        assert!(arm.contains("StatusCode::NOT_IMPLEMENTED"));
    }

    // ---- Request dimensions (WX-055, WX-028, WX-031) ----

    fn requested(
        time: Option<&str>,
        run: Option<&str>,
        forecast: Option<&str>,
        elevation: Option<&str>,
    ) -> DimensionParams {
        DimensionParams {
            time: time.map(str::to_string),
            run: run.map(str::to_string),
            forecast: forecast.map(str::to_string),
            elevation: elevation.map(str::to_string),
        }
    }

    fn gfs_availability() -> ParameterAvailability {
        ParameterAvailability {
            times: vec![
                "2026-12-01T06:00:00Z".to_string(),
                "2026-12-01T00:00:00Z".to_string(),
            ],
            forecast_hours: vec![0, 3],
            levels: vec!["2 m above ground".to_string(), "500 mb".to_string()],
            bbox: wms_common::BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
        }
    }

    /// WX-028: RUN names the model run that is drawn. It must be an advertised
    /// run, in any ISO spelling, on every route (they share this function).
    #[test]
    fn run_selects_an_advertised_model_run() {
        let r = registry();
        let a = gfs_availability();
        let resolve = |run: Option<&str>, forecast: Option<&str>| {
            resolve_tile_dimensions(
                "gfs_TMP",
                "gfs",
                &r,
                &requested(None, run, forecast, None),
                Some(&a),
            )
        };
        let older = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        for spelling in [
            "2026-12-01T00:00:00Z",
            "2026-12-01T00:00:00.000Z",
            "2026-12-01T01:00:00+01:00",
        ] {
            let d = resolve(Some(spelling), Some("3")).unwrap();
            assert_eq!(
                (d.run, d.forecast_hour),
                (Some(older), Some(3)),
                "{spelling}"
            );
        }
        // no RUN, or a keyword: the server picks the newest run with the hour
        for keyword in [None, Some("latest"), Some("default"), Some("")] {
            assert_eq!(
                resolve(keyword, Some("3")).unwrap().run,
                None,
                "{keyword:?}"
            );
        }
        // not an advertised run
        let e = resolve(Some("2026-11-30T18:00:00Z"), None).unwrap_err();
        assert_eq!(e.locator, "run");
        // not a run at all
        let e = resolve(Some("yesterday"), None).unwrap_err();
        assert_eq!(e.locator, "run");
        // RUN on an observation layer is not one of its dimensions: ignored
        let d = resolve_tile_dimensions(
            "mrms_REFL",
            "mrms",
            &r,
            &requested(None, Some("2026-11-30T18:00:00Z"), None, None),
            Some(&a),
        )
        .unwrap();
        assert_eq!(d.run, None);
    }

    /// WX-031 / WX-041: a FORECAST or ELEVATION value is checked, not dropped.
    #[test]
    fn forecast_and_elevation_values_are_validated() {
        let r = registry();
        let a = gfs_availability();
        let resolve =
            |forecast: Option<&str>, elevation: Option<&str>, a: Option<&ParameterAvailability>| {
                resolve_tile_dimensions(
                    "gfs_TMP",
                    "gfs",
                    &r,
                    &requested(None, None, forecast, elevation),
                    a,
                )
            };
        // malformed FORECAST is rejected with or without the catalog (it used
        // to skip validation and select the default hour)
        for bad in ["six", "6.5", "-3", "PT6H"] {
            for availability in [None, Some(&a)] {
                let e = resolve(Some(bad), None, availability).unwrap_err();
                assert_eq!(e.locator, "forecast", "FORECAST={bad}");
            }
        }
        assert_eq!(
            resolve(Some("3"), None, Some(&a)).unwrap().forecast_hour,
            Some(3)
        );
        assert_eq!(
            resolve(Some("default"), None, Some(&a))
                .unwrap()
                .forecast_hour,
            None
        );
        assert_eq!(
            resolve(Some("6"), None, Some(&a)).unwrap_err().locator,
            "forecast"
        );
        // ELEVATION resolves to the catalog's spelling; `default` is the default
        // level on every route (REST / XYZ used to pass the word to the catalog)
        assert_eq!(
            resolve(None, Some("2_M_above_ground"), Some(&a))
                .unwrap()
                .elevation
                .as_deref(),
            Some("2 m above ground")
        );
        for keyword in ["default", "DEFAULT", ""] {
            assert_eq!(
                resolve(None, Some(keyword), Some(&a)).unwrap().elevation,
                None
            );
            assert_eq!(resolve(None, Some(keyword), None).unwrap().elevation, None);
        }
        assert_eq!(
            resolve(None, Some("850 mb"), Some(&a)).unwrap_err().locator,
            "elevation"
        );
        // nothing to validate against: values pass through
        assert_eq!(
            resolve(Some("6"), Some("850 mb"), None).unwrap(),
            TileDimensions {
                forecast_hour: Some(6),
                observation_time: None,
                run: None,
                elevation: Some("850 mb".to_string()),
                time_match: TimeMatch::Exact,
            }
        );
        assert_eq!(named_dimension(Some("latest")), None);
        assert_eq!(named_dimension(Some("3")), Some("3"));
    }

    /// WX-035: an explicit TIME is checked against the layer's times on every
    /// route, and only a request that names an existing scan is long-lived.
    #[test]
    fn an_explicit_time_must_be_near_a_scan_and_is_long_lived_only_if_exact() {
        let r = registry();
        let a = ParameterAvailability {
            times: vec![
                "2026-03-11T16:34:00Z".to_string(),
                "2026-03-11T16:32:00Z".to_string(),
            ],
            forecast_hours: vec![0],
            levels: vec![],
            bbox: wms_common::BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
        };
        let at = |s: &str| parse_iso8601_timestamp(s).unwrap();
        let resolve = |time: &str, a: Option<&ParameterAvailability>| {
            resolve_tile_dimensions(
                "mrms_REFL",
                "mrms",
                &r,
                &requested(Some(time), None, None, None),
                a,
            )
        };
        let max_age = |d: &TileDimensions| {
            let plan = ResolvedTileDims::for_request(
                true,
                d.observation_time,
                d.run,
                d.forecast_hour,
                None,
                None,
            )
            .with_time_match(d.time_match)
            .cache_plan(None);
            let resp = tile_response(
                vec![0],
                "image/png",
                plan.selection,
                TILE_MAX_AGE_SECS,
                "MISS",
            );
            (cache_control(&resp).to_string(), plan.entry_ttl.is_some())
        };

        // an advertised scan: the URL names what it returns
        let exact = resolve("2026-03-11T16:34:00Z", Some(&a)).unwrap();
        assert_eq!(exact.time_match, TimeMatch::Exact);
        assert_eq!(max_age(&exact), ("max-age=3600".to_string(), false));

        // the next scan's minute, not ingested yet: answered with the nearest
        // scan, keyed as that scan, and NOT cacheable for an hour
        let early = resolve("2026-03-11T16:36:00Z", Some(&a)).unwrap();
        assert_eq!(early.observation_time, Some(at("2026-03-11T16:34:00Z")));
        assert_eq!(early.time_match, TimeMatch::Snapped);
        assert_eq!(max_age(&early), ("max-age=60".to_string(), false));

        // nowhere near a scan (2030, or last year): an error, not the newest scan
        for far in [
            "2030-01-01T00:00:00Z",
            "2025-03-11T16:34:00Z",
            "2026-03-11T16:36:01Z",
        ] {
            assert_eq!(resolve(far, Some(&a)).unwrap_err().locator, "time", "{far}");
        }
        // the times could not be read: passed through, short-lived everywhere
        let unverified = resolve("2026-03-11T16:36:00Z", None).unwrap();
        assert_eq!(
            unverified.observation_time,
            Some(at("2026-03-11T16:36:00Z"))
        );
        assert_eq!(unverified.time_match, TimeMatch::Unverified);
        assert_eq!(max_age(&unverified), ("max-age=60".to_string(), true));
        // keywords and a missing TIME are the latest scan
        for keyword in ["latest", "current", "default", ""] {
            let d = resolve(keyword, Some(&a)).unwrap();
            assert_eq!((d.observation_time, d.time_match), (None, TimeMatch::Exact));
        }
        assert_eq!(resolve("16:34", Some(&a)).unwrap_err().locator, "time");
    }

    #[tokio::test]
    async fn dimension_errors_are_400_invalid_parameter_value_with_a_locator() {
        let resp = TileDimensionError {
            locator: "run",
            message: "RUN 'x' is not valid".to_string(),
        }
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("InvalidParameterValue") && text.contains(r#"locator="run""#),
            "{text}"
        );
    }

    /// The KVP route reads a dimension under its identifier, and under the
    /// WMS `DIM_` spelling.
    #[test]
    fn kvp_dimensions_accept_the_dim_prefix() {
        let p = WmtsKvpParams::from_query_string("dim_run=2026-12-01T00:00:00Z&DIM_FORECAST=3");
        assert_eq!(p.run.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(p.forecast.as_deref(), Some("3"));
        let p = WmtsKvpParams::from_query_string("run=latest&dim_run=2026-12-01T00:00:00Z");
        assert_eq!(p.run.as_deref(), Some("latest"));
    }

    // ---- Neighbour prefetch (WX-053) ----

    /// Prefetch walks the matrix of the request's TileMatrixSet, which is twice
    /// as wide as high for WorldCRS84Quad. It used to assume a square matrix,
    /// so the eastern half of a CRS84 level was never a neighbour.
    #[test]
    fn prefetch_neighbours_exist_in_the_requests_matrix_set() {
        // z2: WebMercatorQuad is 4 x 4, WorldCRS84Quad is 8 x 4
        let east_edge = TileCoord::new(2, 3, 1);
        let mercator = get_tiles_in_rings("WebMercatorQuad", &east_edge, 1);
        assert!(mercator.iter().all(|t| t.x < 4 && t.y < 4));
        assert_eq!(mercator.len(), 5);
        let crs84 = get_tiles_in_rings("WorldCRS84Quad", &east_edge, 1);
        assert!(crs84.iter().all(|t| t.x < 8 && t.y < 4));
        assert_eq!(crs84.len(), 8);
        assert!(crs84.contains(&TileCoord::new(2, 4, 1)));
        // every neighbour once, the centre never (the ring walk used to repeat
        // the bottom-right corner and skip the bottom-left one)
        for (rings, expected) in [(1u32, 8usize), (2, 24), (3, 48)] {
            let centre = TileCoord::new(6, 20, 20);
            let tiles = get_tiles_in_rings("WebMercatorQuad", &centre, rings);
            let unique: std::collections::HashSet<_> = tiles.iter().copied().collect();
            assert_eq!(tiles.len(), expected);
            assert_eq!(unique.len(), expected, "duplicates in {rings} ring(s)");
            assert!(!unique.contains(&centre));
            let r = rings as i64;
            for dx in -r..=r {
                for dy in -r..=r {
                    if (dx, dy) != (0, 0) {
                        let t = TileCoord::new(6, (20 + dx) as u32, (20 + dy) as u32);
                        assert!(unique.contains(&t), "missing {t:?}");
                    }
                }
            }
        }

        let far_east = TileCoord::new(2, 7, 3);
        let crs84 = get_tiles_in_rings("WorldCRS84Quad", &far_east, 2);
        assert!(!crs84.is_empty());
        assert!(crs84.iter().all(|t| t.x < 8 && t.y < 4));
        for tile in crs84 {
            assert!(
                validate_tile_index("WorldCRS84Quad", MAX_TILE_MATRIX, 2, tile.x, tile.y).is_ok()
            );
        }
        // z0: nothing to prefetch around the only Web Mercator tile
        assert!(get_tiles_in_rings("WebMercatorQuad", &TileCoord::new(0, 0, 0), 2).is_empty());
        assert_eq!(
            get_tiles_in_rings("WorldCRS84Quad", &TileCoord::new(0, 0, 0), 2),
            [TileCoord::new(0, 1, 0)]
        );
    }

    /// A prefetched neighbour is keyed and bounded exactly like the GetTile
    /// request that will read it: same dimensions (default level included),
    /// same matrix set.
    #[test]
    fn a_prefetched_neighbour_has_the_key_and_bounds_gettile_uses_for_it() {
        let latest = LatestVersion {
            token: "r1700000000f0m0".to_string(),
            run: None,
        };
        // The triggering request: no ELEVATION, FORECAST=3, WorldCRS84Quad.
        // GetTile resolves the default level into its dims and hands the same
        // dims to the prefetch job.
        let request = ResolvedTileDims::for_request(
            false,
            None,
            None,
            Some(3),
            None,
            Some("2 m above ground"),
        );
        let job = PrefetchJob {
            layer: "gfs_TMP".to_string(),
            style: "temperature".to_string(),
            tile_matrix_set: "WorldCRS84Quad".to_string(),
            dims: request.clone(),
        };
        let neighbour = TileCoord::new(3, 9, 2);
        const STYLE: &str = "no-such-dir/temperature.json";

        // What prefetch_single_tile builds for the neighbour ...
        let prefetch_suffix = job.dims.dims().cache_plan(Some(&latest)).dimension_suffix;
        let prefetch_keys = tile_cache_keys(
            &job.tile_matrix_set,
            &job.layer,
            &job.style,
            neighbour.z,
            neighbour.x,
            neighbour.y,
            prefetch_suffix.as_deref(),
            STYLE,
            "c1",
        );
        // ... and what a later GetTile for that tile builds from its own request
        // (again without ELEVATION, so again the default level).
        let gettile = ResolvedTileDims::for_request(
            false,
            None,
            None,
            Some(3),
            None,
            Some("2 m above ground"),
        );
        let gettile_suffix = gettile.dims().cache_plan(Some(&latest)).dimension_suffix;
        let gettile_keys = tile_cache_keys(
            "WorldCRS84Quad",
            "gfs_TMP",
            "temperature",
            3,
            9,
            2,
            gettile_suffix.as_deref(),
            STYLE,
            "c1",
        );
        assert_eq!(prefetch_keys.l1, gettile_keys.l1);
        assert_eq!(prefetch_keys.l2.to_string(), gettile_keys.l2.to_string());
        assert!(
            prefetch_suffix
                .as_deref()
                .unwrap()
                .contains("t3_2_m_above_ground@"),
            "{prefetch_suffix:?}"
        );

        // The two matrix sets never share a key, in either cache.
        let mercator = tile_cache_keys(
            "WebMercatorQuad",
            "gfs_TMP",
            "temperature",
            3,
            9,
            2,
            prefetch_suffix.as_deref(),
            STYLE,
            "c1",
        );
        assert_ne!(mercator.l1, prefetch_keys.l1);
        assert_ne!(mercator.l2.to_string(), prefetch_keys.l2.to_string());

        // And it is rendered over the CRS84 tile, not the Web Mercator tile with
        // the same index.
        let bbox = tile_latlon_bbox(&job.tile_matrix_set, &neighbour);
        assert_eq!(bbox, [22.5, 22.5, 45.0, 45.0]);
        assert_ne!(bbox, tile_latlon_bbox("WebMercatorQuad", &neighbour));

        // One list of speed/direction models for GetTile, prefetch and warming.
        for model in ["nbm-conus", "nbm-alaska", "ndfd"] {
            assert!(wind_barbs_use_speed_direction(model), "{model}");
        }
        for model in ["gfs", "hrrr", "gfswave"] {
            assert!(!wind_barbs_use_speed_direction(model), "{model}");
        }
    }

    // ---- Tile index validation on every route (WX-059) ----

    #[test]
    fn rest_and_xyz_reject_what_the_kvp_route_rejects() {
        // garbage is an error, not tile 0
        assert_eq!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/abc/0/0.png"),
            Err(TilePathError::NotAnInteger {
                what: "TileMatrix",
                value: "abc".to_string()
            })
        );
        assert!(matches!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/3/-1/0.png"),
            Err(TilePathError::NotAnInteger {
                what: "TileRow",
                ..
            })
        ));
        assert!(matches!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/3/1/x.png"),
            Err(TilePathError::NotAnInteger {
                what: "TileCol",
                ..
            })
        ));
        assert!(matches!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/3/1/99999999999.png"),
            Err(TilePathError::NotAnInteger {
                what: "TileCol",
                ..
            })
        ));
        assert!(matches!(
            parse_xyz_row("seven.png"),
            Err(TilePathError::NotAnInteger {
                what: "TileRow",
                ..
            })
        ));
        assert_eq!(parse_xyz_row("7.webp"), Ok((7, "image/webp")));

        // the trigger from the finding: /wmts/rest/gfs_TMP/default/WorldCRS84Quad/40/0/0.png
        // (2u32.pow(41) overflowed in wgs84_tile_to_latlon_bounds)
        let p = parse_rest_tile_path("gfs_TMP/default/WorldCRS84Quad/40/0/0.png").unwrap();
        assert_eq!(
            validate_tile_index(p.tile_matrix_set, MAX_TILE_MATRIX, p.z, p.col, p.row),
            Err(TileIndexError::Matrix { z: 40, max: 22 })
        );
        for z in [23, 31, 32, 40, u32::MAX] {
            assert!(validate_tile_index("WorldCRS84Quad", MAX_TILE_MATRIX, z, 0, 0).is_err());
            assert!(
                validate_tile_index("WebMercatorQuad", MAX_TILE_MATRIX, z.max(23), 0, 0).is_err()
            );
        }

        // /tiles/gfs_TMP/default/5/4000000000/7: off-world column, one cache key each
        assert_eq!(
            validate_tile_index("WebMercatorQuad", MAX_TILE_MATRIX, 5, 4_000_000_000, 7),
            Err(TileIndexError::Col {
                col: 4_000_000_000,
                z: 5,
                max: 31
            })
        );
        assert_eq!(
            validate_tile_index("WebMercatorQuad", MAX_TILE_MATRIX, 5, 7, 32),
            Err(TileIndexError::Row {
                row: 32,
                z: 5,
                max: 31
            })
        );

        // bounds per matrix set: CRS84 is 2^(z+1) x 2^z, Web Mercator 2^z x 2^z
        // the same zoom range on every route and in both sets
        for set in ["WebMercatorQuad", "WorldCRS84Quad"] {
            assert!(validate_tile_index(set, MAX_TILE_MATRIX, 19, 0, 0).is_ok());
            assert!(validate_tile_index(set, MAX_TILE_MATRIX, 22, 0, 0).is_ok());
        }
        assert!(validate_tile_index("WorldCRS84Quad", 18, 0, 1, 0).is_ok());
        assert!(validate_tile_index("WorldCRS84Quad", 18, 0, 2, 0).is_err());
        assert!(validate_tile_index("WorldCRS84Quad", 18, 0, 0, 1).is_err());
        assert!(validate_tile_index("WebMercatorQuad", 18, 0, 1, 0).is_err());
        assert!(
            validate_tile_index("WorldCRS84Quad", 18, 18, (1 << 19) - 1, (1 << 18) - 1).is_ok()
        );
        assert!(
            validate_tile_index("WebMercatorQuad", 18, 18, (1 << 18) - 1, (1 << 18) - 1).is_ok()
        );
        assert!(validate_tile_index("WebMercatorQuad", 18, 18, 1 << 18, 0).is_err());
        // XYZ keeps the zooms it has always served
        assert!(
            validate_tile_index("WebMercatorQuad", MAX_TILE_MATRIX, 22, (1 << 22) - 1, 0).is_ok()
        );
        assert_eq!(
            wms_common::tile::web_mercator_tile_matrix_set()
                .tile_matrices
                .len() as u32,
            MAX_TILE_MATRIX + 1
        );
    }

    #[tokio::test]
    async fn tile_index_errors_are_400_tile_out_of_range() {
        // an unknown TileMatrix is an invalid parameter value ...
        let resp = TileIndexError::Matrix { z: 40, max: 22 }.into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("InvalidParameterValue")
                && !text.contains("TileOutOfRange")
                && text.contains("tilematrix"),
            "{text}"
        );
        // ... a row or column outside its matrix is TileOutOfRange
        let resp = TileIndexError::Row {
            row: 9,
            z: 3,
            max: 7,
        }
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("TileOutOfRange") && text.contains("tilerow"),
            "{text}"
        );

        let resp = TilePathError::NotAnInteger {
            what: "TileRow",
            value: "x".to_string(),
        }
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // ---- Unconfigured layers (WX-051) ----

    /// `<model>_WIND_BARBS` for a model without wind barbs, or for no model at
    /// all, must resolve to "not configured" (-> InvalidParameterValue), not
    /// panic. GetTile used to exempt WIND_BARBS from the configured-layer check
    /// and then call the panicking `get_style_file_for_parameter`.
    #[test]
    fn wind_barbs_of_a_model_without_them_is_an_undefined_layer_not_a_panic() {
        let configs = LayerConfigRegistry::load_from_directory(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config"
        ));
        assert!(configs.has_model("mrms"), "premise: mrms is configured");
        for (model, parameter) in [
            ("mrms", "WIND_BARBS"),
            ("nosuchmodel", "WIND_BARBS"),
            ("", "WIND_BARBS"),
            ("gfs", "NOSUCHPARAM"),
        ] {
            assert_eq!(
                configured_style_file(&configs, model, parameter),
                None,
                "{model}_{parameter}"
            );
        }
        // Configured wind barb layers resolve like any other layer.
        for model in ["gfs", "hrrr", "nbm-conus", "gfswave"] {
            let style = configured_style_file(&configs, model, "WIND_BARBS")
                .unwrap_or_else(|| panic!("{model}_WIND_BARBS is configured"));
            assert!(style.ends_with(".json"), "{style}");
        }
        // The GetTile source no longer contains the exemption or the
        // panicking lookup.
        let source = include_str!("wmts.rs");
        let needle = ["get_style_file_for", "_parameter("].concat();
        assert!(!source.contains(&needle));
    }

    // ---- KVP decoding (WX-050) ----

    #[test]
    fn kvp_names_and_values_are_percent_decoded() {
        assert_eq!(decode_query_component("image%2fpng"), "image/png");
        assert_eq!(decode_query_component("image%2Fpng"), "image/png");
        assert_eq!(
            decode_query_component("2%20m+above%20ground"),
            "2 m above ground"
        );
        assert_eq!(decode_query_component("00%3a00%2B00%3A00"), "00:00+00:00");
        assert_eq!(decode_query_component("caf%C3%A9"), "café");
        // malformed escapes are kept, not dropped and not a panic
        assert_eq!(decode_query_component("100%"), "100%");
        assert_eq!(decode_query_component("%zz%4"), "%zz%4");
        assert_eq!(decode_query_component("%ff"), "\u{fffd}");

        let p = WmtsKvpParams::from_query_string(
            "%73ervice=WMTS&request=GetTile&%4CAYER=nbm%2Dconus%5FTMP&FORMAT=image%2fpng\
             &TIME=2026-12-01T00%3a00%3a00Z&ELEVATION=2%20m%20above%20ground&TILEROW=%33&&TILECOL",
        );
        assert_eq!(p.service.as_deref(), Some("WMTS"));
        assert_eq!(p.layer.as_deref(), Some("nbm-conus_TMP"));
        assert_eq!(p.format.as_deref(), Some("image/png"));
        assert_eq!(p.time.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(p.elevation.as_deref(), Some("2 m above ground"));
        assert_eq!(p.tile_row, Some(3));
        assert_eq!(p.tile_col, None);
    }

    // ---- RESTful path order (WX-044) ----

    /// An off-diagonal tile requested through the advertised template
    /// `{TileMatrix}/{TileRow}/{TileCol}` must reach the renderer as that row
    /// and column, not transposed.
    #[test]
    fn rest_path_follows_the_advertised_row_then_col_template() {
        // The template the capabilities document advertises, filled in the way
        // a client fills it.
        let template = "{layer}/{Style}/{TileMatrixSet}/{TileMatrix}/{TileRow}/{TileCol}.png";
        let source = include_str!("wmts.rs");
        assert!(
            source.contains("{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.png"),
            "capabilities template changed: update this test and parse_rest_tile_path"
        );
        let path = template
            .replace("{layer}", "gfs_TMP")
            .replace("{Style}", "temperature")
            .replace("{TileMatrixSet}", "WorldCRS84Quad")
            .replace("{TileMatrix}", "4")
            .replace("{TileRow}", "5")
            .replace("{TileCol}", "29");
        let parsed = parse_rest_tile_path(&path).expect("valid path");
        assert_eq!(
            parsed,
            RestTilePath {
                layer: "gfs_TMP",
                style: "temperature",
                tile_matrix_set: "WorldCRS84Quad",
                z: 4,
                row: 5,
                col: 29,
                format: "image/png",
            }
        );
        // Leading slash (axum wildcard) and other extensions parse the same.
        let parsed = parse_rest_tile_path("/gfs_TMP/default/WebMercatorQuad/3/2/6.jpg").unwrap();
        assert_eq!((parsed.z, parsed.row, parsed.col), (3, 2, 6));
        assert_eq!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/3/2"),
            Err(TilePathError::Malformed)
        );
    }

    /// WX-052: the three `ResourceURL` templates in GetCapabilities differ only
    /// in extension and declare `format="image/png" | "image/jpeg" |
    /// "image/webp"`. The resource behind each must have that format; the REST
    /// handler used to discard the extension and answer image/png for all.
    #[test]
    fn rest_and_xyz_extension_selects_the_advertised_format() {
        let source = include_str!("wmts.rs");
        for (extension, format) in [
            ("png", "image/png"),
            ("jpg", "image/jpeg"),
            ("webp", "image/webp"),
        ] {
            // the capabilities builder advertises this pair ...
            let advertised = format!(
                "<ResourceURL format=\"{format}\" resourceType=\"tile\" template=\"{{base}}/wmts/rest/{{}}/{{{{Style}}}}/{{{{TileMatrixSet}}}}/{{{{TileMatrix}}}}/{{{{TileRow}}}}/{{{{TileCol}}}}.{extension}"
            );
            assert!(source.contains(&advertised), "not advertised: {advertised}");
            // ... and the handlers serve it
            let path = format!("gfs_TMP/default/WebMercatorQuad/3/2/6.{extension}");
            assert_eq!(parse_rest_tile_path(&path).unwrap().format, format);
            assert_eq!(
                split_tile_file_name(&format!("6.{extension}")),
                Ok(("6", format))
            );
        }
        assert_eq!(split_tile_file_name("6.JPEG"), Ok(("6", "image/jpeg")));
        // no extension keeps meaning PNG (XYZ clients)
        assert_eq!(split_tile_file_name("6"), Ok(("6", "image/png")));
        // an extension the service cannot produce is an error, not a PNG
        assert_eq!(
            parse_rest_tile_path("gfs_TMP/default/WebMercatorQuad/3/2/6.gif"),
            Err(TilePathError::UnsupportedExtension("gif".to_string()))
        );
        assert_eq!(
            split_tile_file_name("6.pbf"),
            Err(TilePathError::UnsupportedExtension("pbf".to_string()))
        );
    }

    // ---- Cache-Control on tile responses ----
    //
    // `wmts_get_tile` needs a full AppState (Postgres, Redis, MinIO), which only
    // exists in the Docker integration tests. These tests instead run the same
    // steps every tile request runs, with the real model config and the real
    // helpers: request dimensions -> (observation time, forecast hour, run) ->
    // `TileRequestDims::cache_plan` (which decides Cache-Control, the key suffix
    // and the entry lifetime for GetTile, prefetch and warming alike), then the
    // shared `tile_response` that all three cache tiers answer through.

    fn registry() -> ModelDimensionRegistry {
        let registry = ModelDimensionRegistry::load_from_directory(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config"
        ));
        // Guard against a silently empty registry (everything would default to
        // a forecast model and the radar cases below would pass for the wrong
        // reason).
        assert!(
            registry.is_observation("mrms"),
            "config/models/mrms.yaml not loaded"
        );
        assert!(
            registry.is_observation("goes19"),
            "config/models/goes19.yaml not loaded"
        );
        assert!(
            !registry.is_observation("gfs"),
            "config/models/gfs.yaml not loaded"
        );
        registry
    }

    fn secs(s: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(s, 0).unwrap()
    }

    /// The dataset the catalog would resolve "latest" to: `run` seconds is the
    /// run, which is what a RUN pin is compared against.
    fn newest(run: i64) -> LatestVersion {
        LatestVersion {
            token: format!("r{run}f0m0"),
            run: Some(secs(run)),
        }
    }

    /// The plan a GetTile for `model` with `dims` runs, given what the catalog
    /// resolved (`latest`; `None` = nothing resolved).
    fn plan_for_request(
        model: &str,
        dims: DimensionParams,
        latest: Option<&LatestVersion>,
    ) -> TileCachePlan {
        let registry = registry();
        let (forecast_hour, observation_time, run) = dims.parse_for_layer(model, &registry);
        TileRequestDims {
            is_observation: registry.is_observation(model),
            observation_time,
            run,
            forecast_hour,
            elevation: dims.effective_elevation(),
        }
        .cache_plan(latest)
    }

    /// What a GetTile for `model` with `dims` is answered with, as a miss.
    fn tile_for_request(model: &str, dims: DimensionParams) -> Response {
        tile_for_request_on(model, dims, TILE_MAX_AGE_SECS, "MISS")
    }

    fn tile_for_request_on(
        model: &str,
        dims: DimensionParams,
        explicit_max_age_secs: u32,
        x_cache: &str,
    ) -> Response {
        let latest = newest(1_700_000_000);
        let plan = plan_for_request(model, dims, Some(&latest));
        tile_response(
            vec![0x89, b'P', b'N', b'G'],
            "image/png",
            plan.selection,
            explicit_max_age_secs,
            x_cache,
        )
    }

    fn cache_control(resp: &Response) -> &str {
        resp.headers()
            .get(header::CACHE_CONTROL)
            .expect("tile response must carry Cache-Control")
            .to_str()
            .unwrap()
    }

    fn time_dims(time: &str) -> DimensionParams {
        DimensionParams {
            time: Some(time.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn radar_tile_without_a_time_is_short_lived() {
        let resp = tile_for_request("mrms", DimensionParams::default());
        assert_eq!(
            cache_control(&resp),
            format!("max-age={LATEST_MAX_AGE_SECS}")
        );
    }

    #[test]
    fn satellite_tile_without_a_time_is_short_lived() {
        let resp = tile_for_request("goes19", DimensionParams::default());
        assert_eq!(cache_control(&resp), "max-age=60");
    }

    #[test]
    fn default_and_latest_keywords_still_mean_latest() {
        // WMTS "default" is parsed to no time; "latest" is not an ISO timestamp
        // and also resolves to no time.
        for keyword in ["default", "DEFAULT", "latest"] {
            let resp = tile_for_request("mrms", time_dims(keyword));
            assert_eq!(cache_control(&resp), "max-age=60", "TIME={keyword}");
        }
    }

    #[test]
    fn radar_tile_with_an_explicit_time_keeps_its_long_ttl() {
        let resp = tile_for_request("mrms", time_dims("2026-10-07T20:00:00Z"));
        assert_eq!(cache_control(&resp), "max-age=3600");
    }

    #[test]
    fn explicit_time_keeps_each_tiers_original_ttl() {
        let t = || time_dims("2026-10-07T20:00:00Z");
        assert_eq!(
            cache_control(&tile_for_request_on(
                "mrms",
                t(),
                TILE_L1_HIT_MAX_AGE_SECS,
                "L1-HIT"
            )),
            "max-age=300"
        );
        assert_eq!(
            cache_control(&tile_for_request_on(
                "mrms",
                t(),
                TILE_MAX_AGE_SECS,
                "L2-HIT"
            )),
            "max-age=3600"
        );
        assert_eq!(
            cache_control(&tile_for_request_on("mrms", t(), TILE_MAX_AGE_SECS, "MISS")),
            "max-age=3600"
        );
    }

    #[test]
    fn latest_tile_is_short_on_every_cache_tier() {
        for (explicit, tier) in [
            (TILE_L1_HIT_MAX_AGE_SECS, "L1-HIT"),
            (TILE_MAX_AGE_SECS, "L2-HIT"),
            (TILE_MAX_AGE_SECS, "MISS"),
        ] {
            let resp = tile_for_request_on("mrms", DimensionParams::default(), explicit, tier);
            assert_eq!(cache_control(&resp), "max-age=60", "{tier}");
        }
    }

    #[test]
    fn model_tile_without_a_run_is_short_lived_with_or_without_a_forecast_hour() {
        // No RUN: the newest run is rendered, whatever the forecast hour.
        let resp = tile_for_request("gfs", DimensionParams::default());
        assert_eq!(cache_control(&resp), "max-age=60");

        let with_hour = DimensionParams {
            forecast: Some("6".to_string()),
            ..Default::default()
        };
        let resp = tile_for_request("gfs", with_hour);
        assert_eq!(cache_control(&resp), "max-age=60");
    }

    #[test]
    fn model_tile_for_the_run_that_is_newest_keeps_its_long_ttl() {
        // RUN-pinned URL naming the run GetTile will actually render: stable.
        let pinned = DimensionParams {
            forecast: Some("6".to_string()),
            run: Some("2023-11-14T22:13:20Z".to_string()), // 1_700_000_000
            ..Default::default()
        };
        let resp = tile_for_request("gfs", pinned);
        assert_eq!(cache_control(&resp), "max-age=3600");
    }

    #[test]
    fn model_tile_for_an_older_run_is_that_run_and_keeps_its_long_ttl() {
        // WX-028: RUN selects the dataset, so the version GetTile resolves for
        // a pinned request is that run's own, whatever the newest run is.
        let pinned = || DimensionParams {
            forecast: Some("6".to_string()),
            run: Some("2023-11-14T22:13:20Z".to_string()), // 1_700_000_000
            ..Default::default()
        };
        let plan = plan_for_request("gfs", pinned(), Some(&newest(1_700_000_000)));
        assert_eq!(plan.selection, TimeSelection::Explicit);
        let latest = DimensionParams {
            forecast: Some("6".to_string()),
            ..Default::default()
        };
        let newest_plan = plan_for_request("gfs", latest, Some(&newest(1_700_021_600)));
        assert_ne!(plan.dimension_suffix, newest_plan.dimension_suffix);

        // a run whose dataset could not be resolved is never pinned for long
        let plan = plan_for_request("gfs", pinned(), None);
        let resp = tile_response(
            vec![0],
            "image/png",
            plan.selection,
            TILE_MAX_AGE_SECS,
            "MISS",
        );
        assert_eq!(cache_control(&resp), "max-age=60");
        assert!(plan.entry_ttl.is_some());
    }

    #[test]
    fn plan_for_a_latest_tile_follows_the_resolved_dataset_and_its_ttl() {
        // The wiring GetTile relies on: new data -> new key; nothing resolved ->
        // the unresolved key with a lifetime that cannot outlive max-age.
        let old = plan_for_request("mrms", DimensionParams::default(), Some(&newest(100)));
        let new = plan_for_request("mrms", DimensionParams::default(), Some(&newest(220)));
        assert_ne!(old.dimension_suffix, new.dimension_suffix);
        assert_eq!(new.entry_ttl, None);

        let unresolved = plan_for_request("mrms", DimensionParams::default(), None);
        assert_eq!(
            unresolved.dimension_suffix.as_deref(),
            Some(format!("@unresolved.{}", crate::tile_version::TILE_GEOMETRY).as_str())
        );
        assert_eq!(
            unresolved.entry_ttl,
            Some(std::time::Duration::from_secs(LATEST_MAX_AGE_SECS as u64))
        );

        // An explicit scan time is its own key whatever "latest" is.
        let explicit = plan_for_request("mrms", time_dims("2026-10-07T20:00:00Z"), None);
        assert_eq!(explicit.selection, TimeSelection::Explicit);
        assert_eq!(explicit.entry_ttl, None);
        assert!(explicit
            .dimension_suffix
            .as_deref()
            .unwrap()
            .starts_with("obs"));
    }

    #[test]
    fn tile_response_keeps_status_cors_and_cache_status() {
        let resp = tile_for_request("mrms", DimensionParams::default());
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(resp.headers().get("X-Cache").unwrap(), "MISS");
    }

    #[test]
    fn test_get_tiles_in_rings_ring1() {
        let center = TileCoord::new(4, 8, 8);
        let tiles = get_tiles_in_rings("WebMercatorQuad", &center, 1);
        assert_eq!(tiles.len(), 8); // 8 neighboring tiles
    }

    #[test]
    fn test_get_tiles_in_rings_ring2() {
        let center = TileCoord::new(4, 8, 8);
        let tiles = get_tiles_in_rings("WebMercatorQuad", &center, 2);
        // Ring 1: 8, Ring 2: 16 = 24 total
        assert_eq!(tiles.len(), 24);
    }

    #[test]
    fn test_get_tiles_edge_handling() {
        // Tile at corner of world (z=2, x=0, y=0)
        let center = TileCoord::new(2, 0, 0);
        let tiles = get_tiles_in_rings("WebMercatorQuad", &center, 1);
        // Should only return valid tiles (not negative coords)
        assert!(tiles.len() < 8);
        for tile in &tiles {
            assert!(tile.x < 4); // max for z=2
            assert!(tile.y < 4);
        }
    }

    #[test]
    fn test_build_tile_matrices() {
        let matrices = build_tile_matrices();
        assert!(matrices.contains("<ows:Identifier>0</ows:Identifier>"));
        assert!(matrices.contains("<ows:Identifier>18</ows:Identifier>"));
        // every level the tile routes accept is advertised, and no other
        assert_eq!(
            matrices.matches("<TileMatrix>").count() as u32,
            MAX_TILE_MATRIX + 1
        );
        assert!(matrices.contains(&format!(
            "<ows:Identifier>{MAX_TILE_MATRIX}</ows:Identifier>"
        )));
        assert_eq!(
            build_wgs84_tile_matrices().matches("<TileMatrix>").count() as u32,
            MAX_TILE_MATRIX + 1
        );
        assert!(matrices.contains("<TileWidth>256</TileWidth>"));
    }

    /// WX-045: the WorldCRS84Quad ScaleDenominators written into
    /// GetCapabilities describe the tiles GetTile serves (WMTS 1.0.0 6.1:
    /// pixel size in CRS units = ScaleDenominator * 0.28 mm / metersPerUnit).
    #[test]
    fn world_crs84_quad_capabilities_scale_matches_served_tiles() {
        let xml = build_wgs84_tile_matrices();
        let scales: Vec<f64> = xml
            .split("<ScaleDenominator>")
            .skip(1)
            .map(|s| s.split('<').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(scales.len(), 23, "levels 0..=22");
        assert_eq!(scales[0], 279541132.0143589);
        assert!(
            xml.contains("<MatrixWidth>2</MatrixWidth>\n        <MatrixHeight>1</MatrixHeight>")
        );
        for (z, scale) in scales.iter().enumerate() {
            let served = wgs84_tile_to_latlon_bounds(&TileCoord::new(z as u32, 0, 0));
            let served_deg_per_px = (served.max_x - served.min_x) / 256.0;
            let advertised = scale * 0.00028 / (6378137.0 * std::f64::consts::PI / 180.0);
            assert!(
                (advertised / served_deg_per_px - 1.0).abs() < 1e-12,
                "z{z}: advertised {advertised} deg/px, served {served_deg_per_px} deg/px"
            );
        }
    }

    #[tokio::test]
    async fn test_prefetch_semaphore_bounds_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Semaphore;
        use tokio::time::{sleep, Duration};

        let max_concurrent = 4;
        let semaphore = Arc::new(Semaphore::new(max_concurrent));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // Spawn 20 tasks (simulating prefetch tiles) that all contend for permits
        let mut handles = vec![];
        for _ in 0..20 {
            let sem = semaphore.clone();
            let active = active.clone();
            let peak = peak.clone();

            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.unwrap();
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                // Update peak concurrency
                peak.fetch_max(current, Ordering::SeqCst);
                // Simulate work
                sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        // Peak concurrency should never exceed the semaphore limit
        let peak_val = peak.load(Ordering::SeqCst);
        assert!(
            peak_val <= max_concurrent,
            "Peak concurrency {} exceeded semaphore limit {}",
            peak_val,
            max_concurrent
        );
        // All tasks completed
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    // ------------------------------------------------------------------
    // GetCapabilities layer filter (`layer=` / `layers=`)
    // ------------------------------------------------------------------

    fn names_from(query: &str) -> Vec<String> {
        let p = WmtsKvpParams::from_query_string(query);
        parse_layer_names(p.layer.as_deref(), p.layers.as_deref())
    }

    #[test]
    fn kvp_params_read_layer_and_layers_case_insensitively() {
        for key in ["layer", "LAYER", "Layer"] {
            let p = WmtsKvpParams::from_query_string(&format!(
                "request=GetCapabilities&{key}=hrrr_DPT"
            ));
            assert_eq!(p.layer.as_deref(), Some("hrrr_DPT"), "key {key}");
            assert!(p.layers.is_none());
        }
        let p = WmtsKvpParams::from_query_string("LAYERS=a,b");
        assert_eq!(p.layers.as_deref(), Some("a,b"));
        assert!(p.layer.is_none());
    }

    #[test]
    fn an_encoded_comma_is_a_separator_not_part_of_a_name() {
        // `%2C` used to survive decoding, turning "a,b" into one bogus name "a%2Cb".
        assert_eq!(
            names_from("layers=hrrr_DPT%2Chrrr_TMP"),
            ["hrrr_DPT", "hrrr_TMP"]
        );
        assert_eq!(
            names_from("layer=hrrr_DPT%2chrrr_TMP"),
            ["hrrr_DPT", "hrrr_TMP"]
        );
        assert_eq!(
            names_from("layers=hrrr_DPT,hrrr_TMP"),
            ["hrrr_DPT", "hrrr_TMP"]
        );
    }

    #[test]
    fn layer_filter_combines_both_spellings_and_ignores_blanks() {
        assert_eq!(
            names_from("layer=hrrr_DPT&layers=HRRR_dpt,gfs_TMP"),
            ["hrrr_DPT", "gfs_TMP"]
        );
        assert!(names_from("request=GetCapabilities").is_empty());
        assert!(names_from("layer=").is_empty());
        assert!(names_from("layer=%2C%20,").is_empty());
    }

    fn real_config() -> (LayerConfigRegistry, ModelDimensionRegistry) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        (
            LayerConfigRegistry::load_from_directory(&root),
            ModelDimensionRegistry::load_from_directory(&root),
        )
    }

    fn avail(hours: &[i32], levels: &[&str]) -> ParameterAvailability {
        ParameterAvailability {
            times: vec!["2026-10-08T12:00:00Z".into(), "2026-10-08T11:00:00Z".into()],
            forecast_hours: hours.to_vec(),
            levels: levels.iter().map(|s| s.to_string()).collect(),
            bbox: wms_common::BoundingBox::new(-135.0, 20.0, -60.0, 55.0),
        }
    }

    fn hrrr_availability() -> HashMap<String, ParameterAvailability> {
        let mut m = HashMap::new();
        m.insert("hrrr_DPT".into(), avail(&[0, 1, 2], &["2 m above ground"]));
        m.insert("hrrr_TMP".into(), avail(&[0, 1], &["2 m above ground"]));
        m.insert(
            "hrrr_UGRD".into(),
            avail(&[0, 1, 2], &["10 m above ground"]),
        );
        m.insert(
            "hrrr_VGRD".into(),
            avail(&[0, 1, 2], &["10 m above ground"]),
        );
        m
    }

    fn build(
        allowed: Option<&[&str]>,
        avail: &HashMap<String, ParameterAvailability>,
    ) -> CapabilitiesDoc {
        let (layers, dims) = real_config();
        let set: Option<std::collections::HashSet<String>> =
            allowed.map(|a| a.iter().map(|s| s.to_string()).collect());
        build_wmts_capabilities_xml_v2(&layers, avail, &dims, set.as_ref())
    }

    fn is_well_formed(xml: &str) -> bool {
        let mut r = quick_xml::Reader::from_str(xml);
        loop {
            match r.read_event() {
                Ok(quick_xml::events::Event::Eof) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    /// The `<Layer>...</Layer>` element whose `ows:Identifier` is `id`.
    fn layer_element(xml: &str, id: &str) -> Option<String> {
        let ident = format!("<ows:Identifier>{id}</ows:Identifier>");
        let at = xml.find(&ident)?;
        let start = xml[..at].rfind("<Layer>")?;
        let end = xml[at..].find("</Layer>")? + at + "</Layer>".len();
        Some(xml[start..end].to_string())
    }

    /// WX-027 (F-OGC-11): every endpoint in the document is the public base
    /// URL of the request, never the listen address, and the cached form
    /// carries only the placeholder.
    #[test]
    fn capabilities_endpoints_use_the_public_base_url_not_localhost() {
        let raw = build(None, &hrrr_availability()).xml;
        assert!(!raw.contains("localhost"));
        // 2 ows:Get + 3 ResourceURL for each of the 5 layers
        assert_eq!(raw.matches(BASE_URL_PLACEHOLDER).count(), 2 + 3 * 5);
        let xml = fill_base_url(&raw, "https://weather.example.org/wx");
        assert!(!xml.contains(BASE_URL_PLACEHOLDER));
        assert!(is_well_formed(&xml));
        assert_eq!(
            xml.matches(r#"<ows:Get xlink:href="https://weather.example.org/wx/wmts?"/>"#)
                .count(),
            2
        );
        assert!(xml.contains(
            r#"template="https://weather.example.org/wx/wmts/rest/hrrr_TMP/{Style}/{TileMatrixSet}/{TileMatrix}/{TileRow}/{TileCol}.png?run={run}&amp;forecast={forecast}""#
        ));
        // header-derived URLs of two requests do not leak into each other
        let other = fill_base_url(&raw, "http://127.0.0.1:8080");
        assert!(!other.contains("weather.example.org"));
    }

    /// WX-025: dimension values and defaults from the catalog are escaped.
    #[test]
    fn capabilities_text_from_the_catalog_is_escaped() {
        let levels = ["a<b & c".to_string(), "500 mb".to_string()];
        let xml = build_layer_elevation_dimension_wmts(&levels, None);
        assert!(xml.contains("<Value>a&lt;b &amp; c</Value>"), "{xml}");
        assert!(xml.contains("<Default>a&lt;b &amp; c</Default>"), "{xml}");
        let a = ParameterAvailability {
            times: vec!["2026<&".to_string()],
            forecast_hours: vec![0],
            levels: vec![],
            bbox: wms_common::BoundingBox::new(-1.0, -1.0, 1.0, 1.0),
        };
        for observational in [true, false] {
            let xml = build_layer_time_dimensions_wmts(&a, observational);
            assert!(!xml.contains("2026<&"), "{xml}");
            assert!(xml.contains("<Value>2026&lt;&amp;</Value>"), "{xml}");
        }
    }

    /// WX-052 (owner decision B): the ResourceURL templates carry the layer's
    /// declared dimensions as query variables, and `<Default>` of time / run is
    /// the keyword `default`, so a client that fills the template with the
    /// advertised defaults keeps getting the latest data with the short
    /// "latest" Cache-Control.
    #[test]
    fn resource_url_templates_carry_the_declared_dimensions() {
        assert_eq!(resource_url_dimension_query(true, false), "?time={time}");
        assert_eq!(
            resource_url_dimension_query(true, true),
            "?time={time}&amp;elevation={elevation}"
        );
        assert_eq!(
            resource_url_dimension_query(false, false),
            "?run={run}&amp;forecast={forecast}"
        );
        assert_eq!(
            resource_url_dimension_query(false, true),
            "?run={run}&amp;forecast={forecast}&amp;elevation={elevation}"
        );

        // In the document: every template variable is a declared dimension of
        // that layer and every declared dimension is in every template.
        let mut availability = hrrr_availability();
        availability.insert(
            "gfs_HGT".into(),
            avail(&[0, 3], &["500 mb", "850 mb", "1000 mb"]),
        );
        availability.insert("mrms_REFL".into(), avail(&[0], &[]));
        let doc = build(None, &availability);
        assert!(is_well_formed(&doc.xml));
        for (id, expected) in [
            ("hrrr_TMP", "?run={run}&amp;forecast={forecast}"),
            ("hrrr_WIND_BARBS", "?run={run}&amp;forecast={forecast}"),
            (
                "gfs_HGT",
                "?run={run}&amp;forecast={forecast}&amp;elevation={elevation}",
            ),
            ("mrms_REFL", "?time={time}"),
        ] {
            let layer = layer_element(&doc.xml, id).unwrap_or_else(|| panic!("{id} missing"));
            for extension in ["png", "jpg", "webp"] {
                let template = format!(
                    r#"/wmts/rest/{id}/{{Style}}/{{TileMatrixSet}}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.{extension}{expected}"/>"#
                );
                assert!(layer.contains(&template), "{id}: {template}\n{layer}");
            }
            for dimension in ["time", "run", "forecast", "elevation"] {
                let declared =
                    layer.contains(&format!("<ows:Identifier>{dimension}</ows:Identifier>"));
                let in_template = expected.contains(&format!("{dimension}={{{dimension}}}"));
                assert_eq!(declared, in_template, "{id}: {dimension}\n{layer}");
            }
        }

        // time / run default to the keyword; the concrete values stay listed
        let hrrr = layer_element(&doc.xml, "hrrr_TMP").unwrap();
        assert!(
            hrrr.contains("<ows:Identifier>run</ows:Identifier>\n        <Default>default</Default>\n        <Value>2026-10-08T12:00:00Z</Value>"),
            "{hrrr}"
        );
        assert!(
            hrrr.contains(
                "<ows:Identifier>forecast</ows:Identifier>\n        <Default>0</Default>"
            ),
            "{hrrr}"
        );
        let mrms = layer_element(&doc.xml, "mrms_REFL").unwrap();
        assert!(
            mrms.contains("<ows:Identifier>time</ows:Identifier>\n        <Default>default</Default>\n        <Value>2026-10-08T12:00:00Z</Value>"),
            "{mrms}"
        );
        // elevation's default is a real level: the layer's default level
        let hgt = layer_element(&doc.xml, "gfs_HGT").unwrap();
        assert!(
            hgt.contains(
                "<ows:Identifier>elevation</ows:Identifier>\n        <Default>500 mb</Default>"
            ),
            "{hgt}"
        );
    }

    /// WX-052: a tile requested with the advertised defaults (`run=default` /
    /// `time=default`, a forecast hour and a level) is a "latest" tile - no run
    /// or scan pinned, short Cache-Control - exactly like one without them.
    #[test]
    fn tiles_requested_with_the_default_keyword_stay_latest_tiles() {
        let r = registry();
        let plan_of = |is_observation: bool, d: &TileDimensions, latest: &LatestVersion| {
            ResolvedTileDims::for_request(
                is_observation,
                d.observation_time,
                d.run,
                d.forecast_hour,
                d.elevation.as_deref(),
                None,
            )
            .with_time_match(d.time_match)
            .cache_plan(Some(latest))
        };
        let cache_control_of = |plan: &TileCachePlan| {
            let resp = tile_response(
                vec![0],
                "image/png",
                plan.selection,
                TILE_MAX_AGE_SECS,
                "MISS",
            );
            cache_control(&resp).to_string()
        };
        let latest_max_age = format!("max-age={LATEST_MAX_AGE_SECS}");

        // forecast layer: ?run=default&forecast=3&elevation=500 mb
        let gfs = gfs_availability();
        let newest_run = parse_iso8601_timestamp("2026-12-01T06:00:00Z").unwrap();
        let latest = LatestVersion {
            token: "r1".to_string(),
            run: Some(newest_run),
        };
        let with_defaults = resolve_tile_dimensions(
            "gfs_TMP",
            "gfs",
            &r,
            &requested(None, Some("default"), Some("3"), Some("500 mb")),
            Some(&gfs),
        )
        .unwrap();
        assert_eq!(with_defaults.run, None);
        let bare = resolve_tile_dimensions(
            "gfs_TMP",
            "gfs",
            &r,
            &requested(None, None, Some("3"), Some("500 mb")),
            Some(&gfs),
        )
        .unwrap();
        assert_eq!(with_defaults, bare);
        let plan = plan_of(false, &with_defaults, &latest);
        assert_eq!(plan.selection, TimeSelection::Latest);
        assert!(cache_control_of(&plan).contains(&latest_max_age));
        // the advertised concrete run, by contrast, pins the tile
        let pinned = resolve_tile_dimensions(
            "gfs_TMP",
            "gfs",
            &r,
            &requested(
                None,
                Some("2026-12-01T06:00:00Z"),
                Some("3"),
                Some("500 mb"),
            ),
            Some(&gfs),
        )
        .unwrap();
        let pinned_plan = plan_of(false, &pinned, &latest);
        assert_eq!(pinned_plan.selection, TimeSelection::Explicit);
        assert!(!cache_control_of(&pinned_plan).contains(&latest_max_age));

        // observation layer: ?time=default
        let mrms = ParameterAvailability {
            times: vec!["2026-03-11T16:34:00Z".to_string()],
            forecast_hours: vec![0],
            levels: vec![],
            bbox: wms_common::BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
        };
        let d = resolve_tile_dimensions(
            "mrms_REFL",
            "mrms",
            &r,
            &requested(Some("default"), None, None, None),
            Some(&mrms),
        )
        .unwrap();
        assert_eq!(d.observation_time, None);
        let plan = plan_of(
            true,
            &d,
            &LatestVersion {
                token: "s1".to_string(),
                run: None,
            },
        );
        assert_eq!(plan.selection, TimeSelection::Latest);
        assert!(cache_control_of(&plan).contains(&latest_max_age));
    }

    #[test]
    fn unfiltered_wmts_document_lists_every_layer_with_data() {
        let doc = build(None, &hrrr_availability());
        assert!(is_well_formed(&doc.xml));
        let mut got = doc.layers.clone();
        got.sort();
        assert_eq!(
            got,
            [
                "hrrr_DPT",
                "hrrr_TMP",
                "hrrr_UGRD",
                "hrrr_VGRD",
                "hrrr_WIND_BARBS"
            ]
        );
        for id in &got {
            assert!(layer_element(&doc.xml, id).is_some(), "{id} not in the XML");
        }
        // the tile matrix sets are part of every document
        assert!(doc
            .xml
            .contains("<ows:Identifier>WebMercatorQuad</ows:Identifier>"));
    }

    #[test]
    fn one_layer_filter_keeps_that_layer_and_the_boilerplate() {
        let a = hrrr_availability();
        let full = build(None, &a);
        let one = build(Some(&["hrrr_DPT"]), &a);
        assert!(is_well_formed(&one.xml));
        assert_eq!(one.layers, ["hrrr_DPT"]);
        for other in ["hrrr_TMP", "hrrr_UGRD", "hrrr_VGRD", "hrrr_WIND_BARBS"] {
            assert!(layer_element(&one.xml, other).is_none(), "{other} leaked");
        }
        assert_eq!(
            layer_element(&one.xml, "hrrr_DPT").unwrap(),
            layer_element(&full.xml, "hrrr_DPT").unwrap()
        );
        assert!(one
            .xml
            .contains("<ows:Title>Weather WMTS Service</ows:Title>"));
        assert!(one
            .xml
            .contains("<ows:Identifier>WorldCRS84Quad</ows:Identifier>"));
    }

    #[test]
    fn multi_layer_filter_emits_each_requested_layer() {
        let two = build(Some(&["hrrr_DPT", "hrrr_TMP"]), &hrrr_availability());
        assert!(is_well_formed(&two.xml));
        let mut got = two.layers.clone();
        got.sort();
        assert_eq!(got, ["hrrr_DPT", "hrrr_TMP"]);
    }

    #[test]
    fn composite_filter_builds_from_components_without_emitting_them() {
        let a = hrrr_availability();
        let full = build(None, &a);
        let wind = build(Some(&["hrrr_WIND_BARBS"]), &a);
        assert!(is_well_formed(&wind.xml));
        assert_eq!(wind.layers, ["hrrr_WIND_BARBS"]);
        assert!(layer_element(&wind.xml, "hrrr_UGRD").is_none());
        assert!(layer_element(&wind.xml, "hrrr_VGRD").is_none());
        assert_eq!(
            layer_element(&wind.xml, "hrrr_WIND_BARBS").unwrap(),
            layer_element(&full.xml, "hrrr_WIND_BARBS").unwrap()
        );
    }

    #[test]
    fn requested_layers_without_data_are_not_reported_as_emitted() {
        let doc = build(Some(&["hrrr_DPT", "hrrr_GUST"]), &hrrr_availability());
        assert_eq!(doc.layers, ["hrrr_DPT"]);
        let mut only_dpt = HashMap::new();
        only_dpt.insert(
            "hrrr_DPT".to_string(),
            hrrr_availability()["hrrr_DPT"].clone(),
        );
        let doc = build(Some(&["hrrr_WIND_BARBS"]), &only_dpt);
        assert!(doc.layers.is_empty(), "composite without components");
    }
}
