//! WX-002: grid-relative U/V are rotated to earth-relative at ingest.
//!
//! Proved on REAL HRRR messages (2026-12-26 00Z f06, `UGRD`/`VGRD` at 850 mb cut from the
//! north-east corner of the grid and at 10 m above ground cut from the north-west corner,
//! see `fixtures/real/README.md`) against what `wgrib2 -new_grid_winds earth` makes of the
//! very same messages (`hrrr_20261226_00z_f06_uv.wgrib2_earth.txt`).
//!
//! The test drives the two pieces `ingest_grib2` itself uses, in the same order: the
//! planning pass (`plan_messages`, which pairs the components) and `WindStage`, which every
//! message of the storing pass goes through before it is masked and written.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use grib2_parser::{Grib2Message, Grib2Reader};
use ingestion::tables::{build_filter_for_model, build_tables_for_model};
use ingestion::wind::{Staged, WindStage};
use ingestion::{plan_messages, MessagePlan};

fn set_config_dir() {
    std::env::set_var(
        "CONFIG_DIR",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
    );
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real")
        .join(name)
}

fn read_messages(data: &Bytes) -> Vec<Grib2Message> {
    let mut reader = Grib2Reader::new(data.clone(), build_tables_for_model("hrrr"));
    let mut out = Vec::new();
    while let Some(m) = reader.next_message().unwrap() {
        out.push(m);
    }
    out
}

fn plan(data: &Bytes) -> MessagePlan {
    let filter = build_filter_for_model("hrrr").unwrap();
    plan_messages(data.clone(), build_tables_for_model("hrrr"), &filter)
}

/// What the storing pass would write: (ordinal, parameter, values), for chosen messages.
fn staged_values(data: &Bytes) -> (Vec<(usize, String, Vec<f32>)>, Vec<String>) {
    let plan = plan(data);
    let mut stage = WindStage::new(plan.wind.clone());
    let mut stored = Vec::new();
    let mut skipped = Vec::new();
    for (ordinal, message) in read_messages(data).into_iter().enumerate() {
        let ready = match stage.accept(ordinal, message) {
            Staged::NotWind(m) => {
                let values = m.unpack_data().unwrap();
                vec![(ordinal, *m, values)]
            }
            Staged::Held => continue,
            Staged::Ready(pair) => pair,
            Staged::Skipped(reason) => {
                skipped.push(format!("{ordinal}: {reason}"));
                continue;
            }
        };
        for (ordinal, _message, values) in ready {
            if let Some(planned) = plan.chosen.get(&ordinal) {
                stored.push((ordinal, planned.param.clone(), values));
            }
        }
    }
    assert!(stage.left_over().is_empty());
    (stored, skipped)
}

/// `wgrib2 -no_header -text`: one value per line, message after message.
fn wgrib2_earth_values(points_per_message: usize) -> Vec<Vec<f32>> {
    let text =
        std::fs::read_to_string(fixture("hrrr_20261226_00z_f06_uv.wgrib2_earth.txt")).unwrap();
    let all: Vec<f32> = text
        .split_whitespace()
        .map(|t| t.parse().unwrap())
        .collect();
    all.chunks(points_per_message).map(|c| c.to_vec()).collect()
}

#[test]
fn the_parser_exposes_the_component_flag_and_the_projection_of_real_hrrr() {
    set_config_dir();
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_uv.grib2")).unwrap());
    let messages = read_messages(&data);
    assert_eq!(messages.len(), 4);
    for m in &messages {
        let g = &m.grid_definition;
        // wgrib2: "Lambert Conformal: (12 x 10) input WE:SN output WE:SN res 8", winds(grid)
        assert_eq!(g.grid_template, 30);
        assert_eq!(g.resolution_and_component_flags, 8);
        assert!(g.uv_is_grid_relative());
        match g.projection {
            Some(grib2_parser::GridProjection::LambertConformal {
                lov_deg,
                lad_deg,
                latin1_deg,
                latin2_deg,
                dx_m,
                dy_m,
                ..
            }) => {
                assert_eq!(
                    (lov_deg, lad_deg, latin1_deg, latin2_deg, dx_m, dy_m),
                    (262.5, 38.5, 38.5, 38.5, 3000.0, 3000.0)
                );
            }
            other => panic!("not Lambert: {other:?}"),
        }
    }
    // Lat1/Lon1 of the two cut-outs, as wgrib2 -grid prints them
    match messages[0].grid_definition.projection.unwrap() {
        grib2_parser::GridProjection::LambertConformal {
            lat1_deg, lon1_deg, ..
        } => {
            assert!((lat1_deg - 47.568147).abs() < 1e-6, "{lat1_deg}");
            assert!((lon1_deg - 298.101221).abs() < 1e-6, "{lon1_deg}");
        }
        _ => unreachable!(),
    }
    // a latitude/longitude grid (GFS) is earth-relative: wgrib2 prints winds(N/S)
    let gfs = Bytes::from(std::fs::read(fixture("gfs_20261226_00z_f006_sel.grib2")).unwrap());
    let mut reader = Grib2Reader::new(gfs, build_tables_for_model("gfs"));
    while let Some(m) = reader.next_message().unwrap() {
        assert_eq!(m.grid_definition.grid_template, 0);
        assert!(!m.grid_definition.uv_is_grid_relative());
    }
}

#[test]
fn hrrr_wind_is_stored_as_wgrib2_new_grid_winds_earth_gives_it() {
    set_config_dir();
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_uv.grib2")).unwrap());
    let plan = plan(&data);
    // UGRD and VGRD of each level are paired with each other
    assert_eq!(plan.chosen.len(), 4, "{:?}", plan.chosen);
    assert_eq!(plan.wind.partner.get(&0), Some(&1));
    assert_eq!(plan.wind.partner.get(&1), Some(&0));
    assert_eq!(plan.wind.partner.get(&2), Some(&3));
    assert_eq!(plan.wind.partner.get(&3), Some(&2));
    assert!(plan.wind.unpaired.is_empty());

    let (stored, skipped) = staged_values(&data);
    assert!(skipped.is_empty(), "{skipped:?}");
    let names: Vec<(usize, &str)> = stored.iter().map(|(o, p, _)| (*o, p.as_str())).collect();
    assert_eq!(
        names,
        [(0, "UGRD"), (1, "VGRD"), (2, "UGRD"), (3, "VGRD")],
        "both halves are stored, in file order"
    );

    let raw: Vec<Vec<f32>> = read_messages(&data)
        .iter()
        .map(|m| m.unpack_data().unwrap())
        .collect();
    let earth = wgrib2_earth_values(120);
    assert_eq!(earth.len(), 4);
    let mut largest_change = 0.0f32;
    for (ordinal, param, values) in &stored {
        let reference = &earth[*ordinal];
        assert_eq!(values.len(), reference.len());
        for (k, (got, want)) in values.iter().zip(reference).enumerate() {
            // wgrib2 repacks its output to the 1/16 m/s of the input: half a step + rounding
            assert!(
                (got - want).abs() < 0.04,
                "message {ordinal} ({param}) point {k}: stored {got}, wgrib2 earth-relative {want}"
            );
            largest_change = largest_change.max((raw[*ordinal][k] - got).abs());
        }
    }
    // and the rotation is not a no-op here: the corners of the HRRR grid are ~20 degrees off
    assert!(largest_change > 3.0, "largest change {largest_change} m/s");
}

#[test]
fn rotation_changes_direction_by_the_convergence_and_keeps_the_speed() {
    set_config_dir();
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_uv.grib2")).unwrap());
    let raw: Vec<Vec<f32>> = read_messages(&data)
        .iter()
        .map(|m| m.unpack_data().unwrap())
        .collect();
    let (stored, _) = staged_values(&data);
    // (U ordinal, V ordinal, expected rotation of the direction in degrees: n * (lon - LoV),
    // n = sin(38.5 deg); NE cut-out is near 61.9 W, NW cut-out near 133.7 W)
    for (u, v, expected) in [(0usize, 1usize, 22.2f64), (2, 3, -22.5)] {
        let mut checked = 0;
        for k in 0..120 {
            let (ug, vg) = (raw[u][k] as f64, raw[v][k] as f64);
            let (ue, ve) = (stored[u].2[k] as f64, stored[v].2[k] as f64);
            assert!((ug.hypot(vg) - ue.hypot(ve)).abs() < 1e-3, "speed is kept");
            if ug.hypot(vg) < 2.0 {
                continue;
            }
            // angle of the vector, counter-clockwise from east; rotating the axes by +g
            // turns the vector's angle by -g
            let mut turned = (vg.atan2(ug) - ve.atan2(ue)).to_degrees();
            if turned > 180.0 {
                turned -= 360.0;
            }
            if turned < -180.0 {
                turned += 360.0;
            }
            assert!(
                (turned - expected).abs() < 0.5,
                "pair ({u},{v}) point {k}: turned {turned}, expected about {expected}"
            );
            checked += 1;
        }
        assert!(
            checked > 20,
            "pair ({u},{v}): only {checked} points with wind"
        );
    }
}

#[test]
fn a_component_without_its_partner_is_not_stored_unrotated() {
    set_config_dir();
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_uv.grib2")).unwrap());
    let messages = read_messages(&data);
    // UGRD 850 mb, VGRD 850 mb, UGRD 10 m: the last has no VGRD 10 m
    let mut bytes = Vec::new();
    for m in &messages[..3] {
        bytes.extend_from_slice(&m.raw_data);
    }
    let data = Bytes::from(bytes);
    let plan = plan(&data);
    assert_eq!(plan.wind.unpaired.iter().copied().collect::<Vec<_>>(), [2]);
    let (stored, skipped) = staged_values(&data);
    let ordinals: Vec<usize> = stored.iter().map(|(o, _, _)| *o).collect();
    assert_eq!(
        ordinals,
        [0, 1],
        "the complete pair is stored, the orphan is not"
    );
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(skipped[0].starts_with("2:"), "{skipped:?}");
}

#[test]
fn levels_are_not_mixed_and_file_order_does_not_matter() {
    set_config_dir();
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_uv.grib2")).unwrap());
    let messages = read_messages(&data);
    let (in_order, _) = staged_values(&data);
    // V before U, and the two levels interleaved: U10 V850 V10 U850
    let order = [2usize, 1, 3, 0];
    let mut bytes = Vec::new();
    for &i in &order {
        bytes.extend_from_slice(&messages[i].raw_data);
    }
    let shuffled = Bytes::from(bytes);
    let plan = plan(&shuffled);
    assert_eq!(plan.wind.partner.get(&0), Some(&2), "U 10 m with V 10 m");
    assert_eq!(plan.wind.partner.get(&1), Some(&3), "V 850 with U 850");
    let (stored, skipped) = staged_values(&shuffled);
    assert!(skipped.is_empty());
    assert_eq!(stored.len(), 4);
    for (ordinal, param, values) in &stored {
        let original = order[*ordinal];
        assert_eq!(param, &in_order[original].1);
        assert_eq!(values, &in_order[original].2, "message {original}");
    }
}

#[test]
fn fields_that_are_not_grid_relative_vectors_pass_through_untouched() {
    set_config_dir();
    // HRRR scalars on the same Lambert grid (APCP), and nothing to pair
    let data = Bytes::from(std::fs::read(fixture("hrrr_20261226_00z_f06_apcp.grib2")).unwrap());
    let plan = plan(&data);
    assert!(plan.wind.partner.is_empty() && plan.wind.unpaired.is_empty());
    let (stored, skipped) = staged_values(&data);
    assert!(skipped.is_empty());
    let raw = read_messages(&data);
    for (ordinal, _, values) in &stored {
        assert_eq!(values, &raw[*ordinal].unpack_data().unwrap());
    }
    // GFS UGRD on a latitude/longitude grid is earth-relative already: no pairing, so a lone
    // UGRD (as in this fixture) is still ingested
    let gfs = Bytes::from(std::fs::read(fixture("gfs_20261226_00z_f006_sel.grib2")).unwrap());
    let filter = build_filter_for_model("gfs").unwrap();
    let plan = plan_messages(gfs, build_tables_for_model("gfs"), &filter);
    assert!(plan.chosen.values().any(|d| d.param == "UGRD"));
    assert!(plan.wind.partner.is_empty() && plan.wind.unpaired.is_empty());
    let _ = Arc::new(());
}
