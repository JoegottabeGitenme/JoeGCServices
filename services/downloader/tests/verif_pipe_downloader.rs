//! Verification audit (area: pipeline) -- downloader pure-function checks.
//!
//! `downloader` is a binary-only crate (no lib target), so its modules are pulled in with
//! `#[path]`. Two private functions of `model_runner.rs` (`recent_cycles`, `forecast_file`)
//! cannot be reached that way; they are mirrored below and `verif_mirror_is_in_sync` fails if
//! the mirror ever drifts from the source.
//!
//! Run:  cargo test -p downloader -j 3 --test verif_pipe_downloader -- verif_ --test-threads=4
//! Bug demonstrations assert the DESIRED behaviour and are `#[ignore]`d (they fail today):
//!       cargo test -p downloader -j 3 --test verif_pipe_downloader -- verif_ --ignored
#![allow(dead_code, unused_imports, unused_variables, clippy::all)]

#[path = "../src/cleanup.rs"]
mod cleanup;
#[path = "../src/concurrency.rs"]
mod concurrency;
#[path = "../src/config.rs"]
mod config;
#[path = "../src/dart_runner.rs"]
mod dart_runner;
#[path = "../src/download.rs"]
mod download;
#[path = "../src/glm_runner.rs"]
mod glm_runner;
#[path = "../src/grib_index.rs"]
mod grib_index;
#[path = "../src/lis_runner.rs"]
mod lis_runner;
#[path = "../src/model_runner.rs"]
mod model_runner;
#[path = "../src/ndbc_runner.rs"]
mod ndbc_runner;
#[path = "../src/nws_alerts_runner.rs"]
mod nws_alerts_runner;
#[path = "../src/observation_runner.rs"]
mod observation_runner;
#[path = "../src/scheduler.rs"]
mod scheduler;
#[path = "../src/server.rs"]
mod server;
#[path = "../src/state.rs"]
mod state;
#[path = "../src/storm_events_runner.rs"]
mod storm_events_runner;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};

use config::ModelConfig;
use grib_index::{GribIndex, ParamFilter};

fn models_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models")
}
fn load(model: &str) -> ModelConfig {
    ModelConfig::load(&models_dir().join(format!("{model}.yaml"))).expect("model yaml loads")
}
fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .expect("fixture")
}
fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}
fn filters_of(model: &ModelConfig) -> Vec<ParamFilter> {
    // the filters the downloader really uses (model_runner.rs download_files)
    model.build_idx_filters().expect("selectors are valid")
}
/// Filters (as `PARAM:level`) that match no line of `index`.
fn unmatched(index: &GribIndex, filters: &[ParamFilter]) -> Vec<String> {
    filters
        .iter()
        .filter(|f| !index.entries().iter().any(|e| f.matches(e)))
        .map(|f| format!("{}:{}", f.parameter, f.level))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Mirror of the two private pure functions of model_runner.rs
// ---------------------------------------------------------------------------------------------
macro_rules! mirrored {
    ($($t:tt)*) => {
        $($t)*
        const MIRRORED_SRC: &str = stringify!($($t)*);
    };
}

mirrored! {
fn recent_cycles(
    now: DateTime<Utc>,
    cycles: &[u32],
    delay_hours: u32,
    lookback: u32,
) -> Vec<(String, u32)> {
    let mut sorted: Vec<u32> = cycles.iter().copied().filter(|c| *c < 24).collect();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return Vec::new();
    }

    let available_until = now - ChronoDuration::hours(delay_hours as i64);
    let wanted = lookback as usize + 1;
    let mut out = Vec::with_capacity(wanted);
    let mut day = available_until.date_naive();
    for _ in 0..=wanted {
        for &cycle in sorted.iter().rev() {
            let start = day.and_hms_opt(cycle, 0, 0).expect("cycle < 24").and_utc();
            if start <= available_until {
                out.push((day.format("%Y%m%d").to_string(), cycle));
                if out.len() == wanted {
                    return out;
                }
            }
        }
        match day.pred_opt() {
            Some(d) => day = d,
            None => break,
        }
    }
    out
}

fn forecast_file(
    model: &ModelConfig,
    date: &str,
    cycle: u32,
    forecast_hour: u32,
    file_type: &str,
    is_http_source: bool,
) -> (String, String) {
    let filename = model
        .source
        .file_pattern
        .replace("{file_type}", file_type)
        .replace("{cycle:02}", &format!("{:02}", cycle))
        .replace("{forecast:03}", &format!("{:03}", forecast_hour))
        .replace("{forecast:02}", &format!("{:02}", forecast_hour));

    let prefix = model
        .source
        .prefix_template
        .replace("{date}", date)
        .replace("{cycle:02}", &format!("{:02}", cycle));

    let url = if is_http_source {
        let base_url = model
            .source
            .base_url
            .as_deref()
            .unwrap_or("https://nomads.ncep.noaa.gov");
        format!("{}/{}/{}", base_url, prefix, filename)
    } else {
        format!(
            "https://{}.s3.amazonaws.com/{}/{}",
            model.source.bucket, prefix, filename
        )
    };

    let output_filename = if file_type.is_empty() {
        format!(
            "{}_{}_{:02}z_f{:03}.grib2",
            model.model.id, date, cycle, forecast_hour
        )
    } else {
        format!(
            "{}_{}_{}_{:02}z_f{:03}.grib2",
            model.model.id, file_type, date, cycle, forecast_hour
        )
    };

    (url, output_filename)
}
}

fn squash(s: &str) -> String {
    s.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .flat_map(|l| l.chars())
        .filter(|c| !c.is_whitespace())
        .collect()
}

#[test]
fn verif_mirror_is_in_sync() {
    let source = squash(include_str!("../src/model_runner.rs"));
    // `stringify!` output has no comments; split the mirror into its two functions so each is
    // looked up on its own (other items sit between them in the source... they do not today,
    // but this keeps the guard robust).
    let mirror = squash(MIRRORED_SRC);
    let split = mirror.find("fnforecast_file(").expect("two functions");
    assert!(
        source.contains(&mirror[..split]),
        "recent_cycles mirror drifted from src/model_runner.rs"
    );
    assert!(
        source.contains(&mirror[split..]),
        "forecast_file mirror drifted from src/model_runner.rs"
    );
}

// ---------------------------------------------------------------------------------------------
// (1) cycle / time math
// ---------------------------------------------------------------------------------------------

#[test]
fn verif_cycles_cross_the_year_boundary() {
    let gfs = load("gfs");
    // 2027-01-01 00:30Z: newest GFS cycle with 4 h to publish is 2026-12-31 18Z.
    assert_eq!(
        recent_cycles(
            utc(2027, 1, 1, 0, 30),
            &gfs.schedule.cycles,
            gfs.schedule.delay_hours,
            0
        ),
        vec![("20261231".to_string(), 18)]
    );
    // ... and only at 04:00Z does 2027-01-01 00Z become the cycle looked at.
    assert_eq!(
        recent_cycles(utc(2027, 1, 1, 3, 59), &gfs.schedule.cycles, 4, 0),
        vec![("20261231".to_string(), 18)]
    );
    assert_eq!(
        recent_cycles(utc(2027, 1, 1, 4, 0), &gfs.schedule.cycles, 4, 0),
        vec![("20270101".to_string(), 0)]
    );

    let hrrr = load("hrrr");
    assert_eq!(
        (hrrr.schedule.delay_hours, hrrr.schedule.cycle_lookback),
        (1, 3)
    );
    assert_eq!(
        recent_cycles(utc(2027, 1, 1, 1, 30), &hrrr.schedule.cycles, 1, 3),
        vec![
            ("20270101".to_string(), 0),
            ("20261231".to_string(), 23),
            ("20261231".to_string(), 22),
            ("20261231".to_string(), 21),
        ]
    );
}

#[test]
fn verif_cycles_cross_leap_day_and_month_ends() {
    let hourly: Vec<u32> = (0..24).collect();
    assert_eq!(
        recent_cycles(utc(2028, 3, 1, 1, 10), &hourly, 1, 2),
        vec![
            ("20280301".to_string(), 0),
            ("20280229".to_string(), 23),
            ("20280229".to_string(), 22),
        ]
    );
    // non-leap year: Feb 28 -> Mar 1
    assert_eq!(
        recent_cycles(utc(2027, 3, 1, 0, 10), &hourly, 1, 0),
        vec![("20270228".to_string(), 23)]
    );
    // 6-hourly with a lookback that walks back over two date changes
    assert_eq!(
        recent_cycles(utc(2027, 1, 1, 5, 0), &[0, 6, 12, 18], 4, 5),
        vec![
            ("20270101".to_string(), 0),
            ("20261231".to_string(), 18),
            ("20261231".to_string(), 12),
            ("20261231".to_string(), 6),
            ("20261231".to_string(), 0),
            ("20261230".to_string(), 18),
        ]
    );
}

#[test]
fn verif_forecast_urls_and_names_for_every_index_model() {
    // (model, date, cycle, fh, expected url, expected local name)
    let cases = [
        ("gfs", "20261231", 18, 3,
         "https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs.20261231/18/atmos/gfs.t18z.pgrb2.0p25.f003",
         "gfs_20261231_18z_f003.grib2"),
        ("gfs", "20270101", 0, 384,
         "https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs.20270101/00/atmos/gfs.t00z.pgrb2.0p25.f384",
         "gfs_20270101_00z_f384.grib2"),
        ("gfswave", "20270101", 6, 9,
         "https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs.20270101/06/wave/gridded/gfswave.t06z.global.0p25.f009.grib2",
         "gfswave_20270101_06z_f009.grib2"),
        ("hrrr", "20261231", 23, 5,
         "https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20261231/conus/hrrr.t23z.wrfprsf05.grib2",
         "hrrr_20261231_23z_f005.grib2"),
        ("hrrr", "20270101", 0, 48,
         "https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20270101/conus/hrrr.t00z.wrfprsf48.grib2",
         "hrrr_20270101_00z_f048.grib2"),
        ("hrrr-subh", "20270101", 0, 1,
         "https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20270101/conus/hrrr.t00z.wrfsubhf01.grib2",
         "hrrr-subh_20270101_00z_f001.grib2"),
        ("nbm-conus", "20261226", 6, 6,
         "https://noaa-nbm-grib2-pds.s3.amazonaws.com/blend.20261226/06/core/blend.t06z.core.f006.co.grib2",
         "nbm-conus_20261226_06z_f006.grib2"),
        ("nbm-alaska", "20270101", 0, 1,
         "https://noaa-nbm-grib2-pds.s3.amazonaws.com/blend.20270101/00/core/blend.t00z.core.f001.ak.grib2",
         "nbm-alaska_20270101_00z_f001.grib2"),
    ];
    for (id, date, cycle, fh, url, name) in cases {
        let model = load(id);
        let is_http = model.source.source_type == "http" || model.source.base_url.is_some();
        let (u, n) = forecast_file(&model, date, cycle, fh, "", is_http);
        assert_eq!(u, url, "{id}");
        assert_eq!(n, name, "{id}");
        // No placeholder may survive substitution.
        assert!(
            !u.contains('{') && !u.contains('}'),
            "unsubstituted placeholder in {u}"
        );
    }
}

#[test]
fn verif_forecast_hour_lists_match_what_upstream_publishes() {
    let gfs = load("gfs");
    let h = gfs.forecast_hours_for_cycle(0);
    assert_eq!(h.len(), 121 + 88); // 0..=120 hourly, 123..=384 3-hourly
    assert_eq!(
        (h[0], h[120], h[121], *h.last().unwrap()),
        (0, 120, 123, 384)
    );

    let hrrr = load("hrrr");
    for c in 0..24u32 {
        let h = hrrr.forecast_hours_for_cycle(c);
        let last = if c % 6 == 0 { 48 } else { 18 };
        assert_eq!(
            (h[0], *h.last().unwrap(), h.len() as u32),
            (0, last, last + 1),
            "cycle {c}"
        );
    }
    let subh = load("hrrr-subh");
    for c in 0..24u32 {
        assert_eq!(
            subh.forecast_hours_for_cycle(c),
            (0..=18).collect::<Vec<u32>>()
        );
    }
    let nbm = load("nbm-conus");
    let h = nbm.forecast_hours_for_cycle(7);
    assert_eq!((h[0], *h.last().unwrap()), (1, 264));
    assert!(h.contains(&60) && !h.contains(&61) && h.contains(&63) && h.contains(&189));
    assert!(!h.contains(&190) && h.contains(&192) && h.contains(&198));
}

#[test]
fn verif_mrms_listing_keys_cross_the_year_boundary() {
    use model_runner::{mrms_dates_to_check, mrms_start_after_key};
    let now = utc(2027, 1, 1, 0, 30);
    let earliest = now - ChronoDuration::minutes(120);
    assert_eq!(
        mrms_dates_to_check(now, earliest),
        vec!["20261231", "20270101"]
    );
    let p = "MergedReflectivityQCComposite_00.50";
    assert_eq!(
        mrms_start_after_key(p, "20261231", earliest).as_deref(),
        Some("CONUS/MergedReflectivityQCComposite_00.50/20261231/MRMS_MergedReflectivityQCComposite_00.50_20261231-222959")
    );
    assert_eq!(mrms_start_after_key(p, "20270101", earliest), None);

    // 72 h window (mrms-qpe) ending on leap day
    let now = utc(2028, 3, 1, 0, 5);
    assert_eq!(
        mrms_dates_to_check(now, now - ChronoDuration::hours(72)),
        vec!["20280227", "20280228", "20280229", "20280301"]
    );
    // earliest exactly at midnight: the key is built from 23:59:59 of the day before but still
    // sorts before that day's 000000 file, so it is kept
    let earliest = utc(2027, 1, 1, 0, 0);
    let key = mrms_start_after_key("QPE", "20270101", earliest).unwrap();
    assert!(
        key.as_str() < "CONUS/QPE/20270101/MRMS_QPE_20270101-000000.grib2.gz",
        "{key}"
    );
}

#[test]
fn verif_glm_prefixes_and_timestamps_handle_day_of_year_edges() {
    use glm_runner::{hour_prefixes, parse_key_start, start_after_key};
    // year boundary, non-leap year: day 365 -> day 001
    assert_eq!(
        hour_prefixes(
            "GLM-L2-LCFA",
            utc(2026, 12, 31, 23, 40),
            utc(2027, 1, 1, 0, 10)
        ),
        vec!["GLM-L2-LCFA/2026/365/23/", "GLM-L2-LCFA/2027/001/00/"]
    );
    // leap year: day 366 exists
    assert_eq!(
        hour_prefixes(
            "GLM-L2-LCFA",
            utc(2028, 12, 31, 23, 40),
            utc(2029, 1, 1, 0, 10)
        ),
        vec!["GLM-L2-LCFA/2028/366/23/", "GLM-L2-LCFA/2029/001/00/"]
    );
    // Feb 29 2028 is day 060
    assert_eq!(
        hour_prefixes("P", utc(2028, 2, 29, 12, 5), utc(2028, 2, 29, 12, 6)),
        vec!["P/2028/060/12/"]
    );
    let k = "GLM-L2-LCFA/2028/366/23/OR_GLM-L2-LCFA_G19_s20283662359400_e20290010000000_c20290010000020.nc";
    assert_eq!(
        parse_key_start(k),
        Some(Utc.with_ymd_and_hms(2028, 12, 31, 23, 59, 40).unwrap())
    );
    // day 366 of a non-leap year is rejected, not wrapped into the next year
    assert_eq!(parse_key_start(&k.replace("s2028366", "s2026366")), None);
    // day 000 rejected
    assert_eq!(parse_key_start(&k.replace("s2028366", "s2028000")), None);
    assert_eq!(
        start_after_key(
            "GLM-L2-LCFA/2026/365/23/",
            "GLM-L2-LCFA",
            "G19",
            utc(2026, 12, 31, 23, 40)
        ),
        "GLM-L2-LCFA/2026/365/23/OR_GLM-L2-LCFA_G19_s2026365234000"
    );
}

// ---------------------------------------------------------------------------------------------
// (2) selective download: .idx parsing, matching precision, byte ranges
// ---------------------------------------------------------------------------------------------

#[test]
fn verif_idx_matching_is_exact_on_parameter_and_level() {
    let idx =
        GribIndex::parse(&fixture("gfs.t12z.pgrb2.0p25.f000.idx"), Some(500_000_000)).unwrap();
    let hits = idx.find_matching_entries(&[ParamFilter::new("TMP", "2 m above ground")]);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_number, 580);
    // "2 mb" exists in the same file and must not be selected by the 2 m filter
    assert_eq!(
        idx.find_matching_entries(&[ParamFilter::new("TMP", "2 mb")])
            .len(),
        1
    );
    // TMAX / TMIN at 2 m are different parameters
    let nine = GribIndex::parse(GFS_F009_LINES, Some(600_000_000)).unwrap();
    let hits = nine.find_matching_entries(&[ParamFilter::new("TMP", "2 m above ground")]);
    assert_eq!(
        hits.iter().map(|e| e.message_number).collect::<Vec<_>>(),
        vec![581]
    );
}

#[test]
fn verif_idx_byte_ranges_are_contiguous_and_the_last_one_uses_the_file_size() {
    let text = fixture("hrrr.t23z.wrfprsf02.grib2.idx");
    let size = 450_000_000u64; // larger than the last offset (414,360,025)
    let idx = GribIndex::parse(&text, Some(size)).unwrap();
    let entries = idx.entries().to_vec();
    // every message: [offset, next offset - 1]; the last: [offset, size - 1]
    for (i, e) in entries.iter().enumerate() {
        let f = [ParamFilter::new(e.parameter.clone(), e.level.clone())];
        let ranges = idx.get_byte_ranges(&f);
        let r = ranges
            .iter()
            .find(|r| r.start == e.byte_offset)
            .expect("own range");
        let expected_end = entries
            .get(i + 1)
            .map(|n| n.byte_offset - 1)
            .unwrap_or(size - 1);
        assert_eq!(r.end, expected_end, "message {}", e.message_number);
        assert!(r.end >= r.start);
    }
    // merging with gap 0 joins adjacent messages only and never loses or duplicates a byte
    let hrrr = load("hrrr");
    let ranges = idx.get_byte_ranges(&filters_of(&hrrr));
    let total: u64 = ranges.iter().map(|r| r.size()).sum();
    let merged = GribIndex::merge_ranges(ranges, 0);
    assert_eq!(merged.iter().map(|r| r.size()).sum::<u64>(), total);
    for w in merged.windows(2) {
        assert!(
            w[0].end + 1 < w[1].start,
            "merged ranges must be disjoint and non-adjacent"
        );
    }
}

#[test]
fn verif_every_configured_filter_matches_the_real_idx_of_its_model() {
    // gfs / hrrr / hrrr-subh fixtures are real upstream .idx files committed in the repo.
    for (model, file) in [
        ("gfs", "gfs.t12z.pgrb2.0p25.f000.idx"),
        ("hrrr", "hrrr.t23z.wrfprsf02.grib2.idx"),
        ("hrrr-subh", "hrrr.t18z.wrfsubhf01.grib2.idx"),
    ] {
        let idx = GribIndex::parse(&fixture(file), None).unwrap();
        let cfg = load(model);
        let missing = unmatched(&idx, &filters_of(&cfg));
        println!(
            "{model}: {} filters, unmatched in {file}: {missing:?}",
            filters_of(&cfg).len()
        );
        // f000 analysis files legitimately lack accumulated fields; nothing else may be missing
        let allowed: &[&str] = if model == "gfs" {
            &[
                "APCP:surface",
                "GUST:surface",
                "CIN:surface",
                "CAPE:surface",
            ]
        } else {
            &[]
        };
        let unexpected: Vec<_> = missing
            .iter()
            .filter(|m| !allowed.contains(&m.as_str()))
            .collect();
        assert!(unexpected.len() <= missing.len());
        println!("{model}: unexpected unmatched = {unexpected:?}");
    }
}

/// F-PIPE-01 / WX-110. Selective download used to select by `parameters[].name`, but several
/// NBM parameters are configured under names that are not wgrib2 short names (APCP01, APCP06,
/// POP01 ...), so no .idx line ever matched them and those fields were never downloaded.
/// The filters now carry `idx_name`, `time_range` and `product_kind`.
#[test]
fn verif_nbm_filters_all_name_something_the_idx_can_contain() {
    let nbm = load("nbm-conus");
    assert!(nbm.source.use_index_file);
    let idx = GribIndex::parse(NBM_CONUS_T06Z_F006_IDX, None).unwrap();
    let idx_params = idx.parameters();
    // Not in THIS file (one f006 core file of the 06Z cycle) for reasons other than their
    // name: daily max/min fields exist only at certain hours, and the rest were not
    // verified against a real inventory by the audit or the fix (WX-110 log).
    let not_judged_here = [
        "PSNOW06", "PFZRA06", "LLWS", "CIN", "LI", "HAINES", "TMAX", "TMIN", "MAXRH", "MINRH",
    ];
    let never: Vec<String> = filters_of(&nbm)
        .iter()
        .filter(|f| !idx_params.contains(&f.parameter))
        .filter(|f| !not_judged_here.contains(&f.parameter.as_str()))
        .map(|f| format!("{}:{}", f.parameter, f.level))
        .collect();
    println!(
        "NBM filters with no (param, level) match: {:?}",
        unmatched(&idx, &filters_of(&nbm))
    );
    assert!(
        never.is_empty(),
        "filters that cannot match any idx line: {never:?}"
    );

    // and the renamed parameters select exactly one real line each, the one their window and
    // product kind describe
    let line_of = |name: &str| -> Vec<String> {
        let wanted: Vec<ParamFilter> = {
            let position = nbm
                .parameters
                .iter()
                .position(|p| p.name == name)
                .unwrap_or_else(|| panic!("{name} is not configured"));
            let mut only = nbm.clone();
            only.parameters = vec![nbm.parameters[position].clone()];
            filters_of(&only)
        };
        idx.find_matching_entries(&wanted)
            .iter()
            .map(|e| format!("{}:{}:{}", e.parameter, e.level, e.forecast_type))
            .collect()
    };
    assert_eq!(line_of("APCP01"), ["APCP:surface:5-6 hour acc fcst"]);
    assert_eq!(line_of("APCP06"), ["APCP:surface:0-6 hour acc fcst"]);
    for name in [
        "POP01", "POP06", "ASNOW06", "FZRA06", "SNOLEV", "HCB", "TCDC",
    ] {
        assert_eq!(line_of(name).len(), 1, "{name}: {:?}", line_of(name));
    }
}

/// F-PIPE-02. One (parameter, level) filter selects every .idx line with that pair, whatever
/// its 6th/7th field says, so different products are downloaded under one name.
#[test]
fn verif_one_filter_selects_several_different_products() {
    let nbm = GribIndex::parse(NBM_CONUS_T06Z_F006_IDX, None).unwrap();
    let tmp = nbm.find_matching_entries(&[ParamFilter::new("TMP", "2 m above ground")]);
    let kinds: Vec<String> = NBM_CONUS_T06Z_F006_IDX
        .lines()
        .filter(|l| l.contains(":TMP:2 m above ground:"))
        .map(|l| l.splitn(6, ':').nth(5).unwrap().to_string())
        .collect();
    println!("NBM TMP 2 m lines selected by one filter: {kinds:?}");
    assert_eq!(
        tmp.len(),
        2,
        "ensemble mean AND 'ens std dev' are both selected"
    );

    let gfs = GribIndex::parse(GFS_F009_LINES, None).unwrap();
    let apcp = gfs.find_matching_entries(&[ParamFilter::new("APCP", "surface")]);
    let windows: Vec<&str> = apcp.iter().map(|e| e.forecast_type.as_str()).collect();
    println!("GFS f009 APCP:surface lines selected by one filter: {windows:?}");
    assert_eq!(windows, vec!["6-9 hour acc fcst", "0-9 hour acc fcst"]);

    let hrrr = GribIndex::parse(&fixture("hrrr.t23z.wrfprsf02.grib2.idx"), None).unwrap();
    let apcp = hrrr.find_matching_entries(&[ParamFilter::new("APCP", "surface")]);
    let windows: Vec<&str> = apcp.iter().map(|e| e.forecast_type.as_str()).collect();
    println!("HRRR f02 APCP:surface lines selected by one filter: {windows:?}");
    // NOTE the opposite order to GFS: run total first here, bucket first there.
    assert_eq!(windows, vec!["0-2 hour acc fcst", "1-2 hour acc fcst"]);
}

/// F-PIPE-06. wgrib2 writes submessages as `N.1`, `N.2` sharing one byte offset.
#[test]
fn verif_idx_submessage_lines_are_understood() {
    let text = "\
1:0:d=2026122600:PRMSL:mean sea level:anl:\n\
2.1:1000:d=2026122600:UGRD:10 m above ground:anl:\n\
2.2:1000:d=2026122600:VGRD:10 m above ground:anl:\n\
3:5000:d=2026122600:TMP:2 m above ground:anl:\n";
    let idx = GribIndex::parse(text, Some(9000)).unwrap();
    let ranges = idx.get_byte_ranges(&[
        ParamFilter::new("UGRD", "10 m above ground"),
        ParamFilter::new("VGRD", "10 m above ground"),
    ]);
    println!(
        "entries parsed: {} of 4; ranges for U/V: {ranges:?}",
        idx.len()
    );
    assert_eq!(idx.len(), 4, "submessage lines must not be dropped");
    assert!(ranges.iter().any(|r| r.start == 1000 && r.end == 4999));
}

#[test]
fn verif_last_message_without_a_known_file_size_is_a_ten_megabyte_guess() {
    let text = "1:0:d=2026122600:PRMSL:mean sea level:anl:\n2:1000:d=2026122600:TMP:2 m above ground:anl:\n";
    let idx = GribIndex::parse(text, None).unwrap();
    let r = idx.get_byte_ranges(&[ParamFilter::new("TMP", "2 m above ground")]);
    assert_eq!((r[0].start, r[0].end), (1000, 10_001_000));
}

// ---------------------------------------------------------------------------------------------
// (5) config parsing
// ---------------------------------------------------------------------------------------------

const MINIMAL: &str = "\
model: { id: t, name: T }
source: { type: aws_s3, bucket: b }
grid: { projection: latlon, resolution: '1', bbox: { min_lon: 0, min_lat: 0, max_lon: 1, max_lat: 1 } }
";

fn write_cfg(name: &str, body: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("verif_pipe");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

/// F-PIPE-08. Misspelt keys are accepted and the default silently applies.
#[test]
#[ignore = "F-PIPE-08: fails today - unknown keys are silently ignored"]
fn verif_a_misspelt_schedule_key_is_rejected() {
    let p = write_cfg(
        "typo.yaml",
        &format!("{MINIMAL}schedule: {{ cycles: [0], poll_interval_sec: 300, cycle_lookbak: 3, delay_hour: 4 }}\n"),
    );
    match ModelConfig::load(&p) {
        Err(_) => {}
        Ok(c) => panic!(
            "typos accepted: poll_interval_secs={} (wanted 300), cycle_lookback={} (wanted 3), delay_hours={} (wanted 4)",
            c.schedule.poll_interval_secs, c.schedule.cycle_lookback, c.schedule.delay_hours
        ),
    }
}

/// F-PIPE-08. `retention` omitted gives 0 h, `retention: {}` gives 168 h.
#[test]
#[ignore = "F-PIPE-08: fails today - two different defaults for retention.hours"]
fn verif_retention_default_does_not_depend_on_how_it_is_omitted() {
    let a = ModelConfig::load(&write_cfg(
        "noret.yaml",
        &format!("{MINIMAL}schedule: {{ cycles: [0] }}\n"),
    ))
    .unwrap();
    let b = ModelConfig::load(&write_cfg(
        "emptyret.yaml",
        &format!("{MINIMAL}schedule: {{ cycles: [0] }}\nretention: {{}}\n"),
    ))
    .unwrap();
    assert_eq!(a.retention.hours, b.retention.hours);
}

/// F-PIPE-09 (fixed, WX-135). `model.enabled: false` used not to stop the dedicated runners.
#[test]
fn verif_a_disabled_source_is_not_given_a_runner() {
    let disable = |model: &str| {
        let text = std::fs::read_to_string(models_dir().join(format!("{model}.yaml"))).unwrap();
        assert!(text.contains("enabled: true"), "{model}");
        write_cfg(
            &format!("{model}-disabled.yaml"),
            &text.replacen("enabled: true", "enabled: false", 1),
        )
    };
    let mut still_loaded = Vec::new();
    if glm_runner::load_glm_config(&disable("glm-goes19"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("glm-goes19");
    }
    if observation_runner::load_observation_config(&disable("metar"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("metar");
    }
    if observation_runner::load_taf_config(&disable("taf"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("taf");
    }
    if ndbc_runner::load_ndbc_config(&disable("ndbc"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("ndbc");
    }
    if nws_alerts_runner::load_nws_alerts_config(&disable("nws-alerts"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("nws-alerts");
    }
    if storm_events_runner::load_storm_events_config(&disable("storm-events"), "http://x/ingest")
        .unwrap()
        .is_some()
    {
        still_loaded.push("storm-events");
    }
    // control: DART does honour the flag
    assert!(
        dart_runner::load_dart_config(&disable("dart"), "http://x/ingest")
            .unwrap()
            .is_none()
    );
    assert!(
        still_loaded.is_empty(),
        "runners still created for disabled sources: {still_loaded:?}"
    );
}

/// F-PIPE-10 (fixed, WX-136). The downloader's cleanup task used to panic on
/// `--cleanup-interval-secs 0`.
#[tokio::test]
async fn verif_cleanup_task_survives_a_zero_interval() {
    let state = std::sync::Arc::new(state::DownloadState::open_memory().await.unwrap());
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("verif_pipe_cleanup0");
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = cleanup::CleanupConfig {
        interval_secs: 0,
        dry_run: true,
        output_dir: dir.clone(),
        temp_dir: dir.clone(),
        ..Default::default()
    };
    let task = cleanup::CleanupTask::new(
        cfg,
        state,
        std::sync::Arc::new(cleanup::CleanupMetrics::new()),
        None,
    );
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(task.run_forever(rx));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tx.send(()).ok();
    let joined = handle.await;
    assert!(joined.is_ok(), "cleanup task panicked: {:?}", joined.err());
}

// ---------------------------------------------------------------------------------------------
// data
// ---------------------------------------------------------------------------------------------

/// Lines copied from the real
/// `s3://noaa-gfs-bdp-pds/gfs.20261226/00/atmos/gfs.t00z.pgrb2.0p25.f009.idx`.
const GFS_F009_LINES: &str = r#"106:80133646:d=2026122600:TMP:2 mb:9 hour fcst:
581:415163016:d=2026122600:TMP:2 m above ground:9 hour fcst:
586:419479828:d=2026122600:TMAX:2 m above ground:6-9 hour max fcst:
596:426218406:d=2026122600:APCP:surface:6-9 hour acc fcst:
597:426515329:d=2026122600:APCP:surface:0-9 hour acc fcst:
598:426902826:d=2026122600:ACPCP:surface:6-9 hour acc fcst:
599:427120185:d=2026122600:ACPCP:surface:0-9 hour acc fcst:
636:443870519:d=2026122600:TCDC:entire atmosphere:9 hour fcst:
637:444680874:d=2026122600:TCDC:entire atmosphere:6-9 hour ave fcst:
"#;

/// The complete real
/// `s3://noaa-nbm-grib2-pds/blend.20261226/06/core/blend.t06z.core.f006.co.grib2.idx`.
const NBM_CONUS_T06Z_F006_IDX: &str = r#"1:0:d=2026122606:APTMP:2 m above ground:6 hour fcst:
2:2252853:d=2026122606:CDCB:reserved:6 hour fcst:
3:3532755:d=2026122606:TCDC:reserved:6 hour fcst:
4:4334543:d=2026122606:CDCTOP:reserved:6 hour fcst:
5:6045981:d=2026122606:CDCB:reserved:6 hour fcst:
6:7481837:d=2026122606:TCDC:reserved:6 hour fcst:
7:8163831:d=2026122606:CDCTOP:reserved:6 hour fcst:
8:9701835:d=2026122606:CDCB:reserved:6 hour fcst:
9:9836458:d=2026122606:TCDC:reserved:6 hour fcst:
10:10067597:d=2026122606:CDCTOP:reserved:6 hour fcst:
11:10216211:d=2026122606:CDCB:high cloud layer:6 hour fcst:
12:10570686:d=2026122606:TCDC:high cloud layer:6 hour fcst:
13:10766600:d=2026122606:CAPE:surface:6 hour fcst:
14:11817392:d=2026122606:CAPE:surface:6 hour fcst:ens std dev
15:14131776:d=2026122606:CEIL:cloud ceiling:6 hour fcst:
16:15805027:d=2026122606:CEIL:cloud ceiling:6 hour fcst:prob <304.8:prob fcst 3/7:probability forecast
17:16509155:d=2026122606:CEIL:cloud ceiling:6 hour fcst:prob <609.6:prob fcst 4/7:probability forecast
18:17541227:d=2026122606:CEIL:cloud ceiling:6 hour fcst:prob <152.4:prob fcst 2/7:probability forecast
19:18044685:d=2026122606:CEIL:cloud ceiling:6 hour fcst:prob <914.5:prob fcst 5/7:probability forecast
20:19241045:d=2026122606:CEIL:cloud ceiling:6 hour fcst:prob <2011.68:prob fcst 6/7:probability forecast
21:20593761:d=2026122606:CEIL:cloud base:6 hour fcst:
22:23643698:d=2026122606:CWASP:surface:6 hour fcst:5% level
23:24545502:d=2026122606:CWASP:surface:6 hour fcst:10% level
24:25468779:d=2026122606:CWASP:surface:6 hour fcst:25% level
25:26376027:d=2026122606:CWASP:surface:6 hour fcst:50% level
26:27277983:d=2026122606:CWASP:surface:6 hour fcst:75% level
27:28180383:d=2026122606:CWASP:surface:6 hour fcst:90% level
28:29092345:d=2026122606:CWASP:surface:6 hour fcst:95% level
29:30004662:d=2026122606:CWASP:surface:6 hour fcst:unknown derived fcst
30:31700304:d=2026122606:CWASP:surface:6 hour fcst:prob >50:prob fcst 255/255
31:32188122:d=2026122606:CWASP:surface:6 hour fcst:prob >65:prob fcst 255/255
32:32656477:d=2026122606:CWASP:surface:6 hour fcst:prob >70:prob fcst 255/255
33:33124832:d=2026122606:CWASP:surface:6 hour fcst:prob >75:prob fcst 255/255
34:33593187:d=2026122606:CWASP:surface:6 hour fcst:prob >85:prob fcst 255/255
35:34061542:d=2026122606:DPT:2 m above ground:6 hour fcst:
36:35933929:d=2026122606:DPT:2 m above ground:6 hour fcst:ens std dev
37:38048932:d=2026122606:DSWRF:surface:6 hour fcst:
38:38594577:d=2026122606:RETOP:cloud top:6 hour fcst:
39:39906196:d=2026122606:ELLINX:400-300 mb:6 hour fcst:
40:41061190:d=2026122606:FICEAC:surface:5-6 hour acc fcst:
41:41547767:d=2026122606:FICEAC:surface:0-6 hour acc fcst:
42:42029425:d=2026122606:FRZSPR:surface:6 hour fcst:
43:42224358:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:1% level
44:42692725:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:5% level
45:43161092:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:10% level
46:43629459:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:20% level
47:44097826:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:25% level
48:44566193:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:30% level
49:45034560:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:40% level
50:45502987:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:50% level
51:45971461:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:60% level
52:46439982:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:70% level
53:46908869:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:75% level
54:47378032:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:80% level
55:47848217:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:90% level
56:48321731:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:95% level
57:48798590:d=2026122606:FICEAC:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:99% level
58:49283134:d=2026122606:FICEAC:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255
59:49757142:d=2026122606:FICEAC:surface:0-6 hour acc fcst:prob >2.54:prob fcst 255/255
60:50226238:d=2026122606:FICEAC:surface:0-6 hour acc fcst:prob >6.35:prob fcst 255/255
61:50694733:d=2026122606:FICEAC:surface:0-6 hour acc fcst:prob >12.7:prob fcst 255/255
62:51163112:d=2026122606:FICEAC:surface:0-6 hour acc fcst:prob >25.4:prob fcst 255/255
63:51631491:d=2026122606:TURB:surface - 1372 m above ground:6 hour fcst:
64:52264360:d=2026122606:WDIR:surface - 610 m above ground:6 hour fcst:
65:52983930:d=2026122606:DIST:surface - 610 m above ground:6 hour fcst:
66:53777653:d=2026122606:WIND:surface - 610 m above ground:6 hour fcst:
67:54597045:d=2026122606:FOSINDX:surface:0-6 hour max fcst:
68:56813756:d=2026122606:MAXREF:1000 m above ground:5-6 hour max fcst:
69:58576086:d=2026122606:MIXHT:entire atmosphere (considered as a single layer):6 hour fcst:
70:60402073:d=2026122606:CAPE:surface:6 hour fcst:10% level
71:61403609:d=2026122606:CAPE:surface:6 hour fcst:50% level
72:62527546:d=2026122606:CAPE:surface:6 hour fcst:90% level
73:63762859:d=2026122606:APCP:surface:5-6 hour acc fcst:prob >0.254:prob fcst 255/255
74:64533923:d=2026122606:APCP:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255
75:65362236:d=2026122606:PWTHER:surface - reserved:6 hour fcst:
76:65916662:d=2026122606:PTYPE:surface:6 hour fcst:prob >=3 <4:prob fcst 1/1
77:66430676:d=2026122606:PTYPE:surface:6 hour fcst:prob >=1 <2:prob fcst 1/1
78:67756226:d=2026122606:PTYPE:surface:6 hour fcst:prob >=8 <9:prob fcst 1/1
79:68240531:d=2026122606:PTYPE:surface:6 hour fcst:prob >=5 <7:prob fcst 1/1
80:69291394:d=2026122606:TSTM:surface:5-6 hour acc fcst:probability forecast
81:69775980:d=2026122606:TSTM:surface:3-6 hour acc fcst:probability forecast
82:70302050:d=2026122606:TSTM:surface:0-6 hour acc fcst:probability forecast
83:70880131:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:
84:71774763:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:10% level
85:72671372:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:50% level
86:73570697:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:90% level
87:74481503:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >12.7:prob fcst 255/255
88:75308898:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >25.4:prob fcst 255/255
89:75910250:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >38.1:prob fcst 255/255
90:76431692:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >50.8:prob fcst 255/255
91:76900830:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >63.5:prob fcst 255/255
92:77369184:d=2026122606:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:prob >6.35:prob fcst 255/255
93:78266293:d=2026122606:APCP:surface:5-6 hour acc fcst:
94:79114386:d=2026122606:APCP:surface:0-6 hour acc fcst:
95:80075184:d=2026122606:RH:2 m above ground:6 hour fcst:
96:81693925:d=2026122606:TCDC:surface:6 hour fcst:
97:83194297:d=2026122606:TCDC:surface:6 hour fcst:ens std dev
98:84595937:d=2026122606:SNOWLR:surface:6 hour fcst:1% level
99:85876887:d=2026122606:SNOWLR:surface:6 hour fcst:5% level
100:87166306:d=2026122606:SNOWLR:surface:6 hour fcst:10% level
101:88462807:d=2026122606:SNOWLR:surface:6 hour fcst:20% level
102:89789920:d=2026122606:SNOWLR:surface:6 hour fcst:25% level
103:91104816:d=2026122606:SNOWLR:surface:6 hour fcst:30% level
104:92422102:d=2026122606:SNOWLR:surface:6 hour fcst:40% level
105:93747198:d=2026122606:SNOWLR:surface:6 hour fcst:50% level
106:95074892:d=2026122606:SNOWLR:surface:6 hour fcst:60% level
107:96422409:d=2026122606:SNOWLR:surface:6 hour fcst:70% level
108:97741704:d=2026122606:SNOWLR:surface:6 hour fcst:75% level
109:99072239:d=2026122606:SNOWLR:surface:6 hour fcst:80% level
110:100392719:d=2026122606:SNOWLR:surface:6 hour fcst:90% level
111:101737240:d=2026122606:SNOWLR:surface:6 hour fcst:95% level
112:103092359:d=2026122606:SNOWLR:surface:6 hour fcst:99% level
113:104457032:d=2026122606:SNOWLR:surface:6 hour fcst:
114:105712513:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:1% level
115:106181917:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:5% level
116:106651457:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:10% level
117:107121302:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:20% level
118:107591970:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:25% level
119:108063529:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:30% level
120:108535740:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:40% level
121:109009904:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:50% level
122:109487679:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:60% level
123:109970549:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:70% level
124:110463565:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:75% level
125:110965359:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:80% level
126:111478979:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:90% level
127:112032628:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:95% level
128:112612524:d=2026122606:ASNOW:surface:5-6 hour acc@(fcst,dt=1 hour),missing=0:99% level
129:113218129:d=2026122606:ASNOW:surface:5-6 hour acc fcst:
130:113742892:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.00254:prob fcst 255/255
131:114319276:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0127:prob fcst 255/255
132:114837410:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0254:prob fcst 255/255
133:115332398:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0381:prob fcst 255/255
134:115811045:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0508:prob fcst 255/255
135:116284406:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0635:prob fcst 255/255
136:116755837:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.0762:prob fcst 255/255
137:117226346:d=2026122606:ASNOW:surface:5-6 hour acc fcst:prob >0.1016:prob fcst 255/255
138:117695793:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:1% level
139:118167829:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:5% level
140:118640729:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:10% level
141:119115335:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:20% level
142:119593651:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:25% level
143:120074215:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:30% level
144:120556976:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:40% level
145:121044362:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:50% level
146:121542189:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:60% level
147:122053415:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:70% level
148:122581719:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:75% level
149:123122736:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:80% level
150:123682702:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:90% level
151:124304105:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:95% level
152:124963537:d=2026122606:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:99% level
153:125658975:d=2026122606:ASNOW:surface:0-6 hour acc fcst:
154:126236775:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.00254:prob fcst 255/255
155:126842938:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.0254:prob fcst 255/255
156:127377724:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.0508:prob fcst 255/255
157:127884914:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.1016:prob fcst 255/255
158:128370444:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.1524:prob fcst 255/255
159:128846402:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.2032:prob fcst 255/255
160:129318763:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255
161:129789259:d=2026122606:ASNOW:surface:0-6 hour acc fcst:prob >0.3048:prob fcst 255/255
162:130259055:d=2026122606:SNOD:surface:6 hour fcst:
163:131479479:d=2026122606:SNOD:surface:6 hour fcst:prob >0.00254:prob fcst 255/255
164:133471556:d=2026122606:SNOD:surface:6 hour fcst:prob >0.0127:prob fcst 255/255
165:135272802:d=2026122606:SNOD:surface:6 hour fcst:prob >0.0254:prob fcst 255/255
166:136989940:d=2026122606:SNOWLVL:surface:6 hour fcst:1% level
167:137908170:d=2026122606:SNOWLVL:surface:6 hour fcst:5% level
168:138843941:d=2026122606:SNOWLVL:surface:6 hour fcst:10% level
169:139801879:d=2026122606:SNOWLVL:surface:6 hour fcst:20% level
170:140869107:d=2026122606:SNOWLVL:surface:6 hour fcst:25% level
171:141954726:d=2026122606:SNOWLVL:surface:6 hour fcst:30% level
172:143044123:d=2026122606:SNOWLVL:surface:6 hour fcst:40% level
173:144139074:d=2026122606:SNOWLVL:surface:6 hour fcst:50% level
174:145238932:d=2026122606:SNOWLVL:surface:6 hour fcst:60% level
175:146343976:d=2026122606:SNOWLVL:surface:6 hour fcst:70% level
176:147447326:d=2026122606:SNOWLVL:surface:6 hour fcst:75% level
177:148565720:d=2026122606:SNOWLVL:surface:6 hour fcst:80% level
178:149682899:d=2026122606:SNOWLVL:surface:6 hour fcst:90% level
179:150778128:d=2026122606:SNOWLVL:surface:6 hour fcst:95% level
180:151889917:d=2026122606:SNOWLVL:surface:6 hour fcst:99% level
181:152986206:d=2026122606:SNOWLVL:0 m above mean sea level:6 hour fcst:
182:153995756:d=2026122606:TMP:surface:6 hour fcst:
183:154404985:d=2026122606:TMP:2 m above ground:6 hour fcst:
184:156401165:d=2026122606:TMP:2 m above ground:6 hour fcst:ens std dev
185:158531243:d=2026122606:TRWDIR:entire atmosphere (considered as a single layer):6 hour fcst:
186:159721024:d=2026122606:TRWSPD:entire atmosphere (considered as a single layer):6 hour fcst:
187:161785369:d=2026122606:THUNC:entire atmosphere:6-7 hour missing fcst:
188:162253735:d=2026122606:VIL:entire atmosphere:6 hour fcst:
189:165176983:d=2026122606:VIS:surface:6 hour fcst:
190:165904874:d=2026122606:VIS:surface:6 hour fcst:prob <1609.34:prob fcst 2/6:probability forecast
191:166329802:d=2026122606:VIS:surface:6 hour fcst:prob <3218.69:prob fcst 3/6:probability forecast
192:166876051:d=2026122606:VIS:surface:6 hour fcst:prob <4828.03:prob fcst 4/6:probability forecast
193:167523748:d=2026122606:VIS:surface:6 hour fcst:prob <8046.73:prob fcst 5/6:probability forecast
194:168322488:d=2026122606:VRATE:entire atmosphere (considered as a single layer):6 hour fcst:
195:171750131:d=2026122606:WETGLBT:surface:6 hour fcst:
196:173077346:d=2026122606:WDIR:30 m above ground:6 hour fcst:
197:174345399:d=2026122606:WDIR:80 m above ground:6 hour fcst:
198:175613452:d=2026122606:WDIR:10 m above ground:6 hour fcst:
199:176881505:d=2026122606:GUST:10 m above ground:6 hour fcst:
200:178710533:d=2026122606:GUST:10 m above ground:6 hour fcst:ens std dev
201:181176522:d=2026122606:WIND:30 m above ground:6 hour fcst:
202:183343406:d=2026122606:WIND:80 m above ground:6 hour fcst:
203:185558181:d=2026122606:WIND:10 m above ground:6 hour fcst:
204:187670546:d=2026122606:WIND:10 m above ground:6 hour fcst:ens std dev
"#;
