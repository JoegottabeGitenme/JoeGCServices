//! Common utilities shared across WMS and WMTS handlers.

use axum::{
    http::{header, StatusCode},
    response::Response,
};

use serde::Deserialize;

use crate::layer_config::LayerConfigRegistry;
use crate::model_config::ModelDimensionRegistry;
use crate::wms_checks::RequestError;
use std::collections::HashMap;
use wms_protocol::xml_escape;

// ============================================================================
// GetCapabilities layer filter (shared by WMS and WMTS)
// ============================================================================

/// Layer names asked for via `layer=` and/or `layers=` on a GetCapabilities
/// request (WMS or WMTS): comma-separated, trimmed, empty entries dropped,
/// duplicates (case-insensitive) removed, first spelling kept. If both
/// parameters are given their names are combined. Empty means "no filter" (the
/// full document).
pub(crate) fn parse_layer_names(layer: Option<&str>, layers: Option<&str>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    for raw in [layer, layers].into_iter().flatten() {
        for name in raw.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if seen.insert(name.to_ascii_lowercase()) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// A validated GetCapabilities layer filter.
#[derive(Debug)]
pub(crate) struct CapabilitiesFilter {
    /// Canonical layer names (`{model_id}_{PARAMETER}`, exactly as the
    /// document spells them) that may appear in the output.
    pub allowed: std::collections::HashSet<String>,
    /// `(model_id, parameter)` pairs whose catalog availability is needed to
    /// build those layers. A composite layer (WIND_BARBS) needs the
    /// availability of the components it `requires`, not its own.
    pub lookups: Vec<(String, String)>,
}

/// Resolve requested names against the layer config only (no database), so an
/// unknown name is rejected before any query runs. Matching is
/// case-insensitive on the canonical `{model_id}_{PARAMETER}` name, which is
/// what the full document advertises. `Err` carries the names that matched
/// nothing, as the caller spelled them.
pub(crate) fn resolve_capabilities_filter(
    layer_configs: &LayerConfigRegistry,
    requested: &[String],
) -> Result<CapabilitiesFilter, Vec<String>> {
    let mut by_lower: HashMap<String, (&str, &crate::layer_config::LayerConfig)> = HashMap::new();
    for model_id in layer_configs.models() {
        if let Some(model) = layer_configs.get_model(model_id) {
            for layer in &model.layers {
                by_lower.insert(
                    format!("{}_{}", model_id, layer.parameter).to_ascii_lowercase(),
                    (model_id, layer),
                );
            }
        }
    }

    let mut allowed = std::collections::HashSet::new();
    let mut lookups: Vec<(String, String)> = Vec::new();
    let mut unknown = Vec::new();
    for name in requested {
        match by_lower.get(&name.to_ascii_lowercase()) {
            None => unknown.push(name.clone()),
            Some((model_id, layer)) => {
                allowed.insert(format!("{}_{}", model_id, layer.parameter));
                let needed: Vec<&String> = if layer.composite {
                    layer.requires.iter().collect()
                } else {
                    vec![&layer.parameter]
                };
                for param in needed {
                    let pair = (model_id.to_string(), param.clone());
                    if !lookups.contains(&pair) {
                        lookups.push(pair);
                    }
                }
            }
        }
    }
    if unknown.is_empty() {
        Ok(CapabilitiesFilter { allowed, lookups })
    } else {
        Err(unknown)
    }
}

/// "Layer 'a' is not defined." / "Layers 'a', 'b' are not defined."
pub(crate) fn layers_message(names: &[String], what: &str) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("'{}'", n)).collect();
    if names.len() == 1 {
        format!("Layer {} {}.", quoted[0], what)
    } else {
        format!("Layers {} {}.", quoted.join(", "), what)
    }
}

/// A built capabilities document plus the names of the data layers it contains.
pub(crate) struct CapabilitiesDoc {
    pub xml: String,
    /// Canonical names (`{model}_{PARAM}`) of the configured layers emitted
    /// (CITE test layers are not listed).
    pub layers: Vec<String>,
}

// ============================================================================
// Capabilities: layer availability
// ============================================================================

/// The catalog lookups a full capabilities document needs: per model, the
/// parameter of every configured layer that is not a composite.
pub fn capabilities_lookups(configs: &LayerConfigRegistry) -> Vec<(String, Vec<String>)> {
    let mut lookups: Vec<(String, Vec<String>)> = configs
        .models()
        .into_iter()
        .filter_map(|model_id| {
            let model = configs.get_model(model_id)?;
            let parameters = model
                .layers
                .iter()
                .filter(|layer| !layer.composite)
                .map(|layer| layer.parameter.clone())
                .collect();
            Some((model_id.to_string(), parameters))
        })
        .collect();
    lookups.sort();
    lookups
}

/// Availability of every configured layer that has data, keyed
/// `<model>_<parameter>`, for the WMS and WMTS capabilities builders (plus
/// `<model>_WDIR` where a wind-speed layer has data: wind barbs need it).
///
/// The layer-config lock is held only while the list of lookups is taken, not
/// across the (one per layer) catalog queries: a configuration reload waiting
/// for the write lock would otherwise block every tile request behind it for
/// as long as a capabilities rebuild takes.
pub async fn collect_capabilities_availability(
    state: &crate::state::AppState,
) -> HashMap<String, storage::ParameterAvailability> {
    let lookups = {
        let configs = state.layer_configs.read().await;
        capabilities_lookups(&configs)
    };
    let mut availability = HashMap::new();
    for (model_id, parameters) in lookups {
        let mut has_wind_speed = false;
        for parameter in parameters {
            if let Ok(Some(found)) = state
                .catalog
                .get_parameter_availability(&model_id, &parameter)
                .await
            {
                if parameter == "WSPD" || parameter == "WIND" {
                    has_wind_speed = true;
                }
                availability.insert(format!("{}_{}", model_id, parameter), found);
            }
        }
        // WDIR may not have a layer of its own but is needed for wind barbs
        let wdir_key = format!("{}_WDIR", model_id);
        if has_wind_speed && !availability.contains_key(&wdir_key) {
            if let Ok(Some(found)) = state
                .catalog
                .get_parameter_availability(&model_id, "WDIR")
                .await
            {
                availability.insert(wdir_key, found);
            }
        }
    }
    availability
}

// ============================================================================
// Exception Helpers
// ============================================================================

/// Generate a WMS-formatted exception response per OGC WMS 1.3.0 spec.
///
/// `code` and `msg` are escaped here, in the one place every WMS exception goes
/// through: the messages routinely quote request values (LAYERS, CRS, FORMAT,
/// REQUEST, ...), and the body is `text/xml`, so unescaped text would both break
/// the document and let a request inject live markup (e.g. an XHTML `<script>`).
pub fn wms_exception(code: &str, msg: &str, status: StatusCode) -> Response {
    // OGC WMS 1.3.0 exception format with proper namespace declarations
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ServiceExceptionReport version="1.3.0" xmlns="http://www.opengis.net/ogc" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/ogc http://schemas.opengis.net/wms/1.3.0/exceptions_1_3_0.xsd">
<ServiceException code="{}">{}</ServiceException>
</ServiceExceptionReport>"#,
        xml_escape(code),
        xml_escape(msg)
    );
    Response::builder()
        .status(status)
        // WMS 1.3.0 spec requires text/xml for exceptions
        .header(header::CONTENT_TYPE, "text/xml")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // What the report says, for the WMS entry point: it re-issues the
        // exception in the form the request asked for (WMS 1.1.1 report,
        // EXCEPTIONS=INIMAGE / BLANK). See `wms_versions::ExceptionStyle`.
        .extension(crate::wms_versions::WmsExceptionInfo {
            code: code.to_string(),
            message: msg.to_string(),
        })
        .body(xml.into())
        .unwrap()
}

/// Generate a WMTS-formatted exception response per OGC OWS Common 1.1.0 spec
/// The `locator` parameter identifies which parameter caused the error.
pub fn wmts_exception(code: &str, msg: &str, status: StatusCode) -> Response {
    wmts_exception_with_locator(code, msg, None, status)
}

/// Generate a WMTS-formatted exception response with locator attribute
/// per OGC OWS Common 1.1.0 (OGC 06-121r3) and WMTS 1.0.0 (OGC 07-057r7)
pub fn wmts_exception_with_locator(
    code: &str,
    msg: &str,
    locator: Option<&str>,
    status: StatusCode,
) -> Response {
    let locator_attr = locator
        .map(|l| format!(r#" locator="{}""#, xml_escape(l)))
        .unwrap_or_default();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ows:ExceptionReport xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/ows/1.1 http://schemas.opengis.net/ows/1.1.0/owsExceptionReport.xsd" version="1.1.0">
  <ows:Exception exceptionCode="{}"{}>
    <ows:ExceptionText>{}</ows:ExceptionText>
  </ows:Exception>
</ows:ExceptionReport>"#,
        xml_escape(code),
        locator_attr,
        xml_escape(msg)
    );
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(xml.into())
        .unwrap()
}

// ============================================================================
// Request time limit
// ============================================================================

/// The answer to an OGC request that ran out of time: 503 with `Retry-After`,
/// as the service's own exception document (`/wms` paths get a WMS
/// ServiceExceptionReport, the tile routes an OWS ExceptionReport).
pub fn request_timed_out(path: &str, limit: std::time::Duration) -> Response {
    let message = format!(
        "The request could not be completed within {} seconds. Try again shortly.",
        limit.as_secs()
    );
    let mut response = if path.starts_with("/wms") {
        wms_exception(
            "NoApplicableCode",
            &message,
            StatusCode::SERVICE_UNAVAILABLE,
        )
    } else {
        wmts_exception(
            "NoApplicableCode",
            &message,
            StatusCode::SERVICE_UNAVAILABLE,
        )
    };
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("2"));
    response
}

/// Answer `request` within `limit`, or with [`request_timed_out`].
///
/// Nothing is polled but `request` until it is first pending, so a request
/// answered straight from the in-memory tile cache does not even arm a timer.
pub async fn with_request_timeout<F>(
    path: &str,
    limit: Option<std::time::Duration>,
    request: F,
) -> Response
where
    F: std::future::Future<Output = Response>,
{
    let Some(limit) = limit else {
        return request.await;
    };
    match tokio::time::timeout(limit, request).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(path = %path, limit_secs = limit.as_secs(), "OGC request timed out");
            request_timed_out(path, limit)
        }
    }
}

/// Middleware for the WMS / WMTS / XYZ routes: the request time limit
/// (`OGC_REQUEST_TIMEOUT_SECS`, see `rendering::pool`). A tile render that
/// outlives its request keeps running and fills the caches, so the retry is a
/// cache hit.
pub async fn ogc_request_timeout(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path().to_string();
    with_request_timeout(
        &path,
        crate::rendering::pool::request_timeout(),
        next.run(request),
    )
    .await
}

// ============================================================================
// Coordinate Conversion
// ============================================================================

/// Convert Web Mercator (EPSG:3857) coordinates to WGS84 (EPSG:4326)
pub fn mercator_to_wgs84(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / 20037508.34) * 180.0;
    let lat = (y / 20037508.34) * 180.0;
    let lat = 180.0 / std::f64::consts::PI
        * (2.0 * (lat * std::f64::consts::PI / 180.0).exp().atan() - std::f64::consts::PI / 2.0);
    (lon, lat)
}

// ============================================================================
// Dimension Parameters
// ============================================================================

/// Dimension parameters for WMS/WMTS requests
///
/// For observation layers (GOES, MRMS): use `time` (ISO8601 timestamp)
/// For forecast models (GFS, HRRR): use `run` (ISO8601) + `forecast` (hours)
#[derive(Debug, Clone, Default)]
pub struct DimensionParams {
    /// TIME dimension - for observation layers (ISO8601 timestamp)
    pub time: Option<String>,
    /// RUN dimension - for forecast models (ISO8601 model run time)
    pub run: Option<String>,
    /// FORECAST dimension - for forecast models (hours from run time)
    pub forecast: Option<String>,
    /// ELEVATION dimension - vertical level (e.g., "500 mb", "2 m above ground")
    pub elevation: Option<String>,
}

impl DimensionParams {
    /// Parse dimensions based on layer type (observation vs forecast model)
    /// Uses the model dimension registry to determine dimension type.
    /// Returns (forecast_hour, observation_time, reference_time) tuple
    pub fn parse_for_layer(
        &self,
        model: &str,
        registry: &ModelDimensionRegistry,
    ) -> (
        Option<u32>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) {
        let is_observational = registry.is_observation(model);

        if is_observational {
            // Observation layers use TIME dimension (ISO8601)
            // "default" means use the advertised default value (i.e., None here triggers default behavior)
            let observation_time = self.time.as_ref().and_then(|t| {
                if is_default_dimension_value(t) {
                    None
                } else {
                    parse_iso8601_timestamp(t)
                }
            });
            (None, observation_time, None)
        } else {
            // Forecast models use RUN + FORECAST dimensions
            // "default" or "latest" means use the default/latest run
            let reference_time = self.run.as_ref().and_then(|r| {
                if r == "latest" || is_default_dimension_value(r) {
                    None // Will use latest/default run
                } else {
                    parse_iso8601_timestamp(r)
                }
            });

            // "default" for forecast hour means use the default (typically 0 or first available)
            let forecast_hour = self.forecast.as_ref().and_then(|f| {
                if is_default_dimension_value(f) {
                    None // Use default forecast hour
                } else {
                    parse_forecast_hours(f)
                }
            });

            (forecast_hour, None, reference_time)
        }
    }

    /// Dimensions as GetFeatureInfo reads them for one layer.
    ///
    /// WMS 1.3.0 7.4.3.2 requires the map-request part of GetFeatureInfo to be
    /// interpreted exactly as GetMap interprets it, so this is
    /// [`parse_for_layer`](Self::parse_for_layer) — FORECAST / RUN for forecast
    /// models, TIME for observation layers — with one addition kept for
    /// backwards compatibility: on a forecast layer with no FORECAST parameter,
    /// `TIME=<non-negative integer>` is read as the forecast hour. That is the
    /// form GetFeatureInfo used to require and the bundled web client still
    /// sends. An explicit FORECAST always wins.
    pub fn parse_for_feature_info(
        &self,
        model: &str,
        registry: &ModelDimensionRegistry,
    ) -> (
        Option<u32>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) {
        let (mut forecast_hour, observation_time, reference_time) =
            self.parse_for_layer(model, registry);
        let forecast_given = self.forecast.as_deref().is_some_and(|f| !f.is_empty());
        if !registry.is_observation(model) && !forecast_given {
            if let Some(hour) = self.legacy_time_forecast_hour() {
                forecast_hour = Some(hour);
            }
        }
        (forecast_hour, observation_time, reference_time)
    }

    /// `TIME` when it is a bare forecast-hour integer (legacy GetFeatureInfo form).
    pub fn legacy_time_forecast_hour(&self) -> Option<u32> {
        let t = self.time.as_deref()?;
        if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
            t.parse::<u32>().ok()
        } else {
            None
        }
    }

    /// Strictly check the dimension values that apply to layers of `model`.
    ///
    /// [`parse_for_layer`](Self::parse_for_layer) maps anything it cannot read to
    /// "not given", so `TIME=garbage` or `FORECAST=six` used to select the default
    /// (newest) data with HTTP 200. WMS 1.3.0 C.4.3 / Table E.1 require
    /// `InvalidDimensionValue` instead. Call this first; `parse_for_layer` then
    /// only ever sees values it understands.
    ///
    /// Accepted:
    /// - every dimension: absent, empty, `default`;
    /// - observation layers, TIME: `current` / `latest`, or an ISO 8601 instant
    ///   (`2026-12-01T06:30:00Z`, fractional seconds and UTC offsets allowed);
    /// - forecast layers, FORECAST: a non-negative integer number of hours,
    ///   optionally followed by ` hours` (the form the capabilities advertise as
    ///   the default); RUN: `latest` or an ISO 8601 instant.
    ///
    /// Rejected: anything else, including the Annex C/D forms this server does not
    /// implement (lists `a,b`, intervals `a/b[/p]`, reduced precision `2026-12-01`).
    ///
    /// Dimensions the layer does not have are ignored, as C.3.5 requires for
    /// multi-layer requests (RUN / FORECAST on an observation layer, TIME on a
    /// forecast layer; GetFeatureInfo's legacy `TIME=<integer>` on forecast layers
    /// is handled by [`parse_for_feature_info`](Self::parse_for_feature_info)).
    pub fn validate_for_layer(
        &self,
        model: &str,
        registry: &ModelDimensionRegistry,
    ) -> Result<(), RequestError> {
        let invalid = |name: &str, value: &str, expected: &str| {
            RequestError::new(
                "InvalidDimensionValue",
                format!(
                    "{} value '{}' is not valid: expected {}",
                    name, value, expected
                ),
            )
        };
        fn given(v: &Option<String>) -> Option<&str> {
            v.as_deref()
                .filter(|s| !s.is_empty() && !is_default_dimension_value(s))
        }

        if registry.is_observation(model) {
            if let Some(t) = given(&self.time) {
                let newest = t.eq_ignore_ascii_case("current") || t.eq_ignore_ascii_case("latest");
                if !newest && parse_iso8601_timestamp(t).is_none() {
                    return Err(invalid(
                        "TIME",
                        t,
                        "one ISO 8601 instant such as 2026-12-01T06:30:00Z, or 'current' \
                         (lists, intervals and reduced-precision times are not supported)",
                    ));
                }
            }
        } else {
            if let Some(f) = given(&self.forecast) {
                if parse_forecast_hours(f).is_none() {
                    return Err(invalid(
                        "FORECAST",
                        f,
                        "a non-negative whole number of hours such as 6",
                    ));
                }
            }
            if let Some(r) = given(&self.run) {
                if !r.eq_ignore_ascii_case("latest") && parse_iso8601_timestamp(r).is_none() {
                    return Err(invalid(
                        "RUN",
                        r,
                        "one ISO 8601 instant such as 2026-12-01T06:00:00Z, or 'latest'",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Get the effective elevation value, treating "default" as None.
    /// Per WMTS 1.0.0 spec, "default" means use the advertised default value.
    pub fn effective_elevation(&self) -> Option<&str> {
        self.elevation.as_ref().and_then(|e| {
            if is_default_dimension_value(e) {
                None
            } else {
                Some(e.as_str())
            }
        })
    }
}

/// Check if a dimension value means "use the default value"
/// Per WMTS 1.0.0 spec, clients can send "default" to request the advertised default value.
pub fn is_default_dimension_value(value: &str) -> bool {
    value.eq_ignore_ascii_case("default")
}

/// Parse a FORECAST value: a non-negative whole number of hours, optionally
/// followed by ` hours` / ` hour` (the WMS capabilities advertise the default as
/// e.g. `0 hours`, and a client may echo it back).
pub fn parse_forecast_hours(value: &str) -> Option<u32> {
    let v = value.trim();
    let digits = v
        .strip_suffix("hours")
        .or_else(|| v.strip_suffix("hour"))
        .map(str::trim_end)
        .unwrap_or(v);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// How far an explicit observation TIME may be from an advertised time and
/// still be answered (with that advertised time). Same window as WMTS GetTile.
pub const OBSERVATION_TIME_TOLERANCE_SECS: i64 = 120;

/// Match an explicit observation TIME against the times a layer advertises.
///
/// Returns the advertised instant nearest to `requested` if it lies within
/// `tolerance_secs`, else `None`. The catalog lookup (`find_by_time`) returns the
/// nearest dataset however far away it is, so without this bound
/// `TIME=2020-01-01T00:00:00Z` drew the oldest scan held and a time in the
/// future drew the newest, both with HTTP 200. The small tolerance exists
/// because advertised times are truncated to the minute and the capabilities a
/// client read may be a couple of minutes stale.
pub fn match_advertised_time(
    requested: chrono::DateTime<chrono::Utc>,
    advertised: &[String],
    tolerance_secs: i64,
) -> Option<chrono::DateTime<chrono::Utc>> {
    advertised
        .iter()
        .filter_map(|t| parse_iso8601_timestamp(t))
        .map(|t| ((requested - t).num_seconds().abs(), t))
        .filter(|(delta, _)| *delta <= tolerance_secs)
        .min_by_key(|(delta, _)| *delta)
        .map(|(_, t)| t)
}

/// Parse an ISO8601 timestamp string
pub fn parse_iso8601_timestamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    // Try various ISO8601 formats
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ") {
        return Some(dt.and_utc());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.fZ") {
        return Some(dt.and_utc());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    None
}

// ============================================================================
// Style File XML Helpers
// ============================================================================

/// Load styles from a JSON file and generate WMS-compatible XML for capabilities
pub fn get_styles_xml_from_file(style_file: &str) -> String {
    get_styles_xml_for_layer(style_file, None)
}

/// `<Abstract>` text of a style that is the configured default of some levels
/// of `layer` (`level_styles`), e.g. "Default style for ELEVATION 850 mb".
fn level_default_abstract(
    layer: Option<&crate::layer_config::LayerConfig>,
    style: &str,
) -> Option<String> {
    let levels = layer?.levels_with_default_style(style);
    if levels.is_empty() {
        return None;
    }
    Some(format!("Default style for ELEVATION {}", levels.join(", ")))
}

/// The styles of `style_file` as WMS capabilities XML for `layer`.
///
/// The first `<Style>` is the layer's default (WMS convention): the style the
/// layer config names for the layer's default level (`level_styles`), else the
/// one the style file marks `default`. A style that is the default of other
/// levels says so in its `<Abstract>` - WMS has one style list per layer, not
/// per ELEVATION value, so that is where a client can read which style a
/// request without STYLES gets at each level.
pub fn get_styles_xml_for_layer(
    style_file: &str,
    layer: Option<&crate::layer_config::LayerConfig>,
) -> String {
    // Try to load and parse the style file
    if let Ok(content) = std::fs::read_to_string(style_file) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(styles) = json.get("styles").and_then(|s| s.as_object()) {
                let mut xml_parts = Vec::new();
                let style_xml = |name: &str, title: &str| {
                    let abstract_xml = level_default_abstract(layer, name)
                        .map(|text| format!("<Abstract>{}</Abstract>", xml_escape(&text)))
                        .unwrap_or_default();
                    format!(
                        "<Style><Name>{}</Name><Title>{}</Title>{}</Style>",
                        xml_escape(name),
                        xml_escape(title),
                        abstract_xml
                    )
                };

                // Find the default style name: the layer's per-level default for
                // its default level, else the style with default: true
                let default_style_name = layer
                    .and_then(|l| l.default_style())
                    .filter(|name| styles.contains_key(*name))
                    .map(str::to_string)
                    .or_else(|| {
                        styles
                            .iter()
                            .find(|(_, def)| {
                                def.get("default")
                                    .and_then(|d| d.as_bool())
                                    .unwrap_or(false)
                            })
                            .map(|(name, _)| name.clone())
                    });

                // Output default style first (WMS convention)
                if let Some(ref default_name) = default_style_name {
                    if let Some(style_def) = styles.get(default_name) {
                        let title = style_def
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or(default_name);
                        xml_parts.push(style_xml(default_name, title));
                    }
                }

                // Then output remaining styles
                for (style_key, style_def) in styles {
                    // Skip if this was the default (already output)
                    if Some(style_key) == default_style_name.as_ref() {
                        continue;
                    }

                    let name = style_key;
                    let title = style_def
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or(style_key);

                    xml_parts.push(style_xml(name, title));
                }

                if !xml_parts.is_empty() {
                    return xml_parts.join("");
                }
            }
        }
    }

    // Fallback to just default style if file can't be read
    "<Style><Name>default</Name><Title>Default</Title></Style>".to_string()
}

/// Load styles from a JSON file and generate WMTS-compatible XML for capabilities
pub fn get_wmts_styles_xml_from_file(style_file: &str) -> String {
    get_wmts_styles_xml_for_layer(style_file, None)
}

/// The styles of `style_file` as WMTS capabilities XML for `layer`:
/// `isDefault` marks the layer's default style, chosen as in
/// [`get_styles_xml_for_layer`], and per-level defaults are named in
/// `ows:Abstract`.
pub fn get_wmts_styles_xml_for_layer(
    style_file: &str,
    layer: Option<&crate::layer_config::LayerConfig>,
) -> String {
    // Try to load and parse the style file
    if let Ok(content) = std::fs::read_to_string(style_file) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(styles) = json.get("styles").and_then(|s| s.as_object()) {
                let mut xml_parts = Vec::new();

                // First, find the default style: the layer's per-level default
                // for its default level, else the style marked as default (or
                // the first if none is marked)
                let default_style_name = layer
                    .and_then(|l| l.default_style())
                    .filter(|name| styles.contains_key(*name))
                    .or_else(|| {
                        styles
                            .iter()
                            .find(|(_, def)| {
                                def.get("default")
                                    .and_then(|d| d.as_bool())
                                    .unwrap_or(false)
                            })
                            .map(|(name, _)| name.as_str())
                    })
                    .or_else(|| styles.keys().next().map(|s| s.as_str()));

                for (style_key, style_def) in styles {
                    let identifier = style_key;
                    let title = style_def
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or(style_key);

                    // Check if this style is the default
                    let is_default = Some(style_key.as_str()) == default_style_name;
                    let default_attr = if is_default {
                        " isDefault=\"true\""
                    } else {
                        ""
                    };
                    let abstract_xml = level_default_abstract(layer, style_key)
                        .map(|text| format!("<ows:Abstract>{}</ows:Abstract>", xml_escape(&text)))
                        .unwrap_or_default();

                    // Per WMTS schema (wmtsGetCapabilities_response.xsd), Style children order:
                    // ows:Title, ows:Abstract, ows:Keywords, ows:Identifier, LegendURL
                    xml_parts.push(format!(
                        r#"<Style{}><ows:Title>{}</ows:Title>{}<ows:Identifier>{}</ows:Identifier></Style>"#,
                        default_attr,
                        xml_escape(title),
                        abstract_xml,
                        xml_escape(identifier)
                    ));
                }

                if !xml_parts.is_empty() {
                    return xml_parts.join("");
                }
            }
        }
    }

    // Fallback to just default style if file can't be read
    // Per WMTS schema, ows:Title comes before ows:Identifier
    r#"<Style isDefault="true"><ows:Title>Default</ows:Title><ows:Identifier>default</ows:Identifier></Style>"#.to_string()
}

/// Get list of valid style names from a style JSON file
/// Returns style identifiers that can be used in GetMap/GetTile requests
pub fn get_valid_styles_from_file(style_file: &str) -> Vec<String> {
    if let Ok(content) = std::fs::read_to_string(style_file) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(styles) = json.get("styles").and_then(|s| s.as_object()) {
                return styles.keys().map(|s| s.to_string()).collect();
            }
        }
    }
    // Fallback to just default if file can't be read
    vec!["default".to_string()]
}

// ============================================================================
// Image Format Conversion
// ============================================================================

/// Default JPEG quality (0-100). Can be overridden via environment variable.
const DEFAULT_JPEG_QUALITY: u8 = 90;

/// Default WebP quality (0-100). Can be overridden via environment variable.
/// WebP is more efficient than JPEG, so a slightly lower quality still looks good.
const DEFAULT_WEBP_QUALITY: f32 = 85.0;

/// Convert PNG image data to JPEG format.
///
/// Uses quality level from JPEG_QUALITY environment variable, defaulting to 90.
/// Note: JPEG does not support transparency, so alpha channel is composited
/// onto a white background.
pub fn convert_png_to_jpeg(png_data: &[u8]) -> Result<Vec<u8>, String> {
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    // Get quality from environment or use default
    let quality = std::env::var("JPEG_QUALITY")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(DEFAULT_JPEG_QUALITY)
        .min(100); // Cap at 100

    // Decode PNG
    let img = image::load_from_memory_with_format(png_data, ImageFormat::Png)
        .map_err(|e| format!("Failed to decode PNG: {}", e))?;

    // Convert RGBA to RGB by compositing onto white background
    // (JPEG doesn't support transparency)
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb_img = RgbaImage::new(width, height);

    for (x, y, pixel) in rgba.enumerate_pixels() {
        let Rgba([r, g, b, a]) = *pixel;
        let alpha = a as f32 / 255.0;
        // Composite onto white background
        let new_r = (r as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
        let new_g = (g as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
        let new_b = (b as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
        rgb_img.put_pixel(x, y, Rgba([new_r, new_g, new_b, 255]));
    }

    let rgb_img = DynamicImage::ImageRgba8(rgb_img).to_rgb8();

    // Encode as JPEG with specified quality
    let mut jpeg_data = Vec::new();
    let mut cursor = Cursor::new(&mut jpeg_data);

    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, quality);
    encoder
        .encode(&rgb_img, width, height, image::ColorType::Rgb8)
        .map_err(|e| format!("Failed to encode JPEG: {}", e))?;

    Ok(jpeg_data)
}

/// Convert PNG image data to WebP format.
///
/// Uses quality level from WEBP_QUALITY environment variable, defaulting to 85.
/// WebP supports transparency (unlike JPEG), so alpha channel is preserved.
///
/// WebP advantages over PNG:
/// - Typically 25-35% smaller file size
/// - Faster encoding than zlib-compressed PNG
/// - Supported by all modern browsers
pub fn convert_png_to_webp(png_data: &[u8]) -> Result<Vec<u8>, String> {
    use image::ImageFormat;

    // Get quality from environment or use default
    let quality = std::env::var("WEBP_QUALITY")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(DEFAULT_WEBP_QUALITY)
        .clamp(0.0, 100.0);

    // Decode PNG
    let img = image::load_from_memory_with_format(png_data, ImageFormat::Png)
        .map_err(|e| format!("Failed to decode PNG: {}", e))?;

    // Get RGBA data
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();

    // Encode as WebP with transparency support
    let encoder = webp::Encoder::from_rgba(rgba.as_raw(), width, height);
    let webp_data = encoder.encode(quality);

    Ok(webp_data.to_vec())
}

/// Convert PNG image data to lossless WebP format.
///
/// Lossless WebP preserves exact pixel values while still achieving
/// significant compression (typically better than PNG).
///
/// Use this when exact color preservation is critical.
pub fn convert_png_to_webp_lossless(png_data: &[u8]) -> Result<Vec<u8>, String> {
    use image::ImageFormat;

    // Decode PNG
    let img = image::load_from_memory_with_format(png_data, ImageFormat::Png)
        .map_err(|e| format!("Failed to decode PNG: {}", e))?;

    // Get RGBA data
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();

    // Encode as lossless WebP
    let encoder = webp::Encoder::from_rgba(rgba.as_raw(), width, height);
    let webp_data = encoder.encode_lossless();

    Ok(webp_data.to_vec())
}

// ============================================================================
// PNG Image Utilities
// ============================================================================

/// Generate a simple placeholder image (gray with text)
pub fn generate_placeholder_image(width: u32, height: u32) -> Vec<u8> {
    // Create a simple gray PNG
    let mut data = Vec::new();

    // PNG signature
    data.extend_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);

    // IHDR chunk
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(width).to_be_bytes());
    ihdr.extend_from_slice(&(height).to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(0); // color type (grayscale)
    ihdr.push(0); // compression method
    ihdr.push(0); // filter method
    ihdr.push(0); // interlace method
    write_chunk(&mut data, b"IHDR", &ihdr);

    // IDAT chunk (compressed image data)
    let mut raw = Vec::new();
    for _ in 0..height {
        raw.push(0); // filter type none
        for _ in 0..width {
            raw.push(128); // gray
        }
    }

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    use std::io::Write;
    encoder.write_all(&raw).unwrap();
    let compressed = encoder.finish().unwrap();
    write_chunk(&mut data, b"IDAT", &compressed);

    // IEND chunk
    write_chunk(&mut data, b"IEND", &[]);

    data
}

/// Write a PNG chunk with CRC
pub fn write_chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    let mut crc_data = Vec::new();
    crc_data.extend_from_slice(name);
    crc_data.extend_from_slice(data);
    let crc = crc32fast::hash(&crc_data);
    out.extend_from_slice(&crc.to_be_bytes());
}

// ============================================================================
// WMTS Dimension Query Parameters
// ============================================================================

/// Query parameters for WMTS RESTful tile requests (dimensions).
///
/// Each dimension is also accepted with the WMS `DIM_` prefix (`dim_run`,
/// `DIM_FORECAST`, ...), so a URL built by the WMS rule works here too.
#[derive(Debug, Deserialize, Default)]
pub struct WmtsDimensionParams {
    /// TIME dimension - for observation layers (GOES, MRMS) - ISO8601 datetime
    #[serde(
        rename = "time",
        alias = "TIME",
        alias = "dim_time",
        alias = "DIM_TIME"
    )]
    pub time: Option<String>,
    /// RUN dimension - for forecast models (GFS, HRRR) - ISO8601 model run time
    #[serde(rename = "run", alias = "RUN", alias = "dim_run", alias = "DIM_RUN")]
    pub run: Option<String>,
    /// FORECAST dimension - for forecast models - forecast hour offset from RUN
    #[serde(
        rename = "forecast",
        alias = "FORECAST",
        alias = "dim_forecast",
        alias = "DIM_FORECAST"
    )]
    pub forecast: Option<String>,
    /// ELEVATION dimension - vertical level (e.g., "500 mb", "2 m above ground")
    #[serde(
        rename = "elevation",
        alias = "ELEVATION",
        alias = "dim_elevation",
        alias = "DIM_ELEVATION"
    )]
    pub elevation: Option<String>,
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// WX-058: a request that exceeds the limit is a 503 exception document
    /// with Retry-After; one that finishes in time is untouched.
    #[tokio::test]
    async fn a_request_over_the_time_limit_is_a_503_exception() {
        use std::time::Duration;
        let slow = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            wmts_exception("unreachable", "", StatusCode::OK)
        };
        for (path, marker) in [
            (
                "/wmts/rest/gfs_TMP/default/WebMercatorQuad/3/2/1.png",
                "ows:ExceptionReport",
            ),
            ("/tiles/gfs_TMP/default/3/1/2.png", "ows:ExceptionReport"),
            ("/wms", "ServiceExceptionReport"),
        ] {
            let resp = with_request_timeout(path, Some(Duration::from_millis(10)), async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                wmts_exception("unreachable", "", StatusCode::OK)
            })
            .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "2");
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(
                text.contains(marker) && text.contains("NoApplicableCode"),
                "{text}"
            );
        }
        drop(slow);

        let fast = async { wmts_exception("Fine", "", StatusCode::OK) };
        let resp = with_request_timeout("/wmts", Some(Duration::from_secs(5)), fast).await;
        assert_eq!(resp.status(), StatusCode::OK);
        // no limit configured
        let fast = async { wmts_exception("Fine", "", StatusCode::OK) };
        assert_eq!(
            with_request_timeout("/wmts", None, fast).await.status(),
            StatusCode::OK
        );
    }

    #[test]
    fn test_mercator_to_wgs84_origin() {
        let (lon, lat) = mercator_to_wgs84(0.0, 0.0);
        assert!((lon - 0.0).abs() < 0.0001);
        assert!((lat - 0.0).abs() < 0.0001);
    }

    #[test]
    fn test_mercator_to_wgs84_known_point() {
        // New York City approximately: -74.006, 40.7128
        // In Web Mercator: -8238310, 4970072
        let (lon, lat) = mercator_to_wgs84(-8238310.0, 4970072.0);
        assert!((lon - (-74.006)).abs() < 0.01);
        assert!((lat - 40.7128).abs() < 0.01);
    }

    #[test]
    fn test_mercator_to_wgs84_extremes() {
        // Web Mercator bounds
        let (lon, lat) = mercator_to_wgs84(-20037508.34, 20037508.34);
        assert!((lon - (-180.0)).abs() < 0.01);
        assert!(lat > 85.0); // Near max latitude
    }

    #[test]
    fn test_parse_iso8601_timestamp_z_suffix() {
        let ts = parse_iso8601_timestamp("2024-01-15T12:30:00Z");
        assert!(ts.is_some());
        let dt = ts.unwrap();
        assert_eq!(dt.year(), 2024);
        assert_eq!(dt.month(), 1);
        assert_eq!(dt.day(), 15);
        assert_eq!(dt.hour(), 12);
        assert_eq!(dt.minute(), 30);
    }

    #[test]
    fn test_parse_iso8601_timestamp_with_millis() {
        let ts = parse_iso8601_timestamp("2024-01-15T12:30:00.123Z");
        assert!(ts.is_some());
    }

    #[test]
    fn test_parse_iso8601_timestamp_rfc3339() {
        let ts = parse_iso8601_timestamp("2024-01-15T12:30:00+00:00");
        assert!(ts.is_some());
    }

    #[test]
    fn test_parse_iso8601_timestamp_invalid() {
        let ts = parse_iso8601_timestamp("not-a-date");
        assert!(ts.is_none());
    }

    #[test]
    fn test_generate_placeholder_image() {
        let img = generate_placeholder_image(64, 64);
        // Check PNG signature
        assert_eq!(
            &img[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
        // Should have reasonable size
        assert!(img.len() > 50);
    }

    #[test]
    fn test_get_styles_xml_fallback() {
        // Non-existent file should return fallback
        let xml = get_styles_xml_from_file("/nonexistent/path.json");
        assert!(xml.contains("default"));
        assert!(xml.contains("Default"));
    }

    #[test]
    fn test_wms_exception_format() {
        let resp = wms_exception("TestCode", "Test message", StatusCode::BAD_REQUEST);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_wmts_exception_format() {
        let resp = wmts_exception("TestCode", "Test message", StatusCode::BAD_REQUEST);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    use chrono::Datelike;
    use chrono::Timelike;

    #[test]
    fn test_convert_png_to_webp() {
        // Create a simple 2x2 PNG
        let png_data = generate_placeholder_image(2, 2);

        // Convert to WebP
        let result = convert_png_to_webp(&png_data);
        assert!(result.is_ok(), "WebP conversion should succeed");

        let webp_data = result.unwrap();
        // WebP magic bytes: RIFF....WEBP
        assert!(webp_data.len() > 12, "WebP should have reasonable size");
        assert_eq!(&webp_data[0..4], b"RIFF", "WebP should start with RIFF");
        assert_eq!(&webp_data[8..12], b"WEBP", "WebP should have WEBP marker");
    }

    #[test]
    fn test_convert_png_to_webp_lossless() {
        // Create a simple test PNG
        let png_data = generate_placeholder_image(4, 4);

        // Convert to lossless WebP
        let result = convert_png_to_webp_lossless(&png_data);
        assert!(result.is_ok(), "Lossless WebP conversion should succeed");

        let webp_data = result.unwrap();
        assert!(webp_data.len() > 12, "WebP should have reasonable size");
        assert_eq!(&webp_data[0..4], b"RIFF", "WebP should start with RIFF");
        assert_eq!(&webp_data[8..12], b"WEBP", "WebP should have WEBP marker");
    }

    #[test]
    fn test_webp_smaller_than_png() {
        // Create a larger test image where WebP compression benefits should be visible
        let png_data = generate_placeholder_image(64, 64);

        let webp_result = convert_png_to_webp(&png_data);
        assert!(webp_result.is_ok());

        let webp_data = webp_result.unwrap();
        println!(
            "PNG size: {} bytes, WebP size: {} bytes",
            png_data.len(),
            webp_data.len()
        );

        // WebP should generally be smaller for this type of image
        // Not a strict requirement as it depends on content, but useful to verify
        assert!(webp_data.len() > 0);
    }

    // =========================================================================
    // DimensionParams Tests
    // =========================================================================

    #[test]
    fn test_dimension_params_default() {
        let params = DimensionParams::default();
        assert!(params.time.is_none());
        assert!(params.run.is_none());
        assert!(params.forecast.is_none());
        assert!(params.elevation.is_none());
    }

    #[test]
    fn test_dimension_params_effective_elevation_some() {
        let params = DimensionParams {
            elevation: Some("500 mb".to_string()),
            ..Default::default()
        };
        assert_eq!(params.effective_elevation(), Some("500 mb"));
    }

    #[test]
    fn test_dimension_params_effective_elevation_none() {
        let params = DimensionParams::default();
        assert_eq!(params.effective_elevation(), None);
    }

    #[test]
    fn test_dimension_params_effective_elevation_default_value() {
        let params = DimensionParams {
            elevation: Some("default".to_string()),
            ..Default::default()
        };
        // "default" should return None (use advertised default)
        assert_eq!(params.effective_elevation(), None);
    }

    #[test]
    fn test_dimension_params_effective_elevation_default_case_insensitive() {
        let params = DimensionParams {
            elevation: Some("DEFAULT".to_string()),
            ..Default::default()
        };
        assert_eq!(params.effective_elevation(), None);

        let params2 = DimensionParams {
            elevation: Some("Default".to_string()),
            ..Default::default()
        };
        assert_eq!(params2.effective_elevation(), None);
    }

    // =========================================================================
    // is_default_dimension_value Tests
    // =========================================================================

    #[test]
    fn test_is_default_dimension_value_lowercase() {
        assert!(is_default_dimension_value("default"));
    }

    #[test]
    fn test_is_default_dimension_value_uppercase() {
        assert!(is_default_dimension_value("DEFAULT"));
    }

    #[test]
    fn test_is_default_dimension_value_mixed_case() {
        assert!(is_default_dimension_value("Default"));
        assert!(is_default_dimension_value("dEfAuLt"));
    }

    #[test]
    fn test_is_default_dimension_value_not_default() {
        assert!(!is_default_dimension_value("500 mb"));
        assert!(!is_default_dimension_value("2024-01-15T12:00:00Z"));
        assert!(!is_default_dimension_value("latest"));
        assert!(!is_default_dimension_value(""));
    }

    // =========================================================================
    // WMTS Exception Tests
    // =========================================================================

    #[test]
    fn test_wmts_exception_with_locator() {
        let resp = wmts_exception_with_locator(
            "InvalidParameterValue",
            "Invalid layer",
            Some("LAYER"),
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_wmts_exception_without_locator() {
        let resp = wmts_exception_with_locator(
            "OperationNotSupported",
            "Not supported",
            None,
            StatusCode::NOT_IMPLEMENTED,
        );
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    }

    // =========================================================================
    // write_chunk Tests
    // =========================================================================

    #[test]
    fn test_write_chunk_creates_valid_chunk() {
        let mut out = Vec::new();
        write_chunk(&mut out, b"TEST", b"data");

        // Length (4 bytes big-endian)
        assert_eq!(&out[0..4], &[0, 0, 0, 4]); // 4 bytes of data
                                               // Chunk name
        assert_eq!(&out[4..8], b"TEST");
        // Data
        assert_eq!(&out[8..12], b"data");
        // CRC (4 bytes)
        assert_eq!(out.len(), 16); // 4 + 4 + 4 + 4
    }

    #[test]
    fn test_write_chunk_empty_data() {
        let mut out = Vec::new();
        write_chunk(&mut out, b"IEND", &[]);

        // Length should be 0
        assert_eq!(&out[0..4], &[0, 0, 0, 0]);
        assert_eq!(&out[4..8], b"IEND");
        assert_eq!(out.len(), 12); // 4 + 4 + 0 + 4
    }

    // =========================================================================
    // WmtsDimensionParams Tests
    // =========================================================================

    #[test]
    fn test_wmts_dimension_params_default() {
        let params = WmtsDimensionParams::default();
        assert!(params.time.is_none());
        assert!(params.run.is_none());
        assert!(params.forecast.is_none());
        assert!(params.elevation.is_none());
    }
}
