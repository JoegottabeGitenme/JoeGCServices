//! Audit (area edr-met): the astronomy the `astro` EDR collection serves, against the `ephem`
//! Python package (PyEphem 4.x, USNO conventions: horizon -0:34, no refraction, upper limb).
//!
//! Reference values come from `.verification/scratch/edr-met/astro_refs.py` and
//! `astro_compare.py`; they are quoted next to each assertion.
//!
//! ```text
//! cargo test -p edr-api -j 3 --test verif_met_astro -- --test-threads=4
//! ```
//!
//! Tests named `bug_*` FAIL today; each documents a finding in
//! `.verification/findings/edr-met.md`. The others pass and pin behaviour that is correct.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use edr_api::astro::{compute_lunar, compute_solar, compute_sunrise_sunset, MoonPhase};
use edr_protocol::CoverageJson;

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}

fn fmt(t: Option<i64>) -> String {
    t.map_or("None".to_string(), |t| {
        Utc.timestamp_opt(t, 0).unwrap().to_rfc3339()
    })
}

// ---------------------------------------------------------------------------------------------
// Correct today
// ---------------------------------------------------------------------------------------------

/// Sunrise and sunset instants themselves are good: within 15 s of ephem at mid latitudes and the
/// equator (the full comparison over 66 place/date pairs has a maximum error of 10.6 s, at 65N in
/// June).
#[test]
fn sunrise_and_sunset_instants_match_ephem_within_15_seconds() {
    // (place, lat, lon, date, ephem sunrise, ephem sunset)
    let cases = [
        (
            "denver",
            39.7392,
            -104.9903,
            (2026, 6, 21),
            1782041533i64,
            1782095487i64,
        ),
        (
            "london",
            51.5,
            -0.12,
            (2026, 12, 21),
            1797840219,
            1797868406,
        ),
        ("quito", 0.0, -78.5, (2026, 3, 20), 1774005487, 1774049077),
    ];
    for (name, lat, lon, (y, m, d), want_rise, want_set) in cases {
        let (rise, set) =
            compute_sunrise_sunset(lat, lon, NaiveDate::from_ymd_opt(y, m, d).unwrap());
        let (rise, set) = (rise.expect("sunrise"), set.expect("sunset"));
        assert!(
            (rise - want_rise).abs() <= 15,
            "{name}: sunrise {rise} vs ephem {want_rise}"
        );
        assert!(
            (set - want_set).abs() <= 15,
            "{name}: sunset {set} vs ephem {want_set}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// F-MET-01. `sun_altitude` is the sun's ECLIPTIC LATITUDE (always ~0, printed as ~360 or ~0) and
/// `sun_azimuth` its ECLIPTIC LONGITUDE (the same for every place on Earth at a given instant).
/// ephem: Denver 2026-06-21T18:00Z alt 69.110 az 136.697; London 2026-12-21T00:00Z alt -61.934.
#[test]
fn bug_sun_altitude_and_azimuth_are_not_the_suns_position_in_the_sky() {
    let denver = compute_solar(39.7392, -104.9903, &utc(2026, 6, 21, 18, 0));
    let london_midnight = compute_solar(51.5, -0.12, &utc(2026, 12, 21, 0, 0));
    let sydney = compute_solar(-33.87, 151.21, &utc(2026, 6, 21, 18, 0));
    eprintln!(
        "denver alt {} az {} | london midnight alt {} | sydney (same instant as denver) az {}",
        denver.altitude, denver.azimuth, london_midnight.altitude, sydney.azimuth
    );
    assert!(
        (-90.0..=90.0).contains(&denver.altitude),
        "an altitude must lie in [-90, 90], got {}",
        denver.altitude
    );
    assert!(
        (denver.altitude - 69.110).abs() < 1.0,
        "Denver solstice 18Z: altitude {} (ephem 69.110)",
        denver.altitude
    );
    assert!(
        (denver.azimuth - 136.697).abs() < 1.0,
        "Denver solstice 18Z: azimuth {} (ephem 136.697)",
        denver.azimuth
    );
    assert!(
        london_midnight.altitude < -50.0,
        "London at midnight in December: the sun is 62 degrees below the horizon, got {}",
        london_midnight.altitude
    );
    assert!(
        (denver.azimuth - sydney.azimuth).abs() > 1.0,
        "Denver and Sydney cannot see the sun at the same azimuth at the same instant"
    );
}

/// F-MET-02. `solar_noon` is 12:00 UTC of the date whatever the longitude.
/// ephem: Denver transit 2026-06-21T19:01:51Z (1782068511).
#[test]
fn bug_solar_noon_is_twelve_utc_everywhere() {
    let denver = compute_solar(39.7392, -104.9903, &utc(2026, 6, 21, 18, 0));
    let err = denver.solar_noon - 1782068511;
    assert!(
        err.abs() < 300,
        "Denver solar noon {} is {} s from the sun's transit (ephem 2026-06-21T19:01:51Z)",
        fmt(Some(denver.solar_noon)),
        err
    );
}

/// F-MET-03. The moon's age is counted from J2000.0 as if that were a new moon. The new moon was
/// 2000-01-06 18:14 UTC, 5.26 days later, so age, illumination and phase are those of a moon ~5.5
/// days ahead of the real one.
/// ephem: 2026-01-03T10:03Z is FULL (illumination 0.9986, age 14.35 d); 2026-01-18T19:52Z is NEW
/// (illumination 0.0009); 2026-03-20T12:00Z illumination 0.028, age 1.44 d.
#[test]
fn bug_moon_age_illumination_and_phase_are_five_days_ahead() {
    let full = compute_lunar(0.0, 0.0, &utc(2026, 1, 3, 10, 3));
    let new = compute_lunar(0.0, 0.0, &utc(2026, 1, 18, 19, 52));
    let thin = compute_lunar(0.0, 0.0, &utc(2026, 3, 20, 12, 0));
    eprintln!(
        "full moon instant: illum {:.3} age {:.2} {:?} | new moon instant: illum {:.3} age {:.2} {:?} | \
         1.4-day-old moon: illum {:.3} age {:.2} {:?}",
        full.illumination, full.age_days, full.phase,
        new.illumination, new.age_days, new.phase,
        thin.illumination, thin.age_days, thin.phase
    );
    assert!(
        full.illumination > 0.95,
        "at the instant of full moon the illuminated fraction is {:.3} (ephem 0.9986)",
        full.illumination
    );
    assert_eq!(
        full.phase,
        MoonPhase::FullMoon,
        "at the instant of full moon"
    );
    assert!(
        new.illumination < 0.05,
        "at the instant of new moon the illuminated fraction is {:.3} (ephem 0.0009)",
        new.illumination
    );
    assert!(
        (thin.age_days - 1.442).abs() < 0.5,
        "2026-03-20T12Z: age {:.2} d (ephem 1.44 d)",
        thin.age_days
    );
}

/// F-MET-04. During polar night and midnight sun the handler documents `null`
/// ("Null during polar night" / "Null during midnight sun"), and `compute_sunrise_sunset` documents
/// `(None, None)`. What comes back is the sunrise and sunset of another month, labelled with the
/// requested date. ephem raises NeverUpError / AlwaysUpError for all four.
#[test]
fn bug_polar_night_and_midnight_sun_return_another_months_sunrise() {
    let cases = [
        ("Tromso 70N, midnight sun", 70.0, 20.0, (2026, 6, 21)),
        ("Tromso 70N, polar night", 70.0, 20.0, (2026, 12, 21)),
        ("McMurdo 78S, polar night", -77.85, 166.67, (2026, 6, 21)),
        ("McMurdo 78S, midnight sun", -77.85, 166.67, (2026, 12, 21)),
    ];
    let mut wrong = Vec::new();
    for (name, lat, lon, (y, m, d)) in cases {
        let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let (rise, set) = compute_sunrise_sunset(lat, lon, date);
        eprintln!("{name} {date}: sunrise {} sunset {}", fmt(rise), fmt(set));
        if rise.is_some() || set.is_some() {
            wrong.push(format!(
                "{name} {date}: sunrise {} sunset {}",
                fmt(rise),
                fmt(set)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "no sunrise/sunset exists on these dates:\n{}",
        wrong.join("\n")
    );
}

/// F-MET-05. Which day's sunrise and sunset a request gets depends on whether the sun happens to
/// be up at 03:00 UTC. For Alaska in summer it is, so a request made at local noon gets the
/// PREVIOUS local day's pair: both already in the past, the "sunset" 12 hours ago, while the sun
/// is 47 degrees up (ephem: Anchorage 2026-06-21T20:00Z altitude 46.9).
#[test]
fn bug_daytime_request_gets_a_sunrise_sunset_pair_that_does_not_contain_it() {
    let t = utc(2026, 6, 21, 20, 0); // 12:00 AKDT
    let s = compute_solar(61.2, -149.9, &t);
    let (rise, set) = (s.sunrise.expect("sunrise"), s.sunset.expect("sunset"));
    eprintln!(
        "Anchorage at {t}: sunrise {} sunset {}",
        fmt(Some(rise)),
        fmt(Some(set))
    );
    assert!(
        rise <= t.timestamp() && t.timestamp() <= set,
        "the sun is up at {t}, so that day's sunrise..sunset must contain it; got {} .. {}",
        fmt(Some(rise)),
        fmt(Some(set))
    );
}

/// F-MET-06. The handler writes Unix timestamps into the CoverageJSON range as `f32`
/// (`handlers/astro.rs` `add_timestamp_parameter`: `v as f32`). An f32 has 24 bits of mantissa;
/// near 1.78e9 its values are 128 s apart, so every sunrise/sunset/solar-noon time is rounded to a
/// multiple of 128 s (up to 64 s off) before it reaches the client.
#[test]
fn bug_unix_timestamps_do_not_survive_the_f32_range() {
    let (rise, _) = compute_sunrise_sunset(
        39.7392,
        -104.9903,
        NaiveDate::from_ymd_opt(2026, 6, 21).unwrap(),
    );
    let rise = rise.unwrap();

    // the handler's own function, with a single value
    let coverage = edr_api::handlers::astro::add_timestamp_parameter(
        CoverageJson::point(
            -104.9903,
            39.7392,
            Some("2026-06-21T18:00:00Z".to_string()),
            None,
        ),
        "sunrise_time",
        "Sunrise Time",
        "Sunrise",
        vec![Some(rise)],
    );
    let json = serde_json::to_value(&coverage).unwrap();
    assert_eq!(json["ranges"]["sunrise_time"]["dataType"], "integer");
    let served = json["ranges"]["sunrise_time"]["values"][0]
        .as_i64()
        .expect("an integer in the JSON, not a float");

    eprintln!(
        "computed {rise} ({}) served {served} ({})",
        fmt(Some(rise)),
        fmt(Some(served))
    );
    assert_eq!(
        served,
        rise,
        "sunrise computed as {} is served as {} ({} s off)",
        fmt(Some(rise)),
        fmt(Some(served)),
        served - rise
    );
}

/// F-MET-07 (cost). One polar date costs a search over months of 10-minute SPA steps, and the
/// handler runs it once per requested instant (inside `compute_solar`) plus once per date, on the
/// async worker. Prints the timing; fails when a polar date costs more than 20x a mid-latitude one
/// (the ratio does not depend on the build profile; measured ~120x).
#[test]
fn bug_one_polar_date_costs_a_months_long_search() {
    let mid = std::time::Instant::now();
    compute_sunrise_sunset(
        39.7392,
        -104.9903,
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(),
    );
    let mid = mid.elapsed();
    let polar = std::time::Instant::now();
    compute_sunrise_sunset(
        -77.85,
        166.67,
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(),
    );
    let polar = polar.elapsed();
    eprintln!("mid-latitude date: {mid:?}; polar date: {polar:?} (debug build)");
    let ratio = polar.as_secs_f64() / mid.as_secs_f64().max(1e-9);
    assert!(
        ratio < 20.0,
        "one polar date took {polar:?} against {mid:?} at mid latitudes ({ratio:.0}x); a 1000-step request does this 1000+ times"
    );
}
