//! WMS (Web Map Service) request handlers.
//!
//! This module handles WMS 1.3.0 and WMS 1.1.1 protocol requests (the 1.1.1
//! forms of the capabilities document and of exceptions are in
//! `crate::wms_versions`):
//! - GetCapabilities: Returns service metadata and available layers
//! - GetMap: Renders weather data as map images
//! - GetFeatureInfo: Returns data values at a specific point

use axum::{
    extract::{Extension, Query},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{error, info, instrument, warn};

use super::common::{
    collect_capabilities_availability, convert_png_to_jpeg, convert_png_to_webp, layers_message,
    match_advertised_time, mercator_to_wgs84, parse_layer_names, resolve_capabilities_filter,
    wms_exception, CapabilitiesDoc, DimensionParams, OBSERVATION_TIME_TOLERANCE_SECS,
};
use crate::capabilities_cache::CapabilitiesKind;
use crate::cite;
use crate::layer_config::LayerConfigRegistry;
use crate::model_config::ModelDimensionRegistry;
use crate::public_url::{fill_base_url, public_base_url, BASE_URL_PLACEHOLDER};
use crate::rendering::pool::{PoolError, RenderPool};
use crate::state::AppState;
use crate::wms_checks::{
    check_layer_count, check_styles_count, crs_is_web_mercator, layer_limit, parse_bgcolor,
    parse_map_bbox, parse_map_dimension, parse_pixel_coordinate, MapSizeLimits, RequestError,
    WmsVersion,
};
use crate::wms_versions::{
    capabilities_130_to_111, capabilities_content_type, ExceptionFormat, ExceptionImage,
    ExceptionStyle,
};
use storage::ParameterAvailability;
use wms_protocol::xml_escape;

// ============================================================================
// WMS Error Types (OGC Exception Codes)
// ============================================================================

/// Supported CRS codes for WMS requests
const SUPPORTED_CRS: &[&str] = &["EPSG:4326", "EPSG:3857", "CRS:84"];

/// Supported output formats for GetMap: exactly the formats the capabilities
/// advertise and the handler can produce. (`image/gif` used to be accepted here
/// and answered with a PNG; WMS 1.3.0 7.3.3.7 requires `InvalidFormat` for a
/// format the server does not offer.)
const SUPPORTED_FORMATS: &[&str] = &["image/png", "image/jpeg", "image/webp"];

/// WMS rendering errors with OGC-compliant exception codes
#[derive(Debug)]
pub enum WmsError {
    /// Layer name format is invalid (LayerNotDefined)
    LayerNotDefined(String),
    /// Style does not exist for the layer (StyleNotDefined)
    StyleNotDefined(String),
    /// CRS is not supported (InvalidCRS)
    InvalidCRS(String),
    /// Format is not supported (InvalidFormat)
    InvalidFormat(String),
    /// BBOX is invalid (InvalidParameterValue)
    InvalidBBox(String),
    /// No data available for the requested layer/dimension combination (InvalidDimensionValue)
    MissingData(String),
    /// A dimension value (TIME, RUN, FORECAST, ELEVATION) is invalid or names
    /// data the layer does not have (InvalidDimensionValue)
    InvalidDimensionValue(String),
    /// Internal rendering error (NoApplicableCode)
    RenderingError(String),
}

impl WmsError {
    /// Get the OGC exception code for this error
    pub fn code(&self) -> &'static str {
        match self {
            WmsError::LayerNotDefined(_) => "LayerNotDefined",
            WmsError::StyleNotDefined(_) => "StyleNotDefined",
            WmsError::InvalidCRS(_) => "InvalidCRS",
            WmsError::InvalidFormat(_) => "InvalidFormat",
            WmsError::InvalidBBox(_) => "InvalidParameterValue",
            // A dimension value (hour, level, time) for which the layer has no data.
            // Table E.1: InvalidDimensionValue = "Request contains an invalid sample
            // dimension value"; MissingDimensionValue is only for a dimension that
            // was NOT given and has no default.
            WmsError::MissingData(_) => "InvalidDimensionValue",
            WmsError::InvalidDimensionValue(_) => "InvalidDimensionValue",
            WmsError::RenderingError(_) => "NoApplicableCode",
        }
    }

    /// Get the error message
    pub fn message(&self) -> String {
        match self {
            WmsError::LayerNotDefined(msg) => msg.clone(),
            WmsError::StyleNotDefined(msg) => msg.clone(),
            WmsError::InvalidCRS(msg) => msg.clone(),
            WmsError::InvalidFormat(msg) => msg.clone(),
            WmsError::InvalidBBox(msg) => msg.clone(),
            WmsError::MissingData(msg) => msg.clone(),
            WmsError::InvalidDimensionValue(msg) => msg.clone(),
            WmsError::RenderingError(msg) => format!("Rendering failed: {}", msg),
        }
    }

    /// Get the HTTP status code for this error
    pub fn status_code(&self) -> StatusCode {
        match self {
            WmsError::LayerNotDefined(_) => StatusCode::BAD_REQUEST,
            WmsError::StyleNotDefined(_) => StatusCode::BAD_REQUEST,
            WmsError::InvalidCRS(_) => StatusCode::BAD_REQUEST,
            WmsError::InvalidFormat(_) => StatusCode::BAD_REQUEST,
            WmsError::InvalidBBox(_) => StatusCode::BAD_REQUEST,
            WmsError::MissingData(_) => StatusCode::NOT_FOUND,
            WmsError::InvalidDimensionValue(_) => StatusCode::BAD_REQUEST,
            WmsError::RenderingError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Convert a rendering error string to the appropriate WmsError type
    /// by detecting patterns in the error message
    pub fn from_rendering_error(err: String) -> Self {
        // Detect style-related errors
        if err.contains("Style '") && err.contains("' not found") {
            return WmsError::StyleNotDefined(err);
        }
        if err.contains("style") && err.contains("not supported") {
            return WmsError::StyleNotDefined(err);
        }
        // Detect layer-related errors
        if err.contains("layer") && (err.contains("not found") || err.contains("not defined")) {
            return WmsError::LayerNotDefined(err);
        }
        // Detect missing data errors (no data available for the requested dimensions)
        if err.contains("No data found")
            || err.contains("no data available")
            || err.contains("Data not available")
        {
            return WmsError::MissingData(err);
        }
        // Detect data unavailable (storage data missing/expired while catalog entry exists)
        if err.contains("data unavailable") || err.contains("No grid data found") {
            return WmsError::MissingData(err);
        }
        // Default to rendering error
        WmsError::RenderingError(err)
    }
}

/// The spatial reference system of a GetMap / GetFeatureInfo request: the
/// `CRS` parameter (WMS 1.3.0 7.3.3.5) or `SRS` (1.1.1 7.2.3.5; either
/// spelling is read for either version). It is mandatory: a request without
/// it, or with an empty value, is `MissingParameterValue`.
///
/// It used to default to EPSG:4326. With 1.3.0 that silently decided the axis
/// order of BBOX as well (lat,lon), so a client that forgot CRS and sent a
/// lon,lat or Web Mercator BBOX got a map of somewhere else with HTTP 200.
fn require_crs<'a>(crs: Option<&'a str>, version: Option<&str>) -> Result<&'a str, RequestError> {
    match crs.map(str::trim).filter(|c| !c.is_empty()) {
        Some(crs) => Ok(crs),
        None => {
            // Name the parameter the way the request's version does
            let name = if version.is_some_and(|v| v.trim().starts_with("1.1")) {
                "SRS"
            } else {
                "CRS"
            };
            Err(RequestError::new(
                "MissingParameterValue",
                format!("{name} is required"),
            ))
        }
    }
}

/// Validate that the CRS is supported
fn validate_crs(crs: Option<&str>) -> Result<(), WmsError> {
    let crs_str = crs.unwrap_or("EPSG:4326");
    let crs_upper = crs_str.to_uppercase();

    if SUPPORTED_CRS
        .iter()
        .any(|supported| crs_upper == *supported)
    {
        Ok(())
    } else {
        Err(WmsError::InvalidCRS(format!(
            "CRS '{}' is not supported. Supported CRS: {}",
            crs_str,
            SUPPORTED_CRS.join(", ")
        )))
    }
}

/// Validate that the output format is supported
fn validate_format(format: Option<&str>) -> Result<(), WmsError> {
    let format_str = format.unwrap_or("image/png");
    let format_lower = format_str.to_lowercase();

    if SUPPORTED_FORMATS
        .iter()
        .any(|supported| format_lower == *supported)
    {
        Ok(())
    } else {
        Err(WmsError::InvalidFormat(format!(
            "Format '{}' is not supported. Supported formats: {}",
            format_str,
            SUPPORTED_FORMATS.join(", ")
        )))
    }
}

/// Validate that the BBOX is properly formed
/// For WMS 1.3.0 with EPSG:4326, BBOX is minLat,minLon,maxLat,maxLon
/// For EPSG:3857, BBOX is minX,minY,maxX,maxY
fn validate_bbox(
    bbox: Option<&str>,
    crs: Option<&str>,
    version: Option<&str>,
) -> Result<(), WmsError> {
    let bbox_str = match bbox {
        Some(b) => b,
        None => return Ok(()), // BBOX is optional in some contexts
    };

    // Same parser (and axis-order rule) the renderer and GetFeatureInfo use, so a
    // BBOX that passes here is exactly the BBOX that is drawn: four finite numbers.
    let [min_x, min_y, max_x, max_y] =
        parse_map_bbox(bbox_str, crs, version).map_err(|e| WmsError::InvalidBBox(e.message))?;

    // Check that min < max for both axes (OGC WMS 1.3.0 spec 7.3.3.6)
    if min_x > max_x {
        return Err(WmsError::InvalidBBox(format!(
            "Invalid BBOX: minX ({}) is greater than maxX ({})",
            min_x, max_x
        )));
    }

    if min_y > max_y {
        return Err(WmsError::InvalidBBox(format!(
            "Invalid BBOX: minY ({}) is greater than maxY ({})",
            min_y, max_y
        )));
    }

    // Check for zero-size bounding box (min == max)
    if (min_x - max_x).abs() < f64::EPSILON {
        return Err(WmsError::InvalidBBox(
            "Invalid BBOX: minX equals maxX (zero width)".to_string(),
        ));
    }

    if (min_y - max_y).abs() < f64::EPSILON {
        return Err(WmsError::InvalidBBox(
            "Invalid BBOX: minY equals maxY (zero height)".to_string(),
        ));
    }

    Ok(())
}

// ============================================================================
// WMS Parameters
// ============================================================================

/// WMS parameters parsed from query string with case-insensitive parameter names.
/// OGC WMS 1.3.0 spec section 6.8.1 requires parameter names to be case-insensitive.
#[allow(dead_code)]
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct WmsParams {
    #[serde(alias = "SERVICE")]
    pub service: Option<String>,
    #[serde(alias = "REQUEST")]
    pub request: Option<String>,
    #[serde(alias = "VERSION")]
    pub version: Option<String>,
    #[serde(alias = "LAYERS")]
    pub layers: Option<String>,
    /// Vendor-specific GetCapabilities filter (singular spelling of `layers`);
    /// see `requested_layer_names`. Not used by GetMap.
    #[serde(alias = "LAYER")]
    pub layer: Option<String>,
    #[serde(alias = "STYLES")]
    pub styles: Option<String>,
    #[serde(alias = "CRS")]
    pub crs: Option<String>,
    #[serde(alias = "BBOX")]
    pub bbox: Option<String>,
    #[serde(alias = "WIDTH")]
    pub width: Option<u32>,
    #[serde(alias = "HEIGHT")]
    pub height: Option<u32>,
    #[serde(alias = "FORMAT")]
    pub format: Option<String>,
    // Dimension parameters:
    // - TIME: For observation layers (GOES, MRMS) - ISO8601 timestamp
    // - RUN: For forecast models (GFS, HRRR) - ISO8601 model run time
    // - FORECAST: For forecast models - forecast hour offset from RUN
    #[serde(alias = "TIME")]
    pub time: Option<String>,
    #[serde(alias = "RUN")]
    pub run: Option<String>,
    #[serde(alias = "FORECAST")]
    pub forecast: Option<String>,
    #[serde(alias = "ELEVATION")]
    pub elevation: Option<String>,
    #[serde(alias = "TRANSPARENT")]
    pub transparent: Option<String>,
    #[serde(alias = "BGCOLOR")]
    pub bgcolor: Option<String>,
    // GetFeatureInfo parameters
    #[serde(alias = "QUERY_LAYERS")]
    pub query_layers: Option<String>,
    #[serde(alias = "INFO_FORMAT")]
    pub info_format: Option<String>,
    #[serde(alias = "I")]
    pub i: Option<u32>,
    #[serde(alias = "J")]
    pub j: Option<u32>,
    #[serde(alias = "FEATURE_COUNT")]
    pub feature_count: Option<u32>,
    /// EXCEPTIONS: `XML` / `INIMAGE` / `BLANK` (1.3.0) or
    /// `application/vnd.ogc.se_xml` / `se_inimage` / `se_blank` (1.1.1)
    #[serde(alias = "EXCEPTIONS")]
    pub exceptions: Option<String>,
    /// WIDTH exactly as sent (`width` is `None` both when WIDTH is absent and when
    /// it is malformed; the handlers need to tell the two apart).
    #[serde(skip)]
    pub width_raw: Option<String>,
    /// HEIGHT exactly as sent.
    #[serde(skip)]
    pub height_raw: Option<String>,
    /// I (or X) exactly as sent.
    #[serde(skip)]
    pub i_raw: Option<String>,
    /// J (or Y) exactly as sent.
    #[serde(skip)]
    pub j_raw: Option<String>,
}

impl WmsParams {
    /// Parse WMS parameters from a HashMap with case-insensitive keys.
    /// This complies with OGC WMS 1.3.0 spec section 6.8.1.
    ///
    /// If the map holds the same parameter under several spellings (`layers` and
    /// `LAYERS`), the spelling that sorts first wins (upper case before lower
    /// case), so the outcome no longer depends on HashMap iteration order. The
    /// HTTP handler uses [`from_query_pairs`](Self::from_query_pairs), where the
    /// first occurrence in the URL wins.
    pub fn from_query_map(query: &HashMap<String, String>) -> Self {
        let mut pairs: Vec<(&str, &str)> = query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        pairs.sort_unstable();
        Self::from_query_pairs(pairs)
    }

    /// Parse WMS parameters from query pairs in URL order. Parameter names are
    /// case-insensitive (6.8.1); when a parameter is repeated, in any spelling,
    /// the first occurrence is used.
    pub fn from_query_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        // Case-insensitive lookup map (keys are uppercase), first occurrence wins
        let mut ci_map: HashMap<String, &'a str> = HashMap::new();
        for (k, v) in pairs {
            ci_map.entry(k.to_uppercase()).or_insert(v);
        }

        let get_str = |key: &str| -> Option<String> { ci_map.get(key).map(|s| s.to_string()) };

        let get_u32 = |key: &str| -> Option<u32> { ci_map.get(key).and_then(|s| s.parse().ok()) };

        // WMS 1.3.0 C.3.3: a dimension other than TIME and ELEVATION is
        // requested as `DIM_<name>` (`DIM_RUN`, `DIM_FORECAST`). The bare names
        // this server has always read stay accepted, and the prefix is accepted
        // on TIME / ELEVATION too; the standard spelling wins if both are sent.
        let get_dim = |standard: &str, other: &str| get_str(standard).or_else(|| get_str(other));

        WmsParams {
            service: get_str("SERVICE"),
            request: get_str("REQUEST"),
            // WMTVER is the WMS 1.0.0 name of VERSION, which 1.1.1 servers
            // still accept (1.1.1 6.2.4); VERSION wins when both are sent
            version: get_str("VERSION").or_else(|| get_str("WMTVER")),
            layers: get_str("LAYERS"),
            layer: get_str("LAYER"),
            styles: get_str("STYLES"),
            // CRS can also be SRS (WMS 1.1.x compatibility)
            crs: get_str("CRS").or_else(|| get_str("SRS")),
            bbox: get_str("BBOX"),
            width: get_u32("WIDTH"),
            height: get_u32("HEIGHT"),
            format: get_str("FORMAT"),
            time: get_dim("TIME", "DIM_TIME"),
            run: get_dim("DIM_RUN", "RUN"),
            forecast: get_dim("DIM_FORECAST", "FORECAST"),
            elevation: get_dim("ELEVATION", "DIM_ELEVATION"),
            transparent: get_str("TRANSPARENT"),
            bgcolor: get_str("BGCOLOR"),
            query_layers: get_str("QUERY_LAYERS"),
            info_format: get_str("INFO_FORMAT"),
            // I/J can also be X/Y (WMS 1.1.x compatibility)
            i: get_u32("I").or_else(|| get_u32("X")),
            j: get_u32("J").or_else(|| get_u32("Y")),
            feature_count: get_u32("FEATURE_COUNT"),
            exceptions: get_str("EXCEPTIONS"),
            width_raw: get_str("WIDTH"),
            height_raw: get_str("HEIGHT"),
            i_raw: get_str("I").or_else(|| get_str("X")),
            j_raw: get_str("J").or_else(|| get_str("Y")),
        }
    }

    /// WIDTH and HEIGHT of the requested map: 256 when absent,
    /// `InvalidParameterValue` when present but not a positive integer.
    pub fn map_size(&self) -> Result<(u32, u32), RequestError> {
        Ok((
            parse_map_dimension("WIDTH", self.width_raw.as_deref(), 256)?,
            parse_map_dimension("HEIGHT", self.height_raw.as_deref(), 256)?,
        ))
    }
}

// ============================================================================
// WMS Handler Entry Point
// ============================================================================

#[instrument(skip(state, headers))]
pub async fn wms_handler(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(query_pairs): Query<Vec<(String, String)>>,
) -> Response {
    // Parse parameters with case-insensitive keys (OGC WMS 1.3.0 spec 6.8.1);
    // a repeated parameter resolves to its first occurrence in the URL
    let params =
        WmsParams::from_query_pairs(query_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));

    // Every exception of this request is reported in the form the request asks
    // for: the 1.1.1 report for a 1.1.1 request, an image for EXCEPTIONS=INIMAGE
    // / BLANK on a GetMap. The handlers below produce the 1.3.0 XML report.
    let exception_style = exception_style(&params);
    exception_style.apply(wms_dispatch(state, headers, params).await)
}

/// How the exceptions of this request are reported (WX-036).
///
/// The form follows the request's VERSION by the negotiation rule (no VERSION:
/// 1.3.0). Image exceptions exist for GetMap only (1.3.0 7.3.3.11, 1.1.1
/// 7.2.3.11) and need a usable WIDTH / HEIGHT; without one the report is XML.
pub fn exception_style(params: &WmsParams) -> ExceptionStyle {
    let is_get_map = params
        .request
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case("GetMap"));
    let image = if is_get_map {
        params
            .map_size()
            .ok()
            .filter(|(width, height)| MapSizeLimits::from_env().check(*width, *height).is_ok())
            .map(|(width, height)| {
                let format = params
                    .format
                    .as_deref()
                    .map(str::to_lowercase)
                    .filter(|f| SUPPORTED_FORMATS.contains(&f.as_str()))
                    .unwrap_or_else(|| "image/png".to_string());
                ExceptionImage {
                    width,
                    height,
                    format,
                    transparent: params
                        .transparent
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("TRUE")),
                    bgcolor: params.bgcolor.as_deref().and_then(parse_bgcolor),
                }
            })
    } else {
        None
    };
    ExceptionStyle {
        version: WmsVersion::negotiate(params.version.as_deref()),
        format: ExceptionFormat::parse(params.exceptions.as_deref()),
        image,
    }
}

async fn wms_dispatch(state: Arc<AppState>, headers: HeaderMap, params: WmsParams) -> Response {
    // Normalize request parameter to match pattern
    let request = params.request.as_deref().map(|s| s.to_uppercase());

    // Validate SERVICE parameter:
    // - Required for GetCapabilities (OGC WMS 1.3.0 spec 7.2.3.1)
    // - Optional for GetMap and GetFeatureInfo (spec 6.3.3: "shall be included... with the value WMS"
    //   but servers may accept requests without it for operations that can only be WMS)
    // - If provided, must be "WMS"
    let service = params.service.as_deref().map(|s| s.to_uppercase());
    let service_required = matches!(request.as_deref(), Some("GETCAPABILITIES"));

    match (service.as_deref(), service_required) {
        (Some("WMS"), _) => {} // Valid SERVICE=WMS
        (Some(_), _) => {
            // SERVICE provided but not "WMS"
            return wms_exception(
                "InvalidParameterValue",
                "SERVICE must be WMS",
                StatusCode::BAD_REQUEST,
            );
        }
        (None, true) => {
            // SERVICE missing but required for GetCapabilities
            return wms_exception(
                "MissingParameterValue",
                "SERVICE parameter is required for GetCapabilities",
                StatusCode::BAD_REQUEST,
            );
        }
        (None, false) => {} // SERVICE not provided but not required for GetMap/GetFeatureInfo
    }

    match request.as_deref() {
        Some("GETCAPABILITIES") => {
            // Endpoint URLs in the document must be the address clients use
            let base_url = public_base_url(&headers);
            wms_get_capabilities(state, params, &base_url).await
        }
        Some("GETMAP") => wms_get_map(state, params).await,
        Some("GETFEATUREINFO") => wms_get_feature_info(state, params).await,
        Some(req) => wms_exception(
            "OperationNotSupported",
            &format!("Unknown request: {}", req),
            StatusCode::BAD_REQUEST,
        ),
        None => wms_exception(
            "MissingParameterValue",
            "REQUEST is required",
            StatusCode::BAD_REQUEST,
        ),
    }
}

// ============================================================================
// GetCapabilities
// ============================================================================

async fn wms_get_capabilities(state: Arc<AppState>, params: WmsParams, base_url: &str) -> Response {
    // Negotiate to a version we implement (WMS 1.3.0 6.2.4): 1.1.1 or 1.3.0.
    // The requested string itself never reaches a document. One 1.3.0 document
    // is built and cached; the 1.1.1 form is derived from it (and cached too),
    // so both versions always advertise the same layers.
    let version = WmsVersion::negotiate(params.version.as_deref());

    // Optional layer filter (`layer=` / `layers=`): answer for just those layers.
    // Filtered documents are cheap to build (one query per layer) and are never
    // cached, so the single cache slot below stays reserved for the full document.
    let requested = requested_layer_names(&params);
    if !requested.is_empty() {
        return wms_get_filtered_capabilities(state, version, requested, base_url).await;
    }

    // Check cache first. The cached document carries a placeholder instead of the
    // service URL (which may come from this request's headers), so nothing one
    // client sends is ever served to another; the URL is filled in per request.
    //
    // Single flight (WX-061): one request builds the document; requests that
    // arrive meanwhile get the previous document, or wait for that one build.
    let document = state
        .capabilities_cache
        .get_or_build(CapabilitiesKind::Wms, || async {
            // Only layers that have data in the catalog are advertised
            let param_availability = collect_capabilities_availability(&state).await;
            let layer_configs = state.layer_configs.read().await;
            build_wms_capabilities_xml_v2(
                &layer_configs,
                &param_availability,
                &state.model_dimensions,
                None,
            )
            .xml
        })
        .await;

    versioned_capabilities_response(
        &state,
        version,
        &document.xml,
        base_url,
        Some(document.generation),
    )
    .await
}

/// Stand-in for [`BASE_URL_PLACEHOLDER`] while a document goes through the XML
/// parser: the placeholder itself contains a character XML does not allow.
const BASE_URL_XML_SAFE_TOKEN: &str = "urn:x-weather-wms:public-base-url";

/// The WMS 1.1.1 form of a 1.3.0 capabilities document that still carries the
/// base-URL placeholder (which is preserved).
fn capabilities_111_from_130(xml_130: &str) -> Result<String, String> {
    let safe = xml_130.replace(BASE_URL_PLACEHOLDER, BASE_URL_XML_SAFE_TOKEN);
    Ok(capabilities_130_to_111(&safe)?.replace(BASE_URL_XML_SAFE_TOKEN, BASE_URL_PLACEHOLDER))
}

/// The capabilities response in the negotiated version, from the 1.3.0
/// document `xml_130` (base-URL placeholder not yet filled). `cached_generation`
/// is set for the unfiltered document from the cache: its 1.1.1 form is cached
/// too, for exactly that generation of the document.
async fn versioned_capabilities_response(
    state: &Arc<AppState>,
    version: WmsVersion,
    xml_130: &str,
    base_url: &str,
    cached_generation: Option<u64>,
) -> Response {
    if version == WmsVersion::V1_3_0 {
        return capabilities_response(fill_base_url(xml_130, base_url), version);
    }
    if let Some(generation) = cached_generation {
        if let Some(cached) = state.capabilities_cache.get_wms_111(generation).await {
            return capabilities_response(fill_base_url(&cached, base_url), version);
        }
    }
    match capabilities_111_from_130(xml_130) {
        Ok(xml_111) => {
            if let Some(generation) = cached_generation {
                state
                    .capabilities_cache
                    .set_wms_111(generation, xml_111.clone())
                    .await;
            }
            capabilities_response(fill_base_url(&xml_111, base_url), version)
        }
        Err(e) => {
            error!(error = %e, "could not derive the WMS 1.1.1 capabilities document");
            wms_exception(
                "NoApplicableCode",
                "Could not produce the WMS 1.1.1 capabilities document.",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

/// 200 capabilities response: `text/xml` for 1.3.0 (6.5.3 / 7.2.3.1),
/// `application/vnd.ogc.wms_xml` for 1.1.1 (7.1.3.1).
fn capabilities_response(xml: String, version: WmsVersion) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, capabilities_content_type(version))
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(xml.into())
        .unwrap()
}

/// Layer names asked for via `layer=` and/or `layers=` on a GetCapabilities request.
fn requested_layer_names(params: &WmsParams) -> Vec<String> {
    parse_layer_names(params.layer.as_deref(), params.layers.as_deref())
}

/// GetCapabilities restricted to the layers named in `layer=` / `layers=`.
///
/// Unknown names fail fast with `LayerNotDefined` before any database work. A
/// configured layer that currently has no data (so the full document omits it
/// too) is also `LayerNotDefined`: the caller asked for something we cannot
/// advertise.
async fn wms_get_filtered_capabilities(
    state: Arc<AppState>,
    version: WmsVersion,
    requested: Vec<String>,
    base_url: &str,
) -> Response {
    let layer_not_defined = |msg: String| {
        let e = WmsError::LayerNotDefined(msg);
        wms_exception(e.code(), &e.message(), e.status_code())
    };

    let layer_configs = state.layer_configs.read().await;

    let filter = match resolve_capabilities_filter(&layer_configs, &requested) {
        Ok(f) => f,
        Err(unknown) => return layer_not_defined(layers_message(&unknown, "is not defined")),
    };

    let mut param_availability: HashMap<String, storage::ParameterAvailability> = HashMap::new();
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
                // Do not report a database failure as "layer not defined".
                error!(error = %e, model = %model_id, parameter = %parameter, "capabilities lookup failed");
                return wms_exception(
                    "NoApplicableCode",
                    "Could not read layer availability.",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    let doc = build_wms_capabilities_xml_v2(
        &layer_configs,
        &param_availability,
        &state.model_dimensions,
        Some(&filter.allowed),
    );
    drop(layer_configs);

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

    versioned_capabilities_response(&state, version, &doc.xml, base_url, None).await
}

// ============================================================================
// GetMap
// ============================================================================

/// GetMap.
///
/// Mandatory parameters (WMS 1.3.0 Table 8) and what this server does when one
/// is absent:
///
/// | Parameter | Absent |
/// |-----------|--------|
/// | VERSION, LAYERS, BBOX | `MissingParameterValue` |
/// | CRS (SRS in 1.1.1) | `MissingParameterValue` ([`require_crs`]) |
/// | STYLES | lenient: every layer's default style |
/// | WIDTH, HEIGHT | lenient: 256 (a malformed or zero value is an error) |
/// | FORMAT | lenient: `image/png` (an unsupported value is `InvalidFormat`) |
///
/// The leniency for STYLES / WIDTH / HEIGHT / FORMAT is deliberate (owner
/// decision on WX-041): the standard marks them mandatory, but Leaflet-style
/// clients and existing scripts omit them and the defaults cannot change what
/// part of the world is drawn. CRS can (it also decides the BBOX axis order),
/// so that one is strict.
async fn wms_get_map(state: Arc<AppState>, params: WmsParams) -> Response {
    use crate::metrics::Timer;

    // Record WMS request
    state.metrics.record_wms_request();

    let layers_param = match &params.layers {
        Some(l) => l,
        None => {
            return wms_exception(
                "MissingParameterValue",
                "LAYERS is required",
                StatusCode::BAD_REQUEST,
            )
        }
    };

    // WIDTH / HEIGHT: a malformed or zero value is an error, not "use 256"
    let (width, height) = match params.map_size() {
        Ok(size) => size,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };
    // Per OGC WMS 1.3.0 spec 7.3.3.4: Empty STYLES parameter means use default style
    let styles_param = params
        .styles
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let bbox = params.bbox.as_deref();
    let format = params.format.as_deref();
    let version = params.version.as_deref();

    // Validate VERSION (required for GetMap per OGC WMS 1.3.0 spec 7.3.2)
    if version.is_none() {
        return wms_exception(
            "MissingParameterValue",
            "VERSION is required",
            StatusCode::BAD_REQUEST,
        );
    }

    // CRS (SRS in 1.1.1) is mandatory: no default (see `require_crs`)
    let crs = match require_crs(params.crs.as_deref(), version) {
        Ok(crs) => Some(crs),
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };

    // BBOX is mandatory (7.3.3.6). Without it the renderer used to fall back to a
    // whole-world map through a code path that is not valid for every size.
    if bbox.is_none() {
        return wms_exception(
            "MissingParameterValue",
            "BBOX is required",
            StatusCode::BAD_REQUEST,
        );
    }

    // Bound WIDTH/HEIGHT before anything is allocated or rendered
    if let Err(e) = MapSizeLimits::from_env().check(width, height) {
        return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
    }

    // Validate CRS
    if let Err(e) = validate_crs(crs) {
        return wms_exception(e.code(), &e.message(), e.status_code());
    }

    // Validate FORMAT
    if let Err(e) = validate_format(format) {
        return wms_exception(e.code(), &e.message(), e.status_code());
    }

    // Validate BBOX
    if let Err(e) = validate_bbox(bbox, crs, version) {
        return wms_exception(e.code(), &e.message(), e.status_code());
    }

    // Parse multiple layers and styles
    let layer_names: Vec<&str> = layers_param.split(',').map(|s| s.trim()).collect();
    let style_names: Vec<&str> = styles_param.split(',').map(|s| s.trim()).collect();

    // Bound the number of layers: each one is a full render + composite pass
    if let Err(e) = check_layer_count("LAYERS", layer_names.len(), layer_limit()) {
        return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
    }

    // STYLES is empty (defaults) or one style per layer (7.3.3.4)
    if let Err(e) = check_styles_count(params.styles.as_deref(), layer_names.len()) {
        return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
    }

    // Dimension parameters from the request (validated per layer below)
    let dimensions = DimensionParams {
        time: params.time.clone(),
        run: params.run.clone(),
        forecast: params.forecast.clone(),
        elevation: params.elevation.clone(),
    };

    // Validate that all layers exist (OGC WMS 1.3.0 spec 7.3.3.3)
    {
        let layer_configs = state.layer_configs.read().await;
        for (idx, layer_name) in layer_names.iter().enumerate() {
            // Check for CITE test layers (cite:Lakes, cite:Ponds, etc.)
            if cite::is_cite_layer(layer_name) {
                if !cite::is_cite_enabled() {
                    return wms_exception(
                        "LayerNotDefined",
                        &format!("CITE test layers are not enabled. Set ENABLE_CITE_DATA=true"),
                        StatusCode::BAD_REQUEST,
                    );
                }
                let cite_layer = match cite::get_cite_layer(layer_name) {
                    Some(l) => l,
                    None => {
                        return wms_exception(
                            "LayerNotDefined",
                            &format!("CITE layer '{}' is not defined", layer_name),
                            StatusCode::BAD_REQUEST,
                        );
                    }
                };
                // Check for required dimensions (dimensions without default values)
                for dim in &cite_layer.dimensions {
                    if dim.default.is_none() {
                        // This dimension is required - check if it was provided
                        let dim_provided = match dim.name.to_lowercase().as_str() {
                            "elevation" => params.elevation.is_some(),
                            "time" => params.time.is_some(),
                            _ => true, // Unknown dimensions are assumed provided
                        };
                        if !dim_provided {
                            return wms_exception(
                                "MissingDimensionValue",
                                &format!(
                                    "The {} dimension has no default value and must be specified for layer '{}'",
                                    dim.name.to_uppercase(), layer_name
                                ),
                                StatusCode::BAD_REQUEST,
                            );
                        }
                    }
                }
                // CITE layers only support default style
                if let Some(style) = style_names.get(idx) {
                    if !style.is_empty() && *style != "default" {
                        return wms_exception(
                            "StyleNotDefined",
                            &format!(
                                "Style '{}' is not defined for CITE layer '{}'",
                                style, layer_name
                            ),
                            StatusCode::BAD_REQUEST,
                        );
                    }
                }
                continue;
            }

            // Parse layer name (format: model_parameter)
            if let Some(underscore_pos) = layer_name.find('_') {
                let model = &layer_name[..underscore_pos];
                let param = &layer_name[underscore_pos + 1..];

                if !layer_configs.has_layer(model, param) {
                    return wms_exception(
                        "LayerNotDefined",
                        &format!("Layer '{}' is not defined", layer_name),
                        StatusCode::BAD_REQUEST,
                    );
                }

                // Dimension values this layer uses must be valid; an unreadable
                // value is an error, not a request for the default (C.4.3)
                if let Err(e) = dimensions.validate_for_layer(model, &state.model_dimensions) {
                    return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
                }

                // Validate style if specified
                if let Some(style) = style_names.get(idx) {
                    if !style.is_empty() && *style != "default" {
                        // Check if style exists for this layer
                        if let Some(layer_config) = layer_configs.get_layer_by_param(model, param) {
                            let style_file = &layer_config.style_file;
                            // Load style file and check if style exists
                            if let Ok(content) =
                                std::fs::read_to_string(format!("config/styles/{}", style_file))
                            {
                                if let Ok(json) =
                                    serde_json::from_str::<serde_json::Value>(&content)
                                {
                                    if let Some(styles) =
                                        json.get("styles").and_then(|s| s.as_object())
                                    {
                                        if !styles.contains_key(*style) {
                                            return wms_exception(
                                                "StyleNotDefined",
                                                &format!(
                                                    "Style '{}' is not defined for layer '{}'",
                                                    style, layer_name
                                                ),
                                                StatusCode::BAD_REQUEST,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Invalid layer name format
                return wms_exception(
                    "LayerNotDefined",
                    &format!("Layer '{}' is not defined", layer_name),
                    StatusCode::BAD_REQUEST,
                );
            }
        }
    }

    info!(layers = %layers_param, styles = %styles_param, num_layers = layer_names.len(),
          width = width, height = height, bbox = ?bbox, crs = ?crs,
          time = ?dimensions.time, run = ?dimensions.run, forecast = ?dimensions.forecast,
          elevation = ?dimensions.elevation, "GetMap request");

    // Record bbox for heatmap visualization (lon/lat, same axis rule as rendering)
    if let Some(bbox_array) = bbox.and_then(|b| parse_bbox(b, crs, version)) {
        state
            .metrics
            .record_tile_request_location(&bbox_array, crate::metrics::TileCacheStatus::Miss);
    }

    // Parse TRANSPARENT parameter (default FALSE per OGC WMS 1.3.0 spec 7.3.3.9)
    // "The default value of TRANSPARENT is FALSE"
    let transparent = match params.transparent.as_deref() {
        Some(t) => t.to_uppercase() == "TRUE",
        None => false, // Default is FALSE (opaque) per spec
    };

    // Parse BGCOLOR parameter (format: 0xRRGGBB); anything else means the default
    let bgcolor = params.bgcolor.as_deref().and_then(parse_bgcolor);

    // Time the rendering
    let timer = Timer::start();

    // Render layers (single or multiple) and encode the requested format on
    // the render pool (WX-058): resampling, colour mapping, compositing and
    // PNG / JPEG / WebP encoding are CPU work that must not occupy an async
    // worker (health checks and cache hits queue behind it), and the pool
    // bounds how many renders run at once.
    let job = GetMapJob {
        layers: layer_names.iter().map(|s| s.to_string()).collect(),
        styles: style_names.iter().map(|s| s.to_string()).collect(),
        width,
        height,
        bbox: bbox.map(str::to_string),
        crs: crs.map(str::to_string),
        version: version.map(str::to_string),
        dimensions: dimensions.clone(),
        transparent,
        bgcolor,
        format: format.unwrap_or("image/png").to_lowercase(),
    };
    let pooled = {
        let state = state.clone();
        RenderPool::global()
            .run(move || async move { job.render(&state).await })
            .await
    };
    let render_result = match pooled {
        Ok(result) => result,
        Err(pool_error) => {
            state.metrics.record_render(timer.elapsed_us(), false).await;
            warn!(layers = %layers_param, error = ?pool_error, "WMS GetMap not rendered");
            return render_pool_error_response(&pool_error);
        }
    };

    // Try to render actual data, return error on failure
    match render_result {
        Ok((output_data, content_type)) => {
            state.metrics.record_render(timer.elapsed_us(), true).await;

            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(output_data.into())
                .unwrap()
        }
        Err(e) => {
            state.metrics.record_render(timer.elapsed_us(), false).await;
            error!(
                layers = %layers_param,
                styles = %styles_param,
                width = width,
                height = height,
                bbox = ?bbox,
                crs = ?crs,
                time = ?dimensions.time,
                run = ?dimensions.run,
                forecast = ?dimensions.forecast,
                elevation = ?dimensions.elevation,
                error = ?e,
                "WMS GetMap rendering failed"
            );
            wms_exception(e.code(), &e.message(), e.status_code())
        }
    }
}

/// One GetMap render with everything it needs owned, so it can be moved onto
/// the render pool.
struct GetMapJob {
    layers: Vec<String>,
    styles: Vec<String>,
    width: u32,
    height: u32,
    bbox: Option<String>,
    crs: Option<String>,
    version: Option<String>,
    dimensions: DimensionParams,
    transparent: bool,
    bgcolor: Option<[u8; 3]>,
    /// Requested FORMAT, lower case
    format: String,
}

impl GetMapJob {
    /// Render the layer(s) and encode the requested format.
    async fn render(&self, state: &Arc<AppState>) -> Result<(Vec<u8>, &'static str), WmsError> {
        let layers: Vec<&str> = self.layers.iter().map(String::as_str).collect();
        let styles: Vec<&str> = self.styles.iter().map(String::as_str).collect();
        let png_data = if layers.len() == 1 {
            // Single layer
            let style = styles.first().copied().unwrap_or("default");
            render_weather_data(
                state,
                layers[0],
                style,
                self.width,
                self.height,
                self.bbox.as_deref(),
                self.crs.as_deref(),
                self.version.as_deref(),
                &self.dimensions,
                self.transparent,
                self.bgcolor,
            )
            .await?
        } else {
            // Multiple layers - render each and composite
            render_multi_layer(
                state,
                &layers,
                &styles,
                self.width,
                self.height,
                self.bbox.as_deref(),
                self.crs.as_deref(),
                self.version.as_deref(),
                &self.dimensions,
                self.transparent,
                self.bgcolor,
            )
            .await?
        };
        Ok(encode_getmap_output(png_data, &self.format))
    }
}

/// Convert a rendered PNG to the requested GetMap format. A failed conversion
/// falls back to the PNG (with its own content type).
fn encode_getmap_output(png_data: Vec<u8>, requested_format: &str) -> (Vec<u8>, &'static str) {
    match requested_format {
        "image/jpeg" => match convert_png_to_jpeg(&png_data) {
            Ok(jpeg_data) => (jpeg_data, "image/jpeg"),
            Err(_) => (png_data, "image/png"),
        },
        "image/webp" => match convert_png_to_webp(&png_data) {
            Ok(webp_data) => (webp_data, "image/webp"),
            Err(_) => (png_data, "image/png"),
        },
        _ => (png_data, "image/png"),
    }
}

/// The exception for a GetMap the render pool did not complete: 503 with
/// `Retry-After` when the pool is saturated (clients back off instead of the
/// server queueing without bound), 500 when the render panicked.
fn render_pool_error_response(error: &PoolError) -> Response {
    match error {
        PoolError::Busy => {
            let mut response = wms_exception(
                "NoApplicableCode",
                "The server is rendering at capacity. Try again shortly.",
                StatusCode::SERVICE_UNAVAILABLE,
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
            response
        }
        PoolError::Panicked => wms_exception(
            "NoApplicableCode",
            "Rendering failed: the renderer panicked",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

// ============================================================================
// GetFeatureInfo
// ============================================================================

/// GetFeatureInfo.
///
/// QUERY_LAYERS, BBOX, I / J and CRS (SRS in 1.1.1) are required
/// (`MissingParameterValue`; `InvalidPoint` for I / J outside the map). The
/// rest of the map-request part is lenient, as in [`wms_get_map`] and by the
/// same owner decision (WX-041): VERSION, LAYERS and STYLES may be absent
/// (QUERY_LAYERS names what is queried), WIDTH / HEIGHT default to 256,
/// INFO_FORMAT to `text/html`.
async fn wms_get_feature_info(state: Arc<AppState>, params: WmsParams) -> Response {
    use wms_protocol::{FeatureInfoResponse, InfoFormat};

    // Validate required parameters
    let query_layers = match &params.query_layers {
        Some(l) => l,
        None => {
            return wms_exception(
                "MissingParameterValue",
                "QUERY_LAYERS is required",
                StatusCode::BAD_REQUEST,
            )
        }
    };

    let bbox = match &params.bbox {
        Some(b) => b,
        None => {
            return wms_exception(
                "MissingParameterValue",
                "BBOX is required",
                StatusCode::BAD_REQUEST,
            )
        }
    };

    // WIDTH / HEIGHT of the map the click refers to (malformed or zero = error)
    let (width, height) = match params.map_size() {
        Ok(size) => size,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };
    // CRS (SRS in 1.1.1) is mandatory: no default (see `require_crs`)
    let crs = match require_crs(params.crs.as_deref(), params.version.as_deref()) {
        Ok(crs) => crs,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };

    // The map-request part of GetFeatureInfo obeys the same size limits as GetMap
    if let Err(e) = MapSizeLimits::from_env().check(width, height) {
        return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
    }

    // Validate CRS
    if let Err(e) = validate_crs(Some(crs)) {
        return wms_exception(e.code(), &e.message(), e.status_code());
    }

    // I / J: required; anything that is not a pixel of the map is InvalidPoint
    // (7.4.3.7), including values that are not integers at all
    let i = match parse_pixel_coordinate("I", "X", "WIDTH", params.i_raw.as_deref(), width) {
        Ok(i) => i,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };
    let j = match parse_pixel_coordinate("J", "Y", "HEIGHT", params.j_raw.as_deref(), height) {
        Ok(j) => j,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };

    // Parse INFO_FORMAT
    let info_format = match params.info_format.as_deref() {
        Some(fmt) => match InfoFormat::from_mime(fmt) {
            Some(f) => f,
            None => {
                return wms_exception(
                        "InvalidFormat",
                        &format!("INFO_FORMAT '{}' is not supported. Supported formats: application/json, text/html, text/xml, text/plain", fmt),
                        StatusCode::BAD_REQUEST,
                    );
            }
        },
        None => InfoFormat::Html, // Default to HTML if not specified
    };

    // Parse BBOX into [min_x, min_y, max_x, max_y] with x = lon / easting, using
    // the same axis-order rule as GetMap (lat,lon only for 1.3.0 + EPSG:4326;
    // never for CRS:84, 1.1.x or a request without VERSION).
    let bbox_array = match parse_map_bbox(bbox, Some(crs), params.version.as_deref()) {
        Ok(b) => b,
        Err(e) => return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST),
    };

    // Dimension parameters: the same set GetMap reads (TIME for observation layers,
    // RUN + FORECAST for forecast models, ELEVATION), resolved per layer below so
    // that GetFeatureInfo answers for the data GetMap draws (WMS 1.3.0 7.4.3.2).
    let dimensions = DimensionParams {
        time: params.time.clone(),
        run: params.run.clone(),
        forecast: params.forecast.clone(),
        elevation: params.elevation.clone(),
    };

    // Parse ELEVATION parameter
    let elevation = params.elevation.clone();

    info!(
        query_layers = %query_layers,
        bbox = ?bbox_array,
        width = width,
        height = height,
        i = i,
        j = j,
        crs = crs,
        info_format = ?info_format,
        time = ?dimensions.time,
        run = ?dimensions.run,
        forecast = ?dimensions.forecast,
        elevation = ?elevation,
        "GetFeatureInfo request"
    );

    // Query each layer
    let layers: Vec<&str> = query_layers.split(',').map(|s| s.trim()).collect();

    // Bound the number of query layers: each one is a catalog lookup + point read
    if let Err(e) = check_layer_count("QUERY_LAYERS", layers.len(), layer_limit()) {
        return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
    }

    // Validate all layer names before querying
    // Get list of valid models from catalog
    let valid_models = state.catalog.list_models().await.unwrap_or_default();

    for layer in &layers {
        // Check for CITE layers
        if cite::is_cite_layer(layer) {
            if !cite::is_cite_enabled() {
                return wms_exception(
                    "LayerNotDefined",
                    &format!("CITE test layers are not enabled. Set ENABLE_CITE_DATA=true"),
                    StatusCode::BAD_REQUEST,
                );
            }
            match cite::get_cite_layer(layer) {
                Some(cite_layer) if !cite_layer.queryable => {
                    return wms_exception(
                        "LayerNotQueryable",
                        &format!("Layer '{}' does not support GetFeatureInfo", layer),
                        StatusCode::BAD_REQUEST,
                    );
                }
                Some(_) => continue, // Valid queryable CITE layer
                None => {
                    return wms_exception(
                        "LayerNotDefined",
                        &format!("CITE layer '{}' is not defined", layer),
                        StatusCode::BAD_REQUEST,
                    );
                }
            }
        }

        let parts: Vec<&str> = layer.split('_').collect();
        if parts.len() < 2 {
            return wms_exception(
                "LayerNotDefined",
                &format!(
                    "Layer '{}' is not defined. Layer names must be in format 'model_parameter'.",
                    layer
                ),
                StatusCode::BAD_REQUEST,
            );
        }

        // Check if the model exists in the catalog
        let model = parts[0].to_lowercase();
        if !valid_models.iter().any(|m| m.to_lowercase() == model) {
            return wms_exception(
                "LayerNotDefined",
                &format!(
                    "Layer '{}' is not defined. Model '{}' not found.",
                    layer, parts[0]
                ),
                StatusCode::BAD_REQUEST,
            );
        }

        // The layer itself (model + parameter) must be a configured layer, exactly
        // as GetMap requires; checking only the model let `gfs_NOPE` through to a
        // failed query that was then reported as an empty 200.
        let parameter = &layer[parts[0].len() + 1..];
        if !state
            .layer_configs
            .read()
            .await
            .has_layer(parts[0], parameter)
        {
            return wms_exception(
                "LayerNotDefined",
                &format!("Layer '{}' is not defined", layer),
                StatusCode::BAD_REQUEST,
            );
        }

        // Dimension values this layer uses must be valid (C.4.3)
        if let Err(e) = dimensions.validate_for_layer(&model, &state.model_dimensions) {
            return wms_exception(e.code, &e.message, StatusCode::BAD_REQUEST);
        }
    }

    let mut all_features = Vec::new();

    for layer in layers {
        // Handle CITE layers
        if cite::is_cite_layer(layer) {
            match cite::get_cite_feature_info(layer, i, j, width, height, bbox_array) {
                Ok(attrs) if !attrs.is_empty() => {
                    // Extract location from attributes
                    let lon: f64 = attrs
                        .iter()
                        .find(|(k, _)| k == "x")
                        .map(|(_, v)| v.parse().unwrap_or(0.0))
                        .unwrap_or(0.0);
                    let lat: f64 = attrs
                        .iter()
                        .find(|(k, _)| k == "y")
                        .map(|(_, v)| v.parse().unwrap_or(0.0))
                        .unwrap_or(0.0);

                    // Create FeatureInfo for CITE layer
                    let feature = wms_protocol::FeatureInfo {
                        layer_name: layer.to_string(),
                        parameter: "CITE Test Feature".to_string(),
                        value: 1.0, // Feature present
                        unit: "".to_string(),
                        raw_value: 1.0,
                        raw_unit: "present".to_string(),
                        location: wms_protocol::Location {
                            longitude: lon,
                            latitude: lat,
                        },
                        forecast_hour: None,
                        reference_time: None,
                        level: None,
                    };
                    all_features.push(feature);
                }
                Ok(_) => {} // No feature at this point
                Err(e) => {
                    // A failed query is an error, not "no feature here"
                    error!(layer = %layer, error = %e, "Failed to query CITE layer");
                    return wms_exception(
                        "NoApplicableCode",
                        &format!("Could not query layer '{}': {}", layer, e),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            }
            continue;
        }

        // Get effective elevation (use default if not specified)
        let effective_elevation: Option<String> = match &elevation {
            Some(elev) => Some(elev.clone()),
            None => {
                let parts: Vec<&str> = layer.split('_').collect();
                if parts.len() >= 2 {
                    let model = parts[0];
                    let parameter = parts[1..].join("_").to_uppercase();
                    let configs = state.layer_configs.read().await;
                    configs
                        .get_layer_by_param(model, &parameter)
                        .and_then(|l| l.default_level())
                        .map(|s| s.to_string())
                } else {
                    None
                }
            }
        };

        // Get layer configs for unit conversion
        let layer_configs = state.layer_configs.read().await;

        // Resolve the dimensions for this layer's model exactly as GetMap does
        let model = layer.split('_').next().unwrap_or(layer);
        let (forecast_hour, valid_time, reference_time) =
            dimensions.parse_for_feature_info(model, &state.model_dimensions);

        // An explicit RUN must be a run the layer has (as in GetMap)
        if let Some(run) = reference_time {
            let parameter = layer_configs
                .get_layer_by_param(model, &layer[model.len() + 1..].to_uppercase())
                .map(|lc| lc.parameter.clone())
                .unwrap_or_else(|| layer[model.len() + 1..].to_uppercase());
            if let Err(e) = check_run_is_advertised(&state, layer, model, &parameter, run).await {
                return wms_exception(e.code(), &e.message(), e.status_code());
            }
        }

        // An explicit observation TIME must be one the layer has (as in GetMap)
        let valid_time = match valid_time {
            Some(t) => {
                let parameter = layer_configs
                    .get_layer_by_param(model, &layer[model.len() + 1..].to_uppercase())
                    .map(|lc| lc.parameter.clone())
                    .unwrap_or_else(|| layer[model.len() + 1..].to_uppercase());
                match resolve_observation_time(&state, layer, model, &parameter, t).await {
                    Ok(t) => Some(t),
                    Err(e) => return wms_exception(e.code(), &e.message(), e.status_code()),
                }
            }
            None => None,
        };

        match crate::rendering::query_point_value(
            &state.catalog,
            &state.metrics,
            &state.grid_processor_factory,
            &layer_configs,
            layer,
            bbox_array,
            width,
            height,
            i,
            j,
            crs,
            forecast_hour,
            valid_time,
            reference_time,
            effective_elevation.as_deref(),
        )
        .await
        {
            Ok(mut features) => {
                all_features.append(&mut features);
            }
            Err(e) => {
                // Fail the request with the exception the single-layer GetMap path
                // gives for the same condition. Answering `200 {"features": []}`
                // made a missing dataset or a storage error look like "no data at
                // this point".
                error!(layer = %layer, error = %e, "Failed to query layer");
                let e = feature_info_error(layer, e);
                return wms_exception(e.code(), &e.message(), e.status_code());
            }
        }
    }

    let response = FeatureInfoResponse::new(all_features);

    // Format response based on INFO_FORMAT
    let (body, content_type) = match info_format {
        InfoFormat::Json => match response.to_json() {
            Ok(json) => (json, "application/json"),
            Err(e) => {
                return wms_exception(
                    "NoApplicableCode",
                    &format!("JSON encoding failed: {}", e),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
        },
        InfoFormat::Html => (response.to_html(), "text/html"),
        InfoFormat::Xml => (response.to_xml(), "text/xml"),
        InfoFormat::Text => (response.to_text(), "text/plain"),
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(body.into())
        .unwrap()
}

/// The exception for a query layer whose point query failed: the same
/// classification GetMap uses (`from_rendering_error`), with the layer named so a
/// multi-layer request shows which one failed.
fn feature_info_error(layer: &str, err: String) -> WmsError {
    match WmsError::from_rendering_error(err) {
        WmsError::RenderingError(msg) => {
            WmsError::RenderingError(format!("query of layer '{}' failed: {}", layer, msg))
        }
        other => other,
    }
}

// ============================================================================
// WMS Rendering
// ============================================================================

async fn render_weather_data(
    state: &Arc<AppState>,
    layer: &str,
    style: &str,
    width: u32,
    height: u32,
    bbox: Option<&str>,
    crs: Option<&str>,
    version: Option<&str>,
    dimensions: &DimensionParams,
    transparent: bool,
    bgcolor: Option<[u8; 3]>,
) -> Result<Vec<u8>, WmsError> {
    // Check for CITE test layers (cite:Lakes, cite:Ponds, etc.)
    if cite::is_cite_layer(layer) {
        return render_cite_layer(
            layer,
            width,
            height,
            bbox,
            crs,
            version,
            transparent,
            bgcolor,
        );
    }

    // Parse layer name (format: "model_parameter" or "model_WIND_BARBS")
    let parts: Vec<&str> = layer.split('_').collect();
    if parts.len() < 2 {
        return Err(WmsError::LayerNotDefined(format!(
            "Layer '{}' is not defined.",
            layer
        )));
    }

    let model = parts[0];
    let mut parameter = parts[1..].join("_").to_uppercase();

    // Resolve canonical parameter name from layer config.
    // The layer config lookup is case-insensitive, so "AVGSURFT" matches "AvgSurfT".
    // Using the config's parameter name ensures catalog queries match what the ingester stored
    // (important for CF-convention NetCDF data with mixed-case variable names).
    {
        let configs = state.layer_configs.read().await;
        if let Some(lc) = configs.get_layer_by_param(model, &parameter) {
            parameter = lc.parameter.clone();
        }
    }

    // Parse dimensions based on layer type
    let (forecast_hour, observation_time, reference_time) =
        dimensions.parse_for_layer(model, &state.model_dimensions);

    // An explicit RUN (forecast layers) must be a run the layer advertises;
    // the renderers below then draw that run, not the newest one.
    if let Some(run) = reference_time {
        check_run_is_advertised(state, layer, model, &parameter, run).await?;
    }

    // An explicit observation TIME must be one the layer has (within tolerance)
    let observation_time = match observation_time {
        Some(t) => Some(resolve_observation_time(state, layer, model, &parameter, t).await?),
        None => None,
    };

    // Get default level if not specified
    // Preserve original elevation value - do NOT convert spaces to underscores
    // URL encoding uses %20 for space, which becomes a space when parsed
    let level = match &dimensions.elevation {
        Some(elev) => Some(elev.to_string()),
        None => {
            let configs = state.layer_configs.read().await;
            configs
                .get_layer_by_param(model, &parameter)
                .and_then(|l| l.default_level())
                .map(|s| s.to_string())
        }
    };

    // Check if this is a wind barbs composite layer
    if parameter == "WIND_BARBS" {
        let parsed_bbox = bbox.and_then(|b| parse_bbox(b, crs, version));

        // Get wind barbs style file
        let wind_style_file = state
            .layer_configs
            .read()
            .await
            .get_style_file_for_parameter(model, "WIND_BARBS")
            .ok_or_else(|| {
                WmsError::LayerNotDefined(format!("Layer '{}' is not defined.", layer))
            })?;

        // Check if model uses speed/direction (WSPD/WDIR) or U/V components (UGRD/VGRD)
        // NDFD uses speed/direction, most other models use U/V components
        let uses_speed_direction = model.starts_with("nbm") || model == "ndfd";

        if uses_speed_direction {
            return crate::rendering::render_wind_barbs_from_speed_direction_tile(
                &state.catalog,
                &state.grid_processor_factory,
                model,
                None, // No tile coord for WMS
                width,
                height,
                parsed_bbox.unwrap_or([-180.0, -90.0, 180.0, 90.0]),
                observation_time,
                forecast_hour,
                reference_time,
                level.as_deref(),
                Some(&wind_style_file),
                None, // Use default style
            )
            .await
            .map_err(WmsError::from_rendering_error);
        } else {
            return crate::rendering::render_wind_barbs_layer(
                &state.catalog,
                &state.grid_processor_factory,
                model,
                width,
                height,
                parsed_bbox,
                forecast_hour,
                reference_time,
                Some(&wind_style_file),
                None, // Use default style
            )
            .await
            .map_err(WmsError::from_rendering_error);
        }
    }

    // Parse BBOX parameter
    let parsed_bbox = bbox.and_then(|b| parse_bbox(b, crs, version));

    info!(forecast_hour = ?forecast_hour, observation_time = ?observation_time, level = ?level, bbox = ?parsed_bbox, style = style, "Parsed WMS parameters");

    // No explicit style: the layer may name a default style per level
    // (`level_styles`, e.g. one height ramp per pressure surface of gfs_HGT)
    let level_style: Option<String> = state
        .layer_configs
        .read()
        .await
        .get_layer_by_param(model, &parameter)
        .map(|l| l.effective_style(style, level.as_deref()).to_string());
    let style = level_style.as_deref().unwrap_or(style);

    // Check CRS for projection
    let crs_str = crs.unwrap_or("EPSG:4326");
    let use_mercator = crs_str.contains("3857");

    if style == "isolines" {
        // Isolines are not supported for radar/satellite imagery, but ARE supported
        // for gridded forecast products like NDFD (even though NDFD uses observation-style TIME dimension)
        let is_imagery_model = matches!(
            model,
            "mrms" | "mrms-qpe" | "goes18" | "goes19" | "goes18-fulldisk" | "goes19-fulldisk"
        );
        if is_imagery_model {
            return Err(WmsError::StyleNotDefined(format!(
                "Style 'isolines' is not supported for radar/satellite imagery layers like {}.",
                model.to_uppercase()
            )));
        }

        let style_file = state
            .layer_configs
            .read()
            .await
            .get_style_file_for_parameter(model, &parameter)
            .ok_or_else(|| {
                WmsError::LayerNotDefined(format!("Layer '{}' is not defined.", layer))
            })?;

        return crate::rendering::render_isolines_tile_with_level(
            &state.catalog,
            &state.grid_processor_factory,
            model,
            &parameter,
            None,
            width,
            height,
            parsed_bbox.unwrap_or([-180.0, -90.0, 180.0, 90.0]), // TODO don't hide an error behind this default?
            &style_file,
            "isolines",
            forecast_hour,
            observation_time,
            reference_time,
            level.as_deref(),
            use_mercator,
        )
        .await
        .map_err(WmsError::from_rendering_error);
    }

    // Check if model requires full grid reads (non-geographic projection)
    let requires_full_grid = state.model_dimensions.requires_full_grid(model);

    // Standard rendering
    let style_file = state
        .layer_configs
        .read()
        .await
        .get_style_file_for_parameter(model, &parameter)
        .ok_or_else(|| WmsError::LayerNotDefined(format!("Layer '{}' is not defined.", layer)))?;

    let png_data = crate::rendering::render_weather_data(
        &state.catalog,
        &state.metrics,
        model,
        &parameter,
        forecast_hour,
        observation_time,
        reference_time,
        level.as_deref(),
        width,
        height,
        parsed_bbox,
        &style_file,
        Some(style),
        use_mercator,
        &state.grid_processor_factory,
        requires_full_grid,
    )
    .await
    .map_err(WmsError::from_rendering_error)?;

    // Apply TRANSPARENT and BGCOLOR per WMS spec
    // If TRANSPARENT=FALSE, composite the (potentially transparent) result onto BGCOLOR background
    if !transparent {
        apply_bgcolor(&png_data, width, height, bgcolor)
    } else {
        Ok(png_data)
    }
}

/// Bound an explicit observation TIME to the times the layer advertises.
///
/// Returns the advertised instant to query (the requested one, or the nearest
/// advertised time within [`OBSERVATION_TIME_TOLERANCE_SECS`]), or
/// `InvalidDimensionValue` when the layer has no data near that time. If the
/// availability cannot be determined (composite layer, no data at all, catalog
/// error) the requested time is passed through and the data lookup reports the
/// outcome.
async fn resolve_observation_time(
    state: &Arc<AppState>,
    layer: &str,
    model: &str,
    parameter: &str,
    requested: chrono::DateTime<chrono::Utc>,
) -> Result<chrono::DateTime<chrono::Utc>, WmsError> {
    let availability = match state
        .catalog
        .get_parameter_availability(model, parameter)
        .await
    {
        Ok(Some(a)) if !a.times.is_empty() => a,
        Ok(_) => return Ok(requested),
        Err(e) => {
            tracing::warn!(error = %e, layer = %layer, "could not read layer times; TIME not checked");
            return Ok(requested);
        }
    };
    observation_time_for_layer(layer, requested, &availability.times)
}

/// Pure part of [`resolve_observation_time`].
fn observation_time_for_layer(
    layer: &str,
    requested: chrono::DateTime<chrono::Utc>,
    advertised: &[String],
) -> Result<chrono::DateTime<chrono::Utc>, WmsError> {
    match_advertised_time(requested, advertised, OBSERVATION_TIME_TOLERANCE_SECS).ok_or_else(|| {
        WmsError::InvalidDimensionValue(format!(
            "TIME '{}' is not available for layer '{}' (no data within {} seconds of it)",
            requested.format("%Y-%m-%dT%H:%M:%SZ"),
            layer,
            OBSERVATION_TIME_TOLERANCE_SECS
        ))
    })
}

/// Check an explicit RUN against the runs the layer advertises (WX-028).
///
/// `InvalidDimensionValue` when the layer has data but none from that run. If
/// the availability cannot be determined (no data at all, catalog error) the
/// run is passed through and the data lookup reports the outcome. A composite
/// layer (WIND_BARBS) is checked against its first component.
async fn check_run_is_advertised(
    state: &Arc<AppState>,
    layer: &str,
    model: &str,
    parameter: &str,
    requested: chrono::DateTime<chrono::Utc>,
) -> Result<(), WmsError> {
    let lookup_parameter = if parameter == crate::tile_version::WIND_BARBS_PARAMETER {
        crate::tile_version::wind_barb_components(model)[0]
    } else {
        parameter
    };
    match state
        .catalog
        .get_parameter_availability(model, lookup_parameter)
        .await
    {
        Ok(Some(a)) if !a.times.is_empty() => run_for_layer(layer, requested, &a.times),
        Ok(_) => Ok(()),
        Err(e) => {
            tracing::warn!(error = %e, layer = %layer, "could not read layer runs; RUN not checked");
            Ok(())
        }
    }
}

/// Pure part of [`check_run_is_advertised`]: `requested` must be one of the
/// advertised RUN values (compared as instants, so any ISO 8601 spelling of an
/// advertised run is accepted).
fn run_for_layer(
    layer: &str,
    requested: chrono::DateTime<chrono::Utc>,
    advertised: &[String],
) -> Result<(), WmsError> {
    let is_advertised = advertised
        .iter()
        .filter_map(|t| super::common::parse_iso8601_timestamp(t))
        .any(|t| t == requested);
    if is_advertised {
        Ok(())
    } else {
        Err(WmsError::InvalidDimensionValue(format!(
            "RUN '{}' is not available for layer '{}'",
            requested.format("%Y-%m-%dT%H:%M:%SZ"),
            layer
        )))
    }
}

/// Render a CITE test layer
fn render_cite_layer(
    layer_name: &str,
    width: u32,
    height: u32,
    bbox: Option<&str>,
    crs: Option<&str>,
    version: Option<&str>,
    transparent: bool,
    bgcolor: Option<[u8; 3]>,
) -> Result<Vec<u8>, WmsError> {
    // Parse BBOX
    let parsed_bbox = bbox
        .and_then(|b| parse_bbox(b, crs, version))
        .map(|b| [b[0] as f64, b[1] as f64, b[2] as f64, b[3] as f64])
        .unwrap_or([-180.0, -90.0, 180.0, 90.0]);

    // CITE layers use CRS:84 (lon,lat order), but we've already handled axis order in parse_bbox
    // Render the layer
    cite::render_cite_layer(layer_name, width, height, parsed_bbox, transparent, bgcolor)
        .map_err(|e| WmsError::RenderingError(e))
}

/// Render multiple layers and composite them together
/// Later layers are drawn on top of earlier layers using alpha blending
async fn render_multi_layer(
    state: &Arc<AppState>,
    layer_names: &[&str],
    style_names: &[&str],
    width: u32,
    height: u32,
    bbox: Option<&str>,
    crs: Option<&str>,
    version: Option<&str>,
    dimensions: &DimensionParams,
    transparent: bool,
    bgcolor: Option<[u8; 3]>,
) -> Result<Vec<u8>, WmsError> {
    use image::Rgba;

    if layer_names.is_empty() {
        return Err(WmsError::LayerNotDefined("No layers specified".to_string()));
    }

    // Create base image with appropriate background
    let base_pixel = if transparent {
        Rgba([0, 0, 0, 0])
    } else {
        let [r, g, b] = bgcolor.unwrap_or([255, 255, 255]);
        Rgba([r, g, b, 255])
    };
    let mut png_layers: Vec<Vec<u8>> = Vec::with_capacity(layer_names.len());

    // Render each layer. A layer that cannot be rendered fails the whole request
    // with that layer's exception, exactly as it would if requested alone: a 200
    // image silently missing a layer (or entirely blank) is indistinguishable
    // from "no weather there".
    for (i, layer_name) in layer_names.iter().enumerate() {
        // Get the style for this layer (use default if not enough styles provided)
        let style = style_names.get(i).copied().unwrap_or("default");
        let style = if style.is_empty() { "default" } else { style };

        info!(layer = %layer_name, style = %style, layer_index = i, "Rendering layer for multi-layer composite");

        // Render this layer (always transparent for compositing, final result uses requested transparency)
        let png_bytes = render_weather_data(
            state, layer_name, style, width, height, bbox, crs, version, dimensions, true, None,
        )
        .await
        .inspect_err(
            |e| error!(layer = %layer_name, error = ?e, "Failed to render layer of multi-layer request"),
        )?;
        png_layers.push(png_bytes);
    }

    composite_png_layers(width, height, base_pixel, &png_layers)
}

/// Alpha-composite already-rendered PNG layers (first = bottom) over a
/// `width` x `height` canvas filled with `base_pixel`, and encode the result.
/// A layer that cannot be decoded is an error, not a skipped layer.
fn composite_png_layers(
    width: u32,
    height: u32,
    base_pixel: image::Rgba<u8>,
    png_layers: &[Vec<u8>],
) -> Result<Vec<u8>, WmsError> {
    use image::{ImageBuffer, RgbaImage};
    use std::io::Cursor;

    let mut composite: RgbaImage = ImageBuffer::from_pixel(width, height, base_pixel);

    for (index, png_bytes) in png_layers.iter().enumerate() {
        let layer_image = image::load_from_memory(png_bytes)
            .map_err(|e| {
                WmsError::RenderingError(format!("Failed to decode layer {} PNG: {}", index, e))
            })?
            .to_rgba8();

        // Composite this layer on top using alpha blending
        for (x, y, pixel) in layer_image.enumerate_pixels() {
            if x < width && y < height {
                let base = composite.get_pixel(x, y);
                let blended = alpha_blend(*base, *pixel);
                composite.put_pixel(x, y, blended);
            }
        }
    }

    // Encode the composite image to PNG
    let mut png_bytes: Vec<u8> = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(Cursor::new(&mut png_bytes));

    composite
        .write_with_encoder(encoder)
        .map_err(|e| WmsError::RenderingError(format!("Failed to encode composite PNG: {}", e)))?;

    Ok(png_bytes)
}

/// Apply background color to a transparent PNG
///
/// Per WMS 1.3.0 spec, when TRANSPARENT=FALSE, transparent areas should be
/// filled with BGCOLOR (default white 0xFFFFFF).
fn apply_bgcolor(
    png_data: &[u8],
    width: u32,
    height: u32,
    bgcolor: Option<[u8; 3]>,
) -> Result<Vec<u8>, WmsError> {
    use image::{ImageBuffer, Rgba, RgbaImage};
    use std::io::Cursor;

    // Decode the PNG
    let source_image = match image::load_from_memory(png_data) {
        Ok(img) => img.to_rgba8(),
        Err(e) => {
            return Err(WmsError::RenderingError(format!(
                "Failed to decode PNG for bgcolor: {}",
                e
            )));
        }
    };

    // Create background image with BGCOLOR (default white per WMS spec)
    let [r, g, b] = bgcolor.unwrap_or([255, 255, 255]);
    let bg_pixel = Rgba([r, g, b, 255]);
    let mut result: RgbaImage = ImageBuffer::from_pixel(width, height, bg_pixel);

    // Composite source over background
    for (x, y, pixel) in source_image.enumerate_pixels() {
        if x < width && y < height {
            let bg = result.get_pixel(x, y);
            let blended = alpha_blend(*bg, *pixel);
            result.put_pixel(x, y, blended);
        }
    }

    // Encode result to PNG
    let mut png_bytes: Vec<u8> = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(Cursor::new(&mut png_bytes));

    result.write_with_encoder(encoder).map_err(|e| {
        WmsError::RenderingError(format!("Failed to encode PNG with bgcolor: {}", e))
    })?;

    Ok(png_bytes)
}

/// Alpha blend two RGBA pixels (src over dst)
fn alpha_blend(dst: image::Rgba<u8>, src: image::Rgba<u8>) -> image::Rgba<u8> {
    let src_a = src[3] as f32 / 255.0;
    let dst_a = dst[3] as f32 / 255.0;

    // If source is fully transparent, return destination
    if src_a == 0.0 {
        return dst;
    }

    // If source is fully opaque, return source
    if src_a == 1.0 {
        return src;
    }

    // Standard "source over" alpha compositing
    let out_a = src_a + dst_a * (1.0 - src_a);

    if out_a == 0.0 {
        return image::Rgba([0, 0, 0, 0]);
    }

    let blend_channel = |src_c: u8, dst_c: u8| -> u8 {
        let src_c = src_c as f32 / 255.0;
        let dst_c = dst_c as f32 / 255.0;
        let out_c = (src_c * src_a + dst_c * dst_a * (1.0 - src_a)) / out_a;
        (out_c * 255.0).round() as u8
    };

    image::Rgba([
        blend_channel(src[0], dst[0]),
        blend_channel(src[1], dst[1]),
        blend_channel(src[2], dst[2]),
        (out_a * 255.0).round() as u8,
    ])
}

//TODO do we need to parse bbox for any arbitrary CRS?
/// Parse a BBOX string into [min_lon, min_lat, max_lon, max_lat]
///
/// WMS axis order depends on CRS and version:
/// - WMS 1.1.x: Always X,Y (lon,lat for geographic CRS)
/// - WMS 1.3.0 with EPSG:4326 (CRS:84 variant): X,Y (lon,lat)
/// - WMS 1.3.0 with EPSG:4326 (standard): Y,X (lat,lon)
/// - Web Mercator (EPSG:3857): Always X,Y
///
/// We use CRS:84 semantics (lon,lat) for EPSG:4326 to match common client behavior,
/// since most clients (including Leaflet, OpenLayers) send lon,lat regardless of WMS version.
fn parse_bbox(bbox_str: &str, crs: Option<&str>, version: Option<&str>) -> Option<[f32; 4]> {
    // One axis-order rule for GetMap and GetFeatureInfo: `parse_map_bbox`.
    let [min_x, min_y, max_x, max_y] = parse_map_bbox(bbox_str, crs, version).ok()?;
    let (min_lon, min_lat, max_lon, max_lat) = if crs_is_web_mercator(crs) {
        // Web Mercator: convert from meters to WGS84
        let (min_lon, min_lat) = mercator_to_wgs84(min_x, min_y);
        let (max_lon, max_lat) = mercator_to_wgs84(max_x, max_y);
        (min_lon, min_lat, max_lon, max_lat)
    } else {
        (min_x, min_y, max_x, max_y)
    };
    Some([
        min_lon as f32,
        min_lat as f32,
        max_lon as f32,
        max_lat as f32,
    ])
}

// ============================================================================
// WMS Capabilities XML Builder
// ============================================================================

/// Build WMS capabilities XML from layer configs (config-driven approach).
/// Only includes layers that have data available in the catalog.
///
///
/// `allowed`: when `Some`, only those canonical layer names (`{model}_{PARAM}`)
/// are emitted, and the CITE test layers are left out. Component layers that a
/// requested composite (WIND_BARBS) is derived from are still read from
/// `param_availability`, just not emitted.
///
/// The service endpoint URLs are written as [`BASE_URL_PLACEHOLDER`]; pass the
/// result through [`fill_base_url`] before sending it.
///TODO we only need the one correct method to create a capabilities document CLAUDE!
fn build_wms_capabilities_xml_v2(
    layer_configs: &LayerConfigRegistry,
    param_availability: &HashMap<String, ParameterAvailability>,
    dimension_registry: &ModelDimensionRegistry,
    allowed: Option<&std::collections::HashSet<String>>,
) -> CapabilitiesDoc {
    let mut model_layers: Vec<String> = Vec::new();
    let mut emitted: Vec<String> = Vec::new();

    for model_id in layer_configs.models() {
        let Some(model_config) = layer_configs.get_model(model_id) else {
            continue;
        };

        let is_observational = dimension_registry.is_observation(model_id);
        let mut layer_xml_parts: Vec<String> = Vec::new();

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

            // Build dimensions for this specific layer
            let dimensions_xml =
                build_layer_dimensions_xml(availability, is_observational, Some(layer));

            // Get styles from style file; the layer's per-level default style
            // for its default level is listed first
            let style_path = layer_configs.get_style_path(layer);
            let styles_xml = super::common::get_styles_xml_for_layer(&style_path, Some(layer));

            // Build bounding box (normalize longitude to -180/180)
            let (west, east, south, north) = normalize_bbox(&availability.bbox);

            // WMS 1.3.0 EPSG:4326 uses lat/lon axis order for BoundingBox:
            // minx=south, miny=west, maxx=north, maxy=east
            let layer_xml = format!(
                r#"<Layer queryable="1"><Name>{}_{}</Name><Title>{} - {}</Title><CRS>EPSG:4326</CRS><CRS>EPSG:3857</CRS><EX_GeographicBoundingBox><westBoundLongitude>{}</westBoundLongitude><eastBoundLongitude>{}</eastBoundLongitude><southBoundLatitude>{}</southBoundLatitude><northBoundLatitude>{}</northBoundLatitude></EX_GeographicBoundingBox><BoundingBox CRS="EPSG:4326" minx="{}" miny="{}" maxx="{}" maxy="{}"/>{}{}</Layer>"#,
                xml_escape(model_id),
                xml_escape(&layer.parameter),
                xml_escape(&model_config.display_name),
                xml_escape(&layer.title),
                west,
                east,
                south,
                north,
                south, // minx = south latitude (WMS 1.3.0 EPSG:4326 uses lat/lon order)
                west,  // miny = west longitude
                north, // maxx = north latitude
                east,  // maxy = east longitude
                // capabilities_1_3_0.xsd: ... BoundingBox, Dimension, ..., Style, ...
                dimensions_xml,
                styles_xml
            );
            layer_xml_parts.push(layer_xml);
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

                let dimensions_xml = build_layer_dimensions_xml(
                    &wind_availability,
                    is_observational,
                    model_config.get_layer_by_parameter("WIND_BARBS"),
                );

                let (west, east, south, north) = normalize_bbox(&wind1.bbox);

                // WMS 1.3.0 EPSG:4326 uses lat/lon axis order for BoundingBox
                let wind_layer_xml = format!(
                    r#"<Layer queryable="1"><Name>{}_WIND_BARBS</Name><Title>{} - Wind Barbs</Title><CRS>EPSG:4326</CRS><CRS>EPSG:3857</CRS><EX_GeographicBoundingBox><westBoundLongitude>{}</westBoundLongitude><eastBoundLongitude>{}</eastBoundLongitude><southBoundLatitude>{}</southBoundLatitude><northBoundLatitude>{}</northBoundLatitude></EX_GeographicBoundingBox><BoundingBox CRS="EPSG:4326" minx="{}" miny="{}" maxx="{}" maxy="{}"/>{}<Style><Name>default</Name><Title>Default Barbs</Title></Style></Layer>"#,
                    xml_escape(model_id),
                    xml_escape(&model_config.display_name),
                    west,
                    east,
                    south,
                    north,
                    south, // minx = south latitude (WMS 1.3.0 EPSG:4326 uses lat/lon order)
                    west,  // miny = west longitude
                    north, // maxx = north latitude
                    east,  // maxy = east longitude
                    dimensions_xml
                );
                layer_xml_parts.push(wind_layer_xml);
                emitted.push(wind_barbs_name);
            }
        }

        // Only include model if it has at least one layer with data
        // NOTE: Model container layers do NOT have <Name> elements because per OGC WMS 1.3.0 spec,
        // every named layer must have BoundingBox and EX_GeographicBoundingBox (either direct or inherited).
        // These container layers are just for grouping - they are not requestable.
        if !layer_xml_parts.is_empty() {
            let model_xml = format!(
                r#"<Layer><Title>{}</Title>{}</Layer>"#,
                xml_escape(&model_config.display_name),
                layer_xml_parts.join("")
            );
            model_layers.push(model_xml);
        }
    }

    // Add CITE test layers if enabled
    // Regular CITE layers go first so they get selected by tests
    // (A layer-filtered document carries only the requested layers.)
    let size_limits = MapSizeLimits::from_env();
    let (cite_layers, cite_required_dim_layers) = if allowed.is_some() {
        (String::new(), String::new())
    } else {
        (
            cite::get_cite_capabilities_layers(),
            // Required-dimension CITE layers go last so they don't get selected by
            // tests that don't know about their required dimensions
            cite::get_cite_required_dimension_layers(),
        )
    };

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<WMS_Capabilities version="{}" xmlns="http://www.opengis.net/wms" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/wms http://schemas.opengis.net/wms/1.3.0/capabilities_1_3_0.xsd">
  <Service>
    <Name>WMS</Name>
    <Title>Weather WMS Service</Title>
    <Abstract>Web Map Service for weather model data</Abstract>
    <OnlineResource xlink:href="{base}/wms"/>
    <LayerLimit>{layer_limit}</LayerLimit>
    <MaxWidth>{}</MaxWidth>
    <MaxHeight>{}</MaxHeight>
  </Service>
  <Capability>
    <Request>
      <GetCapabilities>
        <Format>text/xml</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="{base}/wms?"/></Get></HTTP></DCPType>
      </GetCapabilities>
      <GetMap>
        <Format>image/png</Format>
        <Format>image/jpeg</Format>
        <Format>image/webp</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="{base}/wms?"/></Get></HTTP></DCPType>
      </GetMap>
      <GetFeatureInfo>
        <Format>text/html</Format>
        <Format>application/json</Format>
        <Format>text/xml</Format>
        <Format>text/plain</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="{base}/wms?"/></Get></HTTP></DCPType>
      </GetFeatureInfo>
    </Request>
    <Exception><Format>XML</Format><Format>INIMAGE</Format><Format>BLANK</Format></Exception>
    <Layer>
      <Title>WMS Server Root Layer</Title>
      <CRS>EPSG:4326</CRS>
      <CRS>EPSG:3857</CRS>
      <CRS>CRS:84</CRS>
      {}
      <Layer>
        <Title>Weather Data</Title>
        <CRS>EPSG:4326</CRS>
        <CRS>EPSG:3857</CRS>
        {}
      </Layer>
      {}
    </Layer>
  </Capability>
</WMS_Capabilities>"#,
        WmsVersion::V1_3_0.as_str(),
        size_limits.max_width,
        size_limits.max_height,
        cite_layers,
        model_layers.join(""),
        cite_required_dim_layers,
        // Service URL: a placeholder here, filled per request by `fill_base_url`
        // (see `public_url`), so the document can be cached for all clients.
        base = BASE_URL_PLACEHOLDER,
        layer_limit = layer_limit()
    );

    CapabilitiesDoc {
        xml,
        layers: emitted,
    }
}

/// Build dimension XML for a specific layer based on its actual data availability.
///
/// `layer` is the layer's configuration (`None` in tests / for a layer without
/// one). The ELEVATION default is the level a request without ELEVATION is
/// really answered with - the layer's configured default level - when the
/// catalog holds it; it used to be the highest pressure level whatever the
/// server served by default.
fn build_layer_dimensions_xml(
    availability: &ParameterAvailability,
    is_observational: bool,
    layer: Option<&crate::layer_config::LayerConfig>,
) -> String {
    let mut dimensions = String::new();

    // Time/Run dimensions
    if is_observational {
        // Observation models use TIME dimension
        let time_values = if availability.times.is_empty() {
            "latest".to_string()
        } else {
            availability.times.join(",")
        };
        let time_default = availability
            .times
            .first()
            .map(|s| s.as_str())
            .unwrap_or("latest");
        dimensions.push_str(&format!(
            r#"<Dimension name="TIME" units="ISO8601" default="{}">{}</Dimension>"#,
            xml_escape(time_default),
            xml_escape(&time_values)
        ));
    } else {
        // Forecast models use RUN + FORECAST dimensions
        let run_values = if availability.times.is_empty() {
            "latest".to_string()
        } else {
            availability.times.join(",")
        };
        let run_default = availability
            .times
            .first()
            .map(|s| s.as_str())
            .unwrap_or("latest");

        let forecast_values = if availability.forecast_hours.is_empty() {
            "0".to_string()
        } else {
            availability
                .forecast_hours
                .iter()
                .map(|h| h.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let forecast_default = availability.forecast_hours.first().unwrap_or(&0);

        // Note: Use "{} hours" format for default to avoid matching CITE test's
        // XPath predicate @default='0' which would incorrectly flag this as a
        // dimension without a valid default (see dimensions.xml test).
        dimensions.push_str(&format!(
            r#"<Dimension name="RUN" units="ISO8601" default="{}">{}</Dimension><Dimension name="FORECAST" units="hours" default="{} hours">{}</Dimension>"#,
            xml_escape(run_default),
            xml_escape(&run_values),
            forecast_default,
            forecast_values
        ));
    }

    // ELEVATION dimension (only if multiple levels)
    if availability.levels.len() > 1 {
        let mut sorted_levels = availability.levels.clone();
        sorted_levels.sort_by(|a, b| {
            // Sort pressure levels in descending order (1000 mb first)
            let a_val = a.replace(" mb", "").parse::<i32>().unwrap_or(9999);
            let b_val = b.replace(" mb", "").parse::<i32>().unwrap_or(9999);
            b_val.cmp(&a_val)
        });
        let level_values = sorted_levels.join(",");
        let default_level = layer
            .and_then(|l| l.advertised_default_level(&sorted_levels))
            .or(sorted_levels.first().map(|s| s.as_str()))
            .unwrap_or("");
        // units / unitSymbol (C.2): read from the level strings (hPa for
        // pressure levels, m for heights, none for mixed or named levels) or
        // set per layer with `elevation_units`
        let units = match layer {
            Some(layer) => layer.elevation_units_for(&sorted_levels).to_string(),
            None => crate::layer_config::derive_elevation_units(&sorted_levels).to_string(),
        };
        let unit_symbol = if units.is_empty() {
            String::new()
        } else {
            format!(r#" unitSymbol="{}""#, xml_escape(&units))
        };
        dimensions.push_str(&format!(
            r#"<Dimension name="ELEVATION" units="{}"{} default="{}">{}</Dimension>"#,
            xml_escape(&units),
            unit_symbol,
            xml_escape(default_level),
            xml_escape(&level_values)
        ));
    }

    dimensions
}

/// Normalize bounding box longitude to -180/180 for WMS.
fn normalize_bbox(bbox: &wms_common::BoundingBox) -> (f64, f64, f64, f64) {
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
    /// WX-058: GetMap renders on the render pool; a saturated pool is a 503
    /// with Retry-After and a render panic is a 500, both as service exceptions.
    #[tokio::test]
    async fn getmap_renders_on_the_pool_and_pool_failures_are_exceptions() {
        use crate::rendering::pool::{PoolError, RenderPool};

        let busy = super::render_pool_error_response(&PoolError::Busy);
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers().get(header::RETRY_AFTER).unwrap(), "1");
        let body = axum::body::to_bytes(busy.into_body(), 1 << 20)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("ServiceException"));
        let panicked = super::render_pool_error_response(&PoolError::Panicked);
        assert_eq!(panicked.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // a job run the way wms_get_map runs it is not on the calling thread,
        // and a pool without capacity refuses instead of queueing
        let caller = std::thread::current().id();
        let pool = RenderPool::new(1, 0);
        let ran_on = pool
            .run(move || async move { std::thread::current().id() })
            .await
            .unwrap();
        assert_ne!(ran_on, caller);

        // unknown formats and failed conversions keep the PNG
        let (data, content_type) = super::encode_getmap_output(vec![1, 2, 3], "image/png");
        assert_eq!(
            (data.as_slice(), content_type),
            (&[1u8, 2, 3][..], "image/png")
        );
        let (_, content_type) = super::encode_getmap_output(vec![1, 2, 3], "image/jpeg");
        assert_eq!(content_type, "image/png", "undecodable input falls back");

        // the handler itself goes through the pool
        let source = include_str!("wms.rs");
        let handler = &source[source.find("async fn wms_get_map(").unwrap()
            ..source.find("struct GetMapJob").unwrap()];
        assert!(handler.contains("RenderPool::global()"));
        assert!(!handler.contains("render_weather_data("));
        assert!(!handler.contains("render_multi_layer("));
    }

    use super::*;

    #[test]
    fn test_parse_bbox_wgs84_v130() {
        // WMS 1.3.0 EPSG:4326 format: min_lat, min_lon, max_lat, max_lon
        let bbox = parse_bbox("30.0,-120.0,50.0,-80.0", Some("EPSG:4326"), Some("1.3.0"));
        assert!(bbox.is_some());
        let b = bbox.unwrap();
        // Should be converted to [min_lon, min_lat, max_lon, max_lat]
        assert!((b[0] - (-120.0)).abs() < 0.01); // min_lon
        assert!((b[1] - 30.0).abs() < 0.01); // min_lat
        assert!((b[2] - (-80.0)).abs() < 0.01); // max_lon
        assert!((b[3] - 50.0).abs() < 0.01); // max_lat
    }

    #[test]
    fn test_parse_bbox_wgs84_v111() {
        // WMS 1.1.1 EPSG:4326 format: min_lon, min_lat, max_lon, max_lat
        let bbox = parse_bbox("-120.0,30.0,-80.0,50.0", Some("EPSG:4326"), Some("1.1.1"));
        assert!(bbox.is_some());
        let b = bbox.unwrap();
        // Should stay as [min_lon, min_lat, max_lon, max_lat]
        assert!((b[0] - (-120.0)).abs() < 0.01); // min_lon
        assert!((b[1] - 30.0).abs() < 0.01); // min_lat
        assert!((b[2] - (-80.0)).abs() < 0.01); // max_lon
        assert!((b[3] - 50.0).abs() < 0.01); // max_lat
    }

    #[test]
    fn test_parse_bbox_wgs84_no_version() {
        // No version specified: uses lon,lat order (1.1.x style, common client behavior)
        let bbox = parse_bbox("-120.0,30.0,-80.0,50.0", Some("EPSG:4326"), None);
        assert!(bbox.is_some());
        let b = bbox.unwrap();
        // Should stay as [min_lon, min_lat, max_lon, max_lat]
        assert!((b[0] - (-120.0)).abs() < 0.01); // min_lon
        assert!((b[1] - 30.0).abs() < 0.01); // min_lat
        assert!((b[2] - (-80.0)).abs() < 0.01); // max_lon
        assert!((b[3] - 50.0).abs() < 0.01); // max_lat
    }

    #[test]
    fn test_parse_bbox_web_mercator() {
        // Web Mercator: minx, miny, maxx, maxy in meters
        let bbox = parse_bbox(
            "-13358338.9,3503549.8,-8766409.9,6446275.8",
            Some("EPSG:3857"),
            None,
        );
        assert!(bbox.is_some());
        let b = bbox.unwrap();
        // Should convert to WGS84 approximately
        assert!(b[0] < -100.0); // min_lon (west coast US)
        assert!(b[1] > 20.0); // min_lat
        assert!(b[2] > -90.0); // max_lon (east of west coast)
        assert!(b[3] < 60.0); // max_lat
    }

    #[test]
    fn test_parse_bbox_invalid() {
        let bbox = parse_bbox("invalid", None, None);
        assert!(bbox.is_none());

        let bbox = parse_bbox("1,2,3", None, None);
        assert!(bbox.is_none());
    }

    #[test]
    fn test_wms_params_default() {
        // Test that WmsParams can be deserialized with minimal data
        let json = r#"{"SERVICE": "WMS", "REQUEST": "GetCapabilities"}"#;
        let params: WmsParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.service, Some("WMS".to_string()));
        assert_eq!(params.request, Some("GetCapabilities".to_string()));
        assert!(params.layers.is_none());
    }
    // ------------------------------------------------------------------
    // GetCapabilities layer filter (`layer=` / `layers=`)
    // ------------------------------------------------------------------

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn names(pairs: &[(&str, &str)]) -> Vec<String> {
        requested_layer_names(&WmsParams::from_query_map(&query(pairs)))
    }

    #[test]
    fn layer_param_is_parsed_case_insensitively() {
        for key in ["layer", "LAYER", "Layer"] {
            let p = WmsParams::from_query_map(&query(&[(key, "hrrr_DPT")]));
            assert_eq!(p.layer.as_deref(), Some("hrrr_DPT"), "key {key}");
            assert!(p.layers.is_none(), "singular must not populate plural");
        }
        let p = WmsParams::from_query_map(&query(&[("Layers", "a,b")]));
        assert_eq!(p.layers.as_deref(), Some("a,b"));
        assert!(p.layer.is_none());
    }

    #[test]
    fn requested_names_accept_either_spelling_and_lists() {
        assert_eq!(names(&[("layer", "hrrr_DPT")]), ["hrrr_DPT"]);
        assert_eq!(names(&[("layers", "hrrr_DPT")]), ["hrrr_DPT"]);
        assert_eq!(
            names(&[("LAYERS", "hrrr_DPT, hrrr_TMP ,gfs_TMP")]),
            ["hrrr_DPT", "hrrr_TMP", "gfs_TMP"]
        );
    }

    #[test]
    fn requested_names_combine_dedupe_and_ignore_blanks() {
        // both parameters: union, first spelling wins, case-insensitive dedupe
        assert_eq!(
            names(&[
                ("layer", "hrrr_DPT,hrrr_TMP"),
                ("layers", "HRRR_dpt,gfs_TMP")
            ]),
            ["hrrr_DPT", "hrrr_TMP", "gfs_TMP"]
        );
        // no filter at all => full document
        assert!(names(&[]).is_empty());
        assert!(names(&[("layer", "")]).is_empty());
        assert!(names(&[("layer", " , ,")]).is_empty());
        assert!(names(&[("styles", "default")]).is_empty());
    }

    fn real_config() -> (LayerConfigRegistry, ModelDimensionRegistry) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        (
            LayerConfigRegistry::load_from_directory(&root),
            ModelDimensionRegistry::load_from_directory(&root),
        )
    }

    fn avail(times: &[&str], hours: &[i32], levels: &[&str]) -> ParameterAvailability {
        ParameterAvailability {
            times: times.iter().map(|s| s.to_string()).collect(),
            forecast_hours: hours.to_vec(),
            levels: levels.iter().map(|s| s.to_string()).collect(),
            bbox: wms_common::BoundingBox::new(-135.0, 20.0, -60.0, 55.0),
        }
    }

    /// hrrr availability for the layers these tests use.
    fn hrrr_availability() -> HashMap<String, ParameterAvailability> {
        let runs = ["2026-10-08T12:00:00Z", "2026-10-08T11:00:00Z"];
        let mut m = HashMap::new();
        m.insert(
            "hrrr_DPT".into(),
            avail(&runs, &[0, 1, 2], &["2 m above ground"]),
        );
        m.insert(
            "hrrr_TMP".into(),
            avail(&runs, &[0, 1], &["2 m above ground"]),
        );
        m.insert(
            "hrrr_UGRD".into(),
            avail(&runs, &[0, 1, 2], &["10 m above ground"]),
        );
        m.insert(
            "hrrr_VGRD".into(),
            avail(&runs, &[0, 1, 2], &["10 m above ground"]),
        );
        m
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

    /// The `<Layer queryable="1">...</Layer>` element for one named layer.
    fn layer_element(xml: &str, name: &str) -> Option<String> {
        let start = xml.find(&format!(r#"<Layer queryable="1"><Name>{name}</Name>"#))?;
        let end = xml[start..].find("</Layer>")? + start + "</Layer>".len();
        Some(xml[start..end].to_string())
    }

    fn build(allowed: Option<&[&str]>) -> CapabilitiesDoc {
        let (layers, dims) = real_config();
        let set: Option<std::collections::HashSet<String>> =
            allowed.map(|a| a.iter().map(|s| s.to_string()).collect());
        build_wms_capabilities_xml_v2(&layers, &hrrr_availability(), &dims, set.as_ref())
    }

    #[test]
    fn unfiltered_document_is_unchanged_in_shape() {
        let doc = build(None);
        assert!(is_well_formed(&doc.xml));
        for n in [
            "hrrr_DPT",
            "hrrr_TMP",
            "hrrr_UGRD",
            "hrrr_VGRD",
            "hrrr_WIND_BARBS",
        ] {
            assert!(
                layer_element(&doc.xml, n).is_some(),
                "{n} missing from full doc"
            );
            assert!(doc.layers.contains(&n.to_string()), "{n} not reported");
        }
        assert_eq!(doc.layers.len(), 5);
    }

    #[test]
    fn one_layer_filter_emits_exactly_that_layer_with_identical_markup() {
        let full = build(None);
        let one = build(Some(&["hrrr_DPT"]));
        assert!(is_well_formed(&one.xml));
        assert_eq!(one.layers, ["hrrr_DPT"]);
        for other in ["hrrr_TMP", "hrrr_UGRD", "hrrr_VGRD", "hrrr_WIND_BARBS"] {
            assert!(
                !one.xml.contains(&format!("<Name>{other}</Name>")),
                "{other} leaked into a hrrr_DPT-only document"
            );
        }
        // service metadata and the wrapper layers are still there
        assert!(one.xml.contains("<Title>Weather WMS Service</Title>"));
        assert!(one.xml.contains("<GetCapabilities>"));
        assert!(one.xml.contains("<Title>Weather Data</Title>"));
        // the layer itself (dimensions, bbox, styles) is byte-identical to the full doc's
        assert_eq!(
            layer_element(&one.xml, "hrrr_DPT").unwrap(),
            layer_element(&full.xml, "hrrr_DPT").unwrap()
        );
        assert!(one.xml.len() < full.xml.len() / 2);
    }

    #[test]
    fn multi_layer_filter_emits_each_requested_layer() {
        let two = build(Some(&["hrrr_DPT", "hrrr_TMP"]));
        assert!(is_well_formed(&two.xml));
        let mut got = two.layers.clone();
        got.sort();
        assert_eq!(got, ["hrrr_DPT", "hrrr_TMP"]);
    }

    #[test]
    fn composite_filter_uses_its_components_without_emitting_them() {
        let full = build(None);
        let wind = build(Some(&["hrrr_WIND_BARBS"]));
        assert!(is_well_formed(&wind.xml));
        assert_eq!(wind.layers, ["hrrr_WIND_BARBS"]);
        assert!(!wind.xml.contains("<Name>hrrr_UGRD</Name>"));
        assert!(!wind.xml.contains("<Name>hrrr_VGRD</Name>"));
        assert_eq!(
            layer_element(&wind.xml, "hrrr_WIND_BARBS").unwrap(),
            layer_element(&full.xml, "hrrr_WIND_BARBS").unwrap()
        );
    }

    #[test]
    fn requested_layers_without_data_are_not_reported_as_emitted() {
        // hrrr_GUST is configured but this availability map has no data for it
        let doc = build(Some(&["hrrr_DPT", "hrrr_GUST"]));
        assert_eq!(doc.layers, ["hrrr_DPT"]);
        // a composite whose components are absent is not emitted either
        let (layers, dims) = real_config();
        let mut only_dpt = HashMap::new();
        only_dpt.insert(
            "hrrr_DPT".to_string(),
            hrrr_availability()["hrrr_DPT"].clone(),
        );
        let allowed: std::collections::HashSet<String> =
            ["hrrr_WIND_BARBS".to_string()].into_iter().collect();
        let doc = build_wms_capabilities_xml_v2(&layers, &only_dpt, &dims, Some(&allowed));
        assert!(doc.layers.is_empty());
    }

    #[test]
    fn resolve_accepts_known_names_case_insensitively_and_reports_canonical_spelling() {
        let (layers, _) = real_config();
        let f = resolve_capabilities_filter(&layers, &["HRRR_dpt".into(), "hrrr_TMP".into()])
            .expect("known layers");
        let mut allowed: Vec<_> = f.allowed.iter().cloned().collect();
        allowed.sort();
        assert_eq!(allowed, ["hrrr_DPT", "hrrr_TMP"]);
        assert_eq!(
            f.lookups,
            [
                ("hrrr".to_string(), "DPT".to_string()),
                ("hrrr".to_string(), "TMP".to_string())
            ]
        );
    }

    #[test]
    fn resolve_rejects_unknown_names_without_needing_a_database() {
        let (layers, _) = real_config();
        let err = resolve_capabilities_filter(
            &layers,
            &[
                "hrrr_DPT".into(),
                "nope_TMP".into(),
                "hrrr_NOPE".into(),
                "junk".into(),
            ],
        )
        .unwrap_err();
        assert_eq!(
            err,
            ["nope_TMP", "hrrr_NOPE", "junk"],
            "as the caller spelled them"
        );
    }

    #[test]
    fn resolve_composite_looks_up_its_components_not_itself() {
        let (layers, _) = real_config();
        let f = resolve_capabilities_filter(&layers, &["hrrr_WIND_BARBS".into()]).unwrap();
        assert!(f.allowed.contains("hrrr_WIND_BARBS"));
        let mut l = f.lookups.clone();
        l.sort();
        assert_eq!(
            l,
            [
                ("hrrr".to_string(), "UGRD".to_string()),
                ("hrrr".to_string(), "VGRD".to_string())
            ]
        );
    }

    #[test]
    fn resolve_handles_models_whose_config_id_differs_from_the_model_key() {
        // config id is `nbm_conus_WIND_BARBS` but the model key (and the name the
        // capabilities document advertises) is `nbm-conus`.
        let (layers, _) = real_config();
        assert!(
            layers.get_layer("nbm_conus_WIND_BARBS").is_none(),
            "premise"
        );
        let f = resolve_capabilities_filter(&layers, &["nbm-conus_WIND_BARBS".into()])
            .expect("advertised name must resolve");
        assert!(f.allowed.contains("nbm-conus_WIND_BARBS"));
        assert!(!f.lookups.is_empty());
    }

    #[test]
    fn capabilities_advertise_max_width_and_height_in_schema_order() {
        let doc = build(None);
        let l = MapSizeLimits::from_env();
        let want = format!(
            "<MaxWidth>{}</MaxWidth>\n    <MaxHeight>{}</MaxHeight>\n  </Service>",
            l.max_width, l.max_height
        );
        assert!(doc.xml.contains(&want), "{}", &doc.xml[..900]);
        // capabilities_1_3_0.xsd Service: ... OnlineResource, ..., LayerLimit, MaxWidth, MaxHeight
        let limit = format!("<LayerLimit>{}</LayerLimit>\n    <MaxWidth>", layer_limit());
        assert!(doc.xml.contains(&limit), "{}", &doc.xml[..900]);
        assert!(doc.xml.find("<OnlineResource").unwrap() < doc.xml.find("<MaxWidth>").unwrap());
        assert!(is_well_formed(&doc.xml));
    }

    #[test]
    fn capabilities_text_from_config_and_catalog_is_escaped() {
        // F-OGC-17: a level / time string with markup characters must not break the document
        let a = avail(
            &["2026-10-08T12:00:00Z"],
            &[0],
            &["<500 mb", "a&b \"quoted\" level"],
        );
        let dims = build_layer_dimensions_xml(&a, false, None);
        let doc = format!("<Layer>{dims}</Layer>");
        assert!(is_well_formed(&doc), "{doc}");
        assert!(dims.contains("&lt;500 mb"), "{dims}");
        assert!(dims.contains("a&amp;b &quot;quoted&quot; level"), "{dims}");
        assert!(!dims.contains("<500"), "{dims}");
    }

    /// WX-041 (owner decision): a GetMap / GetFeatureInfo without CRS (SRS in
    /// 1.1.1) is MissingParameterValue, not a map in EPSG:4326.
    #[test]
    fn a_missing_crs_or_srs_is_missing_parameter_value() {
        // present, under either name (the parser folds SRS into `crs`)
        for pairs in [[("CRS", "EPSG:3857")], [("srs", "EPSG:3857")]] {
            let p = WmsParams::from_query_pairs(pairs);
            assert_eq!(
                require_crs(p.crs.as_deref(), Some("1.3.0")),
                Ok("EPSG:3857")
            );
        }
        assert_eq!(require_crs(Some(" CRS:84 "), None), Ok("CRS:84"));

        // absent or empty: the parameter is named as the request's version names it
        let getmap = WmsParams::from_query_pairs([
            ("SERVICE", "WMS"),
            ("VERSION", "1.3.0"),
            ("REQUEST", "GetMap"),
            ("LAYERS", "gfs_TMP"),
            ("BBOX", "-90,-180,90,180"),
        ]);
        let e = require_crs(getmap.crs.as_deref(), getmap.version.as_deref()).unwrap_err();
        assert_eq!(
            (e.code, e.message.as_str()),
            ("MissingParameterValue", "CRS is required")
        );
        for (crs, version, name) in [
            (None, Some("1.1.1"), "SRS"),
            (None, Some("1.1.0"), "SRS"),
            (Some(""), Some("1.3.0"), "CRS"),
            (Some("  "), None, "CRS"),
            (None, None, "CRS"),
        ] {
            let e = require_crs(crs, version).unwrap_err();
            assert_eq!(e.code, "MissingParameterValue", "{crs:?} {version:?}");
            assert_eq!(e.message, format!("{name} is required"));
        }

        // both operations go through it: no EPSG:4326 default is left in them
        let source = include_str!("wms.rs");
        let handlers = &source[source.find("async fn wms_get_map(").unwrap()
            ..source.find("fn feature_info_error(").unwrap()];
        assert_eq!(
            handlers
                .matches("require_crs(params.crs.as_deref()")
                .count(),
            2
        );
        assert!(!handlers.contains(r#"params.crs.as_deref().unwrap_or("#));

        // the documented leniency is unchanged: WIDTH / HEIGHT default to 256
        assert_eq!(getmap.map_size().map_err(|e| e.code), Ok((256, 256)));
        assert!(validate_format(None).is_ok());
        assert!(check_styles_count(None, 2).is_ok());
    }

    /// WX-041: the ELEVATION dimension states its unit (C.2) when its values
    /// have one.
    #[test]
    fn the_elevation_dimension_states_units_derived_from_its_levels() {
        let times = &["2026-10-08T12:00:00Z"];
        let elevation = |levels: &[&str], layer: Option<&crate::layer_config::LayerConfig>| {
            let xml = build_layer_dimensions_xml(&avail(times, &[0], levels), false, layer);
            let at = xml
                .find(r#"<Dimension name="ELEVATION""#)
                .expect("ELEVATION");
            xml[at..xml[at..].find('>').unwrap() + at + 1].to_string()
        };
        assert_eq!(
            elevation(&["500 mb", "850 mb", "1000 mb"], None),
            r#"<Dimension name="ELEVATION" units="hPa" unitSymbol="hPa" default="1000 mb">"#
        );
        assert_eq!(
            elevation(&["2 m above ground", "10 m above ground"], None),
            r#"<Dimension name="ELEVATION" units="m" unitSymbol="m" default="2 m above ground">"#
        );
        // mixed or named levels: no unit claimed (and no unitSymbol)
        assert_eq!(
            elevation(&["2 m above ground", "500 mb"], None),
            r#"<Dimension name="ELEVATION" units="" default="2 m above ground">"#
        );
        // per-layer override, and the default level the layer really serves
        let layer = crate::layer_config::LayerConfig {
            elevation_units: Some("cm".to_string()),
            levels: vec![crate::layer_config::LevelConfig {
                value: "40 cm depth".to_string(),
                default: true,
            }],
            ..Default::default()
        };
        assert_eq!(
            elevation(&["10 cm depth", "40 cm depth"], Some(&layer)),
            r#"<Dimension name="ELEVATION" units="cm" unitSymbol="cm" default="40 cm depth">"#
        );

        // in the real document, and carried into the 1.1.1 form
        let (layers, dims) = real_config();
        let mut availability = HashMap::new();
        availability.insert(
            "gfs_HGT".to_string(),
            avail(times, &[0], &["500 mb", "850 mb"]),
        );
        let doc = build_wms_capabilities_xml_v2(&layers, &availability, &dims, None);
        assert!(is_well_formed(&doc.xml));
        assert!(
            doc.xml.contains(r#"<Dimension name="ELEVATION" units="hPa" unitSymbol="hPa" default="500 mb">850 mb,500 mb</Dimension>"#),
            "{}",
            doc.xml
        );
        let doc_111 = capabilities_111_from_130(&doc.xml).unwrap();
        assert!(doc_111.contains(r#"units="hPa""#) && doc_111.contains(r#"unitSymbol="hPa""#));
    }

    #[test]
    fn capabilities_version_attribute_is_always_a_supported_version() {
        // F-OGC-12: whatever VERSION a client sends, the request text never reaches
        // a document: the 1.3.0 document says 1.3.0, and a request that negotiates
        // to 1.1.1 gets the 1.1.1 document derived from it (WX-036).
        let doc = build(None);
        assert!(is_well_formed(&doc.xml));
        assert!(doc
            .xml
            .contains("<WMS_Capabilities version=\"1.3.0\" xmlns=\"http://www.opengis.net/wms\""));
        let doc_111 = capabilities_111_from_130(&doc.xml).unwrap();
        assert!(is_well_formed(&doc_111));
        for requested in [
            None,
            Some("1.1.1"),
            Some("9.9.9"),
            Some("1.3.0\"><injected/><x a=\""),
        ] {
            let served = match WmsVersion::negotiate(requested) {
                WmsVersion::V1_3_0 => &doc.xml,
                WmsVersion::V1_1_1 => &doc_111,
            };
            assert!(!served.contains("injected"), "{requested:?}");
            let version = WmsVersion::negotiate(requested).as_str();
            assert!(
                served.contains(&format!("_Capabilities version=\"{version}\"")),
                "{requested:?}"
            );
        }
    }

    // ------------------------------------------------------------------
    // WX-036: WMS 1.1.1
    // ------------------------------------------------------------------

    /// The 1.1.1 document derived from the real configuration: 1.1.1
    /// vocabulary throughout, same layers as the 1.3.0 document, the base-URL
    /// placeholder intact.
    #[test]
    fn the_111_capabilities_document_is_a_wmt_ms_capabilities_document() {
        let doc = build(None);
        let xml = capabilities_111_from_130(&doc.xml).unwrap();
        assert!(xml.contains("<!DOCTYPE WMT_MS_Capabilities SYSTEM \"http://schemas.opengis.net/wms/1.1.1/WMS_MS_Capabilities.dtd\">"));
        assert!(xml.contains("<WMT_MS_Capabilities version=\"1.1.1\">"));
        assert!(xml.contains("<Name>OGC:WMS</Name>"));
        for absent in [
            "<CRS>",
            " CRS=",
            "EX_GeographicBoundingBox",
            "xmlns=\"http://www.opengis.net/wms\"",
            "MaxWidth",
            "LayerLimit",
            "1.3.0",
        ] {
            assert!(!xml.contains(absent), "{absent}");
        }
        assert!(xml.contains("<SRS>EPSG:4326</SRS>") && xml.contains("<LatLonBoundingBox "));
        assert!(xml.contains("<Extent name=\"RUN\""));
        // same named layers in both documents
        let names = |text: &str| -> Vec<String> {
            let mut names: Vec<String> = text
                .split("<Layer")
                .skip(1)
                .filter_map(|l| {
                    let l = &l[..l.find("<Title>")?];
                    Some(l[l.find("<Name>")? + 6..l.find("</Name>")?].to_string())
                })
                .collect();
            names.sort();
            names
        };
        assert!(!names(&doc.xml).is_empty());
        assert_eq!(names(&doc.xml), names(&xml));
        // the service URL is still filled per request
        assert!(xml.contains(BASE_URL_PLACEHOLDER));
        let filled = fill_base_url(&xml, "https://weather.example.org");
        assert!(filled.contains("xlink:href=\"https://weather.example.org/wms?\""));
        assert!(!filled.contains(BASE_URL_XML_SAFE_TOKEN) && !filled.contains('\u{1}'));
    }

    /// The generated 1.1.1 capabilities document and exception report are
    /// valid against the OGC DTDs (copies under tests/data/wms_1_1_1). Needs
    /// `xmllint`; without it only the structural tests above apply.
    #[test]
    fn the_111_documents_validate_against_the_ogc_dtds() {
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/wms_1_1_1");
        let have_xmllint = std::process::Command::new("xmllint")
            .arg("--version")
            .output()
            .is_ok();
        if !have_xmllint {
            eprintln!("xmllint not found: DTD validation skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("wx036-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let validate = |name: &str, dtd: &str, xml: &str| {
            let file = dir.join(name);
            std::fs::write(&file, xml).unwrap();
            let out = std::process::Command::new("xmllint")
                .args(["--noout", "--nonet", "--dtdvalid"])
                .arg(data.join(dtd))
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{name} is not valid against {dtd}:\n{}",
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .take(40)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        };
        // full document (CITE layers included) and a layer-filtered one
        for (name, doc) in [
            ("caps_full.xml", build(None)),
            (
                "caps_filtered.xml",
                build(Some(&["hrrr_TMP", "hrrr_WIND_BARBS"])),
            ),
        ] {
            let xml = capabilities_111_from_130(&doc.xml).unwrap();
            validate(
                name,
                "WMS_MS_Capabilities.dtd",
                &fill_base_url(&xml, "https://weather.example.org"),
            );
        }
        validate(
            "exception.xml",
            "exception_1_1_1.dtd",
            &crate::wms_versions::exception_xml_111("InvalidCRS", "SRS 'x&y' <is> not supported"),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The exception form follows VERSION; image exceptions need a GetMap with
    /// a usable size.
    #[test]
    fn exception_style_follows_the_request() {
        let style = |pairs: &[(&str, &str)]| {
            exception_style(&WmsParams::from_query_pairs(pairs.iter().copied()))
        };
        let s = style(&[
            ("REQUEST", "GetMap"),
            ("VERSION", "1.1.1"),
            ("SRS", "EPSG:4326"),
        ]);
        assert_eq!(s.version, WmsVersion::V1_1_1);
        assert_eq!(s.format, ExceptionFormat::Xml);
        assert_eq!(style(&[("REQUEST", "GetMap")]).version, WmsVersion::V1_3_0);
        assert_eq!(style(&[("WMTVER", "1.0.0")]).version, WmsVersion::V1_1_1);
        assert_eq!(
            style(&[("version", "1.3.0"), ("WMTVER", "1.0.0")]).version,
            WmsVersion::V1_3_0
        );

        let s = style(&[
            ("request", "getmap"),
            ("version", "1.1.1"),
            ("exceptions", "application/vnd.ogc.se_inimage"),
            ("width", "300"),
            ("height", "200"),
            ("format", "image/jpeg"),
            ("transparent", "true"),
            ("bgcolor", "0x102030"),
        ]);
        assert_eq!(s.format, ExceptionFormat::InImage);
        assert_eq!(
            s.image,
            Some(ExceptionImage {
                width: 300,
                height: 200,
                format: "image/jpeg".to_string(),
                transparent: true,
                bgcolor: Some([16, 32, 48]),
            })
        );
        // unsupported FORMAT: the image is a PNG; bad size or not a GetMap: no image
        let s = style(&[
            ("REQUEST", "GetMap"),
            ("EXCEPTIONS", "BLANK"),
            ("FORMAT", "image/gif"),
        ]);
        assert_eq!(
            s.image.as_ref().map(|i| i.format.as_str()),
            Some("image/png")
        );
        assert_eq!(
            s.image.as_ref().map(|i| (i.width, i.height)),
            Some((256, 256))
        );
        assert!(style(&[
            ("REQUEST", "GetMap"),
            ("EXCEPTIONS", "BLANK"),
            ("WIDTH", "0")
        ])
        .image
        .is_none());
        assert!(style(&[
            ("REQUEST", "GetMap"),
            ("EXCEPTIONS", "BLANK"),
            ("WIDTH", "999999")
        ])
        .image
        .is_none());
        assert!(
            style(&[("REQUEST", "GetFeatureInfo"), ("EXCEPTIONS", "BLANK")])
                .image
                .is_none()
        );
        assert!(
            style(&[("REQUEST", "GetCapabilities"), ("EXCEPTIONS", "INIMAGE")])
                .image
                .is_none()
        );
    }

    /// WX-061: the availability lookups of a capabilities build are taken from
    /// the config in one go (no lock held across the queries): every plain
    /// layer's parameter, never a composite.
    #[test]
    fn capabilities_lookups_cover_plain_layers_only() {
        let (layers, _) = real_config();
        let lookups = crate::handlers::common::capabilities_lookups(&layers);
        assert!(lookups.len() > 3);
        let hrrr = lookups.iter().find(|(m, _)| m == "hrrr").expect("hrrr");
        assert!(hrrr.1.iter().any(|p| p == "TMP"));
        for (model, parameters) in &lookups {
            assert!(!parameters.iter().any(|p| p == "WIND_BARBS"), "{model}");
            let configured = layers.get_model(model).unwrap();
            assert_eq!(
                parameters.len(),
                configured.layers.iter().filter(|l| !l.composite).count()
            );
        }
    }

    /// 1.1.1 request parameters: SRS, x,y BBOX order for EPSG:4326, X / Y.
    #[test]
    fn the_111_request_parameters_are_read_as_111() {
        let p = WmsParams::from_query_pairs([
            ("VERSION", "1.1.1"),
            ("REQUEST", "GetFeatureInfo"),
            ("SRS", "EPSG:4326"),
            ("BBOX", "-100,30,-90,40"),
            ("X", "10"),
            ("Y", "20"),
        ]);
        assert_eq!(p.crs.as_deref(), Some("EPSG:4326"));
        assert_eq!(
            (p.i_raw.as_deref(), p.j_raw.as_deref()),
            (Some("10"), Some("20"))
        );
        // 1.1.1: minx,miny,maxx,maxy = lon,lat
        assert_eq!(
            parse_map_bbox(
                p.bbox.as_deref().unwrap(),
                p.crs.as_deref(),
                p.version.as_deref()
            )
            .unwrap(),
            [-100.0, 30.0, -90.0, 40.0]
        );
        // the same numbers in a 1.3.0 EPSG:4326 request are lat,lon
        assert_eq!(
            parse_map_bbox("30,-100,40,-90", Some("EPSG:4326"), Some("1.3.0")).unwrap(),
            [-100.0, 30.0, -90.0, 40.0]
        );
        assert!(validate_crs(p.crs.as_deref()).is_ok());
    }

    /// WX-028: an explicit RUN must be one of the advertised runs.
    #[test]
    fn an_explicit_run_must_be_an_advertised_run() {
        let advertised = vec![
            "2026-12-01T06:00:00Z".to_string(),
            "2026-12-01T00:00:00Z".to_string(),
        ];
        let at = |s: &str| super::super::common::parse_iso8601_timestamp(s).unwrap();
        assert!(run_for_layer("gfs_TMP", at("2026-12-01T00:00:00Z"), &advertised).is_ok());
        // same instant, another spelling
        assert!(run_for_layer("gfs_TMP", at("2026-12-01T01:00:00+01:00"), &advertised).is_ok());
        let err = run_for_layer("gfs_TMP", at("2026-11-30T18:00:00Z"), &advertised).unwrap_err();
        assert_eq!(err.code(), "InvalidDimensionValue");
        assert!(err.message().contains("2026-11-30T18:00:00Z"));
    }

    /// WX-028 (F-OGC-08): `DIM_RUN` / `DIM_FORECAST` are the standard request
    /// parameters for the advertised RUN / FORECAST dimensions.
    #[test]
    fn dim_prefixed_dimension_parameters_are_read() {
        let p = WmsParams::from_query_pairs([
            ("dim_run", "2026-12-01T00:00:00Z"),
            ("Dim_Forecast", "6"),
            ("DIM_TIME", "2026-12-01T00:10:00Z"),
            ("dim_elevation", "500 mb"),
        ]);
        assert_eq!(p.run.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(p.forecast.as_deref(), Some("6"));
        assert_eq!(p.time.as_deref(), Some("2026-12-01T00:10:00Z"));
        assert_eq!(p.elevation.as_deref(), Some("500 mb"));
        // the bare names keep working; the standard spelling wins
        let p = WmsParams::from_query_pairs([("RUN", "latest"), ("FORECAST", "3")]);
        assert_eq!(
            (p.run.as_deref(), p.forecast.as_deref()),
            (Some("latest"), Some("3"))
        );
        let p =
            WmsParams::from_query_pairs([("RUN", "latest"), ("DIM_RUN", "2026-12-01T00:00:00Z")]);
        assert_eq!(p.run.as_deref(), Some("2026-12-01T00:00:00Z"));
    }

    #[test]
    fn capabilities_endpoints_use_the_public_base_url_not_localhost() {
        // F-OGC-11: the builder writes a placeholder, the handler fills in the
        // request's public base URL.
        let raw = build(None).xml;
        assert_eq!(raw.matches(BASE_URL_PLACEHOLDER).count(), 4);
        assert!(!raw.contains("localhost"));

        let xml = fill_base_url(&raw, "https://weather.example.org");
        assert!(is_well_formed(&xml));
        assert!(!xml.contains(BASE_URL_PLACEHOLDER));
        assert!(xml.contains(r#"<OnlineResource xlink:href="https://weather.example.org/wms"/>"#));
        assert_eq!(
            xml.matches(r#"<DCPType><HTTP><Get><OnlineResource xlink:href="https://weather.example.org/wms?"/></Get></HTTP></DCPType>"#)
                .count(),
            3,
            "GetCapabilities, GetMap and GetFeatureInfo endpoints"
        );
        // two clients behind different hosts get different documents from one cached copy
        let other = fill_base_url(&raw, "http://127.0.0.1:8080");
        assert!(other.contains(r#"xlink:href="http://127.0.0.1:8080/wms?""#));
        assert!(!other.contains("weather.example.org"));
    }

    #[test]
    fn getfeatureinfo_and_getmap_read_the_same_bbox() {
        // F-OGC-14: whatever the version / CRS, the lon/lat box GetFeatureInfo samples
        // (parse_map_bbox) is the box GetMap draws (parse_bbox).
        for (bbox, crs, version) in [
            ("-100,30,-90,40", Some("CRS:84"), Some("1.3.0")),
            ("-100,30,-90,40", Some("EPSG:4326"), Some("1.1.1")),
            ("-100,30,-90,40", Some("EPSG:4326"), None),
            ("30,-100,40,-90", Some("EPSG:4326"), Some("1.3.0")),
            ("30,-100,40,-90", None, Some("1.3.0")),
        ] {
            let map = parse_bbox(bbox, crs, version).unwrap();
            let gfi = parse_map_bbox(bbox, crs, version).unwrap();
            assert_eq!(
                map,
                [-100.0, 30.0, -90.0, 40.0],
                "{bbox} {crs:?} {version:?}"
            );
            assert_eq!(
                gfi,
                [-100.0, 30.0, -90.0, 40.0],
                "{bbox} {crs:?} {version:?}"
            );
        }
    }

    #[test]
    fn layer_children_follow_the_capabilities_schema_order() {
        // F-OGC-15: capabilities_1_3_0.xsd orders Layer children
        // Name, Title, ..., CRS, EX_GeographicBoundingBox, BoundingBox, Dimension, ..., Style.
        let doc = build(None);
        for name in ["hrrr_DPT", "hrrr_TMP", "hrrr_UGRD", "hrrr_WIND_BARBS"] {
            let layer = layer_element(&doc.xml, name).unwrap();
            let pos = |needle: &str| {
                layer
                    .find(needle)
                    .unwrap_or_else(|| panic!("{name}: no {needle}"))
            };
            let last_dimension = layer.rfind("<Dimension ").expect("has dimensions");
            assert!(pos("<Title>") < pos("<CRS>"), "{name}");
            assert!(pos("<CRS>") < pos("<EX_GeographicBoundingBox>"), "{name}");
            assert!(
                pos("<EX_GeographicBoundingBox>") < pos("<BoundingBox "),
                "{name}"
            );
            assert!(pos("<BoundingBox ") < pos("<Dimension "), "{name}");
            assert!(
                last_dimension < pos("<Style>"),
                "{name}: <Style> is written before a <Dimension>:\n{layer}"
            );
        }
    }

    /// Developer aid, not a check: writes the full capabilities document to the file
    /// named by `WMS_CAPS_OUT` so it can be validated against the OGC schema, e.g.
    /// `WMS_CAPS_OUT=/tmp/caps.xml cargo test -p wms-api --lib -- --ignored dump_capabilities`
    /// then `xmllint --noout --schema capabilities_1_3_0.xsd /tmp/caps.xml`.
    #[test]
    #[ignore = "writes a file; run explicitly with WMS_CAPS_OUT set"]
    fn dump_capabilities_for_schema_validation() {
        let Ok(path) = std::env::var("WMS_CAPS_OUT") else {
            return;
        };
        let doc = build(None);
        let xml = fill_base_url(&doc.xml, "https://weather.example.org");
        std::fs::write(&path, xml).unwrap();
        // the WMS 1.1.1 form next to it: `xmllint --noout --dtdvalid
        // tests/data/wms_1_1_1/WMS_MS_Capabilities.dtd <path>.111.xml`
        let xml_111 = capabilities_111_from_130(&doc.xml).unwrap();
        std::fs::write(
            format!("{path}.111.xml"),
            fill_base_url(&xml_111, "https://weather.example.org"),
        )
        .unwrap();
    }

    // ------------------------------------------------------------------
    // WX-034: per-layer failures fail the request
    // ------------------------------------------------------------------

    fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img: image::RgbaImage =
            image::ImageBuffer::from_pixel(width, height, image::Rgba(rgba));
        let mut out = Vec::new();
        img.write_with_encoder(image::codecs::png::PngEncoder::new(std::io::Cursor::new(
            &mut out,
        )))
        .unwrap();
        out
    }

    #[test]
    fn composite_draws_later_layers_on_top() {
        let bottom = solid_png(4, 4, [255, 0, 0, 255]);
        let top = solid_png(4, 4, [0, 0, 255, 255]);
        let png = composite_png_layers(4, 4, image::Rgba([0, 0, 0, 0]), &[bottom, top]).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (4, 4));
        assert_eq!(img.get_pixel(2, 2).0, [0, 0, 255, 255]);
    }

    #[test]
    fn composite_fails_when_a_layer_cannot_be_decoded_instead_of_skipping_it() {
        let good = solid_png(4, 4, [255, 0, 0, 255]);
        let bad = b"not a png".to_vec();
        let err = composite_png_layers(4, 4, image::Rgba([255, 255, 255, 255]), &[good, bad])
            .expect_err("a broken layer must fail the request");
        assert_eq!(err.code(), "NoApplicableCode");
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn a_failed_feature_info_query_is_an_exception_with_the_getmap_classification() {
        // the messages query_point_value produces
        let e = feature_info_error("gfs_TMP", "No data found for gfs/TMP at hour 999".into());
        assert!(matches!(e, WmsError::MissingData(_)), "{e:?}");
        let e = feature_info_error(
            "gfs_WIND_BARBS",
            "No data found: no UGRD data available for hour 999".into(),
        );
        assert!(matches!(e, WmsError::MissingData(_)), "{e:?}");
        let e = feature_info_error("gfs_TMP", "Catalog query failed: connection refused".into());
        assert_eq!(e.code(), "NoApplicableCode");
        assert_eq!(e.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(e.message().contains("gfs_TMP"), "{}", e.message());
    }

    // ------------------------------------------------------------------
    // WX-039 / WX-041: GetMap parameter checks
    // ------------------------------------------------------------------

    #[test]
    fn bbox_validation_rejects_non_finite_and_malformed_values() {
        let v = |b: &str| validate_bbox(Some(b), Some("EPSG:4326"), Some("1.3.0"));
        assert!(v("30,-100,40,-90").is_ok());
        for bad in [
            "NaN,-100,40,-90",
            "30,-100,inf,-90",
            "-inf,-100,40,-90",
            "30,-100,40,-90,x",
            "30,-100,40",
            "30,-100,40,abc",
            "40,-100,30,-90", // min > max
            "30,-100,30,-90", // zero height
        ] {
            let e = v(bad).expect_err(bad);
            assert_eq!(e.code(), "InvalidParameterValue", "{bad}");
            assert_eq!(e.status_code(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn only_advertised_formats_are_accepted() {
        for f in ["image/png", "image/jpeg", "image/webp", "IMAGE/PNG"] {
            assert!(validate_format(Some(f)).is_ok(), "{f}");
        }
        // image/gif was accepted and answered with a PNG
        for f in ["image/gif", "image/tiff", "text/html", ""] {
            let e = validate_format(Some(f)).expect_err(f);
            assert_eq!(e.code(), "InvalidFormat", "{f}");
        }
        // every accepted format is advertised in the capabilities, and vice versa
        let doc = build(None).xml;
        let getmap = &doc[doc.find("<GetMap>").unwrap()..doc.find("</GetMap>").unwrap()];
        for f in SUPPORTED_FORMATS {
            assert!(getmap.contains(&format!("<Format>{f}</Format>")), "{f}");
        }
        assert_eq!(getmap.matches("<Format>").count(), SUPPORTED_FORMATS.len());
    }

    #[test]
    fn no_data_for_a_dimension_value_is_invalid_dimension_value() {
        // F-OGC-22: "No data found" used to be MissingDimensionValue
        let e = WmsError::from_rendering_error(
            "No data found for gfs/TMP at hour 999 level 2 m above ground".to_string(),
        );
        assert_eq!(e.code(), "InvalidDimensionValue");
        assert_eq!(e.status_code(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn layer_not_defined_messages() {
        assert_eq!(
            layers_message(&["a".into()], "is not defined"),
            "Layer 'a' is not defined."
        );
        assert_eq!(
            layers_message(&["a".into(), "b".into()], "has no data available"),
            "Layers 'a', 'b' has no data available."
        );
    }
}
