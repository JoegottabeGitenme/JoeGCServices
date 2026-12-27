//! Verification audit (area `edr-spec`): landing page, conformance declaration, collection
//! metadata building blocks, exception body.
//!
//! `ok_*` = verified property; `f_edr_NN_*` = evidence for finding F-EDR-NN (fails on purpose).
//!
//! Run: `cargo test -p edr-protocol -j 3 --test verif_edr_metadata -- --test-threads=4`

use edr_protocol::collections::DataQueries;
use edr_protocol::responses::ExceptionResponse;
use edr_protocol::{ConformanceClasses, Extent, LandingPage, TemporalExtent, VerticalExtent};
use serde_json::{json, Value};

/// Every conformance class identifier that OGC API - EDR 1.0 (19-086r5, Annex B) and
/// 1.1 (19-086r6, Annex B) define, plus the OGC API - Common ones they reference.
/// Extracted from the two PDFs in `docs/` with
/// `pdftotext -layout | grep -o 'http://www.opengis.net/spec/ogcapi[^ ]*conf/[a-z0-9_-]*'`.
const DEFINED_CONFORMANCE_CLASSES: &[&str] = &[
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/html",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/json",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/collections",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/json",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/geojson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/edr-geojson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/covjson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/html",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/queries",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/core",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/collections",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/json",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/geojson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/edr-geojson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/covjson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/html",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/queries",
];

#[test]
fn ok_landing_page_links() {
    let v = serde_json::to_value(LandingPage::new("t", "d", "http://h/edr")).unwrap();
    let links = v["links"].as_array().unwrap();
    let href = |rel: &str| -> Option<&str> {
        links
            .iter()
            .find(|l| l["rel"] == rel)
            .and_then(|l| l["href"].as_str())
    };
    // OGC API - Common Part 1, /req/core/root-success: service-desc or service-doc,
    // conformance, and (EDR /req/core/root-success) data
    assert_eq!(href("self"), Some("http://h/edr"));
    assert_eq!(href("conformance"), Some("http://h/edr/conformance"));
    assert_eq!(href("data"), Some("http://h/edr/collections"));
    assert_eq!(href("service-desc"), Some("http://h/edr/api"));
    assert_eq!(href("service-doc"), Some("http://h/edr/api.html"));
    for l in links {
        assert!(l["href"].is_string() && l["rel"].is_string() && l["type"].is_string());
    }
    assert_eq!(v["title"], "t");
}

#[test]
fn ok_conformance_declares_the_core_classes_the_service_implements() {
    let c = ConformanceClasses::current();
    for class in [
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/core",
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/collections",
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/covjson",
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/geojson",
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/edr-geojson",
    ] {
        assert!(c.contains(class), "{class}");
    }
    let v = serde_json::to_value(&c).unwrap();
    assert!(v["conformsTo"].is_array());
}

#[test]
fn ok_extent_shapes() {
    let e = Extent::with_spatial([-130.0, 20.0, -60.0, 55.0], None)
        .with_temporal(
            TemporalExtent::new(Some("2026-12-01T00:00:00Z".into()), None)
                .with_values(vec!["2026-12-01T00:00:00Z".into()]),
        )
        .with_vertical(VerticalExtent::with_levels(
            vec![850.0, 500.0, 700.0],
            Some("hPa".into()),
        ));
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["spatial"]["bbox"], json!([[-130.0, 20.0, -60.0, 55.0]]));
    assert!(v["spatial"]["crs"].is_string());
    assert_eq!(
        v["temporal"]["interval"],
        json!([["2026-12-01T00:00:00Z", null]])
    );
    assert!(v["temporal"]["trs"].as_str().unwrap().contains("Gregorian"));
    // WX-069 (owner decision): strings, a real vrs, and the unit symbol in `unit`
    assert_eq!(v["vertical"]["interval"], json!([["500", "850"]]));
    assert_eq!(v["vertical"]["values"], json!(["500", "700", "850"]));
    assert!(v["vertical"]["vrs"]
        .as_str()
        .unwrap()
        .starts_with("PARAMETRICCRS["));
    assert_eq!(v["vertical"]["unit"], "hPa");
}

#[test]
fn ok_data_query_links() {
    let q = DataQueries::with_position("http://h/edr", "gfs")
        .with_area("http://h/edr", "gfs")
        .with_cube("http://h/edr", "gfs")
        .with_radius("http://h/edr", "gfs")
        .with_trajectory("http://h/edr", "gfs")
        .with_corridor("http://h/edr", "gfs")
        .with_locations("http://h/edr", "gfs");
    let v = serde_json::to_value(&q).unwrap();
    for name in [
        "position",
        "area",
        "cube",
        "radius",
        "trajectory",
        "corridor",
        "locations",
    ] {
        let link = &v[name]["link"];
        assert_eq!(
            link["href"],
            format!("http://h/edr/collections/gfs/{name}"),
            "{name}"
        );
        assert_eq!(link["rel"], "data", "{name}");
        assert!(
            link["variables"]["output_formats"].is_array(),
            "{name}: {link}"
        );
    }
    assert!(v["corridor"]["link"]["variables"]["width_units"].is_array());
    assert!(v["corridor"]["link"]["variables"]["height_units"].is_array());
    // WX-076: the metadata says the corridor is not sampled through its height
    assert_eq!(
        v["corridor"]["link"]["variables"]["vertical_sampling"],
        false
    );
    assert!(v["corridor"]["link"]["title"]
        .as_str()
        .unwrap()
        .contains("not sampled vertically"));
    // ... and no other query carries the member
    assert!(v["position"]["link"]["variables"]
        .get("vertical_sampling")
        .is_none());
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// Eight of the thirteen declared URIs (`.../conf/position`, `area`, `radius`, `cube`,
/// `trajectory`, `corridor`, `locations`, `instances`) are defined by no version of the
/// standard; the classes that the service does implement and that the ETS keys its test
/// groups on (`conf/json`, `conf/oas30`, `conf/queries`; ets-ogcapi-edr10
/// `RequirementClass.java`, quoted in docs/EDR_ETS_BUG_REPORT.md) are not declared, nor is
/// OGC API - Common core.
#[test]
fn f_edr_06_every_declared_conformance_class_exists_in_the_standard() {
    let declared = ConformanceClasses::current().conforms_to;
    let unknown: Vec<_> = declared
        .iter()
        .filter(|c| !DEFINED_CONFORMANCE_CLASSES.contains(&c.as_str()))
        .collect();
    assert!(
        unknown.is_empty(),
        "declared but not defined by 19-086r5 / 19-086r6 / OGC API Common:\n  {}",
        unknown
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

#[test]
fn f_edr_06_implemented_classes_are_declared() {
    let c = ConformanceClasses::current();
    let missing: Vec<_> = [
        // JSON encoding of landing page / collections (served as application/json)
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/json",
        // /edr/api serves an OpenAPI 3.0 document
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/oas30",
        // the data queries themselves
        "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/queries",
        "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core",
        "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections",
    ]
    .into_iter()
    .filter(|class| !c.contains(class))
    .collect();
    assert!(
        missing.is_empty(),
        "not declared:\n  {}",
        missing.join("\n  ")
    );
}

/// EDR 1.0 Requirement A.10 / 1.1 Requirement A.15 `/req/edr/rc-common-variables` statement A:
/// "A variables property SHALL include a query_type property with a value which matches the
/// query type name." `LinkVariables` has no such field.
#[test]
fn f_edr_06_data_query_links_carry_query_type() {
    let q = DataQueries::with_position("http://h/edr", "gfs")
        .with_area("http://h/edr", "gfs")
        .with_cube("http://h/edr", "gfs")
        .with_radius("http://h/edr", "gfs")
        .with_trajectory("http://h/edr", "gfs")
        .with_corridor("http://h/edr", "gfs")
        .with_locations("http://h/edr", "gfs");
    let v = serde_json::to_value(&q).unwrap();
    let missing: Vec<String> = [
        "position",
        "area",
        "cube",
        "radius",
        "trajectory",
        "corridor",
        "locations",
    ]
    .into_iter()
    .filter(|name| v[*name]["link"]["variables"]["query_type"] != Value::from(*name))
    .map(|name| format!("{name}: variables = {}", v[name]["link"]["variables"]))
    .collect();
    assert!(missing.is_empty(), "\n  {}", missing.join("\n  "));
}

/// EDR collection schema (19-086r6 Annex C.8, extent.yaml): `vertical.vrs` is required and
/// `interval`/`values` are arrays of STRINGS ("interval": [["1829.0","3658.0"]]).
/// Informational: recorded in the report under F-EDR-06 as a schema deviation.
#[test]
fn f_edr_06_vertical_extent_values_are_strings_and_vrs_is_present() {
    let v = serde_json::to_value(VerticalExtent::with_levels(vec![850.0, 500.0], None)).unwrap();
    assert!(
        v["interval"][0][0].is_string() && v["values"][0].is_string() && v["vrs"].is_string(),
        "vertical extent: {v}"
    );
}

/// The exception body is RFC 7807-shaped (type/title/status/detail); the EDR OpenAPI
/// `exception.yaml` schema that 19-086r6 clause 9.9.3 references requires `code`
/// (plus optional `description`).
#[test]
fn f_edr_14_exception_body_has_code_and_description() {
    let v = serde_json::to_value(ExceptionResponse::bad_request("bad coords")).unwrap();
    assert!(v["code"].is_string(), "exception body has no `code`: {v}");
}
