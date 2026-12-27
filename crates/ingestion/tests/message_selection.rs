//! Which message of a GRIB2 file becomes which dataset (WX-108, WX-110, WX-112), proved on
//! REAL NOAA messages with the REAL `config/models/*.yaml`.
//!
//! The fixtures in `tests/fixtures/real/` are messages of the 2026-12-26 00Z GFS, HRRR and
//! NBM CONUS runs, cut to 12 x 10 grid points with wgrib2 (see the README there). Each file
//! keeps the messages in the order of the original file. No Docker, no network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use grib2_parser::{Grib2Reader, Grib2Tables, ProductKind};
use ingestion::plan_messages;
use ingestion::tables::{build_filter_for_model, build_tables_for_model};

fn set_config_dir() {
    // Process-wide and identical in every test of this binary.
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

/// The messages of a fixture, each as its own byte string, in file order.
fn messages(name: &str) -> Vec<Bytes> {
    let data = Bytes::from(std::fs::read(fixture(name)).unwrap());
    let mut reader = Grib2Reader::new(data, Arc::new(Grib2Tables::new()));
    let mut out = Vec::new();
    while let Some(m) = reader.next_message().unwrap() {
        out.push(m.raw_data.clone());
    }
    assert!(!out.is_empty(), "{name} has no messages");
    out
}

fn concat(parts: &[Bytes]) -> Bytes {
    let mut v = Vec::new();
    for p in parts {
        v.extend_from_slice(p);
    }
    Bytes::from(v)
}

/// wgrib2-style words for a message: `level:time:product`.
fn describe(m: &grib2_parser::Grib2Message) -> String {
    let pd = &m.product_definition;
    let time = match pd.time_range {
        None => format!("{} hour fcst", pd.lead_minutes / 60),
        Some(r) => format!(
            "{}-{} hour {} fcst",
            r.start_minutes / 60,
            r.end_minutes / 60,
            ["ave", "acc", "max", "min"][r.process as usize]
        ),
    };
    let product = match &pd.product {
        ProductKind::Deterministic => String::new(),
        ProductKind::DerivedEnsemble { derived_type: 2 } => "ens std dev".to_string(),
        ProductKind::Probability {
            probability_type: 1,
            upper_limit,
            ..
        } => format!("prob >{upper_limit}"),
        other => format!("{other:?}"),
    };
    format!("{}:{time}:{product}", pd.level_description)
}

/// What the ingester would store from `data` for `model`: (parameter name, message words),
/// sorted by parameter name.
fn stored(model: &str, data: Bytes) -> Vec<(String, String)> {
    set_config_dir();
    let tables = build_tables_for_model(model);
    let filter = build_filter_for_model(model).unwrap();
    let plan = plan_messages(data.clone(), tables.clone(), &filter);
    let mut reader = Grib2Reader::new(data, tables);
    let mut out = Vec::new();
    let mut ordinal = 0;
    while reader.has_more() {
        // an unreadable stretch is passed over, as the ingester does
        let Ok(Some(m)) = reader.next_message() else {
            continue;
        };
        if let Some(planned) = plan.chosen.get(&ordinal) {
            out.push((planned.param.clone(), describe(&m)));
        }
        ordinal += 1;
    }
    out.sort();
    out
}

/// WX-117. Padding, a damaged message and a truncated tail do not end the file: every
/// readable message around them is still ingested.
#[test]
fn messages_after_padding_or_a_damaged_message_are_still_ingested() {
    let msgs = messages("gfs_20261226_00z_f006_sel.grib2");
    let want = stored("gfs", concat(&msgs));
    assert_eq!(want.len(), 4);

    let mut damaged = msgs[0].to_vec(); // REFC: its end marker is gone
    let n = damaged.len();
    damaged[n - 4..].copy_from_slice(b"XXXX");
    let mut truncated = msgs[2].to_vec(); // PWAT, cut in half
    truncated.truncate(truncated.len() / 2);

    let mut file = Vec::new();
    file.extend_from_slice(b"\r\r\n000 \r\nLTHA98 KWBC 260000\r\r\n"); // a bulletin header
    file.extend_from_slice(&msgs[0]);
    file.extend_from_slice(&[0u8; 7]); // padding
    file.extend_from_slice(&damaged);
    file.extend_from_slice(&msgs[1]);
    file.extend_from_slice(&msgs[2]);
    file.extend_from_slice(&msgs[3]);
    file.extend_from_slice(&msgs[4]);
    file.extend_from_slice(&truncated);
    assert_eq!(stored("gfs", Bytes::from(file)), want);
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// GFS f009 has `APCP:surface:6-9 hour acc` (the 6-hourly bucket) and `APCP:surface:0-9 hour
/// acc` (the run total). gfs.yaml pins the bucket; the choice is by window, not file order.
#[test]
fn gfs_apcp_is_the_six_hourly_bucket_whatever_the_file_order() {
    let msgs = messages("gfs_20261226_00z_f009_apcp.grib2");
    assert_eq!(msgs.len(), 2);
    let want = pairs(&[("APCP", "surface:6-9 hour acc fcst:")]);
    assert_eq!(stored("gfs", concat(&msgs)), want);
    let reversed: Vec<Bytes> = msgs.iter().rev().cloned().collect();
    assert_eq!(
        stored("gfs", concat(&reversed)),
        want,
        "run total first in the file"
    );
    // the run total alone is not the configured window: nothing is stored under APCP
    assert_eq!(stored("gfs", msgs[1].clone()), pairs(&[]));
}

/// HRRR f06 has `0-6 hour acc` (run total) and `5-6 hour acc`. hrrr.yaml pins the run total.
#[test]
fn hrrr_apcp_is_the_run_total_whatever_the_file_order() {
    let msgs = messages("hrrr_20261226_00z_f06_apcp.grib2");
    assert_eq!(msgs.len(), 2);
    let want = pairs(&[("APCP", "surface:0-6 hour acc fcst:")]);
    assert_eq!(stored("hrrr", concat(&msgs)), want);
    let reversed: Vec<Bytes> = msgs.iter().rev().cloned().collect();
    assert_eq!(stored("hrrr", concat(&reversed)), want);
    assert_eq!(
        stored("hrrr", msgs[1].clone()),
        pairs(&[]),
        "the hourly amount is never stored as the run total"
    );
}

/// The NBM core file lists the probability of precipitation (`APCP ... prob >0.254`, percent)
/// BEFORE the amount, and an `ens std dev` twin after TMP and TCDC. None of those may be
/// stored under a deterministic parameter's name, in either file order.
#[test]
fn nbm_probability_and_spread_fields_are_never_stored_as_the_quantity() {
    let msgs = messages("nbm_co_20261226_00z_f006_sel.grib2");
    assert_eq!(msgs.len(), 9);
    for order in ["file", "reversed"] {
        let data = if order == "file" {
            concat(&msgs)
        } else {
            concat(&msgs.iter().rev().cloned().collect::<Vec<_>>())
        };
        let got = stored("nbm-conus", data);
        for (name, words) in &got {
            let deterministic_name =
                !(name.starts_with("POP") || name.starts_with("PTSTM") || name.ends_with("_SD"));
            if deterministic_name {
                assert!(
                    !words.contains("prob") && !words.contains("std dev"),
                    "{order} order: {name} would be filled from '{words}'"
                );
            }
        }
        let tmp: Vec<_> = got.iter().filter(|(n, _)| n == "TMP").collect();
        assert_eq!(
            tmp,
            [&(
                "TMP".to_string(),
                "2 m above ground:6 hour fcst:".to_string()
            )],
            "{order} order"
        );
    }
}

/// WX-109. A stratospheric temperature field (a real-format `TMP:10 mb` message whose values
/// are 180-200 K, made with wgrib2) keeps every value: the range applied is the one of
/// gfs.yaml's pressure-level TMP block, not the surface block's [220, 330].
#[test]
fn gfs_stratospheric_temperature_is_not_masked_by_the_surface_range() {
    if std::process::Command::new("wgrib2")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("SKIPPED: wgrib2 not found on PATH");
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("message_selection");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("tmp_10mb.grib2");
    let status = std::process::Command::new("wgrib2")
        .arg(fixture("gfs_20261226_00z_f006_sel.grib2"))
        .args(["-d", "2", "-set_var", "TMP", "-set_lev", "10 mb"])
        // UGRD (a few m/s) -> 190 K + u: 180..200 K
        .args(["-rpn", "190:+", "-grib_out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(status.status.success());

    set_config_dir();
    let data = Bytes::from(std::fs::read(&out).unwrap());
    let tables = build_tables_for_model("gfs");
    let filter = build_filter_for_model("gfs").unwrap();
    let plan = plan_messages(data.clone(), tables.clone(), &filter);
    let planned = plan.chosen.get(&0).expect("TMP at 10 mb is configured");
    assert_eq!(planned.param, "TMP");
    let range = planned.valid_range.expect("valid_range");

    let m = Grib2Reader::new(data, tables)
        .next_message()
        .unwrap()
        .unwrap();
    assert_eq!(m.product_definition.level_description, "10 mb");
    let values = m.unpack_data().unwrap();
    assert_eq!(values.len(), 120);
    assert!(
        values.iter().all(|v| (170.0..220.0).contains(v)),
        "{values:?}"
    );
    let masked = values.iter().filter(|v| !range.is_valid(**v)).count();
    assert_eq!(
        masked, 0,
        "{masked} of 120 stratospheric temperatures fall outside [{}, {}]",
        range.min, range.max
    );
}

/// WX-110. The NBM names that are not wgrib2 names (APCP01/APCP06/POP01/POP06 share GRIB2
/// code 0/1/8) each get their own real message: the amount by its window, the probability of
/// precipitation by its probability template, in file order and reversed.
#[test]
fn nbm_synthetic_names_are_filled_from_their_own_messages() {
    let msgs = messages("nbm_co_20261226_00z_f006_sel.grib2");
    let want = pairs(&[
        ("APCP01", "surface:5-6 hour acc fcst:"),
        ("APCP06", "surface:0-6 hour acc fcst:"),
        ("POP01", "surface:5-6 hour acc fcst:prob >0.254"),
        ("POP06", "surface:0-6 hour acc fcst:prob >0.254"),
        // NBM publishes total cloud cover at the surface level, not "entire atmosphere"
        ("TCDC", "surface:6 hour fcst:"),
        ("TMP", "2 m above ground:6 hour fcst:"),
        // TSTM 5-6 h is in the file, but PTSTM12 is the 12 h window: nothing is stored
    ]);
    assert_eq!(stored("nbm-conus", concat(&msgs)), want);
    let reversed: Vec<Bytes> = msgs.iter().rev().cloned().collect();
    assert_eq!(stored("nbm-conus", concat(&reversed)), want);
}

/// WX-110. Ice accumulation is FICEAC (0/1/228) and the snow level SNOWLVL (NCEP local
/// 0/19/236) at "0 m above mean sea level" in the real file; both were configured under
/// codes that occur nowhere in it.
#[test]
fn nbm_ice_accumulation_and_snow_level_match_the_real_messages() {
    let got = stored(
        "nbm-conus",
        concat(&messages("nbm_co_20261226_00z_f006_more.grib2")),
    );
    assert!(
        got.contains(&(
            "FZRA06".to_string(),
            "surface:0-6 hour acc fcst:".to_string()
        )),
        "{got:?}"
    );
    assert!(
        got.contains(&("SNOLEV".to_string(), "surface:6 hour fcst:".to_string())),
        "{got:?}"
    );
}

/// WX-120. NBM low-level wind shear is WIND (0/2/1) over the LAYER "surface - 610 m above
/// ground" (second fixed surface 103 / 610). The config entry names that second surface
/// with `layer_to`, so the real message is stored as LLWS under a level name that says it
/// is a layer, and nothing else at the surface can be taken for it.
#[test]
fn nbm_low_level_wind_shear_is_the_wind_over_the_surface_to_610_m_layer() {
    set_config_dir();
    let data = concat(&messages("nbm_co_20261226_00z_f006_more.grib2"));
    let tables = build_tables_for_model("nbm-conus");
    let filter = build_filter_for_model("nbm-conus").unwrap();

    // the real message: both fixed surfaces as wgrib2 prints them
    let mut reader = Grib2Reader::new(data.clone(), tables.clone());
    let mut llws_ordinal = None;
    let mut ordinal = 0;
    while let Some(m) = reader.next_message().unwrap() {
        let pd = &m.product_definition;
        if (pd.parameter_category, pd.parameter_number) == (2, 1) {
            assert_eq!(m.indicator.discipline, 0);
            assert_eq!((pd.level_type, pd.level_value), (1, 0));
            let second = pd.second_level.expect("a layer");
            assert_eq!((second.level_type, second.raw_value), (103, 610));
            assert_eq!(pd.product, ProductKind::Deterministic);
            llws_ordinal = Some(ordinal);
        }
        ordinal += 1;
    }
    let llws_ordinal = llws_ordinal.expect("the fixture holds the LLWS wind message");

    let plan = plan_messages(data, tables, &filter);
    let planned = plan.chosen.get(&llws_ordinal).expect("LLWS is ingested");
    assert_eq!(planned.param, "LLWS");
    assert_eq!(planned.units, "m/s");
    assert_eq!(
        planned.level.as_deref(),
        Some("surface - 610 m above ground"),
        "the stored level name says it is the layer"
    );
    // every other dataset of the file keeps the message's own level description
    for (ordinal, other) in &plan.chosen {
        assert_eq!(other.level.is_some(), *ordinal == llws_ordinal, "{other:?}");
    }

    // only that layer: the same code at the surface (no second surface), or over another
    // layer, is not LLWS; plain 10 m wind is still WIND
    let det = ProductKind::Deterministic;
    let name = |level: (u8, u32), second| {
        filter
            .select_layer((0, 2, 1), level.0, level.1, second, &det, None)
            .map(|s| (s.name.to_string(), s.level_name.map(str::to_string)))
    };
    assert_eq!(
        name((1, 0), Some((103, 610))),
        Some((
            "LLWS".to_string(),
            Some("surface - 610 m above ground".to_string())
        ))
    );
    assert_eq!(name((1, 0), None), None);
    assert_eq!(name((1, 0), Some((103, 1000))), None);
    assert_eq!(name((1, 0), Some((100, 610))), None);
    assert_eq!(name((103, 610), None), None, "the old, wrong identity");
    assert_eq!(name((103, 10), None), Some(("WIND".to_string(), None)));
}

/// WX-110. NBM's precipitation-type probabilities are four PTYPE (0/1/19) messages with a
/// two-sided probability template (type 2, `prob >=5 <7` ...), instantaneous at the valid
/// time. Each becomes its own honestly named parameter, in file order and reversed, and
/// the real values are percentages.
#[test]
fn nbm_precipitation_type_probabilities_are_told_apart_by_their_range() {
    set_config_dir();
    let msgs = messages("nbm_ptype_prob_8x8.grib2");
    assert_eq!(msgs.len(), 4);
    let tables = build_tables_for_model("nbm-conus");
    let filter = build_filter_for_model("nbm-conus").unwrap();

    // (lower limit, upper limit) of each real message -> the name it must be stored under
    let name_of = |limits: (f64, f64)| match limits {
        (l, u) if (l, u) == (1.0, 2.0) => "PTYPE_RAIN",
        (l, u) if (l, u) == (3.0, 4.0) => "PTYPE_FZRA",
        (l, u) if (l, u) == (5.0, 7.0) => "PTYPE_SNOW",
        (l, u) if (l, u) == (8.0, 9.0) => "PTYPE_ICEP",
        other => panic!("unexpected limits {other:?}"),
    };
    for order in [msgs.clone(), msgs.iter().rev().cloned().collect()] {
        let data = concat(&order);
        let plan = plan_messages(data.clone(), tables.clone(), &filter);
        assert_eq!(plan.chosen.len(), 4, "{:?}", plan.chosen);
        let mut reader = Grib2Reader::new(data, tables.clone());
        let mut ordinal = 0;
        let mut seen = Vec::new();
        while let Some(m) = reader.next_message().unwrap() {
            let pd = &m.product_definition;
            assert_eq!(
                (
                    m.indicator.discipline,
                    pd.parameter_category,
                    pd.parameter_number
                ),
                (0, 1, 19)
            );
            assert_eq!((pd.level_type, pd.second_level), (1, None));
            assert!(pd.time_range.is_none(), "instantaneous, not a window");
            assert_eq!(pd.lead_minutes, 360);
            let ProductKind::Probability {
                probability_type,
                lower_limit,
                upper_limit,
            } = pd.product
            else {
                panic!("not a probability: {:?}", pd.product);
            };
            assert_eq!(probability_type, 2, "between the limits");
            let planned = &plan.chosen[&ordinal];
            assert_eq!(planned.param, name_of((lower_limit, upper_limit)));
            assert_eq!(planned.units, "%");
            assert_eq!(planned.level, None);
            let range = planned.valid_range.expect("a valid range");
            assert_eq!((range.min, range.max), (0.0, 100.0));
            // real values of the cut-out: percentages
            let values = m.unpack_data().unwrap();
            assert_eq!(values.len(), 64);
            assert!(
                values.iter().all(|v| (0.0..=100.0).contains(v)),
                "{values:?}"
            );
            seen.push(planned.param.clone());
            ordinal += 1;
        }
        seen.sort();
        assert_eq!(
            seen,
            ["PTYPE_FZRA", "PTYPE_ICEP", "PTYPE_RAIN", "PTYPE_SNOW"]
        );
    }

    // the retired names are gone from every NBM model config
    for model in ["nbm-conus", "nbm-alaska"] {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../config/models")
                .join(format!("{model}.yaml")),
        )
        .unwrap();
        assert!(!text.contains("name: PSNOW06") && !text.contains("name: PFZRA06"));
        for name in ["PTYPE_SNOW", "PTYPE_FZRA", "PTYPE_RAIN", "PTYPE_ICEP"] {
            assert!(text.contains(&format!("name: {name}\n")), "{model}: {name}");
        }
    }
}

/// WX-112, WX-107 and WX-108 on five real GFS f006 messages: REFC and TCDC are level type 10
/// in the file ("entire atmosphere"), PWAT is type 200 ("... considered as a single layer");
/// TCDC comes twice (instantaneous and a 0-6 hour average) and the instantaneous one is kept;
/// 10 m wind keeps its own level name.
#[test]
fn gfs_entire_atmosphere_fields_and_ten_metre_wind_are_ingested() {
    let msgs = messages("gfs_20261226_00z_f006_sel.grib2");
    assert_eq!(msgs.len(), 5);
    let want = pairs(&[
        ("PWAT", "entire atmosphere:6 hour fcst:"),
        ("REFC", "entire atmosphere:6 hour fcst:"),
        ("TCDC", "entire atmosphere:6 hour fcst:"),
        ("UGRD", "10 m above ground:6 hour fcst:"),
    ]);
    assert_eq!(stored("gfs", concat(&msgs)), want);
    let reversed: Vec<Bytes> = msgs.iter().rev().cloned().collect();
    assert_eq!(
        stored("gfs", concat(&reversed)),
        want,
        "the 0-6 hour average of TCDC first in the file"
    );
}

/// WX-118. The row order of a decoded grid is what the message's scanning mode says, and
/// the real HRRR and NBM messages have the flag the ingester's projection branches have
/// always assumed: south first (0x40 / 0x50).
///
/// (The GFS fixtures cannot show the real flag: full GFS messages are 0x00, north first -
/// wgrib2 prints "input WE:NS" for them - but `wgrib2 -ijsmall_grib`, which cut the fixtures,
/// writes its output south to north. They are checked for being what wgrib2 wrote.)
#[test]
fn real_messages_declare_the_row_order_each_model_is_stored_with() {
    for (file, south_first) in [
        ("gfs_20261226_00z_f006_sel.grib2", true),
        ("gfs_20261226_00z_f009_apcp.grib2", true),
        ("hrrr_20261226_00z_f06_apcp.grib2", true),
        ("nbm_co_20261226_00z_f006_sel.grib2", true),
    ] {
        let data = Bytes::from(std::fs::read(fixture(file)).unwrap());
        let mut reader = Grib2Reader::new(data, Arc::new(Grib2Tables::new()));
        while let Some(m) = reader.next_message().unwrap() {
            let scan = m.grid_definition.scanning_mode;
            assert_eq!(
                scan & 0x40 != 0,
                south_first,
                "{file}: scanning mode {scan:#04x}"
            );
            assert_eq!(scan & 0xA0, 0, "{file}: -i or column-major scanning");
        }
    }
}
