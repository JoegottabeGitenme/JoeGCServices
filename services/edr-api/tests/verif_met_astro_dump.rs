//! Audit helper (area edr-met): dump what `edr_api::astro` computes for a spread of places and
//! dates so it can be compared numerically against the `ephem` Python package
//! (`.verification/scratch/edr-met/astro_compare.py`).
//!
//! Does nothing unless `VERIF_MET_ASTRO_CSV` names an output file:
//!
//! ```text
//! VERIF_MET_ASTRO_CSV=/abs/path/astro_rust.csv \
//!   cargo test -p edr-api -j 3 --test verif_met_astro_dump -- --test-threads=1 --nocapture
//! ```

use std::io::Write;

use chrono::{NaiveDate, TimeZone, Utc};
use edr_api::astro::{compute_lunar, compute_solar, compute_sunrise_sunset};

const PLACES: &[(&str, f64, f64)] = &[
    ("denver", 39.7392, -104.9903),
    ("quito_equator", 0.0, -78.5),
    ("sydney", -33.87, 151.21),
    ("london", 51.5, -0.12),
    ("tokyo", 35.68, 139.69),
    ("tromso_70n", 70.0, 20.0),
    ("fiji_178e", -17.7, 178.0),
    ("adak_176w", 51.88, -176.65),
    ("chukotka_179_9e", 65.0, 179.9),
    ("mcmurdo_78s", -77.85, 166.67),
    ("anchorage", 61.2, -149.9),
];

const DATES: &[(i32, u32, u32)] = &[
    (2026, 1, 15),
    (2026, 3, 20),
    (2026, 6, 21),
    (2026, 9, 23),
    (2026, 12, 21),
    (2027, 2, 6),
];

#[test]
fn dump_astro_values_for_the_ephem_comparison() {
    let Ok(path) = std::env::var("VERIF_MET_ASTRO_CSV") else {
        eprintln!("VERIF_MET_ASTRO_CSV not set: nothing dumped");
        return;
    };
    let mut out = std::fs::File::create(&path).expect("create csv");
    writeln!(out, "kind,place,lat,lon,time,a,b,c,d,e").unwrap();
    for (name, lat, lon) in PLACES {
        for (y, m, d) in DATES {
            let date = NaiveDate::from_ymd_opt(*y, *m, *d).unwrap();
            let started = std::time::Instant::now();
            let (rise, set) = compute_sunrise_sunset(*lat, *lon, date);
            let micros = started.elapsed().as_micros();
            // kind=riseset: a=sunrise unix (or empty), b=sunset unix (or empty), c=micros taken
            writeln!(
                out,
                "riseset,{name},{lat},{lon},{date}T03:00:00Z,{},{},{micros},,",
                rise.map_or(String::new(), |v| v.to_string()),
                set.map_or(String::new(), |v| v.to_string()),
            )
            .unwrap();
            for hour in [0u32, 6, 12, 18] {
                let t = Utc.with_ymd_and_hms(*y, *m, *d, hour, 0, 0).unwrap();
                let s = compute_solar(*lat, *lon, &t);
                let l = compute_lunar(*lat, *lon, &t);
                // kind=instant: a=sun altitude, b=sun azimuth, c=solar noon unix,
                //               d=moon illumination, e=moon age days
                writeln!(
                    out,
                    "instant,{name},{lat},{lon},{},{},{},{},{},{}",
                    t.format("%Y-%m-%dT%H:%M:%SZ"),
                    s.altitude,
                    s.azimuth,
                    s.solar_noon,
                    l.illumination,
                    l.age_days
                )
                .unwrap();
                // kind=phase: a=phase name
                writeln!(
                    out,
                    "phase,{name},{lat},{lon},{},{},,,,",
                    t.format("%Y-%m-%dT%H:%M:%SZ"),
                    l.phase.as_str()
                )
                .unwrap();
            }
        }
    }
    eprintln!("wrote {path}");
}
