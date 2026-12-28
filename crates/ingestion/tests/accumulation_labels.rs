//! WX-111: the accumulation window of a stored field is labelled explicitly.
//!
//! OWNER DECISION: keep NOAA's raw values, say which window they cover. Real messages of the
//! 2026-12-26 00Z runs (`fixtures/real/`), real `config/models/*.yaml`.

use std::path::Path;

use bytes::Bytes;
use grib2_parser::Grib2Reader;
use ingestion::tables::{build_filter_for_model, build_tables_for_model};
use ingestion::{plan_messages, statistical_window_json};

fn set_config_dir() {
    std::env::set_var(
        "CONFIG_DIR",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
    );
}

/// `statistical_window` of every dataset `model` would store from `fixture`, by parameter.
fn stored_windows(model: &str, fixture: &str) -> Vec<(String, serde_json::Value)> {
    set_config_dir();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real")
        .join(fixture);
    let data = Bytes::from(std::fs::read(path).unwrap());
    let filter = build_filter_for_model(model).unwrap();
    let plan = plan_messages(data.clone(), build_tables_for_model(model), &filter);
    let mut reader = Grib2Reader::new(data, build_tables_for_model(model));
    let mut out = Vec::new();
    let mut ordinal = 0;
    while let Some(m) = reader.next_message().unwrap() {
        if let Some(planned) = plan.chosen.get(&ordinal) {
            // exactly what ingest_grib2 annotates: the chosen message's own time range
            if let Some(range) = &m.product_definition.time_range {
                out.push((planned.param.clone(), statistical_window_json(range)));
            }
        }
        ordinal += 1;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn window_of<'a>(windows: &'a [(String, serde_json::Value)], param: &str) -> &'a serde_json::Value {
    &windows
        .iter()
        .find(|(p, _)| p == param)
        .unwrap_or_else(|| panic!("{param} not stored: {windows:?}"))
        .1
}

#[test]
fn hrrr_apcp_is_labelled_as_the_run_total() {
    let w = stored_windows("hrrr", "hrrr_20261226_00z_f06_apcp.grib2");
    let apcp = window_of(&w, "APCP");
    assert_eq!(apcp["label"], "0-6 hour accumulation");
    assert_eq!(apcp["process"], "accumulation");
    assert_eq!(apcp["start_minutes"], 0);
    assert_eq!(apcp["end_minutes"], 360);
    assert_eq!(apcp["since_run_start"], true);
}

#[test]
fn gfs_apcp_is_labelled_as_the_bucket_since_the_last_six_hourly_reset() {
    let w = stored_windows("gfs", "gfs_20261226_00z_f009_apcp.grib2");
    let apcp = window_of(&w, "APCP");
    assert_eq!(apcp["label"], "6-9 hour accumulation");
    assert_eq!(apcp["length_minutes"], 180);
    assert_eq!(apcp["since_run_start"], false);
}

#[test]
fn nbm_windows_and_averages_are_labelled_too() {
    let w = stored_windows("nbm-conus", "nbm_co_20261226_00z_f006_sel.grib2");
    assert_eq!(window_of(&w, "APCP01")["label"], "5-6 hour accumulation");
    assert_eq!(window_of(&w, "APCP06")["label"], "0-6 hour accumulation");
    assert_eq!(window_of(&w, "POP06")["label"], "0-6 hour accumulation");
    // an instantaneous field has no window
    assert!(w.iter().all(|(p, _)| p != "TMP"));
}

#[test]
fn model_configs_say_which_window_apcp_is() {
    for (model, words) in [("gfs", "6-hourly"), ("hrrr", "run total")] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/models")
            .join(format!("{model}.yaml"));
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let apcp = yaml["parameters"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|p| p["name"].as_str() == Some("APCP"))
            .unwrap();
        let description = apcp["description"].as_str().unwrap();
        assert!(
            description.contains(words) && description.contains("accumulated"),
            "{model}: {description}"
        );
        assert!(apcp.get("time_range").is_some(), "{model}: window pinned");
    }
}
