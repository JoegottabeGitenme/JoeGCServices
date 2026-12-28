//! Verification audit (Dec 2026), area `wms-wmts`.
//!
//! Public-API tests for `wms-protocol`. Tests named `bug_*` assert the behaviour the OGC
//! specs require and are EXPECTED TO FAIL until the finding they name is fixed (see
//! `.verification/findings/wms-wmts.md`). Tests named `ok_*` document properties that were
//! checked and hold.
//!
//! Run: `cargo test -p wms-protocol -j 3 --test verif_ogc_protocol -- --test-threads=4`

use wms_protocol::{
    mercator_to_wgs84, pixel_to_geographic, pixel_to_lonlat, FeatureInfo, FeatureInfoResponse,
    InfoFormat, Location,
};

const R: f64 = 6378137.0;
const HALF_WORLD: f64 = std::f64::consts::PI * R; // 20037508.342789244

/// Exact inverse spherical Mercator (EPSG:3857 -> EPSG:4326), the pyproj reference formula.
fn inv_merc(x: f64, y: f64) -> (f64, f64) {
    (
        (x / R).to_degrees(),
        (2.0 * (y / R).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees(),
    )
}

/// What `rendering::sampling::query_point_value` does for `CRS=EPSG:3857`: it calls
/// `wms_protocol::pixel_to_lonlat(.., web_mercator = true)`.
///
/// (Before WX-023 this helper re-implemented the handler's old logic -- project the two
/// bbox corners to degrees, then interpolate the pixel LINEARLY IN DEGREES -- because that
/// logic lived inline in wms-api. It now calls the shared function the handler uses.)
fn gfi_point_as_implemented(i: u32, j: u32, w: u32, h: u32, bbox_3857: [f64; 4]) -> (f64, f64) {
    pixel_to_lonlat(i, j, w, h, bbox_3857, true)
}

/// Where that pixel really is: interpolate in the map CRS (metres), then unproject.
/// This is what GetMap draws at that pixel (WMS 1.3.0 7.4.3.7: I,J address a pixel of the
/// map that GetMap with the same parameters would return).
fn gfi_point_true(i: u32, j: u32, w: u32, h: u32, bbox_3857: [f64; 4]) -> (f64, f64) {
    let [min_x, min_y, max_x, max_y] = bbox_3857;
    let x = min_x + (i as f64 + 0.5) / w as f64 * (max_x - min_x);
    let y = max_y - (j as f64 + 0.5) / h as f64 * (max_y - min_y);
    inv_merc(x, y)
}

/// F-OGC-03. GetFeatureInfo in EPSG:3857 samples the wrong latitude.
#[test]
fn bug_f_ogc_03_getfeatureinfo_epsg3857_latitude_is_interpolated_in_degrees() {
    // (description, bbox, w, h, i, j)
    let cases: [(&str, [f64; 4], u32, u32, u32, u32); 4] = [
        (
            "whole world (z0 tile)",
            [-HALF_WORLD, -HALF_WORLD, HALF_WORLD, HALF_WORLD],
            256,
            256,
            128,
            64,
        ),
        (
            "CONUS map 1024x512",
            [-14000000.0, 2800000.0, -7000000.0, 6300000.0],
            1024,
            512,
            512,
            100,
        ),
        (
            "z4 tile over the northern US",
            [
                -10018754.171394622,
                5009377.085697312,
                -7514065.628545966,
                7514065.628545966,
            ],
            256,
            256,
            128,
            64,
        ),
        (
            "z10 tile (small bbox)",
            [-10996331.33, 4852834.05, -10957195.58, 4891969.81],
            256,
            256,
            128,
            64,
        ),
    ];

    let mut worst = 0.0f64;
    let mut report = String::new();
    for (name, bbox, w, h, i, j) in cases {
        let (lon_impl, lat_impl) = gfi_point_as_implemented(i, j, w, h, bbox);
        let (lon_true, lat_true) = gfi_point_true(i, j, w, h, bbox);
        let dlat = (lat_impl - lat_true).abs();
        let dlon = (lon_impl - lon_true).abs();
        let km = dlat * 111.2;
        report.push_str(&format!(
            "\n  {name}: implemented lat {lat_impl:.4}, true lat {lat_true:.4}, error {dlat:.4} deg (~{km:.1} km), lon error {dlon:.6}"
        ));
        worst = worst.max(dlat);
    }
    println!("{report}");
    // Half a pixel of a z4 tile is ~0.04 deg; anything above 0.01 deg is a different grid cell
    // for HRRR (3 km) and MRMS (1 km).
    assert!(
        worst < 0.01,
        "GetFeatureInfo pixel->lat mapping for EPSG:3857 is off by up to {worst:.3} deg:{report}"
    );
}

/// The longitude half of the same mapping, and the EPSG:4326 mapping, are exact.
#[test]
fn ok_pixel_mapping_is_exact_for_longitude_and_for_geographic_bboxes() {
    let bbox = [-HALF_WORLD, -HALF_WORLD, HALF_WORLD, HALF_WORLD];
    for i in [0u32, 17, 128, 255] {
        let (lon_impl, _) = gfi_point_as_implemented(i, 10, 256, 256, bbox);
        let (lon_true, _) = gfi_point_true(i, 10, 256, 256, bbox);
        assert!(
            (lon_impl - lon_true).abs() < 1e-6,
            "lon {lon_impl} vs {lon_true}"
        );
    }
    // EPSG:4326: pixel centres, row 0 at the top (WMS 1.3.0 7.4.3.7).
    let (lon, lat) = pixel_to_geographic(0, 0, 360, 180, [-180.0, -90.0, 180.0, 90.0]);
    assert!((lon - -179.5).abs() < 1e-12 && (lat - 89.5).abs() < 1e-12);
    let (lon, lat) = pixel_to_geographic(359, 179, 360, 180, [-180.0, -90.0, 180.0, 90.0]);
    assert!((lon - 179.5).abs() < 1e-12 && (lat - -89.5).abs() < 1e-12);
}

/// `mercator_to_wgs84` uses 20037508.34 instead of pi*R; the error is negligible.
#[test]
fn ok_mercator_to_wgs84_agrees_with_reference_to_a_millionth_of_a_degree() {
    for (x, y) in [
        (0.0, 0.0),
        (-8238310.0, 4970072.0),
        (HALF_WORLD, HALF_WORLD),
        (-13358338.9, 3503549.8),
        (1113194.9, -7361866.1),
    ] {
        let (lon, lat) = mercator_to_wgs84(x, y);
        let (rlon, rlat) = inv_merc(x, y);
        assert!((lon - rlon).abs() < 1e-6, "lon {lon} vs {rlon}");
        assert!((lat - rlat).abs() < 1e-6, "lat {lat} vs {rlat}");
    }
}

fn feature(layer: &str, unit: &str, level: Option<&str>, value: f64) -> FeatureInfo {
    FeatureInfo {
        layer_name: layer.to_string(),
        parameter: "Temperature".to_string(),
        value,
        unit: unit.to_string(),
        raw_value: value,
        raw_unit: "K".to_string(),
        location: Location {
            longitude: -95.0,
            latitude: 40.0,
        },
        forecast_hour: Some(3),
        reference_time: Some("2026-12-01T00:00:00Z".to_string()),
        level: level.map(str::to_string),
    }
}

fn is_well_formed(xml: &str) -> bool {
    let mut r = quick_xml::Reader::from_str(xml);
    let mut depth = 0i32;
    loop {
        match r.read_event() {
            Ok(quick_xml::events::Event::Eof) => return depth == 0,
            Ok(quick_xml::events::Event::Start(_)) => depth += 1,
            Ok(quick_xml::events::Event::End(_)) => depth -= 1,
            Ok(quick_xml::events::Event::Text(t)) => {
                if t.unescape().is_err() {
                    return false;
                }
            }
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// F-OGC-17 (hardening). The text/xml and text/html GetFeatureInfo bodies are built with
/// `format!` and no escaping. Today the strings come from config / catalog, so this is latent.
#[test]
fn bug_f_ogc_17_feature_info_xml_and_html_do_not_escape_markup() {
    let resp = FeatureInfoResponse::new(vec![feature("gfs_TMP", "m&s", Some("<500 mb"), 1.0)]);
    let xml = resp.to_xml();
    let html = resp.to_html();
    assert!(
        is_well_formed(&xml),
        "INFO_FORMAT=text/xml body is not well-formed XML:\n{xml}"
    );
    assert!(
        !html.contains("<500 mb"),
        "INFO_FORMAT=text/html body contains unescaped markup:\n{html}"
    );
}

/// A no-data point is reported as NaN; JSON must stay valid JSON (serde_json writes null).
#[test]
fn ok_feature_info_json_stays_valid_for_nan() {
    let resp = FeatureInfoResponse::new(vec![feature("mrms_REFL", "N/A", None, f64::NAN)]);
    let json = resp.to_json().expect("NaN must not fail serialization");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(v["features"][0]["value"].is_null());
}

/// INFO_FORMAT matching is case-insensitive on the MIME type and rejects unknown types.
#[test]
fn ok_info_format_parsing() {
    assert_eq!(InfoFormat::from_mime("TEXT/XML"), Some(InfoFormat::Xml));
    assert_eq!(
        InfoFormat::from_mime("application/json"),
        Some(InfoFormat::Json)
    );
    assert_eq!(InfoFormat::from_mime("application/vnd.ogc.gml"), None);
    assert_eq!(InfoFormat::from_mime(""), None);
    // A MIME type with parameters is not recognised (hardening only).
    assert_eq!(InfoFormat::from_mime("text/html; charset=utf-8"), None);
}
