//! Verification audit (Dec 2026), area `grib2`: differential tests of `grib2-parser`
//! against `wgrib2` (the reference GRIB2 decoder).
//!
//! Every test shells out to `/usr/bin/wgrib2`; when it is not installed the test prints
//! `SKIPPED` and passes. Derived inputs (other packings, statistical time ranges, other
//! levels, sub-messages) are produced with wgrib2 from the checked-in fixtures and written
//! under `CARGO_TARGET_TMPDIR`.
//!
//! Run: `cargo test -p grib2-parser -j 3 --test verif_grib2_wgrib2 -- --test-threads=4`
//!
//! Tests whose name starts with `finding_` are EXPECTED TO FAIL today: each one proves a
//! finding of `.verification/findings/grib2.md` (the F-GRIB id is in the test's doc comment).

use bytes::Bytes;
use grib2_parser::{Grib2Message, Grib2Reader, Grib2Tables};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const WGRIB2: &str = "wgrib2";
/// wgrib2's "undefined" marker in binary output.
const UNDEF: f32 = 9.999e20;
/// Serialises creation of the cached derived files (tests run on several threads).
static GEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn gen_lock() -> std::sync::MutexGuard<'static, ()> {
    GEN.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------------------

fn have_wgrib2() -> bool {
    let ok = Command::new(WGRIB2).arg("-version").output().is_ok();
    if !ok {
        eprintln!("SKIPPED: wgrib2 not found on PATH");
    }
    ok
}

fn wg(args: &[&str]) -> String {
    let out = Command::new(WGRIB2)
        .args(args)
        .output()
        .expect("run wgrib2");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn repo_crates() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn tmp_dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("verif_grib2");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Every small GRIB2 file checked into the repository's test directories.
fn fixtures() -> Vec<PathBuf> {
    let c = repo_crates();
    let mut v = vec![
        c.join("grib2-parser/testdata/gfs_sample.grib2"),
        c.join("grib2-parser/testdata/mrms_refl.grib2"),
        c.join("grib2-parser/testdata/seamless_hsr.grib2"),
        c.join("ingestion/tests/fixtures/gfswave/gfswave_20261025_12z_f006.grib2"),
        c.join("ingestion/tests/fixtures/hrrr/hrrr_20261009_23z_f002.grib2"),
        c.join("ingestion/tests/fixtures/hrrr/hrrr_20261104_12z_f006_sbt124_small.grib2"),
        c.join("ingestion/tests/fixtures/hrrr-subh/hrrr-subh_20261011_18z_f000.grib2"),
        c.join("ingestion/tests/fixtures/hrrr-subh/hrrr-subh_20261011_18z_f001.grib2"),
        c.join("ingestion/tests/fixtures/hrrr-subh/hrrr-subh_20261011_18z_f002.grib2"),
        c.join("ingestion/tests/fixtures/hrrr-subh/hrrr-subh_20261104_12z_f002_sbt124_small.grib2"),
        // real NOAA messages of 2026-12-26 00Z cut to 12x10 points (fixtures/real/README.md)
        c.join("ingestion/tests/fixtures/real/gfs_20261226_00z_f006_sel.grib2"),
        c.join("ingestion/tests/fixtures/real/gfs_20261226_00z_f009_apcp.grib2"),
        c.join("ingestion/tests/fixtures/real/hrrr_20261226_00z_f06_apcp.grib2"),
        c.join("ingestion/tests/fixtures/real/nbm_co_20261226_00z_f006_sel.grib2"),
    ];
    v.retain(|f| f.exists());
    assert!(!v.is_empty(), "no fixtures found");
    v
}

fn gfswave() -> PathBuf {
    repo_crates().join("ingestion/tests/fixtures/gfswave/gfswave_20261025_12z_f006.grib2")
}

/// A 60x41 piece of the GFS-Wave significant wave height field (322 undefined land points),
/// simple packing + bitmap, WE:SN. The seed of every derived file.
fn wave_small() -> PathBuf {
    let _g = gen_lock();
    let out = tmp_dir().join("wave_small.grib2");
    if !out.exists() {
        let t = tmp_dir().join(format!("wave_small.{}.tmp", std::process::id()));
        wg(&[
            p(&gfswave()),
            "-d",
            "1",
            "-ijsmall_grib",
            "1:60",
            "300:340",
            p(&t),
        ]);
        std::fs::rename(&t, &out).unwrap();
    }
    out
}

/// `wgrib2 <seed> <args...> -grib_out <name>` (or `-grib` when `copy` is set), cached.
fn derive(name: &str, seed: &Path, args: &[&str], copy: bool) -> PathBuf {
    let _g = gen_lock();
    let out = tmp_dir().join(name);
    if !out.exists() {
        let t = tmp_dir().join(format!("{name}.{}.tmp", std::process::id()));
        let mut a: Vec<&str> = vec![p(seed)];
        a.extend_from_slice(args);
        a.push(if copy { "-grib" } else { "-grib_out" });
        a.push(p(&t));
        wg(&a);
        assert!(t.exists(), "wgrib2 did not produce {name}");
        std::fs::rename(&t, &out).unwrap();
    }
    out
}

fn read_all(path: &Path) -> Vec<Grib2Message> {
    let data = std::fs::read(path).unwrap();
    let mut r = Grib2Reader::new(Bytes::from(data), Arc::new(Grib2Tables::new()));
    let mut v = Vec::new();
    while let Some(m) = r.next_message().unwrap_or_else(|e| panic!("{path:?}: {e}")) {
        v.push(m);
    }
    v
}

/// What wgrib2 says about one field.
#[derive(Debug, Default, Clone)]
struct Inv {
    ref_time: String,
    start_ft: String,
    end_ft: String,
    disc: u8,
    cat: u8,
    num: u8,
    lvl1_type: u8,
    lvl1_value: Option<f64>,
    lvl2_type: u8,
    lvl2_value: Option<f64>,
    nx: u32,
    ny: u32,
    scan: u8,
    ndata: usize,
    undef: usize,
    min: f64,
    max: f64,
    mean: f64,
    pdt: u16,
    ftime: String,
}

fn lvl(field: &str) -> (u8, Option<f64>) {
    // lvl1=(103,2,0,2)  /  lvl2=(255,missing,missing,missing)
    let inner = field
        .split_once("=(")
        .unwrap()
        .1
        .trim_end_matches(')')
        .to_string();
    let mut it = inner.split(',');
    let t: u8 = it.next().unwrap().parse().unwrap();
    let v = it.next().unwrap().parse::<f64>().ok();
    (t, v)
}

fn inventory(path: &Path) -> Vec<Inv> {
    let mut args = vec![
        p(path),
        "-T",
        "-start_FT",
        "-end_FT",
        "-varX",
        "-lvl",
        "-nxny",
        "-flag_table_3.4",
        "-pdt",
        "-ftime",
        "-stats",
    ];
    let mut txt = wg(&args);
    if txt.trim().is_empty() {
        // The two synthetic fixtures of this crate (gfs_sample, mrms_refl) declare scanning
        // mode 0x40 (south to north) with La1 > La2; wgrib2 aborts on "-stats" with
        // "lat1 and lat2 inconsistent with scan order, bad grid definition" (F-GRIB-16).
        args.pop();
        txt = wg(&args);
    }
    let mut out = Vec::new();
    for line in txt.lines() {
        if !line.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let mut inv = Inv::default();
        let fields: Vec<&str> = line.split(':').collect();
        for f in &fields {
            if let Some(v) = f.strip_prefix("D=") {
                inv.ref_time = v.to_string();
            } else if let Some(v) = f.strip_prefix("start_FT=") {
                inv.start_ft = v.to_string();
            } else if let Some(v) = f.strip_prefix("end_FT=") {
                inv.end_ft = v.to_string();
            } else if f.starts_with("var") && f.contains('_') {
                let n: Vec<u16> = f[3..].split('_').map(|x| x.parse().unwrap()).collect();
                inv.disc = n[0] as u8;
                inv.cat = n[4] as u8;
                inv.num = n[5] as u8;
            } else if f.starts_with("lvl1=") {
                (inv.lvl1_type, inv.lvl1_value) = lvl(f);
            } else if f.starts_with("lvl2=") {
                (inv.lvl2_type, inv.lvl2_value) = lvl(f);
            } else if f.starts_with('(') && f.contains(" x ") {
                let s = f.trim_matches(|c| c == '(' || c == ')');
                let (a, b) = s.split_once(" x ").unwrap();
                inv.nx = a.trim().parse().unwrap();
                inv.ny = b.trim().parse().unwrap();
            } else if let Some(v) = f.strip_prefix("flag table 3.4=") {
                inv.scan = v.split_whitespace().next().unwrap().parse().unwrap();
            } else if let Some(v) = f.strip_prefix("pdt=") {
                inv.pdt = v.parse().unwrap();
            } else if let Some(v) = f.strip_prefix("ndata=") {
                inv.ndata = v.parse().unwrap();
            } else if let Some(v) = f.strip_prefix("undef=") {
                inv.undef = v.parse().unwrap();
            } else if let Some(v) = f.strip_prefix("min=") {
                inv.min = v.parse().unwrap();
            } else if let Some(v) = f.strip_prefix("max=") {
                inv.max = v.parse().unwrap();
            } else if let Some(v) = f.strip_prefix("mean=") {
                inv.mean = v.parse().unwrap();
            } else if f.ends_with("fcst") || *f == "anl" {
                inv.ftime = f.to_string();
            }
        }
        out.push(inv);
    }
    out
}

/// wgrib2's decoded values of field `n` (1-based) in storage ("raw") order.
fn wgrib2_values(path: &Path, n: usize) -> Vec<f32> {
    let bin = tmp_dir().join(format!(
        "vals.{}.{:?}.bin",
        std::process::id(),
        std::thread::current().id()
    ));
    wg(&[
        p(path),
        "-d",
        &n.to_string(),
        "-order",
        "raw",
        "-no_header",
        "-bin",
        p(&bin),
    ]);
    let b = std::fs::read(&bin).unwrap();
    let _ = std::fs::remove_file(&bin);
    b.chunks_exact(4)
        .map(|c| f32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn ts(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y%m%d%H%M%S").to_string()
}

/// Compare decoded values with wgrib2's; returns a description of the first differences.
fn compare_values(label: &str, ours: &[f32], theirs: &[f32]) -> Vec<String> {
    let mut bad = Vec::new();
    if ours.len() != theirs.len() {
        bad.push(format!(
            "{label}: {} values decoded, wgrib2 has {}",
            ours.len(),
            theirs.len()
        ));
        return bad;
    }
    let (mut n_val, mut n_undef, mut worst) = (0usize, 0usize, 0f64);
    let mut first = None;
    for (i, (a, b)) in ours.iter().zip(theirs).enumerate() {
        let b_undef = *b >= UNDEF * 0.99;
        if a.is_nan() != b_undef {
            n_undef += 1;
            first.get_or_insert((i, *a, *b));
            continue;
        }
        if b_undef {
            continue;
        }
        // both decoders work in f32; allow 1e-5 relative (+ tiny absolute) for rounding order
        let tol = 1e-5 * (b.abs() as f64).max(1.0) + 1e-6;
        let d = (*a as f64 - *b as f64).abs();
        if d > tol {
            n_val += 1;
            worst = worst.max(d);
            first.get_or_insert((i, *a, *b));
        }
    }
    if n_val + n_undef > 0 {
        bad.push(format!(
            "{label}: {n_val} values differ (worst {worst}), {n_undef} undefined/defined \
             mismatches of {}; first at {:?}",
            ours.len(),
            first.unwrap()
        ));
    }
    bad
}

fn report(mismatches: Vec<String>) {
    assert!(
        mismatches.is_empty(),
        "{} mismatch(es) against wgrib2:\n  {}",
        mismatches.len(),
        mismatches.join("\n  ")
    );
}

// ---------------------------------------------------------------------------------------
// fixtures: identity, level, times, grid, values
// ---------------------------------------------------------------------------------------

/// discipline/category/number, first fixed surface (type + value), reference time,
/// forecast (start) time, Ni/Nj and scanning mode of every message of every fixture.
#[test]
fn fixtures_identity_level_time_grid_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    let mut checked = 0;
    for f in fixtures() {
        let inv = inventory(&f);
        let msgs = read_all(&f);
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if inv.len() != msgs.len() {
            bad.push(format!(
                "{name}: parser sees {} messages, wgrib2 {} fields",
                msgs.len(),
                inv.len()
            ));
            continue;
        }
        for (i, (m, w)) in msgs.iter().zip(&inv).enumerate() {
            let l = format!("{name}#{}", i + 1);
            let pd = &m.product_definition;
            let got = (
                m.indicator.discipline,
                pd.parameter_category,
                pd.parameter_number,
            );
            if got != (w.disc, w.cat, w.num) {
                bad.push(format!(
                    "{l}: parameter {got:?} != {:?}",
                    (w.disc, w.cat, w.num)
                ));
            }
            if pd.level_type != w.lvl1_type {
                bad.push(format!(
                    "{l}: level type {} != {}",
                    pd.level_type, w.lvl1_type
                ));
            }
            // wgrib2 prints the value of a surface that has none (surface, MSL, entire
            // atmosphere ...) from the raw octets; only compare levels that carry a value.
            if matches!(w.lvl1_type, 100 | 102 | 103 | 104 | 105 | 106 | 108) {
                if let Some(v) = w.lvl1_value {
                    if (pd.level_value as f64 - v).abs() > 1e-9 {
                        bad.push(format!("{l}: level value {} != {v}", pd.level_value));
                    }
                }
            }
            // second fixed surface: a layer or none, on every real fixture message
            let second = pd.second_level.map(|s| s.level_type).unwrap_or(255);
            if second != w.lvl2_type {
                bad.push(format!(
                    "{l}: second surface type {second} != {}",
                    w.lvl2_type
                ));
            }
            if ts(m.identification.reference_time) != w.ref_time {
                bad.push(format!(
                    "{l}: reference time {} != {}",
                    ts(m.identification.reference_time),
                    w.ref_time
                ));
            }
            // seamless_hsr has "significance of reference time" = 3 (observation time), for
            // which wgrib2 prints no start_FT. valid_time() is the time the field is valid
            // at: wgrib2's end_FT (verification time), which for an instantaneous field is
            // also its start_FT and for an accumulation / average is the end of the window.
            if !w.start_ft.is_empty() && ts(m.valid_time()) != w.end_ft {
                bad.push(format!(
                    "{l}: valid time {} != {}",
                    ts(m.valid_time()),
                    w.end_ft
                ));
            }
            let g = &m.grid_definition;
            if (g.num_points_longitude, g.num_points_latitude) != (w.nx, w.ny) {
                bad.push(format!(
                    "{l}: grid {}x{} != {}x{}",
                    g.num_points_longitude, g.num_points_latitude, w.nx, w.ny
                ));
            }
            if g.scanning_mode != w.scan {
                bad.push(format!(
                    "{l}: scanning mode {} != {}",
                    g.scanning_mode, w.scan
                ));
            }
            checked += 1;
        }
    }
    eprintln!("checked {checked} messages");
    report(bad);
}

/// La1/Lo1 (and La2/Lo2, Di/Dj for lat-lon grids) of the first message of every fixture
/// against `wgrib2 -grid`, to the parser's millidegree resolution.
#[test]
fn fixtures_grid_corners_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    for f in fixtures() {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let txt = wg(&[p(&f), "-d", "1", "-grid"]);
        let g = &read_all(&f)[0].grid_definition;
        let nums = |line: &str| -> Vec<f64> {
            line.split_whitespace()
                .filter_map(|t| t.parse::<f64>().ok())
                .collect()
        };
        let near = |milli: i64, deg: f64| (milli as f64 / 1000.0 - deg).abs() <= 0.000_500_1;
        if txt.contains("lat-lon grid") {
            let lat = nums(
                txt.lines()
                    .find(|l| l.trim_start().starts_with("lat "))
                    .unwrap(),
            );
            let lon = nums(
                txt.lines()
                    .find(|l| l.trim_start().starts_with("lon "))
                    .unwrap(),
            );
            let checks = [
                ("La1", g.first_latitude_millidegrees as i64, lat[0]),
                ("La2", g.last_latitude_millidegrees as i64, lat[1]),
                ("Lo1", g.first_longitude_millidegrees as i64, lon[0]),
                ("Lo2", g.last_longitude_millidegrees as i64, lon[1]),
            ];
            for (what, ours, theirs) in checks {
                if !near(ours, theirs) {
                    bad.push(format!("{name}: {what} {ours} millideg != {theirs}"));
                }
            }
            // NOTE (F-GRIB-13): the parser stores Di in `latitude_increment_millidegrees` and
            // Dj in `longitude_increment_millidegrees`. All fixtures have Di == Dj, so only
            // the magnitudes are compared here; the swap is proven in
            // `finding_di_dj_are_stored_in_swapped_fields`.
            if !near(g.latitude_increment_millidegrees as i64, lat[2])
                || !near(g.longitude_increment_millidegrees as i64, lon[2])
            {
                bad.push(format!(
                    "{name}: increments {}/{} millideg != {}/{}",
                    g.latitude_increment_millidegrees,
                    g.longitude_increment_millidegrees,
                    lat[2],
                    lon[2]
                ));
            }
        } else if txt.contains("Lambert Conformal") {
            let l = nums(txt.lines().find(|l| l.contains("Lat1")).unwrap());
            if !near(g.first_latitude_millidegrees as i64, l[0]) {
                bad.push(format!(
                    "{name}: La1 {} != {}",
                    g.first_latitude_millidegrees, l[0]
                ));
            }
            if !near(g.first_longitude_millidegrees as i64, l[1]) {
                bad.push(format!(
                    "{name}: Lo1 {} != {}",
                    g.first_longitude_millidegrees, l[1]
                ));
            }
        } else {
            bad.push(format!("{name}: unexpected grid: {txt}"));
        }
    }
    report(bad);
}

/// Decoded values of EVERY message of every fixture (simple, PNG, JPEG 2000, complex +
/// 1st/2nd order spatial differencing, with and without bitmap) against `wgrib2 -bin`,
/// point by point in storage order, including which points are undefined.
#[test]
fn fixtures_values_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    let mut checked = 0;
    for f in fixtures() {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let inv = inventory(&f);
        for (i, m) in read_all(&f).iter().enumerate() {
            let l = format!("{name}#{}", i + 1);
            match m.unpack_data() {
                Err(e) => bad.push(format!("{l}: unpack failed: {e}")),
                Ok(v) => {
                    let w = wgrib2_values(&f, i + 1);
                    bad.extend(compare_values(&l, &v, &w));
                    // and the summary wgrib2 prints
                    let defined: Vec<f64> = v
                        .iter()
                        .filter(|x| !x.is_nan())
                        .map(|x| *x as f64)
                        .collect();
                    let undef = v.len() - defined.len();
                    if let Some(iv) = inv.get(i).filter(|iv| iv.ndata > 0) {
                        if undef != iv.undef || v.len() != iv.ndata {
                            bad.push(format!(
                                "{l}: ndata/undef {}/{} != {}/{}",
                                v.len(),
                                undef,
                                iv.ndata,
                                iv.undef
                            ));
                        }
                    }
                    checked += 1;
                }
            }
        }
    }
    eprintln!("compared values of {checked} messages");
    report(bad);
}

// ---------------------------------------------------------------------------------------
// packing variants of one field (wgrib2 re-packs, both decoders must agree)
// ---------------------------------------------------------------------------------------

fn packing_case(name: &str, grib_type: &str, bitmap: bool) -> Vec<String> {
    let seed = wave_small();
    let mut args = vec![];
    if bitmap {
        args.extend_from_slice(&["-set_bitmap", "1"]);
    }
    args.extend_from_slice(&["-set_grib_type", grib_type]);
    let f = derive(name, &seed, &args, false);
    let msgs = read_all(&f);
    let m = &msgs[0];
    match m.unpack_data() {
        Err(e) => vec![format!("{name}: unpack failed: {e}")],
        Ok(v) => compare_values(name, &v, &wgrib2_values(&f, 1)),
    }
}

/// Simple packing, complex packing (5.2) and complex + spatial differencing order 1 and 2
/// (5.3), each with a bitmap (Section 6) and - for complex - with missing-value management
/// (Code Table 5.5 = 1, no bitmap), and JPEG 2000. 322 of 2460 points are undefined.
#[test]
fn packing_variants_values_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    bad.extend(packing_case("d_simple.grib2", "simple", false));
    bad.extend(packing_case("d_jpeg.grib2", "jpeg", false));
    for (t, n) in [("complex1", "c1"), ("complex2", "c2"), ("complex3", "c3")] {
        // missing value management inside the packed stream
        bad.extend(packing_case(&format!("d_{n}_mv.grib2"), t, false));
        // explicit bitmap
        bad.extend(packing_case(&format!("d_{n}_bm.grib2"), t, true));
    }
    report(bad);
}

/// The cases of the two tests below: (file, wgrib2 -set_scaling dec, bin, packing).
/// wgrib2 prints `dec_scale` = -D and `bin_scale` = E of Y = (R + X * 2^E) / 10^D.
const SCALE_CASES: [(&str, &str, &str, &str); 4] = [
    ("d_neg_D2_E0.grib2", "-2", "0", "simple"),
    ("d_neg_D1_Em2.grib2", "-1", "-2", "simple"),
    ("d_neg_Dm1_E1.grib2", "1", "1", "simple"),
    ("d_neg_D3_Em1_c3.grib2", "-3", "-1", "complex3"),
];

fn scale_case(name: &str, d: &str, b: &str, t: &str) -> PathBuf {
    // value -> -(value*1000) - 5 : all negative, range about -1895 .. -395, so the
    // reference value R is negative too.
    derive(
        name,
        &wave_small(),
        &[
            "-rpn",
            "-1000:*:-5:+",
            "-set_scaling",
            d,
            b,
            "-set_grib_type",
            t,
        ],
        false,
    )
}

/// Negative values, negative reference value R, positive and negative decimal scale D and
/// binary scale E: the decoded VALUES agree with wgrib2 (decoding is done by the `grib`
/// crate, which reads the sign-magnitude scale factors correctly).
#[test]
fn negative_reference_and_scale_factors_values_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    for (name, d, b, t) in SCALE_CASES {
        let f = scale_case(name, d, b, t);
        let m = &read_all(&f)[0];
        let v = m.unpack_data().unwrap();
        let defined: Vec<f32> = v.iter().copied().filter(|x| !x.is_nan()).collect();
        assert!(
            defined.len() > 2000 && defined.iter().all(|x| *x < 0.0),
            "{name}: expected an all-negative field"
        );
        assert!(
            defined.iter().any(|x| *x != defined[0]),
            "{name}: field must not be constant"
        );
        bad.extend(compare_values(name, &v, &wgrib2_values(&f, 1)));
    }
    report(bad);
}

/// F-GRIB-12. `DataRepresentation::{binary,decimal}_scale_factor` are read with
/// `i16::from_be_bytes` (two's complement). GRIB2 integers are sign-magnitude (regulation
/// 92.1.5), so every NEGATIVE scale factor is wrong: E = -2 reads as -32766.
#[test]
fn finding_negative_scale_factors_are_read_as_twos_complement() {
    if !have_wgrib2() {
        return;
    }
    let mut bad = Vec::new();
    for (name, d, b, t) in SCALE_CASES {
        let f = scale_case(name, d, b, t);
        let dr = &read_all(&f)[0].data_representation;
        // what wgrib2 reads back from the file
        let scaling = wg(&[p(&f), "-scaling"]);
        let num = |key: &str| -> i32 {
            scaling
                .split(key)
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let (want_d, want_e) = (-num("dec_scale="), num("bin_scale="));
        if (
            dr.decimal_scale_factor as i32,
            dr.binary_scale_factor as i32,
        ) != (want_d, want_e)
        {
            bad.push(format!(
                "{name}: parser D={} E={}, wgrib2 D={want_d} E={want_e}",
                dr.decimal_scale_factor, dr.binary_scale_factor
            ));
        }
    }
    report(bad);
}

// ---------------------------------------------------------------------------------------
// scanning modes
// ---------------------------------------------------------------------------------------

/// Re-order the packed values of a no-bitmap simple-packed lat-lon message so that it is
/// stored in scanning mode `scan`, and set the flag. Input must be mode 0x40 (+i, +j).
fn rescan(src: &Path, name: &str, scan: u8) -> PathBuf {
    let _g = gen_lock();
    let out = tmp_dir().join(name);
    let mut b = std::fs::read(src).unwrap();
    // walk sections
    let mut off = 16;
    let (mut s3, mut s5, mut s7) = (0, 0, 0);
    while off + 5 <= b.len() - 4 {
        let len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
        match b[off + 4] {
            3 => s3 = off,
            5 => s5 = off,
            7 => s7 = off,
            _ => {}
        }
        off += len;
    }
    let nx = u32::from_be_bytes(b[s3 + 30..s3 + 34].try_into().unwrap()) as usize;
    let ny = u32::from_be_bytes(b[s3 + 34..s3 + 38].try_into().unwrap()) as usize;
    assert_eq!(b[s3 + 71], 0x40, "seed must be scan 0x40");
    let nbits = b[s5 + 19] as usize;
    assert!(nbits > 0 && nbits <= 32);
    let data = b[s7 + 5..s7 + 5 + (nx * ny * nbits).div_ceil(8)].to_vec();
    let get = |k: usize| -> u32 {
        let mut v = 0u32;
        for i in 0..nbits {
            let bit = k * nbits + i;
            v = (v << 1) | ((data[bit / 8] >> (7 - bit % 8)) & 1) as u32;
        }
        v
    };
    // canonical: c[j][i], j south->north, i west->east
    let mut newvals = Vec::with_capacity(nx * ny);
    for row in 0..ny {
        let j = if scan & 0x40 != 0 { row } else { ny - 1 - row };
        let mut reverse = scan & 0x80 != 0;
        if scan & 0x10 != 0 && row % 2 == 1 {
            reverse = !reverse;
        }
        for col in 0..nx {
            let i = if reverse { nx - 1 - col } else { col };
            newvals.push(get(j * nx + i));
        }
    }
    let mut nd = vec![0u8; data.len()];
    for (k, v) in newvals.iter().enumerate() {
        for i in 0..nbits {
            if (v >> (nbits - 1 - i)) & 1 == 1 {
                let bit = k * nbits + i;
                nd[bit / 8] |= 1 << (7 - bit % 8);
            }
        }
    }
    b[s7 + 5..s7 + 5 + nd.len()].copy_from_slice(&nd);
    b[s3 + 71] = scan;
    // La1/Lo1 <-> La2/Lo2 as the first point moves
    let mut swap = |a: usize, c: usize| {
        for k in 0..4 {
            b.swap(a + k, c + k);
        }
    };
    if scan & 0x40 == 0 {
        swap(s3 + 46, s3 + 55);
    }
    if scan & 0x80 != 0 {
        swap(s3 + 50, s3 + 59);
    }
    std::fs::write(&out, &b).unwrap();
    out
}

/// A 7x5 field with no undefined points, simple packing, scan 0x40.
fn scan_seed() -> PathBuf {
    scan_seed_with("scan_seed.grib2", "-3") // 9 bits per value
}

fn scan_seed_with(name: &str, dec_scale: &str) -> PathBuf {
    // HTSGW piece over open ocean; replaced by a ramp so every point is distinct
    let sub = tmp_dir().join("scan_sub.grib2");
    let guard = gen_lock();
    if !sub.exists() {
        let t = tmp_dir().join(format!("scan_sub.{}.tmp", std::process::id()));
        wg(&[
            p(&gfswave()),
            "-d",
            "1",
            "-ijsmall_grib",
            "721:727",
            "300:304",
            p(&t),
        ]);
        std::fs::rename(&t, &sub).unwrap();
    }
    drop(guard);
    let f = derive(
        name,
        &sub,
        &["-set_grib_type", "simple", "-set_scaling", dec_scale, "0"],
        false,
    );
    let inv = &inventory(&f)[0];
    assert_eq!(inv.undef, 0, "scan seed must have no undefined points");
    assert_eq!(inv.scan, 0x40);
    f
}

/// What `unpack_data` returns for each scanning mode, compared with wgrib2's raw (storage)
/// order and with wgrib2's normalised WE:SN order. Passing documents the ACTUAL contract:
/// storage order, except that alternating rows (bit 0x10) are un-reversed.
#[test]
fn scan_modes_unpack_data_returns_storage_order_with_alternating_rows_undone() {
    if !have_wgrib2() {
        return;
    }
    let seed = scan_seed();
    let canonical = wgrib2_values(&seed, 1); // 0x40 raw == WE:SN
    let m = &read_all(&seed)[0];
    let (nx, ny) = (
        m.grid_definition.num_points_longitude as usize,
        m.grid_definition.num_points_latitude as usize,
    );
    let mut bad = Vec::new();
    for scan in [0x40u8, 0x00, 0x50, 0x10, 0x80, 0xC0] {
        let f = rescan(&seed, &format!("scan_{scan:02x}.grib2"), scan);
        // sanity: wgrib2 must still see the same WE:SN field in the re-ordered file
        let bin = tmp_dir().join(format!("scan_{scan:02x}.wesn.bin"));
        wg(&[p(&f), "-order", "we:sn", "-no_header", "-bin", p(&bin)]);
        let wesn: Vec<f32> = std::fs::read(&bin)
            .unwrap()
            .chunks_exact(4)
            .map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
            .collect();
        assert!(
            compare_values("wesn", &wesn, &canonical).is_empty(),
            "test bug: rescan({scan:#x}) is not the same field for wgrib2"
        );

        let ours = read_all(&f)[0].unpack_data().unwrap();
        // expected by the documented-in-code behaviour: rows in storage order (south first
        // for +j, north first for -j), each row in the PRIMARY i direction.
        let mut expect = Vec::new();
        for row in 0..ny {
            let j = if scan & 0x40 != 0 { row } else { ny - 1 - row };
            for col in 0..nx {
                let i = if scan & 0x80 != 0 { nx - 1 - col } else { col };
                expect.push(canonical[j * nx + i]);
            }
        }
        bad.extend(compare_values(&format!("scan {scan:#04x}"), &ours, &expect));
    }
    report(bad);
}

/// F-GRIB-09. `unpack_data`'s doc comment promises "normalized to standard WE:SN order ...
/// handling any scanning mode transformations". It is not: -i scanning (0x80) comes back
/// east-to-west, and nothing downstream (ingestion/src/grib2.rs) looks at the flag.
#[test]
fn finding_minus_i_scanning_is_not_normalised_to_west_east() {
    if !have_wgrib2() {
        return;
    }
    let seed = scan_seed();
    let canonical = wgrib2_values(&seed, 1);
    let m = &read_all(&seed)[0];
    let nx = m.grid_definition.num_points_longitude as usize;
    let f = rescan(&seed, "scan_c0.grib2", 0xC0); // -i, +j
    let ours = read_all(&f)[0].unpack_data().unwrap();
    // same row order as the seed (+j), so a WE-normalised decode equals the seed's.
    let bad = compare_values("scan 0xC0 vs WE:SN", &ours, &canonical);
    assert!(
        bad.is_empty(),
        "unpack_data() of a -i scanned grid is mirrored east-west (first row ours {:?}, \
         wgrib2 WE:SN {:?}): {bad:?}",
        &ours[..nx],
        &canonical[..nx]
    );
}

/// F-GRIB-06. Section 7 is padded to a whole octet. With simple packing, no bitmap and
/// fewer than 8 bits per value, the padding holds one or more whole "values", which
/// `unpack_data` returns as real numbers (they decode to the reference value, not NaN, so
/// the trailing-NaN trim in lib.rs does not remove them). The ingester then rejects the
/// field with "Grid data size mismatch, skipping".
#[test]
fn finding_simple_packing_padding_bits_become_extra_values() {
    if !have_wgrib2() {
        return;
    }
    let f = scan_seed_with("pad_seed.grib2", "-2"); // 7x5 = 35 points, 6 bits per value
    let m = &read_all(&f)[0];
    assert!(m.bitmap.is_none() && m.data_representation.bits_per_value == 6);
    let ours = m.unpack_data().unwrap();
    let theirs = wgrib2_values(&f, 1);
    assert_eq!(theirs.len(), 35);
    assert_eq!(
        ours.len(),
        theirs.len(),
        "35 points x 6 bits = 210 bits, padded to 216: the 36th 'value' is padding. \
         unpack_data() tail: {:?}",
        &ours[33..]
    );
    report(compare_values("6-bit simple packing", &ours, &theirs));
}

// ---------------------------------------------------------------------------------------
// time ranges
// ---------------------------------------------------------------------------------------

/// Forecast time units of Code Table 4.4 that are a fixed number of minutes.
#[test]
fn forecast_time_units_minutes_hours_days_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, ftime, minutes) in [
        ("t_30min.grib2", "30 min fcst", 30u32),
        ("t_75min.grib2", "75 min fcst", 75),
        ("t_6h.grib2", "6 hour fcst", 360),
        ("t_2day.grib2", "2 day fcst", 2880),
        ("t_384h.grib2", "384 hour fcst", 384 * 60),
    ] {
        let f = derive(name, &seed, &["-set_ftime", ftime], true);
        let m = &read_all(&f)[0];
        let w = &inventory(&f)[0];
        if m.product_definition.lead_minutes != minutes {
            bad.push(format!(
                "{name}: lead_minutes {} != {minutes}",
                m.product_definition.lead_minutes
            ));
        }
        if ts(m.valid_time()) != w.end_ft {
            bad.push(format!(
                "{name}: valid time {} != wgrib2 {}",
                ts(m.valid_time()),
                w.end_ft
            ));
        }
    }
    report(bad);
}

/// F-GRIB-05. For a statistically processed field (PDT 4.8: accumulation, average, max,
/// min) the forecast time in octets 19-22 is the START of the interval; the field is valid
/// at the END of the overall time interval (octets 35-41). `valid_time()`/`lead_minutes`
/// return the start, so "0-6 hour acc" is reported as valid at the analysis time.
#[test]
fn finding_statistical_fields_report_the_start_of_the_window_as_valid_time() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, ftime) in [
        ("t_acc0_6.grib2", "0-6 hour acc fcst"),
        ("t_acc5_6.grib2", "5-6 hour acc fcst"),
        ("t_ave3_6.grib2", "3-6 hour ave fcst"),
        ("t_max0_24.grib2", "0-24 hour max fcst"),
        ("t_acc45_60min.grib2", "45-60 min acc fcst"),
    ] {
        let f = derive(name, &seed, &["-set_ftime", ftime], true);
        let m = &read_all(&f)[0];
        let w = &inventory(&f)[0];
        assert_eq!(w.pdt, 8, "{name} should be PDT 4.8");
        if ts(m.valid_time()) != w.end_ft {
            bad.push(format!(
                "{name} ({ftime}): valid_time() {} (lead {} min), wgrib2 verification time {}",
                ts(m.valid_time()),
                m.product_definition.lead_minutes,
                w.end_ft
            ));
        }
    }
    report(bad);
}

/// F-GRIB-15. Month/year (and other non-fixed) units are read as hours.
#[test]
fn finding_month_forecast_unit_is_read_as_hours() {
    if !have_wgrib2() {
        return;
    }
    let f = derive(
        "t_1mon.grib2",
        &wave_small(),
        &["-set_ftime", "1 month fcst"],
        true,
    );
    let m = &read_all(&f)[0];
    let w = &inventory(&f)[0];
    assert_eq!(
        ts(m.valid_time()),
        w.end_ft,
        "'1 month fcst': parser lead = {} minutes",
        m.product_definition.lead_minutes
    );
}

// ---------------------------------------------------------------------------------------
// levels
// ---------------------------------------------------------------------------------------

/// Levels whose first fixed surface has scale factor 0 and no second surface.
#[test]
fn plain_levels_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, lev) in [
        ("l_2m.grib2", "2 m above ground"),
        ("l_80m.grib2", "80 m above ground"),
        ("l_850mb.grib2", "850 mb"),
        ("l_10mb.grib2", "10 mb"),
        ("l_msl.grib2", "mean sea level"),
    ] {
        let f = derive(name, &seed, &["-set_lev", lev], true);
        let pd = &read_all(&f)[0].product_definition;
        let w = &inventory(&f)[0];
        if pd.level_type != w.lvl1_type {
            bad.push(format!("{name}: type {} != {}", pd.level_type, w.lvl1_type));
        }
        if matches!(w.lvl1_type, 100 | 103)
            && (pd.level_value as f64 - w.lvl1_value.unwrap()).abs() > 1e-9
        {
            bad.push(format!(
                "{name}: value {} != {:?}",
                pd.level_value, w.lvl1_value
            ));
        }
    }
    report(bad);
}

/// F-GRIB-10. The scale factor of the first fixed surface (octet 24) was read and then
/// ignored, so the physical value of any level that is not a whole number of its unit
/// (sigma 0.995, 0.1 m below ground, 2e-6 PVU ...) was not available. `level_value_scaled`
/// is that value; `level_value` stays the scaled integer as encoded, because model configs
/// name levels by it (the audit's version of this test compared `level_value`).
#[test]
fn finding_level_scale_factor_is_ignored() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, lvl1, raw, factor) in [
        // (type, missing?, scale factor, scaled value) exactly as NCEP encodes them
        ("l_sigma995.grib2", "(104,0,3,995)", 995u32, 3i8), // 0.995 sigma level (GFS)
        ("l_dbl_0p1.grib2", "(106,0,1,1)", 1, 1),           // 0.1 m below ground (GFS/HRRR soil)
        ("l_0p4mb.grib2", "(100,0,0,40)", 40, 0),           // 0.4 mb = 40 Pa: scale 0, fine
        ("l_pv.grib2", "(109,0,9,2000)", 2000, 9), // 2e-06 PV surface (GFS dynamic tropopause)
        ("l_1p5m.grib2", "(103,0,1,15)", 15, 1),   // 1.5 m above ground (UKMO/ECMWF style)
    ] {
        let f = derive(name, &seed, &["-set_lvl1", lvl1], true);
        let pd = &read_all(&f)[0].product_definition;
        let w = &inventory(&f)[0];
        let want = w.lvl1_value.unwrap();
        if (pd.level_value_scaled - want).abs() > 1e-9 * want.abs().max(1.0) {
            bad.push(format!(
                "{name}: lvl1={lvl1} is {want} per wgrib2 ('{}'), parser level_value_scaled = {}",
                wg(&[p(&f), "-lev"]).trim(),
                pd.level_value_scaled
            ));
        }
        if (pd.level_value, pd.level_scale_factor) != (raw, factor) {
            bad.push(format!(
                "{name}: encoded (value, scale factor) {:?} != {:?}",
                (pd.level_value, pd.level_scale_factor),
                (raw, factor)
            ));
        }
    }
    report(bad);
}

/// F-GRIB-10. The second fixed surface (octets 29-34) was never read, so a LAYER was
/// indistinguishable from the LEVEL at its first surface: "3000-0 m above ground" (storm
/// relative helicity layer) == "3000 m above ground", "0-0.1 m below ground" == "0 m below
/// ground" == "0-2 m below ground". `second_level` now tells them apart and equals wgrib2's
/// lvl2. (The audit's version compared `level_description`. That text is the catalog's
/// level name, keyed by the first surface in the model configs - GFS soil layers are stored
/// as "0 cm below ground", "10 cm below ground" - and is deliberately unchanged.)
#[test]
fn finding_layers_are_indistinguishable_from_levels() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    type Identity = (u8, u32, Option<(u8, f64)>);
    let describe = |name: &str, lev: &str| -> (Identity, String, Vec<String>) {
        let f = derive(name, &seed, &["-set_lev", lev], true);
        let pd = read_all(&f).remove(0).product_definition;
        let w = &inventory(&f)[0];
        let second = pd.second_level.map(|s| (s.level_type, s.value));
        let mut bad = Vec::new();
        let want = (w.lvl2_type != 255).then(|| (w.lvl2_type, w.lvl2_value.unwrap_or(f64::NAN)));
        let same = match (second, want) {
            (None, None) => true,
            // (wgrib2 -set_lev encodes 0.1 as the float 0.1f: 1000000015 / 10^10)
            (Some((t, v)), Some((wt, wv))) => t == wt && (v - wv).abs() <= 1e-6 * wv.abs().max(1.0),
            _ => false,
        };
        if !same {
            bad.push(format!(
                "{name} ('{lev}'): second surface {second:?}, wgrib2 {want:?}"
            ));
        }
        (
            (pd.level_type, pd.level_value, second),
            wg(&[p(&f), "-lev"]).trim().to_string(),
            bad,
        )
    };
    let mut bad = Vec::new();
    for (a, b) in [
        (
            ("l_3000m.grib2", "3000 m above ground"),
            ("l_3000_0m.grib2", "3000-0 m above ground"),
        ),
        (
            ("l_0_0p1.grib2", "0-0.1 m below ground"),
            ("l_0_2.grib2", "0-2 m below ground"),
        ),
    ] {
        let (ours_a, w_a, bad_a) = describe(a.0, a.1);
        let (ours_b, w_b, bad_b) = describe(b.0, b.1);
        bad.extend(bad_a);
        bad.extend(bad_b);
        assert_ne!(w_a, w_b, "wgrib2 must tell them apart");
        if ours_a == ours_b {
            bad.push(format!(
                "wgrib2 '{w_a}' and '{w_b}' are both {ours_a:?} for the parser"
            ));
        }
    }
    report(bad);
}

// ---------------------------------------------------------------------------------------
// product templates other than 4.0
// ---------------------------------------------------------------------------------------

/// Ensemble member (4.1) and probability (4.5) products carry the same parameter, level and
/// time as the deterministic field (F-GRIB-02); the parser's `product` (from the product
/// definition template) is what tells them apart, and must be part of any dataset identity.
/// (The audit's version of this test compared parameter/level/lead only, which by
/// construction can never differ; the identity now includes `product`.)
#[test]
fn finding_ensemble_and_probability_products_are_indistinguishable() {
    if !have_wgrib2() {
        return;
    }
    let seed = derive(
        "d_simple.grib2",
        &wave_small(),
        &["-set_grib_type", "simple"],
        false,
    );
    let det = derive("p_det.grib2", &seed, &[], true);
    let ens = derive(
        "p_ens.grib2",
        &seed,
        &["-set_ens_num", "3", "5", "30"],
        true,
    );
    let prob = derive(
        "p_prob.grib2",
        &seed,
        &["-set_prob", "1", "1", "1", "0.254", "0.254"],
        true,
    );
    let key = |f: &Path| {
        let m = &read_all(f)[0];
        let pd = &m.product_definition;
        format!(
            "{}/{}/{} lvl {}:{} lead {} product {:?}",
            m.indicator.discipline,
            pd.parameter_category,
            pd.parameter_number,
            pd.level_type,
            pd.level_value,
            pd.lead_minutes,
            pd.product
        )
    };
    {
        use grib2_parser::ProductKind;
        let kind = |f: &Path| read_all(f)[0].product_definition.product.clone();
        assert_eq!(kind(&det), ProductKind::Deterministic);
        assert_eq!(
            kind(&ens),
            ProductKind::EnsembleMember {
                member_type: 3,
                number: 5
            }
        );
        match kind(&prob) {
            ProductKind::Probability {
                probability_type: 1,
                upper_limit,
                ..
            } => assert!((upper_limit - 0.254).abs() < 1e-9, "{upper_limit}"),
            other => panic!("-set_prob 1 1 1 0.254 0.254 parsed as {other:?}"),
        }
    }
    let w = |f: &Path| wg(&[p(f), "-s"]).trim().to_string();
    assert_ne!(w(&det), w(&prob), "wgrib2 tells them apart");
    assert_ne!(w(&det), w(&ens), "wgrib2 tells them apart");
    let mut bad = Vec::new();
    if key(&det) == key(&prob) {
        bad.push(format!(
            "probability field '{}' has the same parser identity as '{}': {}",
            w(&prob),
            w(&det),
            key(&det)
        ));
    }
    if key(&det) == key(&ens) {
        bad.push(format!(
            "ensemble member '{}' has the same parser identity as '{}': {}",
            w(&ens),
            w(&det),
            key(&det)
        ));
    }
    report(bad);
}

// ---------------------------------------------------------------------------------------
// product kind and statistical window (WX-108), real NOAA messages + derived ones
// ---------------------------------------------------------------------------------------

/// What wgrib2's short inventory says after the level: (window "a-b unit stat" or None,
/// product words such as "prob >0.254" / "ens std dev" / "10% level").
fn wgrib2_time_and_product(path: &Path) -> Vec<(String, String)> {
    wg(&[p(path), "-s"])
        .lines()
        .map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f[5].to_string(), f[6..].join(":"))
        })
        .collect()
}

/// Our rendering of a message's time field in wgrib2's words, for whole-hour/minute leads.
fn our_ftime(pd: &grib2_parser::sections::ProductDefinition, unit_minutes: u32) -> String {
    let unit = if unit_minutes == 60 { "hour" } else { "min" };
    match pd.time_range {
        None => format!("{} {unit} fcst", pd.lead_minutes / unit_minutes),
        Some(r) => {
            let stat = match r.process {
                0 => "ave",
                1 => "acc",
                2 => "max",
                3 => "min",
                other => panic!("statistical process {other}"),
            };
            format!(
                "{}-{} {unit} {stat} fcst",
                r.start_minutes / unit_minutes,
                r.end_minutes / unit_minutes
            )
        }
    }
}

/// Our rendering of the product kind in wgrib2's words.
fn our_product(kind: &grib2_parser::ProductKind) -> String {
    use grib2_parser::ProductKind::*;
    match kind {
        Deterministic => String::new(),
        DerivedEnsemble { derived_type: 2 } => "ens std dev".into(),
        DerivedEnsemble { derived_type } => format!("derived {derived_type}"),
        Percentile { percentile } => format!("{percentile}% level"),
        Probability {
            probability_type: 1,
            upper_limit,
            ..
        } => format!("prob >{upper_limit}"),
        Probability {
            probability_type: 0,
            lower_limit,
            ..
        } => format!("prob <{lower_limit}"),
        other => format!("{other:?}"),
    }
}

/// Real GFS, HRRR and NBM messages (2026-12-26 00Z): product template number, the
/// statistical window and the product kind agree with wgrib2 for every message, and the
/// fields a `param:level` key cannot tell apart all have a distinct (window, product).
#[test]
fn real_messages_window_and_product_kind_match_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let dir = repo_crates().join("ingestion/tests/fixtures/real");
    let mut bad = Vec::new();
    let mut checked = 0;
    for name in [
        "gfs_20261226_00z_f006_sel.grib2",
        "gfs_20261226_00z_f009_apcp.grib2",
        "hrrr_20261226_00z_f06_apcp.grib2",
        "nbm_co_20261226_00z_f006_sel.grib2",
    ] {
        let f = dir.join(name);
        let msgs = read_all(&f);
        let inv = inventory(&f);
        let words = wgrib2_time_and_product(&f);
        assert_eq!(msgs.len(), inv.len(), "{name}");
        let mut seen = std::collections::HashSet::new();
        for (i, m) in msgs.iter().enumerate() {
            let pd = &m.product_definition;
            let l = format!("{name}#{}", i + 1);
            if pd.template != inv[i].pdt {
                bad.push(format!("{l}: template {} != {}", pd.template, inv[i].pdt));
            }
            let (w_time, w_product) = &words[i];
            if our_ftime(pd, 60) != *w_time {
                bad.push(format!("{l}: time '{}' != '{w_time}'", our_ftime(pd, 60)));
            }
            // wgrib2 appends "prob fcst 255/255" to a probability and prints "probability
            // forecast" for Section 1 "type of data"; neither is part of the product kind.
            let w_product = w_product
                .split(':')
                .find(|s| {
                    !s.is_empty() && !s.starts_with("prob fcst") && *s != "probability forecast"
                })
                .unwrap_or("");
            if our_product(&pd.product) != w_product {
                bad.push(format!(
                    "{l}: product '{}' != '{w_product}'",
                    our_product(&pd.product)
                ));
            }
            let identity = format!(
                "{}/{}/{} {}:{} {:?} {:?}",
                m.indicator.discipline,
                pd.parameter_category,
                pd.parameter_number,
                pd.level_type,
                pd.level_value,
                pd.time_range,
                pd.product
            );
            if !seen.insert(identity.clone()) {
                bad.push(format!("{l}: second message with identity {identity}"));
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 18);
    report(bad);
}

/// Statistical windows written by wgrib2 in hours and in minutes, with and without a
/// probability / percentile / ensemble block in front of the time range (templates 4.8, 4.9,
/// 4.10, 4.11, 4.12).
#[test]
fn derived_statistical_templates_window_matches_wgrib2() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, ftime, unit, extra, pdt) in [
        ("w_acc0_6.grib2", "0-6 hour acc fcst", 60u32, &[][..], 8u16),
        ("w_acc5_6.grib2", "5-6 hour acc fcst", 60, &[][..], 8),
        ("w_ave3_6.grib2", "3-6 hour ave fcst", 60, &[][..], 8),
        ("w_max0_18.grib2", "0-18 hour max fcst", 60, &[][..], 8),
        ("w_min6_12.grib2", "6-12 hour min fcst", 60, &[][..], 8),
        ("w_acc45_60.grib2", "45-60 min acc fcst", 1, &[][..], 8),
        (
            "w_prob_acc.grib2",
            "5-6 hour acc fcst",
            60,
            &["-set_prob", "1", "1", "1", "0.254", "0.254"][..],
            9,
        ),
        (
            "w_ens_acc.grib2",
            "0-6 hour acc fcst",
            60,
            &["-set_ens_num", "3", "5", "30"][..],
            11,
        ),
    ] {
        let mut args = vec!["-set_ftime", ftime];
        args.extend_from_slice(extra);
        let f = derive(name, &seed, &args, true);
        let w = &inventory(&f)[0];
        if w.pdt != pdt {
            eprintln!(
                "{name}: this wgrib2 wrote PDT 4.{} (wanted 4.{pdt}); skipped",
                w.pdt
            );
            continue;
        }
        let pd = &read_all(&f)[0].product_definition;
        if pd.template != pdt {
            bad.push(format!("{name}: template {} != {pdt}", pd.template));
        }
        if our_ftime(pd, unit) != w.ftime {
            bad.push(format!(
                "{name}: time '{}' != wgrib2 '{}'",
                our_ftime(pd, unit),
                w.ftime
            ));
        }
    }
    report(bad);
}

// ---------------------------------------------------------------------------------------
// multi-field messages
// ---------------------------------------------------------------------------------------

/// F-GRIB-04. A GRIB2 message may repeat sections 2-7 / 3-7 / 4-7 (NCEP ships U and V wind
/// in one message in many products). The reader returns ONE Grib2Message per GRIB..7777
/// and only ever looks at the first section 4/5/6/7.
#[test]
fn finding_multi_field_messages_lose_every_field_after_the_first() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let a = derive("s_a.grib2", &seed, &["-set_var", "HTSGW"], true);
    let b = derive(
        "s_b.grib2",
        &seed,
        &[
            "-set_var",
            "PERPW",
            "-rpn",
            "10:*",
            "-set_grib_type",
            "simple",
        ],
        false,
    );
    let two = tmp_dir().join("s_two.grib2");
    let mut bytes = std::fs::read(&a).unwrap();
    bytes.extend(std::fs::read(&b).unwrap());
    std::fs::write(&two, &bytes).unwrap();
    let sub = tmp_dir().join("s_sub.grib2");
    let _ = std::fs::remove_file(&sub);
    wg(&[p(&two), "-tosubmsg", p(&sub)]);

    let inv = inventory(&sub);
    assert_eq!(
        inv.len(),
        2,
        "wgrib2 sees two fields in the multi-field message"
    );
    let raw = std::fs::read(&sub).unwrap();
    assert_eq!(
        raw.windows(4).filter(|w| w == b"GRIB").count(),
        1,
        "they are in ONE message"
    );
    let msgs = read_all(&sub);
    let got: Vec<(u8, u8)> = msgs
        .iter()
        .map(|m| {
            (
                m.product_definition.parameter_category,
                m.product_definition.parameter_number,
            )
        })
        .collect();
    let want: Vec<(u8, u8)> = inv.iter().map(|i| (i.cat, i.num)).collect();
    assert_eq!(
        got, want,
        "parser fields (category, number) vs wgrib2's; the second field is never seen"
    );
    // ... and each field decodes to the values of the single-field message it came from
    let mut bad = compare_values(
        "field 1",
        &msgs[0].unpack_data().unwrap(),
        &wgrib2_values(&a, 1),
    );
    bad.extend(compare_values(
        "field 2",
        &msgs[1].unpack_data().unwrap(),
        &wgrib2_values(&b, 1),
    ));
    report(bad);
}

// ---------------------------------------------------------------------------------------
// public helper `unpack_simple`
// ---------------------------------------------------------------------------------------

/// F-GRIB-14. `grib2_parser::unpack_simple` (public, re-exported) skips `bits_per_value`
/// bits for every bitmap-masked point, but GRIB2 does not store masked points at all
/// (Section 7 holds only the points whose bitmap bit is 1).
#[test]
fn finding_unpack_simple_misreads_data_behind_a_bitmap() {
    if !have_wgrib2() {
        return;
    }
    let f = derive(
        "d_simple_bm.grib2",
        &wave_small(),
        &["-set_bitmap", "1", "-set_grib_type", "simple"],
        false,
    );
    let m = &read_all(&f)[0];
    let dr = &m.data_representation;
    let bm = m.bitmap.as_ref().expect("bitmap present");
    let npts = m.grid_definition.num_points_longitude * m.grid_definition.num_points_latitude;
    let res = grib2_parser::unpack_simple(
        &m.data_section.data,
        npts,
        dr.bits_per_value,
        dr.reference_value,
        dr.binary_scale_factor,
        dr.decimal_scale_factor,
        Some(&bm.data),
    );
    let theirs = wgrib2_values(&f, 1);
    match res {
        Err(e) => panic!("unpack_simple fails on a valid simple-packed field with bitmap: {e}"),
        Ok(v) => {
            let ours: Vec<f32> = v.into_iter().map(|x| x.unwrap_or(f32::NAN)).collect();
            report(compare_values("unpack_simple+bitmap", &ours, &theirs));
        }
    }
}

/// F-GRIB-13. Di is the i-direction (longitude) increment and Dj the j-direction
/// (latitude) one; the parser stores Di in `latitude_increment_millidegrees` and Dj in
/// `longitude_increment_millidegrees`.
#[test]
fn finding_di_dj_are_stored_in_swapped_fields() {
    if !have_wgrib2() {
        return;
    }
    // regrid the seed onto a 0.5 (lon) x 0.25 (lat) grid
    let out = tmp_dir().join("g_rect.grib2");
    if !out.exists() {
        wg(&[
            p(&wave_small()),
            "-new_grid_winds",
            "earth",
            "-new_grid",
            "latlon",
            "0:10:0.5",
            "-15:20:0.25",
            p(&out),
        ]);
    }
    if !out.exists() || std::fs::metadata(&out).unwrap().len() == 0 {
        eprintln!("SKIPPED: this wgrib2 build has no -new_grid");
        return;
    }
    let grid = wg(&[p(&out), "-grid"]);
    assert!(
        grid.contains("by 0.500000") && grid.contains("by 0.250000"),
        "{grid}"
    );
    let g = &read_all(&out)[0].grid_definition;
    assert_eq!(
        (
            g.longitude_increment_millidegrees,
            g.latitude_increment_millidegrees
        ),
        (500, 250),
        "wgrib2: {grid}"
    );
}

// ---------------------------------------------------------------------------------------
// corrupt / truncated input
// ---------------------------------------------------------------------------------------

/// Parse and decode everything in `data` the way the ingester does.
fn parse_and_decode(data: Vec<u8>) {
    let mut r = Grib2Reader::new(Bytes::from(data), Arc::new(Grib2Tables::new()));
    for _ in 0..8 {
        match r.next_message() {
            Ok(Some(m)) => {
                let _ = m.valid_time();
                let _ = m.unpack_data();
            }
            _ => break,
        }
    }
}

/// Deterministic corruption `idx` of `orig`: first every truncation, then four single-byte
/// mutations of every byte.
fn corrupt_case(orig: &[u8], idx: usize) -> Option<(String, Vec<u8>)> {
    let n = orig.len();
    if idx < n {
        return Some((format!("truncated to {idx} bytes"), orig[..idx].to_vec()));
    }
    let k = idx - n;
    let (pos, kind) = (k / 4, k % 4);
    if pos >= n {
        return None;
    }
    let mut d = orig.to_vec();
    let new = match kind {
        0 => 0x00,
        1 => 0xFF,
        2 => d[pos] ^ 0x01,
        _ => d[pos] ^ 0x80,
    };
    let desc = format!("byte {pos}: {:#04x} -> {new:#04x}", d[pos]);
    d[pos] = new;
    Some((desc, d))
}

/// Helper, not a test of its own: runs the corruption cases of `VERIF_FUZZ_FILE` from
/// `VERIF_FUZZ_START` in THIS process, so that the parent test can put an address-space
/// limit on it and survive aborts (allocation failure, stack overflow, C library crash).
#[test]
#[ignore = "child process of corrupt_input_* (needs VERIF_FUZZ_FILE)"]
fn fuzz_child() {
    let Ok(file) = std::env::var("VERIF_FUZZ_FILE") else {
        return;
    };
    let start: usize = std::env::var("VERIF_FUZZ_START").unwrap().parse().unwrap();
    let progress = std::env::var("VERIF_FUZZ_PROGRESS").unwrap();
    let log = std::env::var("VERIF_FUZZ_LOG").unwrap();
    let orig = std::fs::read(&file).unwrap();
    let last_panic = Arc::new(std::sync::Mutex::new(String::new()));
    let lp = last_panic.clone();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| info.payload().downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        *lp.lock().unwrap() = format!("{loc}\t{msg}");
    }));
    let mut idx = start;
    while let Some((desc, data)) = corrupt_case(&orig, idx) {
        if idx % 16 == 0 {
            std::fs::write(&progress, idx.to_string()).unwrap();
        }
        let before = idx;
        // the progress file must name the case that kills us
        if std::panic::catch_unwind(|| parse_and_decode(data)).is_err() {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)
                .unwrap();
            writeln!(f, "PANIC\t{before}\t{desc}\t{}", last_panic.lock().unwrap()).unwrap();
        }
        idx += 1;
    }
    std::fs::write(&progress, "done").unwrap();
}

/// Run every corruption case of `file` in child processes limited to 3 GiB of address
/// space. Returns (cases, panics grouped by source location, aborts/hangs).
fn fuzz_file(
    file: &Path,
) -> (
    usize,
    std::collections::BTreeMap<String, (usize, String)>,
    Vec<String>,
) {
    let orig = std::fs::read(file).unwrap();
    let total = orig.len() * 5;
    let tag = file.file_name().unwrap().to_string_lossy().to_string();
    let progress = tmp_dir().join(format!("{tag}.progress"));
    let log = tmp_dir().join(format!("{tag}.fuzzlog"));
    let _ = std::fs::remove_file(&log);
    let exe = std::env::current_exe().unwrap();
    let mut aborts = Vec::new();
    let mut start = 0usize;
    while start < total && aborts.len() < 40 {
        std::fs::write(&progress, start.to_string()).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("ulimit -v 3145728; ulimit -c 0; exec \"$0\" \"$@\"")
            .arg(&exe)
            .args(["--exact", "fuzz_child", "--ignored", "--test-threads=1"])
            .env("VERIF_FUZZ_FILE", file)
            .env("VERIF_FUZZ_START", start.to_string())
            .env("VERIF_FUZZ_PROGRESS", &progress)
            .env("VERIF_FUZZ_LOG", &log)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let begun = std::time::Instant::now();
        let mut hung = false;
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if begun.elapsed().as_secs() > 240 {
                let _ = child.kill();
                hung = true;
                break child.wait().unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let p = std::fs::read_to_string(&progress).unwrap_or_default();
        if p.trim() == "done" && status.success() {
            break;
        }
        // The child died somewhere in [last, last + 16): find the exact case in-process is
        // not safe, so bisect with one child per case.
        let last: usize = p.trim().parse().unwrap_or(start);
        let mut culprit = None;
        for idx in last..(last + 16).min(total) {
            let Some((desc, data)) = corrupt_case(&orig, idx) else {
                break;
            };
            let case = tmp_dir().join(format!("{tag}.case"));
            std::fs::write(&case, &data).unwrap();
            let st = Command::new("sh")
                .arg("-c")
                .arg("ulimit -v 3145728; ulimit -c 0; exec \"$0\" \"$@\"")
                .arg(&exe)
                .args(["--exact", "fuzz_one", "--ignored", "--test-threads=1"])
                .env("VERIF_FUZZ_CASE", &case)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .output()
                .unwrap();
            if !st.status.success() {
                let err = String::from_utf8_lossy(&st.stderr);
                let why = err
                    .lines()
                    .find(|l| {
                        l.contains("memory allocation")
                            || l.contains("overflow")
                            || l.contains("panicked")
                    })
                    .unwrap_or("killed by signal")
                    .to_string();
                // a plain panic is already in the log via fuzz_child; aborts are not
                if !err.contains("panicked at") || err.contains("memory allocation") {
                    aborts.push(format!("{tag} case {idx} ({desc}): {:?} {why}", st.status));
                }
                culprit = Some(idx);
                if !err.contains("panicked at") || err.contains("memory allocation") {
                    break;
                }
            }
        }
        if hung && culprit.is_none() {
            aborts.push(format!("{tag}: no progress for 240 s near case {last}"));
        }
        start = culprit.unwrap_or(last + 15) + 1;
    }
    let mut panics = std::collections::BTreeMap::new();
    for line in std::fs::read_to_string(&log).unwrap_or_default().lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 5 {
            let e = panics
                .entry(f[3].to_string())
                .or_insert((0usize, format!("{} [{}]: {}", tag, f[2], f[4])));
            e.0 += 1;
        }
    }
    (total, panics, aborts)
}

/// Helper for `fuzz_file`: decode one corrupted file given by `VERIF_FUZZ_CASE`.
#[test]
#[ignore = "child process of corrupt_input_* (needs VERIF_FUZZ_CASE)"]
fn fuzz_one() {
    let Ok(case) = std::env::var("VERIF_FUZZ_CASE") else {
        return;
    };
    parse_and_decode(std::fs::read(case).unwrap());
}

/// F-GRIB-07. Truncated or bit-flipped input must give `Err`, never a panic, an abort or an
/// allocation sized by a corrupt header. Every truncation and four mutations of every byte
/// of five small messages (simple, complex, complex + spatial differencing with and without
/// bitmap, JPEG 2000) are parsed and decoded exactly as the ingester does.
#[test]
fn finding_corrupt_input_panics_or_aborts_the_decoder() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let files = [
        derive(
            "d_simple.grib2",
            &seed,
            &["-set_grib_type", "simple"],
            false,
        ),
        derive(
            "d_c1_mv.grib2",
            &seed,
            &["-set_grib_type", "complex1"],
            false,
        ),
        derive(
            "d_c3_mv.grib2",
            &seed,
            &["-set_grib_type", "complex3"],
            false,
        ),
        derive(
            "d_c3_bm.grib2",
            &seed,
            &["-set_bitmap", "1", "-set_grib_type", "complex3"],
            false,
        ),
        derive("d_jpeg.grib2", &seed, &["-set_grib_type", "jpeg"], false),
    ];
    let mut report_lines = Vec::new();
    let (mut cases, mut n_panics) = (0, 0);
    for f in &files {
        let (total, panics, aborts) = fuzz_file(f);
        cases += total;
        for (loc, (count, example)) in panics {
            n_panics += count;
            report_lines.push(format!("{count:5} panics at {loc}  e.g. {example}"));
        }
        for a in aborts {
            report_lines.push(format!("ABORT {a}"));
        }
    }
    assert!(
        report_lines.is_empty(),
        "{n_panics} of {cases} corrupted inputs panicked (plus aborts below):\n  {}",
        report_lines.join("\n  ")
    );
}

/// F-GRIB-07 (allocation). The number of values `unpack_data` returns is taken from the
/// header (Section 5 "number of data points" when bits-per-value is 0), not from Ni x Nj
/// and not bounded by the size of the message: a 200-byte message decodes to as many f32
/// as it claims. 8 million is used here (32 MB); 0xFFFFFFFF would ask for 16 GiB.
#[test]
fn finding_header_declared_point_count_sizes_the_output() {
    if !have_wgrib2() {
        return;
    }
    let seed = scan_seed(); // 7x5, simple packing, no bitmap
    let mut b = std::fs::read(&seed).unwrap();
    let claimed: u32 = 8_000_000;
    let mut off = 16;
    while off + 5 <= b.len() - 4 {
        let len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
        match b[off + 4] {
            3 => b[off + 6..off + 10].copy_from_slice(&claimed.to_be_bytes()),
            5 => {
                b[off + 5..off + 9].copy_from_slice(&claimed.to_be_bytes());
                b[off + 19] = 0; // bits per value = 0: "every point = reference value"
            }
            _ => {}
        }
        off += len;
    }
    let size = b.len();
    let mut r = Grib2Reader::new(Bytes::from(b), Arc::new(Grib2Tables::new()));
    let m = r.next_message().unwrap().unwrap();
    let grid = m.grid_definition.num_points_longitude * m.grid_definition.num_points_latitude;
    assert_eq!(grid, 35);
    let n = m.unpack_data().map(|v| v.len()).unwrap_or(0);
    assert!(
        n <= grid as usize + 8,
        "a {size}-byte message with a 7x5 grid decoded to {n} values ({} MB)",
        n * 4 / 1_000_000
    );
}

/// Bitmap indicator 254 ("use the bitmap previously defined in this message") is how the
/// 2nd..nth field of a multi-field message shares a bitmap. Documented behaviour today:
/// `unpack_data` returns an error (the `grib` crate does not support it), it does not
/// decode garbage.
#[test]
fn bitmap_indicator_254_is_rejected_not_misdecoded() {
    if !have_wgrib2() {
        return;
    }
    let f = derive(
        "d_simple_bm.grib2",
        &wave_small(),
        &["-set_bitmap", "1", "-set_grib_type", "simple"],
        false,
    );
    let mut b = std::fs::read(&f).unwrap();
    let mut off = 16;
    while off + 5 <= b.len() - 4 {
        let len = u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize;
        if b[off + 4] == 6 {
            assert_eq!(b[off + 5], 0);
            b[off + 5] = 254;
        }
        off += len;
    }
    let mut r = Grib2Reader::new(Bytes::from(b), Arc::new(Grib2Tables::new()));
    let m = r.next_message().unwrap().unwrap();
    assert_eq!(m.bitmap.as_ref().map(|b| b.indicator), Some(254));
    assert!(m.unpack_data().is_err());
}

// ---------------------------------------------------------------------------------------
// reader behaviour between messages, other product templates
// ---------------------------------------------------------------------------------------

/// F-GRIB-08. Bytes that are not a GRIB2 message (padding, a WMO bulletin header, a GRIB1
/// record) make `next_message` return `Err` without advancing, forever. wgrib2 searches for
/// the next "GRIB". The ingester's loop is `while let Some(m) = reader.next_message().ok()
/// .flatten()`, so everything after the first such byte is dropped without a log line.
#[test]
fn finding_reader_does_not_resynchronise_after_non_grib_bytes() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let a = std::fs::read(derive("s_a.grib2", &seed, &["-set_var", "HTSGW"], true)).unwrap();
    let mut bytes = a.clone();
    bytes.extend_from_slice(&[0u8; 4]); // 4 bytes of padding between two messages
    bytes.extend_from_slice(&a);
    let f = tmp_dir().join("r_padded.grib2");
    std::fs::write(&f, &bytes).unwrap();
    let wgrib2_fields = wg(&[p(&f)]).lines().count();
    assert_eq!(wgrib2_fields, 2, "wgrib2 reads both messages");

    let mut r = Grib2Reader::new(Bytes::from(bytes), Arc::new(Grib2Tables::new()));
    let mut ours = 0;
    // exactly the ingester's loop
    while let Some(_m) = r.next_message().ok().flatten() {
        ours += 1;
    }
    assert_eq!(
        ours,
        wgrib2_fields,
        "messages seen by the ingester's loop; reader stuck at offset {} of {} (has_more = {})",
        r.position(),
        r.size(),
        r.has_more()
    );
}

/// F-GRIB-11. Level and forecast time are read at the octets of PDT 4.0
/// whatever the template number says. They sit elsewhere in e.g. 4.48 (optical properties
/// of aerosol, +25 octets), so such a field gets a level and lead time made of other bytes.
#[test]
fn finding_pdt_4_48_level_and_time_are_read_from_template_4_0_octets() {
    if !have_wgrib2() {
        return;
    }
    let base = derive(
        "l_2m.grib2",
        &wave_small(),
        &["-set_lev", "2 m above ground"],
        true,
    );
    let f = derive("p_pdt48.grib2", &base, &["-set_pdt", "+48"], true);
    let w = &inventory(&f)[0];
    assert_eq!((w.pdt, w.lvl1_type, w.lvl1_value), (48, 103, Some(2.0)));
    let m = &read_all(&f)[0];
    let pd = &m.product_definition;
    assert_eq!(
        (pd.level_type, pd.level_value, ts(m.valid_time())),
        (103, 2, w.end_ft.clone()),
        "wgrib2: 2 m above ground, valid {}",
        w.end_ft
    );
    // a chemical / aerosol field is never the plain field of its parameter code
    assert!(!pd.product.is_deterministic());

    // Every other template with a horizontal-level block that this wgrib2 can write
    let mut bad = Vec::new();
    let mut checked = Vec::new();
    for t in [
        1u16, 2, 5, 6, 8, 9, 10, 11, 12, 15, 40, 41, 42, 43, 45, 46, 47, 49,
    ] {
        let out = tmp_dir().join(format!("p_pdt{t}.grib2"));
        let _ = std::fs::remove_file(&out);
        let made = Command::new("wgrib2")
            .args([p(&base), "-set_pdt", &format!("+{t}"), "-grib", p(&out)])
            .output()
            .unwrap();
        if !made.status.success() || !out.exists() {
            continue;
        }
        let Some(w) = inventory(&out).into_iter().next() else {
            continue;
        };
        if w.pdt != t {
            continue;
        }
        let m = &read_all(&out)[0];
        let pd = &m.product_definition;
        // -set_pdt leaves the statistical block of 4.8-4.12 / 4.42+ all-missing, so those
        // have no meaningful time; the level proves the layout.
        let statistical = matches!(t, 8..=12 | 42 | 43 | 46 | 47);
        let time = |s: String| if statistical { String::new() } else { s };
        let got = (
            pd.template,
            pd.level_type,
            pd.level_value,
            time(ts(m.valid_time())),
        );
        let want = (
            t,
            w.lvl1_type,
            w.lvl1_value.unwrap_or(-1.0) as u32,
            time(w.end_ft.clone()),
        );
        if got != want {
            bad.push(format!("PDT 4.{t}: parser {got:?}, wgrib2 {want:?}"));
        }
        checked.push(t);
    }
    eprintln!("templates checked against wgrib2: {checked:?}");
    assert!(checked.len() >= 8, "wgrib2 made only {checked:?}");
    report(bad);

    // A template without a known layout has no level and no lead time
    let mut raw = std::fs::read(&f).unwrap();
    let s4 = (16..raw.len() - 5)
        .scan(16usize, |off, _| {
            let here = *off;
            if here + 5 > raw.len() {
                return None;
            }
            *off += u32::from_be_bytes([raw[here], raw[here + 1], raw[here + 2], raw[here + 3]])
                as usize;
            Some(here)
        })
        .find(|off| raw[off + 4] == 4)
        .unwrap();
    raw[s4 + 7..s4 + 9].copy_from_slice(&1000u16.to_be_bytes());
    let mut r = Grib2Reader::new(Bytes::from(raw), Arc::new(Grib2Tables::new()));
    let pd = r.next_message().unwrap().unwrap().product_definition;
    assert_eq!(
        (pd.template, pd.level_type, pd.lead_minutes),
        (1000, 255, 0)
    );
    assert!(!pd.product.is_deterministic());
}

/// Packings the build cannot decode (IEEE 5.4, CCSDS/AEC 5.42 - the `grib` crate's
/// `ccsds-unpack-with-libaec` feature is off) must come back as `Err`, not as a panic.
/// (F-GRIB-07 lists the template numbers that DO panic: the ones unknown to the crate.)
#[test]
fn undecodable_packings_are_an_error_not_a_panic() {
    if !have_wgrib2() {
        return;
    }
    let seed = wave_small();
    let mut bad = Vec::new();
    for (name, t) in [("d_ieee.grib2", "ieee"), ("d_aec.grib2", "aec")] {
        let f = derive(name, &seed, &["-set_grib_type", t], false);
        let packing = wg(&[p(&f), "-packing"]);
        let m = read_all(&f).remove(0);
        match std::panic::catch_unwind(move || m.unpack_data().map(|v| v.len())) {
            Err(_) => bad.push(format!("{name} ({}): unpack_data PANICKED", packing.trim())),
            Ok(Ok(n)) => {
                // decoded after all: then it must agree with wgrib2
                let m = &read_all(&f)[0];
                let v = m.unpack_data().unwrap();
                assert_eq!(v.len(), n);
                bad.extend(compare_values(name, &v, &wgrib2_values(&f, 1)));
            }
            Ok(Err(e)) => eprintln!("{name}: Err as expected: {e}"),
        }
    }
    report(bad);
}
