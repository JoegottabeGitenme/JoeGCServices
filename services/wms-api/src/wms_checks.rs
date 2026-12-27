//! Pure request checks for the WMS handlers.
//!
//! The HTTP handlers need a full `AppState` (database, object store, caches), so
//! everything that decides whether a request is acceptable lives here as plain
//! functions that can be unit-tested without any of that.

/// A rejected request: OGC service-exception code plus message (always HTTP 400).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    /// Service-exception code (WMS 1.3.0 Table E.1, or `InvalidParameterValue` /
    /// `MissingParameterValue` where the table has no entry).
    pub code: &'static str,
    /// Human-readable message. May contain request values; the exception writer
    /// escapes it.
    pub message: String,
}

impl RequestError {
    /// Build an error with the given code.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// `InvalidParameterValue`.
    pub fn invalid_parameter(message: impl Into<String>) -> Self {
        Self::new("InvalidParameterValue", message)
    }
}

// ============================================================================
// Map size limits
// ============================================================================

/// Default maximum GetMap WIDTH / HEIGHT in pixels (same as EDR's `MAX_PNG_DIMENSION`).
pub const DEFAULT_MAX_MAP_DIMENSION: u32 = 4096;

/// Upper bounds on the size of a requested map.
///
/// WIDTH and HEIGHT feed several `width * height` allocations (resample buffers,
/// palette indices, RGBA composites, the encoded image), so they are checked
/// before anything is allocated. The limits are advertised as `<MaxWidth>` /
/// `<MaxHeight>` in the capabilities document (WMS 1.3.0 7.2.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapSizeLimits {
    /// Largest accepted WIDTH (pixels).
    pub max_width: u32,
    /// Largest accepted HEIGHT (pixels).
    pub max_height: u32,
    /// Largest accepted WIDTH * HEIGHT (pixels).
    pub max_pixels: u64,
}

impl Default for MapSizeLimits {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MAP_DIMENSION, DEFAULT_MAX_MAP_DIMENSION, None)
    }
}

impl MapSizeLimits {
    /// Limits with an optional total-pixel cap (default and upper bound:
    /// `max_width * max_height`). A zero value falls back to the default, so a
    /// bad setting can neither disable the service nor the limit.
    pub fn new(max_width: u32, max_height: u32, max_pixels: Option<u64>) -> Self {
        let or_default = |v: u32| {
            if v == 0 {
                DEFAULT_MAX_MAP_DIMENSION
            } else {
                v
            }
        };
        let max_width = or_default(max_width);
        let max_height = or_default(max_height);
        let area = max_width as u64 * max_height as u64;
        let max_pixels = max_pixels.filter(|p| *p > 0).unwrap_or(area).min(area);
        Self {
            max_width,
            max_height,
            max_pixels,
        }
    }

    /// Build from setting strings (`None` or unparsable = default).
    pub fn from_settings(
        max_width: Option<&str>,
        max_height: Option<&str>,
        max_pixels: Option<&str>,
    ) -> Self {
        let dim = |v: Option<&str>| {
            v.and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(DEFAULT_MAX_MAP_DIMENSION)
        };
        Self::new(
            dim(max_width),
            dim(max_height),
            max_pixels.and_then(|s| s.trim().parse::<u64>().ok()),
        )
    }

    /// Process-wide limits from `WMS_MAX_WIDTH`, `WMS_MAX_HEIGHT` and
    /// `WMS_MAX_PIXELS` (read once).
    pub fn from_env() -> Self {
        static LIMITS: std::sync::OnceLock<MapSizeLimits> = std::sync::OnceLock::new();
        *LIMITS.get_or_init(|| {
            let var = |name: &str| std::env::var(name).ok();
            Self::from_settings(
                var("WMS_MAX_WIDTH").as_deref(),
                var("WMS_MAX_HEIGHT").as_deref(),
                var("WMS_MAX_PIXELS").as_deref(),
            )
        })
    }

    /// Reject a map larger than the limits.
    ///
    /// WMS 1.3.0 Table E.1 has no code for an oversized map
    /// (`InvalidDimensionValue` is about sample dimensions such as TIME), so the
    /// general `InvalidParameterValue` is used.
    pub fn check(&self, width: u32, height: u32) -> Result<(), RequestError> {
        if width > self.max_width {
            return Err(RequestError::invalid_parameter(format!(
                "WIDTH {} exceeds the maximum of {} (MaxWidth)",
                width, self.max_width
            )));
        }
        if height > self.max_height {
            return Err(RequestError::invalid_parameter(format!(
                "HEIGHT {} exceeds the maximum of {} (MaxHeight)",
                height, self.max_height
            )));
        }
        if width as u64 * height as u64 > self.max_pixels {
            return Err(RequestError::invalid_parameter(format!(
                "WIDTH x HEIGHT ({} x {}) exceeds the maximum of {} pixels",
                width, height, self.max_pixels
            )));
        }
        Ok(())
    }
}

// ============================================================================
// Version negotiation
// ============================================================================

/// A WMS protocol version this server can answer GetCapabilities in.
///
/// Only values of this type are ever written into a capabilities document, so
/// request text (the `VERSION` parameter) cannot reach the document or the
/// capabilities cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WmsVersion {
    /// WMS 1.1.1 (OGC 01-068r3): `WMT_MS_Capabilities`, `SRS`, x,y axis order,
    /// `application/vnd.ogc.se_xml` exceptions. See `wms_versions`.
    V1_1_1,
    /// WMS 1.3.0 (ISO 19128).
    V1_3_0,
}

impl WmsVersion {
    /// Every supported version, ascending.
    pub const SUPPORTED: &'static [WmsVersion] = &[WmsVersion::V1_1_1, WmsVersion::V1_3_0];

    /// The version string as written in documents.
    pub fn as_str(self) -> &'static str {
        match self {
            WmsVersion::V1_1_1 => "1.1.1",
            WmsVersion::V1_3_0 => "1.3.0",
        }
    }

    fn number(self) -> (u32, u32, u32) {
        match self {
            WmsVersion::V1_1_1 => (1, 1, 1),
            WmsVersion::V1_3_0 => (1, 3, 0),
        }
    }

    /// Version negotiation (WMS 1.3.0 6.2.4, same rule in WMS 1.1.1 6.2.4).
    ///
    /// - no VERSION: the highest supported version;
    /// - a supported version: that version;
    /// - an unsupported one: the highest supported version below it, or the
    ///   lowest supported version if the request is lower than all of them;
    /// - not a version number at all: the highest supported version.
    ///
    /// So `1.1.1` is 1.1.1, `1.2.0` is 1.1.1 (highest below it), `1.0.0` and
    /// `1.1.0` are 1.1.1 (lowest supported), `1.3.0`, `1.4` and `9.9.9` are 1.3.0.
    ///
    /// The same rule picks the form of the exceptions of a GetMap /
    /// GetFeatureInfo request from its VERSION.
    pub fn negotiate(requested: Option<&str>) -> WmsVersion {
        let highest = *Self::SUPPORTED.last().expect("at least one version");
        let lowest = Self::SUPPORTED[0];
        let Some(wanted) = requested.and_then(parse_version_number) else {
            return highest;
        };
        Self::SUPPORTED
            .iter()
            .rev()
            .find(|v| v.number() <= wanted)
            .copied()
            .unwrap_or(lowest)
    }
}

/// `"1.3.0"` -> `(1, 3, 0)`; one to three dot-separated non-negative integers.
fn parse_version_number(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().split('.');
    let mut next = |required: bool| -> Option<u32> {
        match parts.next() {
            Some(p) => p.parse::<u32>().ok(),
            None if required => None,
            None => Some(0),
        }
    };
    let v = (next(true)?, next(false)?, next(false)?);
    if parts.next().is_some() {
        return None;
    }
    Some(v)
}

// ============================================================================
// BGCOLOR
// ============================================================================

/// Parse `BGCOLOR=0xRRGGBB` (WMS 1.3.0 7.3.3.10); the `0x` prefix is optional.
///
/// Returns `None` for anything that is not exactly six ASCII hex digits, in
/// which case the caller uses the default (white). Works on bytes: slicing the
/// string by byte offsets panicked on multi-byte input such as `aébcd`, which is
/// six bytes long but has no character boundary at offset 2.
pub fn parse_bgcolor(value: &str) -> Option<[u8; 3]> {
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value)
        .as_bytes();
    if hex.len() != 6 {
        return None;
    }
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let channel = |i: usize| Some(digit(hex[i])? * 16 + digit(hex[i + 1])?);
    Some([channel(0)?, channel(2)?, channel(4)?])
}

// ============================================================================
// Layer count limit
// ============================================================================

/// Default maximum number of layers in one GetMap / GetFeatureInfo request.
pub const DEFAULT_MAX_LAYERS: usize = 10;

/// Parse a layer-limit setting (`None`, unparsable or zero = default).
pub fn layer_limit_from_setting(value: Option<&str>) -> usize {
    value
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_LAYERS)
}

/// Process-wide layer limit from `WMS_MAX_LAYERS` (read once). Advertised as
/// `<LayerLimit>` in the capabilities document (WMS 1.3.0 7.2.4.3).
pub fn layer_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| layer_limit_from_setting(std::env::var("WMS_MAX_LAYERS").ok().as_deref()))
}

/// Reject a `LAYERS` / `QUERY_LAYERS` list longer than `limit`.
///
/// Every listed layer costs a full render, encode, decode and composite pass
/// (duplicates of one valid name included), so the list length bounds the work
/// one request can demand.
pub fn check_layer_count(parameter: &str, count: usize, limit: usize) -> Result<(), RequestError> {
    if count > limit {
        return Err(RequestError::invalid_parameter(format!(
            "{} lists {} layers; at most {} are allowed per request (LayerLimit)",
            parameter, count, limit
        )));
    }
    Ok(())
}

// ============================================================================
// BBOX
// ============================================================================

/// True when the BBOX of a request is written `minLat,minLon,maxLat,maxLon`.
///
/// Only WMS 1.3.0 with EPSG:4326 uses latitude-first axis order (6.7.3 / 6.7.4).
/// `CRS:84` is longitude-first by definition, WMS 1.1.x is always x,y, and a
/// request without VERSION is read the way 1.1.x clients (Leaflet, OpenLayers)
/// write it. GetMap and GetFeatureInfo must agree on this, or the same
/// parameters name two different places.
pub fn bbox_is_lat_lon(crs: Option<&str>, version: Option<&str>) -> bool {
    let crs = crs.unwrap_or("EPSG:4326").trim().to_ascii_uppercase();
    version.is_some_and(|v| v.trim().starts_with("1.3")) && crs == "EPSG:4326"
}

/// True for the Web Mercator CRS (BBOX in metres).
pub fn crs_is_web_mercator(crs: Option<&str>) -> bool {
    crs.is_some_and(|c| c.contains("3857"))
}

/// Parse a BBOX into `[min_x, min_y, max_x, max_y]` in the units of the request
/// CRS, with x = longitude / easting whatever axis order the request used
/// (degrees for EPSG:4326 and CRS:84, metres for EPSG:3857).
///
/// Exactly four comma-separated finite numbers are required.
pub fn parse_map_bbox(
    bbox: &str,
    crs: Option<&str>,
    version: Option<&str>,
) -> Result<[f64; 4], RequestError> {
    let tokens: Vec<&str> = bbox.split(',').map(str::trim).collect();
    if tokens.len() != 4 {
        return Err(RequestError::invalid_parameter(format!(
            "BBOX must contain exactly 4 comma-separated values, got {}",
            tokens.len()
        )));
    }
    let mut c = [0.0f64; 4];
    for (slot, token) in c.iter_mut().zip(&tokens) {
        *slot = token
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| {
                RequestError::invalid_parameter(format!(
                    "BBOX value '{}' is not a finite number",
                    token
                ))
            })?;
    }
    if !crs_is_web_mercator(crs) && bbox_is_lat_lon(crs, version) {
        Ok([c[1], c[0], c[3], c[2]])
    } else {
        Ok(c)
    }
}

// ============================================================================
// Integer parameters
// ============================================================================

/// Read WIDTH or HEIGHT.
///
/// - absent: `default` (this server has always defaulted a missing size to 256;
///   see WX-041 for why that leniency is kept);
/// - present but not a positive integer (`abc`, `-5`, `1e3`, `0`, empty, too
///   large for u32): `InvalidParameterValue`. A malformed value used to be
///   indistinguishable from a missing one and silently rendered 256 px; a zero
///   size reached `par_chunks_mut(0)` / `width - 1` and panicked.
pub fn parse_map_dimension(
    name: &str,
    raw: Option<&str>,
    default: u32,
) -> Result<u32, RequestError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.trim().parse::<u32>() {
        Ok(v) if v >= 1 => Ok(v),
        _ => Err(RequestError::invalid_parameter(format!(
            "{} value '{}' is not a positive integer",
            name, raw
        ))),
    }
}

/// Read GetFeatureInfo I or J (`alias` is the WMS 1.1.1 spelling, X / Y) for a
/// map `size` pixels wide / high.
///
/// Absent: `MissingParameterValue`. Not an integer, negative, or outside
/// `0..size`: `InvalidPoint` (WMS 1.3.0 7.4.3.7: "If the value of I or of J is
/// invalid, the server shall issue a service exception (code = InvalidPoint)").
pub fn parse_pixel_coordinate(
    name: &str,
    alias: &str,
    size_name: &str,
    raw: Option<&str>,
    size: u32,
) -> Result<u32, RequestError> {
    let Some(raw) = raw else {
        return Err(RequestError::new(
            "MissingParameterValue",
            format!("{} (or {}) parameter is required", name, alias),
        ));
    };
    let invalid = |why: String| RequestError::new("InvalidPoint", why);
    let value = raw.trim().parse::<u32>().map_err(|_| {
        invalid(format!(
            "{} parameter value '{}' is not a non-negative integer",
            name, raw
        ))
    })?;
    if value >= size {
        return Err(invalid(format!(
            "{} parameter value {} is out of range. Must be between 0 and {} ({}-1).",
            name,
            value,
            size.saturating_sub(1),
            size_name
        )));
    }
    Ok(value)
}

/// STYLES must be empty (all defaults) or name exactly one style per layer
/// (WMS 1.3.0 7.3.3.4: "a one-to-one correspondence between the values in the
/// LAYERS parameter and the values in the STYLES parameter"). `STYLES=,` is a
/// two-entry list of defaults.
pub fn check_styles_count(styles: Option<&str>, layer_count: usize) -> Result<(), RequestError> {
    let Some(styles) = styles.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let count = styles.split(',').count();
    if count != layer_count {
        return Err(RequestError::invalid_parameter(format!(
            "STYLES lists {} styles for {} layers; give one style per layer or leave STYLES empty",
            count, layer_count
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------------
    // WX-039 / WX-040 / WX-041: integer parameters and STYLES
    // ------------------------------------------------------------------

    #[test]
    fn map_dimension_distinguishes_missing_from_malformed() {
        assert_eq!(parse_map_dimension("WIDTH", None, 256), Ok(256));
        assert_eq!(parse_map_dimension("WIDTH", Some("512"), 256), Ok(512));
        assert_eq!(parse_map_dimension("WIDTH", Some(" 512 "), 256), Ok(512));
        for bad in [
            "abc",
            "-5",
            "1e3",
            "0",
            "",
            "+",
            "4294967296",
            "12.0",
            "\u{1F600}",
        ] {
            let e = parse_map_dimension("HEIGHT", Some(bad), 256).expect_err(bad);
            assert_eq!(e.code, "InvalidParameterValue", "{bad:?}");
            assert!(e.message.starts_with("HEIGHT"), "{}", e.message);
        }
    }

    #[test]
    fn pixel_coordinate_errors_use_the_codes_the_standard_names() {
        let p = |raw: Option<&str>, size| parse_pixel_coordinate("I", "X", "WIDTH", raw, size);
        assert_eq!(p(Some("0"), 256), Ok(0));
        assert_eq!(p(Some("255"), 256), Ok(255));
        assert_eq!(p(None, 256).unwrap_err().code, "MissingParameterValue");
        for bad in ["-1", "1e3", "abc", "", "256", "4294967296", "1.5"] {
            assert_eq!(
                p(Some(bad), 256).unwrap_err().code,
                "InvalidPoint",
                "{bad:?}"
            );
        }
        // no arithmetic underflow in the message when the size is degenerate
        assert_eq!(p(Some("0"), 0).unwrap_err().code, "InvalidPoint");
    }

    #[test]
    fn styles_must_match_layers_one_to_one_or_be_empty() {
        assert!(check_styles_count(None, 3).is_ok());
        assert!(check_styles_count(Some(""), 3).is_ok());
        assert!(check_styles_count(Some("default"), 1).is_ok());
        assert!(check_styles_count(Some("a,b"), 2).is_ok());
        assert!(check_styles_count(Some(","), 2).is_ok(), "two defaults");
        for (styles, layers) in [("a", 2), ("a,b,c", 2), (",", 1), ("a,", 1)] {
            let e = check_styles_count(Some(styles), layers).unwrap_err();
            assert_eq!(e.code, "InvalidParameterValue", "{styles:?} / {layers}");
        }
    }

    // ------------------------------------------------------------------
    // WX-032: BBOX axis order shared by GetMap and GetFeatureInfo
    // ------------------------------------------------------------------

    #[test]
    fn bbox_axis_order_depends_on_version_and_crs() {
        // WMS 1.3.0 + EPSG:4326: lat,lon
        assert!(bbox_is_lat_lon(Some("EPSG:4326"), Some("1.3.0")));
        assert!(bbox_is_lat_lon(Some("epsg:4326"), Some("1.3.0")));
        assert!(
            bbox_is_lat_lon(None, Some("1.3.0")),
            "CRS defaults to EPSG:4326"
        );
        // everything else: lon,lat / x,y
        assert!(!bbox_is_lat_lon(Some("CRS:84"), Some("1.3.0")));
        assert!(!bbox_is_lat_lon(Some("crs:84"), Some("1.3.0")));
        assert!(!bbox_is_lat_lon(Some("EPSG:4326"), Some("1.1.1")));
        assert!(!bbox_is_lat_lon(Some("EPSG:4326"), None));
        assert!(!bbox_is_lat_lon(Some("EPSG:3857"), Some("1.3.0")));
    }

    #[test]
    fn map_bbox_is_returned_x_first_for_every_request_form() {
        // the ticket's trigger: lon -100..-90, lat 30..40
        let want = [-100.0, 30.0, -90.0, 40.0];
        assert_eq!(
            parse_map_bbox("-100,30,-90,40", Some("CRS:84"), Some("1.3.0")),
            Ok(want)
        );
        assert_eq!(
            parse_map_bbox("-100,30,-90,40", Some("EPSG:4326"), Some("1.1.1")),
            Ok(want)
        );
        assert_eq!(
            parse_map_bbox("-100,30,-90,40", Some("EPSG:4326"), None),
            Ok(want)
        );
        assert_eq!(
            parse_map_bbox("30,-100,40,-90", Some("EPSG:4326"), Some("1.3.0")),
            Ok(want)
        );
        // metres stay as they are
        assert_eq!(
            parse_map_bbox(
                " -1.0e7, 5.0e6 ,-7.5e6,7.5e6",
                Some("EPSG:3857"),
                Some("1.3.0")
            ),
            Ok([-1.0e7, 5.0e6, -7.5e6, 7.5e6])
        );
    }

    #[test]
    fn map_bbox_requires_four_finite_numbers() {
        for bad in [
            "",
            "1,2,3",
            "1,2,3,4,5",
            "1,2,3,x",
            "1,2,3,",
            "NaN,0,1,1",
            "0,0,inf,1",
            "0,-inf,1,1",
            "0,0,1e999,1",
        ] {
            let e = parse_map_bbox(bad, Some("EPSG:4326"), Some("1.3.0")).expect_err(bad);
            assert_eq!(e.code, "InvalidParameterValue", "{bad:?}");
        }
    }

    // ------------------------------------------------------------------
    // WX-030: layer count limit
    // ------------------------------------------------------------------

    #[test]
    fn layer_count_is_bounded() {
        assert!(check_layer_count("LAYERS", 1, 10).is_ok());
        assert!(check_layer_count("LAYERS", 10, 10).is_ok());
        let e = check_layer_count("LAYERS", 11, 10).unwrap_err();
        assert_eq!(e.code, "InvalidParameterValue");
        assert!(e.message.contains("LAYERS") && e.message.contains("11"));
        // the ticket's trigger: one valid layer repeated ~300 times
        let layers = vec!["gfs_TMP"; 300].join(",");
        let n = layers.split(',').count();
        assert!(check_layer_count("LAYERS", n, DEFAULT_MAX_LAYERS).is_err());
    }

    #[test]
    fn layer_limit_setting_is_parsed_defensively() {
        assert_eq!(layer_limit_from_setting(None), DEFAULT_MAX_LAYERS);
        assert_eq!(layer_limit_from_setting(Some("0")), DEFAULT_MAX_LAYERS);
        assert_eq!(layer_limit_from_setting(Some("x")), DEFAULT_MAX_LAYERS);
        assert_eq!(layer_limit_from_setting(Some("-3")), DEFAULT_MAX_LAYERS);
        assert_eq!(layer_limit_from_setting(Some(" 4 ")), 4);
    }

    // ------------------------------------------------------------------
    // WX-029: BGCOLOR
    // ------------------------------------------------------------------

    #[test]
    fn bgcolor_parses_six_hex_digits_with_optional_prefix() {
        assert_eq!(parse_bgcolor("0xFF8000"), Some([255, 128, 0]));
        assert_eq!(parse_bgcolor("0Xff8000"), Some([255, 128, 0]));
        assert_eq!(parse_bgcolor("000000"), Some([0, 0, 0]));
        assert_eq!(parse_bgcolor("aBcDeF"), Some([0xab, 0xcd, 0xef]));
    }

    #[test]
    fn bgcolor_rejects_everything_else_without_panicking() {
        for bad in [
            "",
            "0x",
            "fff",
            "0xFFFFFFF",
            "gggggg",
            "+f+f+f",  // from_str_radix would have accepted a sign
            "aébcd",   // 6 bytes, char boundary inside: used to panic
            "0xaébcd", // same behind the prefix
            "ééé",     // 6 bytes, all multi-byte
            "\u{1F600}ab",
            "ＦＦＦＦＦＦ",
            "0x0xFFFFFF",
            " FFFFFF",
        ] {
            assert_eq!(parse_bgcolor(bad), None, "{bad:?}");
        }
    }

    // ------------------------------------------------------------------
    // WX-026: version negotiation
    // ------------------------------------------------------------------

    #[test]
    fn every_requested_version_negotiates_to_a_supported_one() {
        for requested in [
            None,
            Some("1.3.0"),
            Some("1.1.1"),
            Some("1.0.0"),
            Some("9.9.9"),
            Some("1.3"),
            Some(""),
            Some("garbage"),
            Some("1.3.0\"><injected/><x a=\""),
            Some("1.3.0.0"),
            Some("-1.3.0"),
            Some("<script>"),
        ] {
            let v = WmsVersion::negotiate(requested);
            assert!(WmsVersion::SUPPORTED.contains(&v), "{requested:?}");
            assert!(["1.1.1", "1.3.0"].contains(&v.as_str()));
        }
    }

    /// WX-036: negotiation between the two implemented versions, per 6.2.4.
    #[test]
    fn negotiation_follows_the_standard_between_111_and_130() {
        use WmsVersion::*;
        for (requested, expected) in [
            (None, V1_3_0),
            (Some("1.3.0"), V1_3_0),
            (Some("1.3"), V1_3_0),
            (Some("1.1.1"), V1_1_1),
            (Some(" 1.1.1 "), V1_1_1),
            // unknown, above the lowest: the highest supported below it
            (Some("1.2.0"), V1_1_1),
            (Some("1.1.2"), V1_1_1),
            (Some("1.3.1"), V1_3_0),
            (Some("1.4.0"), V1_3_0),
            (Some("9.9.9"), V1_3_0),
            // below everything: the lowest supported
            (Some("1.1.0"), V1_1_1),
            (Some("1.0.0"), V1_1_1),
            (Some("0.9"), V1_1_1),
            // not a version number: the highest
            (Some(""), V1_3_0),
            (Some("garbage"), V1_3_0),
            (Some("1.1.1\"><x/>"), V1_3_0),
        ] {
            assert_eq!(WmsVersion::negotiate(requested), expected, "{requested:?}");
        }
        assert!(V1_1_1 < V1_3_0);
    }

    #[test]
    fn version_numbers_are_parsed_strictly() {
        assert_eq!(parse_version_number("1.3.0"), Some((1, 3, 0)));
        assert_eq!(parse_version_number("1.1"), Some((1, 1, 0)));
        assert_eq!(parse_version_number("2"), Some((2, 0, 0)));
        for bad in ["", "a", "1.", "1.3.0.0", "1.3.x", "1,3,0", "1.3.0 extra"] {
            assert_eq!(parse_version_number(bad), None, "{bad:?}");
        }
    }

    // ------------------------------------------------------------------
    // WX-022: WIDTH / HEIGHT limits
    // ------------------------------------------------------------------

    #[test]
    fn map_size_limits_default_to_4096_square() {
        let l = MapSizeLimits::default();
        assert_eq!((l.max_width, l.max_height), (4096, 4096));
        assert_eq!(l.max_pixels, 4096 * 4096);
        assert!(l.check(1, 1).is_ok());
        assert!(l.check(256, 256).is_ok());
        assert!(l.check(4096, 4096).is_ok());
    }

    #[test]
    fn map_size_limits_reject_oversized_maps_with_a_service_exception_code() {
        let l = MapSizeLimits::default();
        for (w, h) in [
            (4097, 1),
            (1, 4097),
            (30000, 30000),
            (u32::MAX, u32::MAX),
            (u32::MAX, 1),
        ] {
            let e = l.check(w, h).expect_err("oversized map must be rejected");
            assert_eq!(e.code, "InvalidParameterValue", "{w}x{h}");
        }
        // the total-pixel cap applies even when each side is within its own limit
        let l = MapSizeLimits::new(8192, 8192, Some(4096 * 4096));
        assert!(l.check(8192, 2048).is_ok());
        assert!(l.check(8192, 2049).is_err());
        assert!(l.check(8192, 8192).is_err());
    }

    #[test]
    fn map_size_limits_settings_are_parsed_defensively() {
        let d = MapSizeLimits::default();
        assert_eq!(MapSizeLimits::from_settings(None, None, None), d);
        assert_eq!(
            MapSizeLimits::from_settings(Some("abc"), Some("0"), Some("-1")),
            d
        );
        let l = MapSizeLimits::from_settings(Some("2048"), Some(" 1024 "), None);
        assert_eq!(
            (l.max_width, l.max_height, l.max_pixels),
            (2048, 1024, 2048 * 1024)
        );
        // a pixel cap above the area of the two limits cannot widen them
        let l = MapSizeLimits::from_settings(Some("100"), Some("100"), Some("999999999999"));
        assert_eq!(l.max_pixels, 10_000);
    }
}
