//! Verification audit (Dec 2026), area `grib2`: how the ingestion layer names what a GRIB2
//! message is (parameter name, level description), checked against the REAL
//! `config/models/*.yaml`. No Docker, no network, public API only.
//!
//! Run: `cargo test -p ingestion -j 3 --test verif_grib2_naming -- --test-threads=4`
//!
//! Tests named `finding_*` are EXPECTED TO FAIL today; each proves a finding of
//! `.verification/findings/grib2.md`.

use std::path::{Path, PathBuf};

use ingestion::tables::{build_filter_for_model, build_tables_for_model};

fn config_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
}

fn set_config_dir() {
    // Process-wide and identical in every test of this binary.
    std::env::set_var("CONFIG_DIR", config_dir());
}

/// (model id, parsed yaml) of every model config that maps GRIB2 codes.
fn grib_models() -> Vec<(String, serde_yaml::Value)> {
    let mut out = Vec::new();
    let mut paths: Vec<_> = std::fs::read_dir(config_dir().join("models"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    paths.sort();
    for path in paths {
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let has_grib = yaml
            .get("parameters")
            .and_then(|p| p.as_sequence())
            .is_some_and(|ps| ps.iter().any(|p| p.get("grib2").is_some()));
        if has_grib {
            out.push((
                path.file_stem().unwrap().to_string_lossy().to_string(),
                yaml,
            ));
        }
    }
    assert!(out.len() >= 5, "expected the real model configs");
    out
}

fn code(v: &serde_yaml::Value, key: &str) -> u8 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(0) as u8
}

/// F-GRIB-03. A message is named by its GRIB2 code, level, product kind and time window
/// (`IngestionFilter::select`). Two parameters of one model may share a GRIB2 code and a
/// level (NBM `APCP01` / `APCP06` / `POP06` are all 0/1/8 at the surface) only if their
/// `time_range` or `product_kind` differs; otherwise the second can never be produced by
/// ingestion: its layer stays empty and its messages are stored under the first name.
///
/// (The audit's version asked the GRIB2 code table for ONE name per code. That is no longer
/// how messages are named - the table's name is only a label for unconfigured messages - so
/// the check is now made on what distinguishes the parameters.)
#[test]
fn finding_configured_parameters_shadowed_by_another_with_the_same_grib2_code() {
    set_config_dir();
    let mut bad = Vec::new();
    let mut shared = 0;
    for (model, yaml) in grib_models() {
        build_filter_for_model(&model).unwrap();
        let params: Vec<&serde_yaml::Value> = yaml["parameters"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter(|p| p.get("grib2").is_some() && p["name"].as_str().is_some())
            .collect();
        let level_codes = |p: &serde_yaml::Value| -> Vec<(u64, Option<u64>)> {
            p.get("levels")
                .and_then(|l| l.as_sequence())
                .map(|ls| {
                    ls.iter()
                        .filter_map(|l| {
                            Some((
                                l.get("level_code")?.as_u64()?,
                                l.get("value").and_then(|v| v.as_u64()),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for (i, a) in params.iter().enumerate() {
            for b in &params[i + 1..] {
                let (an, bn) = (a["name"].as_str().unwrap(), b["name"].as_str().unwrap());
                if an == bn {
                    continue;
                }
                let (ga, gb) = (&a["grib2"], &b["grib2"]);
                let same_code = ["discipline", "category", "number"]
                    .iter()
                    .all(|k| code(ga, k) == code(gb, k));
                if !same_code {
                    continue;
                }
                let (la, lb) = (level_codes(a), level_codes(b));
                let same_level = la.iter().any(|(ca, va)| {
                    lb.iter()
                        .any(|(cb, vb)| ca == cb && (va.is_none() || vb.is_none() || va == vb))
                });
                if !same_level {
                    continue;
                }
                shared += 1;
                if a.get("time_range") == b.get("time_range")
                    && a.get("product_kind") == b.get("product_kind")
                {
                    bad.push(format!(
                        "{model}: '{bn}' has the GRIB2 code, level, time_range and product_kind \
                         of '{an}': every such message is named '{an}'"
                    ));
                }
            }
        }
    }
    eprintln!("{shared} pairs of parameters share a GRIB2 code and level");
    assert!(
        bad.is_empty(),
        "{} configured parameter(s) can never be ingested under their own name:\n  {}",
        bad.len(),
        bad.join("\n  ")
    );
}

/// F-GRIB-01. The level description stored with a dataset is built from ONE display string per level
/// type per model (the first one in the file). Every configured (parameter, level, value)
/// must come out as the text its own config entry declares, e.g. UGRD at 103/10 must be
/// "10 m above ground" even though TMP's 103 entry came first.
#[test]
fn finding_levels_stored_under_another_entrys_description() {
    set_config_dir();
    let mut bad = Vec::new();
    let mut checked = 0;
    for (model, yaml) in grib_models() {
        let tables = build_tables_for_model(&model);
        for param in yaml["parameters"].as_sequence().unwrap() {
            let Some(name) = param["name"].as_str() else {
                continue;
            };
            let Some(levels) = param.get("levels").and_then(|l| l.as_sequence()) else {
                continue;
            };
            for level in levels {
                // A layer entry (`layer_to:`, WX-120) is not named by the tables: its
                // display reaches the dataset through `IngestionFilter::select_layer`
                // (proved on the real NBM message in tests/message_selection.rs), and the
                // tables must go on describing its first surface as what it is.
                if level.get("layer_to").is_some() {
                    continue;
                }
                let Some(lc) = level.get("level_code").and_then(|v| v.as_u64()) else {
                    continue;
                };
                let Some(display) = level
                    .get("display")
                    .and_then(|d| d.as_str())
                    .or_else(|| level.get("display_template").and_then(|d| d.as_str()))
                else {
                    continue;
                };
                let mut values: Vec<u32> = Vec::new();
                if let Some(v) = level.get("value").and_then(|v| v.as_u64()) {
                    values.push(v as u32);
                }
                if let Some(vs) = level.get("values").and_then(|v| v.as_sequence()) {
                    values.extend(vs.iter().filter_map(|v| v.as_u64()).map(|v| v as u32));
                }
                if values.is_empty() {
                    values.push(0);
                }
                for v in values {
                    let want = display
                        .replace("{value_mb}", &(v / 100).to_string())
                        .replace("{value}", &v.to_string());
                    let got = tables.get_level_description(lc as u8, v);
                    checked += 1;
                    if got != want {
                        bad.push(format!(
                            "{model}: {name} level {lc} value {v}: config says '{want}', \
                             ingester stores '{got}'"
                        ));
                    }
                }
            }
        }
    }
    eprintln!("checked {checked} configured levels");
    assert!(
        bad.is_empty(),
        "{} level(s) are stored under a different description than configured:\n  {}",
        bad.len(),
        bad.join("\n  ")
    );
}

/// Every configured GRIB2 model builds a filter (valid_range present etc.).
#[test]
fn every_grib_model_config_builds_an_ingestion_filter() {
    set_config_dir();
    for (model, _) in grib_models() {
        let f = build_filter_for_model(&model);
        assert!(f.is_ok(), "{model}: {:?}", f.err());
    }
}

/// F-GRIB-01, end to end on a message. A real-format GRIB2 message "UGRD:10 m above ground"
/// (made with wgrib2) read through the GFS tables exactly as `ingest_grib2` does: the
/// filter accepts it (103/10 is configured), and the level text that becomes the catalog
/// `level` and the storage path is "2 m above ground".
#[test]
fn finding_gfs_10_m_wind_is_stored_as_2_m_above_ground() {
    set_config_dir();
    if std::process::Command::new("wgrib2")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("SKIPPED: wgrib2 not found on PATH");
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("verif_grib2_naming");
    std::fs::create_dir_all(&dir).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/gfswave/gfswave_20261025_12z_f006.grib2");
    let small = dir.join("small.grib2");
    let wind = dir.join("ugrd10m.grib2");
    let run = |args: &[&str]| {
        std::process::Command::new("wgrib2")
            .args(args)
            .output()
            .unwrap();
    };
    run(&[
        src.to_str().unwrap(),
        "-d",
        "1",
        "-ijsmall_grib",
        "1:4",
        "300:303",
        small.to_str().unwrap(),
    ]);
    run(&[
        small.to_str().unwrap(),
        "-set_var",
        "UGRD",
        "-set_lev",
        "10 m above ground",
        "-grib",
        wind.to_str().unwrap(),
    ]);
    let inv = String::from_utf8_lossy(
        &std::process::Command::new("wgrib2")
            .arg(&wind)
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    assert!(inv.contains(":UGRD:10 m above ground:"), "wgrib2: {inv}");

    let tables = build_tables_for_model("gfs");
    let filter = build_filter_for_model("gfs").unwrap();
    let mut reader =
        grib2_parser::Grib2Reader::new(bytes::Bytes::from(std::fs::read(&wind).unwrap()), tables);
    let m = reader.next_message().unwrap().unwrap();
    let pd = &m.product_definition;
    assert_eq!(pd.parameter_short_name, "UGRD");
    assert!(filter.should_ingest("UGRD", pd.level_type, pd.level_value));
    assert_eq!(
        pd.level_description,
        "10 m above ground",
        "wgrib2 inventory: {}",
        inv.trim()
    );
}
