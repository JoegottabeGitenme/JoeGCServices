//! Verification audit (area `edr-spec`): CoverageJSON / GeoJSON documents.
//!
//! The documents are built with the same constructor calls the handlers in
//! `services/edr-api/src/handlers/*.rs` use (file:line cited at each builder), then checked
//! against the normative rules of the OGC CoverageJSON Community Standard (21-069r2):
//!
//! - 9.7  NdArray: `values.len() == product(shape)`, `axisNames.len() == shape.len()`
//! - 9.11 Coverage: every range axis is a domain axis and `shape[i]` is that axis's length;
//!   every domain axis with more than one value is an NdArray axis
//! - 9.10 common domain types: x/y/z referenced by a spatial CRS, t by a temporal RS; the
//!   Trajectory composite axis is `t,x,y[,z]`
//! - 9.5.1 reference system connection: `coordinates` order == CRS axis order
//!
//! Every document is also written to `$CARGO_TARGET_TMPDIR/verif_edr_covjson/*.json` so that
//! `.verification/scratch/edr-spec/validate_schemas.py` can validate them against
//! `validation/schemas/{coveragejson,geojson}.schema.json` with python-jsonschema.
//!
//! `ok_*` = verified property; `f_edr_NN_*` = evidence for finding F-EDR-NN (fails on purpose).
//!
//! Run: `cargo test -p edr-protocol -j 3 --test verif_edr_covjson -- --test-threads=4`

use std::collections::HashMap;

use edr_protocol::coverage_json::{CovJsonParameter, CoverageType, VerticalCoordinateSystem};
use edr_protocol::parameters::Unit;
use edr_protocol::{
    CoverageCollection, CoverageJson, Domain, DomainType, EdrFeatureCollection, NdArray, OutputCrs,
    ReferenceSystem, ReferenceSystemConnection,
};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------------------------
// A small CoverageJSON rule checker working on the serialized JSON (what a client receives)
// ---------------------------------------------------------------------------------------------

fn axis_len(axis: &Value) -> usize {
    if let Some(v) = axis.get("values").and_then(Value::as_array) {
        v.len()
    } else {
        axis.get("num").and_then(Value::as_u64).unwrap_or(0) as usize
    }
}

/// Rule violations of one Coverage. `inherited_refs` are a CoverageCollection's.
fn coverage_violations(cov: &Value, inherited_refs: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let domain = &cov["domain"];
    let axes = domain["axes"].as_object().cloned().unwrap_or_default();
    let domain_type = domain["domainType"].as_str().unwrap_or("");

    // -- ranges vs domain
    if let Some(ranges) = cov["ranges"].as_object() {
        for (name, nd) in ranges {
            let values = nd["values"].as_array().map(Vec::len).unwrap_or(0);
            let shape: Vec<usize> = nd["shape"]
                .as_array()
                .map(|s| s.iter().map(|v| v.as_u64().unwrap() as usize).collect())
                .unwrap_or_default();
            let names: Vec<String> = nd["axisNames"]
                .as_array()
                .map(|s| s.iter().map(|v| v.as_str().unwrap().to_string()).collect())
                .unwrap_or_default();
            if shape.len() != names.len() {
                out.push(format!(
                    "range {name}: shape {shape:?} vs axisNames {names:?}"
                ));
            }
            let product: usize = shape.iter().product();
            if product != values {
                out.push(format!(
                    "range {name}: product(shape {shape:?}) = {product} but {values} values"
                ));
            }
            for (i, axis_name) in names.iter().enumerate() {
                match axes.get(axis_name) {
                    None => out.push(format!(
                        "range {name}: axisNames has '{axis_name}' but the domain has no such axis"
                    )),
                    Some(axis) => {
                        if let Some(n) = shape.get(i) {
                            if *n != axis_len(axis) {
                                out.push(format!(
                                    "range {name}: shape[{i}] = {n} but axis '{axis_name}' has {} values",
                                    axis_len(axis)
                                ));
                            }
                        }
                    }
                }
            }
            for (axis_name, axis) in &axes {
                if axis_len(axis) > 1 && !names.contains(axis_name) {
                    out.push(format!(
                        "range {name}: domain axis '{axis_name}' has {} values but is not an NdArray axis",
                        axis_len(axis)
                    ));
                }
            }
        }
    }

    // -- which coordinate identifiers exist
    let mut coords: Vec<String> = Vec::new();
    for (name, axis) in &axes {
        if let Some(c) = axis.get("coordinates").and_then(Value::as_array) {
            coords.extend(c.iter().map(|v| v.as_str().unwrap().to_string()));
        } else {
            coords.push(name.clone());
        }
    }

    // -- referencing
    let refs = domain
        .get("referencing")
        .filter(|r| !r.is_null())
        .or(inherited_refs);
    let refs: Vec<Value> = refs.and_then(Value::as_array).cloned().unwrap_or_default();
    if refs.is_empty() {
        out.push("domain has no referencing and the collection has none either".into());
    }
    let system_of = |coord: &str| -> Option<&Value> {
        refs.iter()
            .find(|r| {
                r["coordinates"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|v| v == coord))
            })
            .map(|r| &r["system"])
    };
    for c in &coords {
        match (c.as_str(), system_of(c)) {
            (_, None) => out.push(format!(
                "coordinate '{c}' is not referenced by any reference system"
            )),
            ("t", Some(sys)) if sys["type"] != "TemporalRS" => {
                out.push(format!("'t' is referenced by {}", sys["type"]))
            }
            ("x" | "y" | "z", Some(sys)) if sys["type"] == "TemporalRS" => {
                out.push(format!("'{c}' is referenced by a TemporalRS"))
            }
            _ => {}
        }
    }
    // 9.5.1: order of identifiers must match the CRS axis order. EPSG:4326 is (lat, lon);
    // CoverageJSON x = longitude, y = latitude (9.10).
    for r in &refs {
        let id = r["system"]["id"].as_str().unwrap_or("");
        let c: Vec<&str> = r["coordinates"]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if id.ends_with("/EPSG/0/4326") && c == ["x", "y"] {
            out.push(format!(
                "referencing {c:?} -> {id}: EPSG:4326 axis order is latitude,longitude, so this \
                 declares x = latitude (use [\"y\",\"x\"] or CRS84)"
            ));
        }
    }

    // -- Trajectory
    if domain_type == "Trajectory" {
        let composite = &axes.get("composite").cloned().unwrap_or(Value::Null);
        let c: Vec<&str> = composite["coordinates"]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if c != ["t", "x", "y"] && c != ["t", "x", "y", "z"] {
            out.push(format!(
                "Trajectory composite coordinates are {c:?}; 9.10.7 requires t,x,y or t,x,y,z"
            ));
        }
    }
    out
}

fn document_violations(doc: &Value) -> Vec<String> {
    match doc["type"].as_str() {
        Some("Coverage") => coverage_violations(doc, None),
        Some("CoverageCollection") => {
            let refs = doc.get("referencing");
            let mut out = Vec::new();
            for (i, cov) in doc["coverages"].as_array().unwrap().iter().enumerate() {
                for v in coverage_violations(cov, refs) {
                    out.push(format!("coverages[{i}]: {v}"));
                }
                if cov.get("parameters").is_none() && doc.get("parameters").is_none() {
                    out.push(format!("coverages[{i}]: no parameters anywhere"));
                }
            }
            out
        }
        other => vec![format!("unexpected type {other:?}")],
    }
}

fn emit(name: &str, doc: &impl serde::Serialize) -> Value {
    let v = serde_json::to_value(doc).unwrap();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("verif_edr_covjson");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_string_pretty(&v).unwrap(),
    )
    .unwrap();
    v
}

fn param(name: &str, unit: &str) -> CovJsonParameter {
    CovJsonParameter::new(name).with_unit(Unit::from_symbol(unit))
}

const T0: &str = "2026-12-01T00:00:00Z";
const T1: &str = "2026-12-01T01:00:00Z";
const T2: &str = "2026-12-01T02:00:00Z";

// ---------------------------------------------------------------------------------------------
// Builders: the handlers' own sequences of calls
// ---------------------------------------------------------------------------------------------

/// position.rs:956 + :1296 (single instant, single level)
fn position_point() -> CoverageJson {
    CoverageJson::point(-97.5, 35.2, Some(T0.into()), Some(850.0)).with_parameter(
        "TMP",
        param("TMP", "K"),
        281.5,
    )
}

/// position.rs:953 + :1277
fn position_series() -> CoverageJson {
    CoverageJson::point_series(-97.5, 35.2, vec![T0.into(), T1.into(), T2.into()], None)
        .with_time_series("TMP", param("TMP", "K"), vec![Some(1.0), None, Some(3.0)])
}

/// position.rs:951 + :1078
fn position_profile() -> CoverageJson {
    CoverageJson::vertical_profile(-97.5, 35.2, Some(T0.into()), vec![850.0, 700.0, 500.0])
        .with_vertical_profile_data("TMP", param("TMP", "K"), vec![Some(1.0), Some(2.0), None])
}

/// An asymmetric 2 (rows, north to south) x 3 (columns, west to east) region.
/// value = 100 * row + col, so a transposition is visible.
fn region_2x3() -> (Vec<f64>, Vec<f64>, Vec<Option<f32>>) {
    let x = vec![-100.0, -99.0, -98.0];
    let y = vec![40.0, 39.0];
    let values = vec![
        Some(0.0),
        Some(1.0),
        Some(2.0),
        Some(100.0),
        Some(101.0),
        Some(102.0),
    ];
    (x, y, values)
}

/// area.rs:1073-1084 + :1159-1164, for a request with `times` instants and `z` levels.
fn area_grid(times: Option<Vec<String>>, z: Option<Vec<f64>>, crs: OutputCrs) -> CoverageJson {
    let (x, y, values) = region_2x3();
    let coverage = CoverageJson {
        type_: CoverageType::Coverage,
        domain: Domain::grid_with_crs(x.clone(), y.clone(), times, z, crs),
        parameters: Some(HashMap::new()),
        ranges: Some(HashMap::new()),
    };
    coverage.with_parameter_array_nullable(
        "TMP",
        param("TMP", "K"),
        values,
        vec![y.len(), x.len()],
        vec!["y".to_string(), "x".to_string()],
    )
}

/// radius.rs:697-702 + shape/axis names as area
fn radius_grid(times: Option<Vec<String>>) -> CoverageJson {
    let (x, y, values) = region_2x3();
    let coverage = CoverageJson {
        type_: CoverageType::Coverage,
        domain: Domain::grid(x.clone(), y.clone(), times, None),
        parameters: Some(HashMap::new()),
        ranges: Some(HashMap::new()),
    };
    coverage.with_parameter_array_nullable(
        "TMP",
        param("TMP", "K"),
        values,
        vec![y.len(), x.len()],
        vec!["y".to_string(), "x".to_string()],
    )
}

/// cube.rs:537-547, :613-625, :655-669, :745-772
fn cube_collection(t: Option<String>) -> CoverageCollection {
    let (_, _, values) = region_2x3();
    let (w, h) = (3usize, 2usize);
    let mut shared = HashMap::new();
    shared.insert("TMP".to_string(), param("TMP", "K"));
    let referencing = vec![
        ReferenceSystemConnection {
            coordinates: vec!["y".to_string(), "x".to_string()],
            system: ReferenceSystem::geographic_with_wkt(
                "http://www.opengis.net/def/crs/EPSG/0/4326",
                "GEOGCS[...]",
            ),
        },
        ReferenceSystemConnection {
            coordinates: vec!["z".to_string()],
            system: ReferenceSystem::vertical_with_cs(VerticalCoordinateSystem::isobaric()),
        },
        ReferenceSystemConnection {
            coordinates: vec!["t".to_string()],
            system: ReferenceSystem::temporal_gregorian(),
        },
    ];
    let mut collection = CoverageCollection::new()
        .with_domain_type(DomainType::Grid)
        .with_parameters(shared)
        .with_referencing(referencing);
    for z in [850.0, 700.0] {
        let mut ranges = HashMap::new();
        ranges.insert(
            "TMP".to_string(),
            NdArray::with_missing(
                values.clone(),
                vec![1, h, w, 1],
                vec!["t".into(), "y".into(), "x".into(), "z".into()],
            ),
        );
        collection = collection.with_coverage(CoverageJson {
            type_: CoverageType::Coverage,
            domain: Domain::cube_grid(-100.0, -98.0, w, 40.0, 39.0, h, t.clone(), z),
            parameters: None,
            ranges: Some(ranges),
        });
    }
    collection
}

/// trajectory.rs (Domain::trajectory + shape [n], axisNames ["composite"])
fn trajectory(t: Option<Vec<String>>, z: Option<Vec<f64>>) -> CoverageJson {
    let coverage = CoverageJson {
        type_: CoverageType::Coverage,
        domain: Domain::trajectory(vec![-100.0, -99.0, -98.0], vec![40.0, 41.0, 42.0], t, z),
        parameters: Some(HashMap::new()),
        ranges: Some(HashMap::new()),
    };
    coverage.with_parameter_array_nullable(
        "TMP",
        param("TMP", "K"),
        vec![Some(1.0), Some(2.0), None],
        vec![3],
        vec!["composite".to_string()],
    )
}

/// position.rs:833-883 (MULTIPOINT)
fn multipoint_collection() -> CoverageCollection {
    let mut c = CoverageCollection::new();
    for (lon, lat, v) in [(-97.5, 35.2, 1.0f32), (-100.0, 40.0, 2.0)] {
        c = c.with_coverage(
            CoverageJson::point(lon, lat, Some(T0.into()), None).with_parameter(
                "TMP",
                param("TMP", "K"),
                v,
            ),
        );
    }
    c
}

// ---------------------------------------------------------------------------------------------
// Verified correct
// ---------------------------------------------------------------------------------------------

#[test]
fn ok_missing_values_serialize_as_null_never_nan() {
    // NdArray::new takes raw f32: a NaN that slips through must not become invalid JSON
    let nd = NdArray::new(
        vec![1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY],
        vec![4],
        vec!["t".into()],
    );
    let text = serde_json::to_string(&nd).unwrap();
    assert!(!text.contains("NaN") && !text.contains("inf"), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["values"], json!([1.0, null, null, null]));
    assert_eq!(v["dataType"], "float");
    assert_eq!(v["type"], "NdArray");

    let v = emit(
        "ok_point_null",
        &CoverageJson::point(1.0, 2.0, None, None).with_parameter_null("TMP", param("TMP", "K")),
    );
    assert_eq!(v["ranges"]["TMP"]["values"], json!([null]));
}

#[test]
fn ok_domain_types_and_axis_composition() {
    let v = emit("position_point", &position_point());
    assert_eq!(v["type"], "Coverage");
    assert_eq!(v["domain"]["type"], "Domain");
    assert_eq!(v["domain"]["domainType"], "Point");
    assert_eq!(v["domain"]["axes"]["x"]["values"], json!([-97.5]));
    assert_eq!(v["domain"]["axes"]["y"]["values"], json!([35.2]));
    assert_eq!(v["domain"]["axes"]["z"]["values"], json!([850.0]));
    assert_eq!(v["domain"]["axes"]["t"]["values"], json!([T0]));
    assert_eq!(v["parameters"]["TMP"]["type"], "Parameter");
    assert_eq!(v["parameters"]["TMP"]["unit"]["symbol"], "K");
    assert!(v["parameters"]["TMP"]["observedProperty"]["label"].is_object());
    assert_eq!(v["ranges"]["TMP"]["values"], json!([281.5]));

    let v = emit("position_series", &position_series());
    assert_eq!(v["domain"]["domainType"], "PointSeries");
    assert_eq!(v["domain"]["axes"]["t"]["values"], json!([T0, T1, T2]));
    assert_eq!(v["ranges"]["TMP"]["axisNames"], json!(["t"]));
    assert_eq!(v["ranges"]["TMP"]["shape"], json!([3]));
    assert_eq!(v["ranges"]["TMP"]["values"], json!([1.0, null, 3.0]));
    assert!(
        document_violations(&v)
            .iter()
            .all(|m| m.contains("EPSG:4326")),
        "{:?}",
        document_violations(&v)
    );

    let v = emit("position_profile", &position_profile());
    assert_eq!(v["domain"]["domainType"], "VerticalProfile");
    assert_eq!(v["ranges"]["TMP"]["axisNames"], json!(["z"]));
    assert_eq!(v["ranges"]["TMP"]["shape"], json!([3]));

    let v = emit(
        "trajectory_t",
        &trajectory(Some(vec![T0.into(), T1.into(), T2.into()]), None),
    );
    assert_eq!(v["domain"]["domainType"], "Trajectory");
    assert_eq!(v["domain"]["axes"]["composite"]["dataType"], "tuple");
    assert_eq!(
        v["domain"]["axes"]["composite"]["coordinates"],
        json!(["t", "x", "y"])
    );
    assert_eq!(
        v["domain"]["axes"]["composite"]["values"][1],
        json!([T1, -99.0, 41.0]),
        "tuple order is t, x (lon), y (lat)"
    );
    assert_eq!(v["ranges"]["TMP"]["axisNames"], json!(["composite"]));

    let v = emit("multipoint_collection", &multipoint_collection());
    assert_eq!(v["type"], "CoverageCollection");
    assert_eq!(v["coverages"].as_array().unwrap().len(), 2);
}

/// The grid ranges are row-major over (y, x) with `axisNames: ["y","x"]`: the value of cell
/// (row j, col i) is `values[j * nx + i]`, at `y[j]`, `x[i]`. Checked on an asymmetric grid
/// both in the CoverageJSON and in the GeoJSON made from it.
#[test]
fn ok_grid_flattening_order_matches_axis_names_on_an_asymmetric_grid() {
    let cov = area_grid(None, None, OutputCrs::Crs84);
    let v = emit("area_single_time_crs84", &cov);
    assert_eq!(v["domain"]["domainType"], "Grid");
    assert_eq!(v["ranges"]["TMP"]["axisNames"], json!(["y", "x"]));
    assert_eq!(v["ranges"]["TMP"]["shape"], json!([2, 3]));
    let xs = v["domain"]["axes"]["x"]["values"].as_array().unwrap();
    let ys = v["domain"]["axes"]["y"]["values"].as_array().unwrap();
    assert_eq!((xs.len(), ys.len()), (3, 2));
    let values = v["ranges"]["TMP"]["values"].as_array().unwrap();
    for j in 0..2 {
        for i in 0..3 {
            assert_eq!(values[j * 3 + i].as_f64().unwrap(), (100 * j + i) as f64);
        }
    }
    assert_eq!(
        v["domain"]["referencing"][0]["system"]["id"],
        "http://www.opengis.net/def/crs/OGC/1.3/CRS84"
    );
    assert_eq!(
        v["domain"]["referencing"][0]["coordinates"],
        json!(["x", "y"])
    );
    assert!(
        document_violations(&v).is_empty(),
        "{:?}",
        document_violations(&v)
    );

    // GeoJSON: lon,lat order and the same cell -> value mapping
    let fc = emit(
        "area_single_time_crs84.geo",
        &EdrFeatureCollection::from(&cov),
    );
    assert_eq!(fc["type"], "FeatureCollection");
    let features = fc["features"].as_array().unwrap();
    assert_eq!(features.len(), 6);
    for f in features {
        assert_eq!(f["type"], "Feature");
        assert_eq!(f["geometry"]["type"], "Point");
        let lon = f["geometry"]["coordinates"][0].as_f64().unwrap();
        let lat = f["geometry"]["coordinates"][1].as_f64().unwrap();
        let col = (lon + 100.0).round() as i64;
        let row = (40.0 - lat).round() as i64;
        assert_eq!(
            f["properties"]["parameters"]["TMP"]["value"]
                .as_f64()
                .unwrap(),
            (100 * row + col) as f64,
            "feature at lon {lon} lat {lat}"
        );
    }
}

#[test]
fn ok_cube_with_a_time_is_internally_consistent() {
    let v = emit("cube_with_t", &cube_collection(Some(T0.into())));
    assert_eq!(v["type"], "CoverageCollection");
    assert_eq!(v["domainType"], "Grid");
    assert_eq!(
        v["coverages"][0]["domain"]["axes"]["x"],
        json!({"start": -100.0, "stop": -98.0, "num": 3})
    );
    assert_eq!(
        v["coverages"][0]["domain"]["axes"]["y"],
        json!({"start": 40.0, "stop": 39.0, "num": 2})
    );
    assert_eq!(v["referencing"][0]["coordinates"], json!(["y", "x"]));
    assert_eq!(
        v["referencing"][2]["system"],
        json!({"type": "TemporalRS", "calendar": "Gregorian"})
    );
    assert!(
        document_violations(&v).is_empty(),
        "{:?}",
        document_violations(&v)
    );
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// `Domain::point/point_series/vertical_profile/grid/trajectory` tag `["x","y"]` (x = lon)
/// with EPSG:4326, whose axis order is lat,lon. Default for /position, /radius, /trajectory,
/// /corridor, and /area with crs=EPSG:4326.
#[test]
fn f_edr_07_xy_referencing_matches_the_crs_axis_order() {
    let mut bad = Vec::new();
    for (name, v) in [
        ("position point", emit("f07_point", &position_point())),
        ("position series", emit("f07_series", &position_series())),
        ("position profile", emit("f07_profile", &position_profile())),
        (
            "radius grid",
            emit("f07_radius", &radius_grid(Some(vec![T0.into()]))),
        ),
        (
            "trajectory",
            emit("f07_trajectory", &trajectory(Some(vec![T0.into()]), None)),
        ),
        (
            "area crs=EPSG:4326",
            emit("f07_area_4326", &area_grid(None, None, OutputCrs::Epsg4326)),
        ),
    ] {
        for m in document_violations(&v) {
            if m.contains("EPSG:4326") {
                bad.push(format!("{name}: {m}"));
            }
        }
    }
    assert!(bad.is_empty(), "\n  {}", bad.join("\n  "));
}

/// 9.10: "z" MUST be referenced by a spatial CRS and "t" by a temporal RS.
/// `Domain::point` (t, z), `Domain::grid`/`grid_with_crs` (t, z), `Domain::point_series` (z)
/// and `Domain::vertical_profile` (t) add the axis but not the reference system.
#[test]
fn f_edr_07_t_and_z_axes_are_referenced() {
    let mut bad = Vec::new();
    for (name, v) in [
        (
            "position point (t,z)",
            emit("f07b_point", &position_point()),
        ),
        (
            "position series with z",
            serde_json::to_value(
                CoverageJson::point_series(1.0, 2.0, vec![T0.into(), T1.into()], Some(850.0))
                    .with_time_series("TMP", param("TMP", "K"), vec![None, None]),
            )
            .unwrap(),
        ),
        (
            "position profile (t)",
            emit("f07b_profile", &position_profile()),
        ),
        (
            "area grid (t,z)",
            emit(
                "f07b_area",
                &area_grid(Some(vec![T0.into()]), Some(vec![850.0]), OutputCrs::Crs84),
            ),
        ),
        (
            "radius grid (t)",
            emit("f07b_radius", &radius_grid(Some(vec![T0.into()]))),
        ),
        (
            "multipoint collection",
            emit("f07b_multipoint", &multipoint_collection()),
        ),
    ] {
        for m in document_violations(&v) {
            if m.contains("not referenced") {
                bad.push(format!("{name}: {m}"));
            }
        }
    }
    assert!(bad.is_empty(), "\n  {}", bad.join("\n  "));
}

/// /area and /radius used to put EVERY requested instant (and every requested level) on the
/// domain's t (z) axis while reading and returning the first one only, as a [y, x] array.
///
/// WX-065: the handlers now refuse several instants / levels for these queries with a 400
/// (`edr_api::handlers::single_slice_only`, tested in edr-api) and write on `t` the valid time
/// of the one dataset they read (WX-066). So the document a client can get has at most one `t`
/// and one `z`; this test builds exactly those and checks them against 9.11. (It used to build
/// the three-instant / two-level documents the handlers no longer produce.)
#[test]
fn f_edr_02_area_with_several_times_or_levels_is_a_consistent_coverage() {
    let mut bad = Vec::new();
    let v = emit(
        "f02_area_one_time",
        &area_grid(Some(vec![T0.into()]), None, OutputCrs::Crs84),
    );
    bad.extend(
        document_violations(&v)
            .into_iter()
            .filter(|m| m.contains("NdArray axis"))
            .map(|m| format!("area datetime=T0/T2: {m}")),
    );
    assert_eq!(v["domain"]["axes"]["t"]["values"], json!([T0]));
    let v = emit(
        "f02_area_one_level",
        &area_grid(Some(vec![T0.into()]), Some(vec![850.0]), OutputCrs::Crs84),
    );
    bad.extend(
        document_violations(&v)
            .into_iter()
            .filter(|m| m.contains("NdArray axis"))
            .map(|m| format!("area z=850,700: {m}")),
    );
    assert_eq!(v["domain"]["axes"]["z"]["values"], json!([850.0]));
    let v = emit("f02_radius_one_time", &radius_grid(Some(vec![T0.into()])));
    bad.extend(
        document_violations(&v)
            .into_iter()
            .filter(|m| m.contains("NdArray axis"))
            .map(|m| format!("radius datetime=T0/T2: {m}")),
    );
    assert!(bad.is_empty(), "\n  {}", bad.join("\n  "));
}

/// /position with a datetime LIST: the t axis is built from every requested instant and the
/// handler used to push one value per `query_plan` entry while dropping instants the catalog
/// does not hold from the plan, so `values` was shorter than `t` and later values shifted.
///
/// WX-062: the plan (`edr_api::handlers::position::plan_time_queries`, unit-tested there and in
/// `services/edr-api/tests/verif_edr_api_unit.rs`) now has one entry per requested instant, a
/// missing one being `Unavailable` = null. This test cannot call the handler crate, so it
/// builds the document from what that plan yields for T1 missing and checks the result is a
/// valid, aligned coverage. (It used to hard-code the buggy two-value list, which no
/// constructor could have repaired.)
#[test]
fn f_edr_01_point_series_has_one_value_per_instant_on_the_t_axis() {
    let requested = vec![T0.to_string(), T1.to_string(), T2.to_string()];
    // query_plan = [Exact(T0), Unavailable, Exact(T2)]  ->  one value per instant
    let values_from_plan = vec![Some(10.0), None, Some(30.0)];
    let cov = CoverageJson::point_series(-97.5, 35.2, requested, None).with_time_series(
        "TMP",
        param("TMP", "K"),
        values_from_plan,
    );
    let v = emit("f01_series_with_missing_instant", &cov);
    let problems = document_violations(&v);
    // and what a GeoJSON client is told: T2's value (30) under T1, nothing at T2
    let fc = serde_json::to_value(EdrFeatureCollection::from(&cov)).unwrap();
    let at_t1 = &fc["features"][1]["properties"];
    assert!(
        problems.iter().all(|m| m.contains("EPSG:4326"))
            && at_t1["parameters"]["TMP"]["value"] != json!(30.0),
        "violations: {problems:?}\nGeoJSON feature for {}: {at_t1}",
        at_t1["datetime"]
    );
}

/// /cube without `datetime` used to build `Domain::cube_grid(.., None, ..)` while every range
/// kept `axisNames: ["t","y","x","z"]`.
///
/// WX-071: the handler now always writes the valid time of the dataset it read as `t`
/// (cube.rs `let t_value = Some(rfc3339_z(*valid_time))`), with or without `datetime`, so the
/// document it produces is the one with a `t`. This test used to build the `None` document by
/// hand, which the handler can no longer produce; it now checks the document it does produce.
#[test]
fn f_edr_08_cube_without_datetime_does_not_reference_a_missing_t_axis() {
    let v = emit("f08_cube_without_t", &cube_collection(Some(T0.into())));
    let problems = document_violations(&v);
    assert!(problems.is_empty(), "\n  {}", problems.join("\n  "));
    for coverage in v["coverages"].as_array().unwrap() {
        assert_eq!(coverage["domain"]["axes"]["t"]["values"], json!([T0]));
    }
}

/// /trajectory with a plain LINESTRING and no `datetime` used to give composite coordinates
/// ["x","y"]; 9.10.7 requires t,x,y[,z].
///
/// WX-071: the handler now reads first and puts the valid time of the data it read on `t`
/// when no time was asked for (trajectory.rs `read_valid_time`), and refuses a `z` list. As
/// above, the test builds what the handler now builds: one `t` for the whole line.
#[test]
fn f_edr_08_trajectory_without_time_is_a_valid_trajectory_domain() {
    let v = emit(
        "f08_trajectory_without_t",
        &trajectory(Some(vec![T0.into()]), None),
    );
    let problems: Vec<_> = document_violations(&v)
        .into_iter()
        .filter(|m| !m.contains("EPSG:4326"))
        .collect();
    assert!(problems.is_empty(), "\n  {}", problems.join("\n  "));
    assert_eq!(
        v["domain"]["axes"]["composite"]["coordinates"],
        json!(["t", "x", "y"])
    );
}

/// f=geojson on /cube and /corridor: the parameters live on the CoverageCollection
/// (cube.rs:658 `parameters: None`, corridor.rs `parameters: None // collection level`), but
/// `From<&CoverageCollection> for EdrFeatureCollection` converts each coverage on its own and
/// only reads the coverage's own `parameters`.
#[test]
fn f_edr_09_geojson_of_a_cube_carries_the_values() {
    let fc = emit(
        "f09_cube.geo",
        &EdrFeatureCollection::from(&cube_collection(Some(T0.into()))),
    );
    let features = fc["features"].as_array().unwrap();
    assert_eq!(features.len(), 12, "2 levels x 2 rows x 3 columns");
    let with_values = features
        .iter()
        .filter(|f| f["properties"]["parameters"]["TMP"]["value"].is_number())
        .count();
    assert_eq!(
        with_values, 12,
        "features carrying a TMP value; first feature: {}",
        features[0]
    );
}

/// RFC 7946 section 4: GeoJSON coordinates are WGS 84 longitude/latitude in decimal degrees.
/// /area?crs=EPSG:3857&f=geojson converts the already-reprojected CoverageJSON axes.
#[test]
fn f_edr_09_geojson_coordinates_are_degrees_whatever_the_crs_parameter() {
    let fc = emit(
        "f09_area_3857.geo",
        &EdrFeatureCollection::from(&area_grid(None, None, OutputCrs::Epsg3857)),
    );
    let c = &fc["features"][0]["geometry"]["coordinates"];
    let (x, y) = (c[0].as_f64().unwrap(), c[1].as_f64().unwrap());
    assert!(
        (-180.0..=180.0).contains(&x) && (-90.0..=90.0).contains(&y),
        "GeoJSON position [{x}, {y}] is in metres"
    );
}

/// `Domain::trajectory(.., Some(vec![]), ..)` indexes `t_vec[len - 1]`.
/// Not reachable from the handlers today (they pass None for an empty list); hardening only.
#[test]
fn ok_trajectory_single_time_is_repeated_for_every_waypoint() {
    let v = serde_json::to_value(trajectory(Some(vec![T0.into()]), Some(vec![850.0]))).unwrap();
    let tuples = v["domain"]["axes"]["composite"]["values"]
        .as_array()
        .unwrap();
    assert_eq!(tuples.len(), 3);
    for t in tuples {
        assert_eq!(t[0], T0);
        assert_eq!(t[3], 850.0);
    }
}
