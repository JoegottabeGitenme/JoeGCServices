//! Verification audit (Dec 2026), area `wms-wmts`.
//!
//! Public-API tests for the wms-api request parsing / exception helpers. No database:
//! everything here uses `pub` functions of the `wms_api` lib and the real `config/` directory.
//! The HTTP handlers themselves need a full `AppState` (Postgres, Redis, MinIO) and are NOT
//! exercised here; findings that live inside them are documented by code citation in
//! `.verification/findings/wms-wmts.md`.
//!
//! Tests named `bug_*` assert what the OGC specs require and are EXPECTED TO FAIL until the
//! finding they name is fixed. Tests named `ok_*` / `char_*` pass: `ok_*` are verified-correct
//! properties, `char_*` pin down current behaviour that a finding refers to.
//!
//! Run: `cargo test -p wms-api -j 3 --test verif_ogc_handlers -- --test-threads=4`

use std::collections::HashMap;

use axum::http::{header, StatusCode};
use axum::response::Response;
use wms_api::handlers::common::{
    is_default_dimension_value, match_advertised_time, parse_iso8601_timestamp,
    wmts_exception_with_locator, OBSERVATION_TIME_TOLERANCE_SECS,
};
use wms_api::handlers::{wms_exception, DimensionParams, WmsParams, WmtsKvpParams};
use wms_api::layer_config::LayerConfigRegistry;
use wms_api::model_config::ModelDimensionRegistry;

fn config_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
}

async fn body_text(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Well-formedness check: balanced elements, parsable attributes and text.
fn xml_error(xml: &str) -> Option<String> {
    use quick_xml::events::Event;
    let mut r = quick_xml::Reader::from_str(xml);
    let mut stack: Vec<Vec<u8>> = Vec::new();
    loop {
        match r.read_event() {
            Ok(Event::Eof) => {
                return if stack.is_empty() {
                    None
                } else {
                    Some("unclosed element at EOF".into())
                }
            }
            Ok(Event::Start(e)) => {
                for a in e.attributes() {
                    if let Err(err) = a {
                        return Some(format!("bad attribute: {err}"));
                    }
                }
                stack.push(e.name().as_ref().to_vec());
            }
            Ok(Event::Empty(e)) => {
                for a in e.attributes() {
                    if let Err(err) = a {
                        return Some(format!("bad attribute: {err}"));
                    }
                }
            }
            Ok(Event::End(e)) => {
                if stack.pop().as_deref() != Some(e.name().as_ref()) {
                    return Some("mismatched end tag".into());
                }
            }
            Ok(Event::Text(t)) => {
                if let Err(err) = t.unescape() {
                    return Some(format!("bad text: {err}"));
                }
            }
            Ok(_) => {}
            Err(err) => return Some(format!("{err}")),
        }
    }
}

fn names_in(xml: &str) -> Vec<String> {
    use quick_xml::events::Event;
    let mut r = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    while let Ok(ev) = r.read_event() {
        match ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                out.push(String::from_utf8_lossy(e.name().as_ref()).to_string())
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Service exceptions
// ---------------------------------------------------------------------------------------

/// WMS 1.3.0 6.11 / Annex E.2 / H.2: structure and MIME type of a 1.3.0 service exception.
#[tokio::test]
async fn ok_wms_130_exception_structure_and_mime() {
    let resp = wms_exception(
        "LayerNotDefined",
        "Layer 'x' is not defined",
        StatusCode::BAD_REQUEST,
    );
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/xml");
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let xml = body_text(resp).await;
    assert_eq!(xml_error(&xml), None, "{xml}");
    assert!(xml
        .contains(r#"<ServiceExceptionReport version="1.3.0" xmlns="http://www.opengis.net/ogc""#));
    assert!(xml.contains(r#"<ServiceException code="LayerNotDefined">"#));
    assert_eq!(
        names_in(&xml),
        ["ServiceExceptionReport", "ServiceException"]
    );
}

/// OWS Common 1.1 8.5 + WMTS 1.0.0 7.x: ows:ExceptionReport with exceptionCode and locator.
#[tokio::test]
async fn ok_wmts_exception_structure() {
    let resp = wmts_exception_with_locator(
        "TileOutOfRange",
        "TILEROW '9' is out of range",
        Some("tilerow"),
        StatusCode::BAD_REQUEST,
    );
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let xml = body_text(resp).await;
    assert_eq!(xml_error(&xml), None, "{xml}");
    assert!(xml.contains(r#"xmlns:ows="http://www.opengis.net/ows/1.1""#));
    assert!(xml.contains(r#"<ows:Exception exceptionCode="TileOutOfRange" locator="tilerow">"#));
    assert_eq!(
        names_in(&xml),
        ["ows:ExceptionReport", "ows:Exception", "ows:ExceptionText"]
    );
}

/// F-OGC-05. Request values are copied into the exception XML without escaping.
///
/// These are the exact messages the handlers build from request input:
/// - wms.rs:698  `Layer '{}' is not defined`        (LAYERS)
/// - wms.rs:138  `CRS '{}' is not supported...`      (CRS)
/// - wms.rs:157  `Format '{}' is not supported...`   (FORMAT)
/// - wms.rs:383  `Unknown request: {}`               (REQUEST)
#[tokio::test]
async fn bug_f_ogc_05_wms_exception_escapes_request_values() {
    // GET /wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS=a_b%3Cc%3E%26d  (percent-decoded by axum)
    let layers = "a_b<c>&d";
    let msg = format!("Layer '{}' is not defined", layers);
    let xml = body_text(wms_exception(
        "LayerNotDefined",
        &msg,
        StatusCode::BAD_REQUEST,
    ))
    .await;
    println!("{xml}");
    assert_eq!(
        xml_error(&xml),
        None,
        "exception for LAYERS={layers:?} is not well-formed XML:\n{xml}"
    );
}

/// Same defect, security angle: the response is `text/xml`, so an element in the XHTML
/// namespace is executed by browsers that open the URL (reflected XSS on the API origin).
#[tokio::test]
async fn bug_f_ogc_05_wms_exception_does_not_reflect_markup() {
    // GET /wms?SERVICE=WMS&REQUEST=<script xmlns="http://www.w3.org/1999/xhtml">alert(1)</script>
    let request = r#"<script xmlns="http://www.w3.org/1999/xhtml">alert(document.domain)</script>"#;
    let msg = format!("Unknown request: {}", request.to_uppercase());
    let xml = body_text(wms_exception(
        "OperationNotSupported",
        &msg,
        StatusCode::BAD_REQUEST,
    ))
    .await;
    assert!(
        !names_in(&xml)
            .iter()
            .any(|n| n.eq_ignore_ascii_case("script")),
        "request value became a live element in a text/xml response:\n{xml}"
    );
    // (The handler upper-cases REQUEST, which happens to break this particular payload in
    // browsers. LAYERS, CRS and FORMAT are reflected verbatim:)
    let msg = format!("Layer '{}' is not defined", format!("x_{request}"));
    let xml = body_text(wms_exception(
        "LayerNotDefined",
        &msg,
        StatusCode::BAD_REQUEST,
    ))
    .await;
    assert!(
        !names_in(&xml).iter().any(|n| n == "script"),
        "LAYERS value became a live <script> element in a text/xml response:\n{xml}"
    );
}

/// Same for WMTS: wmts.rs:144 `SERVICE must be WMTS, got '{}'`, :209 FORMAT, :230 TILEMATRIXSET,
/// :1141 LAYER, :1163 STYLE.
#[tokio::test]
async fn bug_f_ogc_05_wmts_exception_escapes_request_values() {
    let service = "W<M&TS";
    let msg = format!("SERVICE must be WMTS, got '{}'", service);
    let xml = body_text(wmts_exception_with_locator(
        "InvalidParameterValue",
        &msg,
        Some("service"),
        StatusCode::BAD_REQUEST,
    ))
    .await;
    assert_eq!(
        xml_error(&xml),
        None,
        "exception for SERVICE={service:?} is not well-formed XML:\n{xml}"
    );
}

// ---------------------------------------------------------------------------------------
// KVP parsing
// ---------------------------------------------------------------------------------------

fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// WMS 1.3.0 6.8.1: parameter names are case-insensitive; SRS/X/Y are accepted as the 1.1.1
/// spellings of CRS/I/J.
#[test]
fn ok_wms_parameter_names_are_case_insensitive() {
    let p = WmsParams::from_query_map(&q(&[
        ("service", "WMS"),
        ("Request", "GetMap"),
        ("vErSiOn", "1.3.0"),
        ("layers", "gfs_TMP"),
        ("srs", "EPSG:4326"),
        ("bbox", "1,2,3,4"),
        ("width", "10"),
        ("HEIGHT", "20"),
        ("x", "3"),
        ("Y", "4"),
        ("query_layers", "gfs_TMP"),
        ("info_format", "text/xml"),
    ]));
    assert_eq!(p.service.as_deref(), Some("WMS"));
    assert_eq!(p.request.as_deref(), Some("GetMap"));
    assert_eq!(p.version.as_deref(), Some("1.3.0"));
    assert_eq!(p.crs.as_deref(), Some("EPSG:4326"));
    assert_eq!(
        (p.width, p.height, p.i, p.j),
        (Some(10), Some(20), Some(3), Some(4))
    );
    assert_eq!(p.query_layers.as_deref(), Some("gfs_TMP"));
}

/// F-OGC-09. The typed fields drop what they cannot parse (`width`, `i`, ... are `None` for
/// a malformed value exactly as for a missing one). Since WX-040 the handlers no longer use
/// them for that decision: the raw strings are kept (`width_raw`, `i_raw`, ...) and
/// `WmsParams::map_size` / `wms_checks::parse_pixel_coordinate` report malformed values —
/// see `ok_f_ogc_09_malformed_integers_are_errors_not_defaults`.
#[test]
fn char_f_ogc_09_malformed_integers_are_indistinguishable_from_missing() {
    let p = WmsParams::from_query_map(&q(&[
        ("WIDTH", "abc"),
        ("HEIGHT", "-5"),
        ("I", "-1"),
        ("J", "1e3"),
        ("FEATURE_COUNT", "99999999999999999999"),
    ]));
    assert_eq!(
        (p.width, p.height, p.i, p.j, p.feature_count),
        (None, None, None, None, None)
    );
}

/// F-OGC-09 / F-PANIC-06 (WX-040, WX-039). `WIDTH=abc` / `HEIGHT=-5` / `WIDTH=0` are
/// InvalidParameterValue instead of a 256 px map (or a panic for 0); `I=-1` / `J=1e3` are
/// InvalidPoint (WMS 1.3.0 7.4.3.7) instead of "I parameter is required".
#[test]
fn ok_f_ogc_09_malformed_integers_are_errors_not_defaults() {
    use wms_api::wms_checks::parse_pixel_coordinate;

    // absent: the historical default
    let p = WmsParams::from_query_map(&q(&[("LAYERS", "gfs_TMP")]));
    assert_eq!(p.map_size(), Ok((256, 256)));
    let p = WmsParams::from_query_map(&q(&[("WIDTH", "800"), ("HEIGHT", "600")]));
    assert_eq!(p.map_size(), Ok((800, 600)));

    for (w, h) in [
        ("abc", "256"),
        ("256", "-5"),
        ("0", "256"),
        ("256", "0"),
        ("", "256"),
        ("1e3", "256"),
        ("99999999999", "256"),
    ] {
        let p = WmsParams::from_query_map(&q(&[("WIDTH", w), ("HEIGHT", h)]));
        let e = p.map_size().expect_err("malformed size must be rejected");
        assert_eq!(e.code, "InvalidParameterValue", "WIDTH={w} HEIGHT={h}");
    }

    let p = WmsParams::from_query_map(&q(&[("I", "-1"), ("Y", "1e3")]));
    assert_eq!(
        (p.i_raw.as_deref(), p.j_raw.as_deref()),
        (Some("-1"), Some("1e3"))
    );
    let i = parse_pixel_coordinate("I", "X", "WIDTH", p.i_raw.as_deref(), 256).unwrap_err();
    let j = parse_pixel_coordinate("J", "Y", "HEIGHT", p.j_raw.as_deref(), 256).unwrap_err();
    assert_eq!((i.code, j.code), ("InvalidPoint", "InvalidPoint"));
    let missing = parse_pixel_coordinate("I", "X", "WIDTH", None, 256).unwrap_err();
    assert_eq!(missing.code, "MissingParameterValue");
}

/// F-OGC-22 (WX-041). A parameter repeated under different spellings no longer resolves by
/// HashMap iteration order: in URL order the first occurrence wins; from a map, the
/// spelling that sorts first (upper case) wins. Either way it is the same on every request.
#[test]
fn ok_f_ogc_22_duplicate_parameters_resolve_deterministically() {
    for _ in 0..50 {
        let p = WmsParams::from_query_pairs([("layers", "a"), ("LAYERS", "b"), ("Layers", "c")]);
        assert_eq!(p.layers.as_deref(), Some("a"));
        let p = WmsParams::from_query_pairs([("LAYERS", "b"), ("layers", "a")]);
        assert_eq!(p.layers.as_deref(), Some("b"));
        let p = WmsParams::from_query_map(&q(&[("layers", "a"), ("LAYERS", "b"), ("Layers", "c")]));
        assert_eq!(p.layers.as_deref(), Some("b"));
    }
}

/// F-OGC-08. The WMS dimension parameters defined by the standard for the dimensions this
/// server advertises (`<Dimension name="RUN">`, `<Dimension name="FORECAST">`) are
/// `DIM_RUN` / `DIM_FORECAST` (WMS 1.3.0 C.3.3: "constructed by concatenating the prefix
/// dim_ with the sample dimension Name"). Only the bare names are read.
#[test]
fn bug_f_ogc_08_dim_prefixed_dimension_parameters_are_read() {
    let p = WmsParams::from_query_map(&q(&[
        ("LAYERS", "gfs_TMP"),
        ("DIM_RUN", "2026-12-01T00:00:00Z"),
        ("DIM_FORECAST", "6"),
    ]));
    assert_eq!(
        (p.run.as_deref(), p.forecast.as_deref()),
        (Some("2026-12-01T00:00:00Z"), Some("6")),
        "DIM_RUN / DIM_FORECAST are ignored; a standards-following client gets the default run and hour"
    );
}

/// OWS Common 1.1 11.5.2: WMTS KVP names are case-insensitive.
#[test]
fn ok_wmts_parameter_names_are_case_insensitive() {
    let p = WmtsKvpParams::from_query_string(
        "service=WMTS&Request=GetTile&version=1.0.0&layer=gfs_TMP&STYLE=default&format=image/png&TileMatrixSet=WebMercatorQuad&tilematrix=3&TILEROW=2&tilecol=1",
    );
    assert_eq!(p.service.as_deref(), Some("WMTS"));
    assert_eq!(p.layer.as_deref(), Some("gfs_TMP"));
    assert_eq!(p.tile_matrix_set.as_deref(), Some("WebMercatorQuad"));
    assert_eq!(
        (p.tile_matrix.as_deref(), p.tile_row, p.tile_col),
        (Some("3"), Some(2), Some(1))
    );
}

/// The percent-escapes the hand-written decoder knows are decoded.
#[test]
fn ok_wmts_kvp_decodes_the_escapes_it_knows() {
    let p = WmtsKvpParams::from_query_string(
        "SERVICE=WMTS&FORMAT=image%2Fpng&TIME=2026-12-01T00%3A00%3A00Z&ELEVATION=500%20mb&LAYERS=a%2Cb",
    );
    assert_eq!(p.format.as_deref(), Some("image/png"));
    assert_eq!(p.time.as_deref(), Some("2026-12-01T00:00:00Z"));
    assert_eq!(p.elevation.as_deref(), Some("500 mb"));
    assert_eq!(p.layers.as_deref(), Some("a,b"));
}

/// F-OGC-06. WMTS KVP values are not URL-decoded (RFC 3986 2.1: hex digits of an escape are
/// case-insensitive; any octet may be escaped). `wmts_kvp_handler` takes the raw query and
/// replaces six literal strings (wmts.rs:79-87).
#[test]
fn bug_f_ogc_06_wmts_kvp_values_are_percent_decoded() {
    let mut failures = Vec::new();
    let mut check = |query: &str, what: &str, got: Option<String>, want: &str| {
        if got.as_deref() != Some(want) {
            failures.push(format!("{what}: `{query}` -> {got:?}, expected {want:?}"));
        }
    };

    let query = "SERVICE=WMTS&REQUEST=GetTile&FORMAT=image%2fpng";
    check(
        query,
        "lower-case hex",
        WmtsKvpParams::from_query_string(query).format,
        "image/png",
    );

    let query = "SERVICE=WMTS&TIME=2026-12-01T00%3a00%3a00Z";
    check(
        query,
        "lower-case hex in TIME",
        WmtsKvpParams::from_query_string(query).time,
        "2026-12-01T00:00:00Z",
    );

    let query = "SERVICE=WMTS&LAYER=gfs%5FTMP";
    check(
        query,
        "escaped underscore",
        WmtsKvpParams::from_query_string(query).layer,
        "gfs_TMP",
    );

    let query = "SERVICE=WMTS&LAYER=nbm%2Dconus_TMP";
    check(
        query,
        "escaped hyphen",
        WmtsKvpParams::from_query_string(query).layer,
        "nbm-conus_TMP",
    );

    let query = "SERVICE=WMTS&ELEVATION=2%20m%20above%20ground%20%28AGL%29";
    check(
        query,
        "escaped parentheses",
        WmtsKvpParams::from_query_string(query).elevation,
        "2 m above ground (AGL)",
    );

    let query = "SERVICE=WMTS&TIME=2026-12-01T00%3A00%3A00%2B00%3A00";
    check(
        query,
        "escaped plus",
        WmtsKvpParams::from_query_string(query).time,
        "2026-12-01T00:00:00+00:00",
    );

    let query = "SERVICE=WMTS&%4CAYER=gfs_TMP";
    check(
        query,
        "escaped parameter name",
        WmtsKvpParams::from_query_string(query).layer,
        "gfs_TMP",
    );

    assert!(
        failures.is_empty(),
        "{} of 7 valid encodings are not decoded:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// F-OGC-09. Malformed TILEROW/TILECOL become "missing" (wmts.rs:104-105), so the handler
/// answers MissingParameterValue instead of InvalidParameterValue / TileOutOfRange.
#[test]
fn char_f_ogc_09_wmts_malformed_tile_indices_are_indistinguishable_from_missing() {
    let p = WmtsKvpParams::from_query_string("SERVICE=WMTS&TILEROW=-1&TILECOL=4294967296");
    assert_eq!((p.tile_row, p.tile_col), (None, None));
    let p = WmtsKvpParams::from_query_string("SERVICE=WMTS&TILEROW=1.0&TILECOL=NaN");
    assert_eq!((p.tile_row, p.tile_col), (None, None));
}

/// Robustness: none of these panic.
#[test]
fn ok_kvp_parsers_do_not_panic_on_hostile_input() {
    let long = "A".repeat(200_000);
    let many = (0..20_000)
        .map(|i| format!("k{i}=v"))
        .collect::<Vec<_>>()
        .join("&");
    for query in [
        "",
        "&&&",
        "=",
        "==&=&",
        "SERVICE",
        "SERVICE=",
        "%",
        "%%%",
        "SERVICE=%E0%A4%A",
        "TILEROW=\u{1F600}&tilecol=\u{0}",
        long.as_str(),
        many.as_str(),
        "TILEROW=99999999999999999999999999&TILECOL=-0",
    ] {
        let _ = WmtsKvpParams::from_query_string(query);
    }
    let _ = WmsParams::from_query_map(&q(&[
        ("WIDTH", ""),
        ("HEIGHT", "\u{1F600}"),
        ("BBOX", "NaN,inf,-inf,1e308"),
        ("I", "+"),
        ("", ""),
    ]));
}

// ---------------------------------------------------------------------------------------
// Dimensions
// ---------------------------------------------------------------------------------------

fn dims(time: Option<&str>, run: Option<&str>, forecast: Option<&str>) -> DimensionParams {
    DimensionParams {
        time: time.map(str::to_string),
        run: run.map(str::to_string),
        forecast: forecast.map(str::to_string),
        elevation: None,
    }
}

fn registry() -> ModelDimensionRegistry {
    let r = ModelDimensionRegistry::load_from_directory(config_dir());
    assert!(
        r.is_observation("mrms"),
        "config/models/mrms.yaml not loaded"
    );
    assert!(!r.is_observation("gfs"), "gfs must be a forecast model");
    r
}

#[test]
fn ok_dimension_values_that_are_parsed() {
    let r = registry();
    let t = chrono::DateTime::parse_from_rfc3339("2026-12-01T06:30:00Z").unwrap();
    // observation layer: TIME as ISO 8601 instant, with or without fraction / offset
    for s in [
        "2026-12-01T06:30:00Z",
        "2026-12-01T06:30:00.000Z",
        "2026-12-01T07:30:00+01:00",
    ] {
        let (fh, obs, run) = dims(Some(s), None, None).parse_for_layer("mrms", &r);
        assert_eq!(
            (fh, obs, run),
            (None, Some(t.with_timezone(&chrono::Utc)), None),
            "{s}"
        );
    }
    // forecast layer: RUN + FORECAST
    let (fh, obs, run) =
        dims(None, Some("2026-12-01T06:30:00Z"), Some("6")).parse_for_layer("gfs", &r);
    assert_eq!(
        (fh, obs, run),
        (Some(6), None, Some(t.with_timezone(&chrono::Utc)))
    );
    // "default" (WMTS) and "latest" select the default
    assert!(is_default_dimension_value("DEFAULT"));
    let (fh, _, run) = dims(None, Some("latest"), Some("default")).parse_for_layer("gfs", &r);
    assert_eq!((fh, run), (None, None));
}

/// F-OGC-07. A dimension value `parse_for_layer` cannot interpret is treated exactly like an
/// absent one. This characterises the lenient PARSER, which WMTS still relies on; since
/// WX-031 the WMS GetMap / GetFeatureInfo handlers call `validate_for_layer` first and answer
/// `InvalidDimensionValue` (see `ok_f_ogc_07_uninterpretable_dimension_values_are_invalid_dimension_value`).
#[test]
fn char_f_ogc_07_uninterpretable_dimension_values_silently_select_the_default() {
    let r = registry();
    let absent_obs = dims(None, None, None).parse_for_layer("mrms", &r);
    for time in [
        "garbage",
        "2026-12-01",                                // Annex D reduced precision
        "2026-12-01T06:30Z",                         // Annex D reduced precision
        "2026-12-01T00:00:00Z/2026-12-01T06:00:00Z", // Annex C interval
        "2026-12-01T00:00:00Z,2026-12-01T06:00:00Z", // Annex C list
        "2026-13-45T99:99:99Z",                      // not a date
        "current",                                   // legal keyword, means newest: fine
    ] {
        assert_eq!(
            dims(Some(time), None, None).parse_for_layer("mrms", &r),
            absent_obs,
            "TIME={time}"
        );
        assert!(parse_iso8601_timestamp(time).is_none());
    }

    let absent_fc = dims(None, None, None).parse_for_layer("gfs", &r);
    for (run, forecast) in [
        (Some("yesterday"), None),
        (None, Some("six")),
        (None, Some("-3")),
        (None, Some("6.5")),
        (None, Some("PT6H")),
        (Some("2026-12-01"), Some("99999999999")),
    ] {
        assert_eq!(
            dims(None, run, forecast).parse_for_layer("gfs", &r),
            absent_fc,
            "RUN={run:?} FORECAST={forecast:?}"
        );
    }
}

/// F-OGC-07/F-OGC-04. On a forecast layer the standard TIME parameter is not read at all.
#[test]
fn char_f_ogc_07_time_is_ignored_on_forecast_layers() {
    let r = registry();
    assert_eq!(
        dims(Some("2026-12-01T06:00:00Z"), None, None).parse_for_layer("gfs", &r),
        (None, None, None)
    );
    // ... while GetFeatureInfo used to read ONLY `TIME` (as an integer forecast hour or an ISO
    // instant) and never RUN / FORECAST. Fixed by WX-024, see the next test.
}

/// F-OGC-04 (WX-024). GetFeatureInfo resolves the dimension parameters exactly as GetMap
/// does (WMS 1.3.0 7.4.3.2), so the same parameter set names the same dataset in both.
#[test]
fn ok_f_ogc_04_getfeatureinfo_reads_dimensions_like_getmap() {
    let r = registry();
    let t = "2026-12-01T06:30:00Z";
    let cases = [
        dims(None, None, Some("48")),
        dims(None, Some("2026-12-01T00:00:00Z"), Some("6")),
        dims(None, Some("latest"), None),
        dims(Some(t), None, None),
        dims(Some(t), None, Some("12")),
        dims(None, None, None),
    ];
    for d in &cases {
        for model in ["gfs", "hrrr", "mrms"] {
            assert_eq!(
                d.parse_for_feature_info(model, &r),
                d.parse_for_layer(model, &r),
                "{model} {d:?}: GetFeatureInfo and GetMap disagree"
            );
        }
    }
    // The ticket's trigger: FORECAST=48 must query f048, not the default hour.
    assert_eq!(
        dims(None, None, Some("48"))
            .parse_for_feature_info("gfs", &r)
            .0,
        Some(48)
    );
    // Observation layer: TIME is the instant, as in GetMap.
    let want = chrono::DateTime::parse_from_rfc3339(t)
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(
        dims(Some(t), None, None).parse_for_feature_info("mrms", &r),
        (None, Some(want), None)
    );
}

/// Backwards compatibility kept by WX-024: GetFeatureInfo used to take the forecast hour
/// as `TIME=<integer>` and the bundled web client (web/app.js) still sends that. It is
/// honoured on forecast layers when FORECAST is absent; FORECAST wins when both are given;
/// it never applies to observation layers.
#[test]
fn ok_f_ogc_04_getfeatureinfo_legacy_integer_time_is_a_forecast_hour() {
    let r = registry();
    assert_eq!(
        dims(Some("6"), None, None).parse_for_feature_info("gfs", &r),
        (Some(6), None, None)
    );
    assert_eq!(
        dims(Some("6"), None, Some("48"))
            .parse_for_feature_info("gfs", &r)
            .0,
        Some(48)
    );
    assert_eq!(
        dims(Some("6"), None, Some(""))
            .parse_for_feature_info("gfs", &r)
            .0,
        Some(6)
    );
    for not_an_hour in ["", "-6", "+6", "6.0", "six", "2026-12-01T06:30:00Z"] {
        assert_eq!(
            dims(Some(not_an_hour), None, None)
                .parse_for_feature_info("gfs", &r)
                .0,
            None,
            "TIME={not_an_hour:?}"
        );
    }
    assert_eq!(
        dims(Some("6"), None, None).parse_for_feature_info("mrms", &r),
        (None, None, None)
    );
}

/// The FORECAST default advertised in WMS capabilities is the string "N hours"
/// (a CITE workaround). Before WX-031 it was not a parsable value and only "worked" because
/// unparsable meant "default"; it is now read as N hours, so a client echoing the advertised
/// default (or any "N hours") gets exactly that hour.
#[test]
fn ok_f_ogc_07_advertised_forecast_default_is_a_parsable_value() {
    let r = registry();
    for (value, want) in [("0 hours", 0), ("6 hours", 6), ("1 hour", 1), ("12", 12)] {
        let d = dims(None, None, Some(value));
        assert_eq!(d.validate_for_layer("gfs", &r), Ok(()), "{value}");
        assert_eq!(d.parse_for_layer("gfs", &r).0, Some(want), "{value}");
    }
}

/// F-OGC-07 (WX-031). The WMS handlers now call `validate_for_layer` before
/// `parse_for_layer`: a dimension value the server cannot interpret is
/// `InvalidDimensionValue` (WMS 1.3.0 C.4.3 / Table E.1), not the default data.
#[test]
fn ok_f_ogc_07_uninterpretable_dimension_values_are_invalid_dimension_value() {
    let r = registry();
    for time in [
        "garbage",
        "2026-12-01",        // Annex D reduced precision: unsupported
        "2026-12-01T06:30Z", // Annex D reduced precision: unsupported
        "2026-12-01T00:00:00Z/2026-12-01T06:00:00Z", // Annex C interval: unsupported
        "2026-12-01T00:00:00Z,2026-12-01T06:00:00Z", // Annex C list: unsupported
        "2026-13-45T99:99:99Z", // not a date
        "6",                 // a forecast hour is not an observation time
    ] {
        let e = dims(Some(time), None, None)
            .validate_for_layer("mrms", &r)
            .expect_err(time);
        assert_eq!(e.code, "InvalidDimensionValue", "TIME={time}");
        assert!(e.message.contains("TIME"), "{}", e.message);
    }
    for (run, forecast, which) in [
        (Some("yesterday"), None, "RUN"),
        (None, Some("six"), "FORECAST"),
        (None, Some("-3"), "FORECAST"),
        (None, Some("6.5"), "FORECAST"),
        (None, Some("PT6H"), "FORECAST"),
        (None, Some("99999999999"), "FORECAST"),
        (Some("2026-12-01"), Some("6"), "RUN"),
    ] {
        let e = dims(None, run, forecast)
            .validate_for_layer("gfs", &r)
            .expect_err("must be rejected");
        assert_eq!(
            e.code, "InvalidDimensionValue",
            "RUN={run:?} FORECAST={forecast:?}"
        );
        assert!(e.message.contains(which), "{}", e.message);
    }
}

/// WX-031: everything clients legitimately send keeps working.
#[test]
fn ok_f_ogc_07_legitimate_dimension_forms_are_accepted() {
    let r = registry();
    // observation layer
    for time in [
        None,
        Some(""), // web/app.js sends TIME= when it has no time yet
        Some("default"),
        Some("current"),
        Some("latest"),
        Some("2026-12-01T06:30:00Z"),
        Some("2026-12-01T06:30:00.000Z"),
        Some("2026-12-01T07:30:00+01:00"),
    ] {
        assert_eq!(
            dims(time, None, None).validate_for_layer("mrms", &r),
            Ok(()),
            "TIME={time:?}"
        );
    }
    // forecast layer
    for (run, forecast) in [
        (None, None),
        (Some(""), Some("")),
        (Some("latest"), Some("0")),
        (Some("default"), Some("default")),
        (Some("2026-12-01T06:00:00Z"), Some("48")),
        (None, Some("0 hours")),
    ] {
        assert_eq!(
            dims(None, run, forecast).validate_for_layer("gfs", &r),
            Ok(()),
            "RUN={run:?} FORECAST={forecast:?}"
        );
    }
    // C.3.5: a dimension the layer does not have is ignored, so one request can mix
    // observation and forecast layers (and GetFeatureInfo's legacy TIME=<hour> still works).
    assert_eq!(
        dims(Some("6"), None, None).validate_for_layer("gfs", &r),
        Ok(())
    );
    assert_eq!(
        dims(Some("2026-12-01T06:30:00Z"), Some("nonsense"), Some("x"))
            .validate_for_layer("mrms", &r),
        Ok(())
    );
}

/// WX-031: an explicit observation TIME is matched against the advertised times with a
/// 2-minute tolerance (as WMTS GetTile does) instead of "nearest, however far".
#[test]
fn ok_f_ogc_07_observation_time_must_be_near_an_advertised_time() {
    let advertised: Vec<String> = [
        "2026-12-01T06:32:00Z",
        "2026-12-01T06:30:00Z",
        "2026-12-01T06:28:00Z",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let t = |s: &str| parse_iso8601_timestamp(s).unwrap();
    let tol = OBSERVATION_TIME_TOLERANCE_SECS;
    // exact
    assert_eq!(
        match_advertised_time(t("2026-12-01T06:30:00Z"), &advertised, tol),
        Some(t("2026-12-01T06:30:00Z"))
    );
    // advertised times are truncated to the minute; seconds snap to the nearest one
    assert_eq!(
        match_advertised_time(t("2026-12-01T06:30:42Z"), &advertised, tol),
        Some(t("2026-12-01T06:30:00Z"))
    );
    assert_eq!(
        match_advertised_time(t("2026-12-01T06:33:59Z"), &advertised, tol),
        Some(t("2026-12-01T06:32:00Z"))
    );
    // too far: before the oldest, after the newest, the ticket's 2020 / 2030 examples
    for far in [
        "2026-12-01T06:34:01Z",
        "2026-12-01T06:25:59Z",
        "2020-01-01T00:00:00Z",
        "2030-01-01T00:00:00Z",
    ] {
        assert_eq!(
            match_advertised_time(t(far), &advertised, tol),
            None,
            "{far}"
        );
    }
    assert_eq!(
        match_advertised_time(t("2026-12-01T06:30:00Z"), &[], tol),
        None
    );
}

// ---------------------------------------------------------------------------------------
// Layer lookup used by GetTile
// ---------------------------------------------------------------------------------------

/// F-OGC-10. `wmts_get_tile` exempts any `*_WIND_BARBS` layer name from the "layer is
/// configured" check (wmts.rs:1138) and then calls `get_style_file_for_parameter(model,
/// "WIND_BARBS")` (wmts.rs:1182-1186), which panics for a model that has no such layer.
/// `GET /tiles/mrms_WIND_BARBS/default/0/0/0.png` (or any `x_WIND_BARBS`) therefore aborts the
/// connection instead of returning InvalidParameterValue (WMTS 1.0.0 Table 23/24).
#[test]
fn bug_f_ogc_10_wind_barbs_on_a_model_without_them_is_an_error_not_a_panic() {
    let layers = LayerConfigRegistry::load_from_directory(config_dir());
    assert!(layers.has_model("mrms"), "premise: mrms is configured");
    for model in ["mrms", "nosuchmodel"] {
        assert!(
            !layers.has_layer(model, "WIND_BARBS"),
            "premise: {model} has no wind barbs"
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            layers.get_style_file_for_parameter(model, "WIND_BARBS")
        }));
        assert!(
            result.is_ok(),
            "the call wmts_get_tile makes for layer `{model}_WIND_BARBS` panics"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Static consistency checks on the handler source (the builders are private and the
// handlers need a database, so these pin the two halves of each inconsistency together).
// ---------------------------------------------------------------------------------------

const WMTS_SRC: &str = include_str!("../src/handlers/wmts.rs");
const WMS_SRC: &str = include_str!("../src/handlers/wms.rs");

/// F-OGC-01. The ResourceURL template advertised in WMTS GetCapabilities is
/// `.../{TileMatrix}/{TileRow}/{TileCol}.png` (WMTS 1.0.0 10.2.1), but `wmts_rest_handler`
/// reads the 5th path segment as the column (`x`) and the 6th as the row (`y`).
#[test]
fn bug_f_ogc_01_rest_handler_segment_order_matches_the_advertised_template() {
    let advertises_row_then_col = WMTS_SRC.contains("{{TileMatrix}}/{{TileRow}}/{{TileCol}}.png");
    let handler_reads_col_then_row = WMTS_SRC.contains("let x: u32 = parts[4].parse()")
        && WMTS_SRC.contains("let last = parts[5];")
        && WMTS_SRC.contains("let y: u32 = y_str.parse()");
    assert!(
        advertises_row_then_col,
        "premise: template changed, re-check this test"
    );
    assert!(
        !handler_reads_col_then_row,
        "capabilities advertise {{TileMatrix}}/{{TileRow}}/{{TileCol}} but wmts_rest_handler parses \
         {{TileMatrix}}/{{x=col}}/{{y=row}}: a client that follows the template gets row and column swapped"
    );
}

/// F-OGC-11. Capabilities documents hard-code `http://localhost:8080` as the service URL.
///
/// WMS half (WX-027, fixed): the document is built with a placeholder that the handler
/// fills from `public_url::public_base_url` (PUBLIC_BASE_URL, else Forwarded /
/// X-Forwarded-* / Host, else localhost). Behaviour is covered by
/// `public_url::tests::*` and `handlers::wms::tests::capabilities_endpoints_use_the_public_base_url_not_localhost`.
#[test]
fn bug_f_ogc_11_wms_capabilities_do_not_hard_code_localhost() {
    let wms = WMS_SRC
        .matches(r#"xlink:href="http://localhost:8080/wms"#)
        .count();
    assert_eq!(
        wms, 0,
        "OnlineResource points at localhost:8080 in {wms} WMS places"
    );
    assert!(
        WMS_SRC.contains("public_base_url(&headers)"),
        "the WMS handler must derive the service URL from config / the request"
    );
}

/// F-OGC-11, WMTS half. Split from the WMS test by WX-027: `handlers/wmts.rs` belongs to
/// another fix cluster and is converted to `public_url` in wave 2, so this half is
/// EXPECTED TO FAIL until then.
#[test]
fn bug_f_ogc_11_wmts_capabilities_do_not_hard_code_localhost() {
    let wmts = WMTS_SRC
        .matches(r#"template="http://localhost:8080/wmts/rest/"#)
        .count()
        + WMTS_SRC
            .matches(r#"xlink:href="http://localhost:8080/wmts?"#)
            .count();
    assert_eq!(
        wmts, 0,
        "ows:Get / ResourceURL point at localhost:8080 in {wmts} WMTS places"
    );
}
