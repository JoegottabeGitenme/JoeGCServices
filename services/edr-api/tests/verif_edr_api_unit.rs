//! Verification audit (area `edr-spec`): the parts of the EDR service that can be exercised
//! without Postgres / object storage (content negotiation, response-size limits, the OpenAPI
//! document).
//!
//! `ok_*` = verified property; `f_edr_NN_*` = evidence for finding F-EDR-NN (fails on purpose).
//!
//! Run: `cargo test -p edr-api -j 3 --test verif_edr_api_unit -- --test-threads=4`

use std::collections::HashMap;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use edr_api::config::LimitsConfig;
use edr_api::content_negotiation::{negotiate_format, OutputFormat};
use edr_api::limits::ResponseSizeEstimate;
use edr_protocol::coverage_json::{CovJsonParameter, CoverageType};
use edr_protocol::parameters::Unit;
use edr_protocol::{CoverageJson, Domain, OutputCrs};

fn accept(value: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::ACCEPT, HeaderValue::from_str(value).unwrap());
    h
}

#[test]
fn ok_f_parameter_and_accept_negotiation() {
    let none = HeaderMap::new();
    // default
    assert_eq!(
        negotiate_format(&none, None).unwrap(),
        OutputFormat::CoverageJson
    );
    assert_eq!(
        negotiate_format(&none, Some("")).unwrap(),
        OutputFormat::CoverageJson
    );
    // f wins over Accept
    assert_eq!(
        negotiate_format(&accept("application/vnd.cov+json"), Some("GeoJSON")).unwrap(),
        OutputFormat::GeoJson
    );
    for (f, want) in [
        ("CoverageJSON", OutputFormat::CoverageJson),
        ("covjson", OutputFormat::CoverageJson),
        ("application/vnd.cov+json", OutputFormat::CoverageJson),
        ("geojson", OutputFormat::GeoJson),
        ("application/geo+json", OutputFormat::GeoJson),
        ("json", OutputFormat::CoverageJson),
    ] {
        assert_eq!(negotiate_format(&none, Some(f)).unwrap(), want, "f={f}");
    }
    // unsupported f -> 400 with a JSON body
    let r = negotiate_format(&none, Some("netcdf")).unwrap_err();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
    // unsupported Accept -> 406
    for a in [
        "text/html",
        "application/xml",
        "text/*",
        "application/x-netcdf",
    ] {
        let r = negotiate_format(&accept(a), None).unwrap_err();
        assert_eq!(r.status(), StatusCode::NOT_ACCEPTABLE, "Accept: {a}");
    }
    // Accept
    assert_eq!(
        negotiate_format(&accept("application/geo+json"), None).unwrap(),
        OutputFormat::GeoJson
    );
    assert_eq!(
        negotiate_format(
            &accept("application/geo+json;q=0.5, application/vnd.cov+json"),
            None
        )
        .unwrap(),
        OutputFormat::CoverageJson
    );
    assert_eq!(
        negotiate_format(
            &accept("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
            None
        )
        .unwrap(),
        OutputFormat::CoverageJson
    );
}

#[test]
fn ok_count_limits_are_checked() {
    let limits = LimitsConfig::default();
    assert!(ResponseSizeEstimate::for_position(1, 1, 1)
        .check_limits(&limits)
        .is_ok());
    assert!(
        ResponseSizeEstimate::for_position(limits.max_parameters_per_request + 1, 1, 1)
            .check_limits(&limits)
            .is_err()
    );
    assert!(
        ResponseSizeEstimate::for_position(1, limits.max_time_steps + 1, 1)
            .check_limits(&limits)
            .is_err()
    );
    assert!(
        ResponseSizeEstimate::for_position(1, 1, limits.max_vertical_levels + 1)
            .check_limits(&limits)
            .is_err()
    );
}

/// The response-size limit of /area and /cube (area.rs:724-741, cube.rs:365-379) is an estimate
/// that assumes a 0.05 degree grid and 4 bytes per value, whatever the collection. The body is
/// `serde_json::to_string_pretty` (area.rs:1240), one value per line.
///
/// Take MRMS (config/edr/mrms.yaml: 0.01 degree, max_area_sq_degrees 250, max_response_size_mb
/// 50): a 2 x 2 degree box is 200 x 200 = 40 000 cells, read and serialized here exactly as the
/// handler does. The estimate for it must be within a factor of 2 of the real body for the
/// limit to mean anything.
#[test]
fn f_edr_17_area_size_estimate_is_within_a_factor_of_two_of_the_body() {
    let (nx, ny) = (200usize, 200usize); // 2 x 2 degrees at 0.01
    let x: Vec<f64> = (0..nx).map(|i| -100.0 + (i as f64 + 0.5) * 0.01).collect();
    let y: Vec<f64> = (0..ny).map(|j| 40.0 - (j as f64 + 0.5) * 0.01).collect();
    // reflectivity-like values with two decimals
    let values: Vec<Option<f32>> = (0..nx * ny)
        .map(|k| Some(((k % 6000) as f32) / 100.0 - 10.0))
        .collect();
    let coverage = CoverageJson {
        type_: CoverageType::Coverage,
        domain: Domain::grid_with_crs(x, y, None, None, OutputCrs::Crs84),
        parameters: Some(HashMap::new()),
        ranges: Some(HashMap::new()),
    }
    .with_parameter_array_nullable(
        "REFL",
        CovJsonParameter::new("REFL").with_unit(Unit::from_symbol("dBZ")),
        values,
        vec![ny, nx],
        vec!["y".to_string(), "x".to_string()],
    );
    let body = serde_json::to_string_pretty(&coverage).unwrap().len();

    // WX-075: the check before the read (`for_area` with an assumed 0.05 degree resolution)
    // cannot know this collection is 0.01 degree; the handlers now check again with the size
    // of the region they read (`for_grid`, area.rs after `geometry.axes`). That second check is
    // the one that has to be within a factor of two, so it is what is measured here. (The test
    // used to call `for_area(.., 0.05)`, which no bytes-per-value figure can make right for a
    // grid 25 times denser than it assumes.)
    let estimate = ResponseSizeEstimate::for_grid(1, 1, 1, nx, ny);

    // the same ratio at the collection's own limit: 250 sq degrees x 4 parameters
    let per_cell = body as f64 / (nx * ny) as f64;
    let at_limit_cells = 250.0 / (0.01 * 0.01) * 4.0;
    let at_limit_estimate = ResponseSizeEstimate::for_grid(4, 1, 1, 2500, 1000);
    let mrms = LimitsConfig {
        max_parameters_per_request: 4,
        max_response_size_mb: 50,
        max_area_sq_degrees: Some(250.0),
        ..LimitsConfig::default()
    };

    assert!(
        (body as f64) < 2.0 * estimate.estimated_bytes as f64,
        "2x2 degree MRMS area, 1 parameter: estimated {} bytes ({} points), real body {} bytes \
         ({:.1} bytes per cell) = {:.0}x the estimate. At the collection's limits (250 sq deg, 4 \
         parameters) the estimate is {:.1} MB and check_limits says {:?} against a 50 MB limit, \
         while the body would be about {:.0} MB",
        estimate.estimated_bytes,
        estimate.num_points,
        body,
        per_cell,
        body as f64 / estimate.estimated_bytes as f64,
        at_limit_estimate.estimated_mb(),
        at_limit_estimate
            .check_limits(&mrms)
            .map_err(|e| e.to_string()),
        per_cell * at_limit_cells / 1_048_576.0,
    );
}

/// The API definition served at /edr/api (conformance class oas30) lists the collection-level
/// queries but none of the instance-level ones that main.rs routes
/// (`/edr/collections/:collection_id/instances/:instance_id/{position,area,radius,cube,
/// trajectory,corridor,locations}`), which the declared "instances" support advertises.
#[test]
fn f_edr_06_openapi_describes_the_instance_queries() {
    let spec =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/openapi.yaml")).unwrap();
    // sanity: the collection-level paths are there in this spelling
    assert!(spec.contains("\n  /collections/{collectionId}/position:"));
    assert!(spec.contains("\n  /collections/{collectionId}/instances/{instanceId}:"));
    let missing: Vec<String> = [
        "position",
        "area",
        "radius",
        "cube",
        "trajectory",
        "corridor",
        "locations",
    ]
    .iter()
    .map(|q| format!("/collections/{{collectionId}}/instances/{{instanceId}}/{q}"))
    .filter(|path| !spec.contains(&format!("\n  {path}:")))
    .collect();
    assert!(
        missing.is_empty(),
        "routed in main.rs but absent from openapi.yaml:\n  {}",
        missing.join("\n  ")
    );
}

/// WX-062 / F-EDR-01 / F-MET-10: `/position?datetime=T0,T1,T2` where the collection has no T1.
/// The handler's plan has one entry per requested instant, so the range has one value per
/// instant of the `t` axis and T2's value stays under T2 (CoverageJSON and GeoJSON alike).
#[test]
fn f_edr_01_a_missing_instant_of_a_datetime_list_is_a_null_in_place() {
    use chrono::{TimeZone, Utc};
    use edr_api::handlers::position::{plan_time_queries, QueryStrategy};
    use edr_protocol::queries::TemporalInterpolationMethod;
    use edr_protocol::EdrFeatureCollection;

    let at = |h: u32, m: u32| Utc.with_ymd_and_hms(2026, 12, 1, h, m, 0).unwrap();
    let available = [at(0, 0), at(1, 0), at(2, 0)];
    let requested = [at(0, 0), at(0, 30), at(2, 0)];
    let plan = plan_time_queries(&requested, &available, TemporalInterpolationMethod::None);

    // what the handler does with the plan: axis from the requested instants, one value per entry
    let axis: Vec<String> = requested
        .iter()
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .collect();
    let values: Vec<Option<f32>> = plan
        .iter()
        .map(|(_, strategy)| match strategy {
            QueryStrategy::Exact(t) => Some(chrono::Timelike::hour(t) as f32 * 10.0),
            QueryStrategy::Unavailable => None,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let coverage = CoverageJson::point_series(-105.0, 40.0, axis, None).with_time_series(
        "TMP",
        CovJsonParameter::new("TMP"),
        values,
    );
    let json = serde_json::to_value(&coverage).unwrap();
    assert_eq!(
        json["domain"]["axes"]["t"]["values"],
        serde_json::json!([
            "2026-12-01T00:00:00Z",
            "2026-12-01T00:30:00Z",
            "2026-12-01T02:00:00Z"
        ])
    );
    assert_eq!(json["ranges"]["TMP"]["shape"], serde_json::json!([3]));
    assert_eq!(
        json["ranges"]["TMP"]["values"],
        serde_json::json!([0.0, null, 20.0])
    );
    let fc = serde_json::to_value(EdrFeatureCollection::from(&coverage)).unwrap();
    let last = &fc["features"][2]["properties"];
    assert_eq!(last["datetime"], "2026-12-01T02:00:00Z");
    assert_eq!(last["parameters"]["TMP"]["value"], 20.0);
}
