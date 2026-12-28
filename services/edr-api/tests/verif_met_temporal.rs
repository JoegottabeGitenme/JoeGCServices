//! Audit (area edr-met): temporal interpolation and time-axis handling of the EDR position
//! handler, through the public helpers it is built from.
//!
//! ```text
//! cargo test -p edr-api -j 3 --test verif_met_temporal -- --test-threads=4
//! ```
//!
//! Tests named `bug_*` FAIL today; each documents a finding in
//! `.verification/findings/edr-met.md`. The others pass.

use chrono::{DateTime, Duration, TimeZone, Utc};
use edr_api::temporal_interpolation::{
    calculate_weight, expand_interval_bounded, expand_interval_with_step, find_bracketing_times,
    interpolate_parameter_f32, interpolate_parameter_in_time, interpolation_class,
    interval_step_count, linear_interpolate_f32, parse_iso8601_duration, InterpolationClass,
    IntervalExpansionError,
};
use edr_protocol::{coverage_json::CovJsonParameter, CoverageJson};

fn t(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 26, h, m, 0).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Correct today
// ---------------------------------------------------------------------------------------------

/// Linear interpolation of an instantaneous field between two forecast steps: weights are the
/// fractions of the interval, an exact step is returned as is, a missing neighbour gives NaN.
#[test]
fn instantaneous_fields_are_interpolated_linearly_in_time() {
    let steps = [t(0, 0), t(3, 0), t(6, 0)];
    let (before, after) = find_bracketing_times(t(4, 0), &steps);
    assert_eq!((before, after), (Some(t(3, 0)), Some(t(6, 0))));
    let w = calculate_weight(t(3, 0), t(6, 0), t(4, 0));
    assert!((w - 1.0 / 3.0).abs() < 1e-12);
    // 280 K at 03Z, 286 K at 06Z -> 282 K at 04Z
    assert!((linear_interpolate_f32(280.0, 286.0, w) - 282.0).abs() < 1e-4);
    assert_eq!(linear_interpolate_f32(280.0, 286.0, 0.0), 280.0);
    assert_eq!(linear_interpolate_f32(280.0, 286.0, 1.0), 286.0);
    assert!(linear_interpolate_f32(f32::NAN, 286.0, 0.5).is_nan());
    // an instant that is a step brackets as (itself, next): weight 0, no blending
    let (before, _) = find_bracketing_times(t(3, 0), &steps);
    assert_eq!(before, Some(t(3, 0)));
}

/// Interval expansion includes both ends and nothing outside.
#[test]
fn an_interval_expands_to_both_ends_inclusive() {
    let times = expand_interval_with_step(t(0, 0), t(1, 0), Duration::minutes(15));
    assert_eq!(times.len(), 5);
    assert_eq!(times.first(), Some(&t(0, 0)));
    assert_eq!(times.last(), Some(&t(1, 0)));
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// F-MET-08. `interpolation=linear` used to blend every parameter with `linear_interpolate_f32`
/// (`handlers/position.rs` `QueryStrategy::Interpolate`), whatever it is. The collections serve
/// directions in degrees (NBM `WDIR`, GFS-Wave `WDIR`, `WVDIR`, `DIRPW`): a wind backing from 350
/// to 010 through north was reported as a southerly halfway between the two steps.
///
/// Fix (WX-089): `linear_interpolate_f32` stays the plain linear blend it documents (it is right
/// for temperatures); the parameter-aware entry point is `interpolate_parameter_f32`, which this
/// test now exercises for every direction parameter served.
#[test]
fn bug_a_direction_interpolated_between_350_and_010_points_south() {
    for param in ["WDIR", "WVDIR", "DIRPW", "wind_direction"] {
        assert_eq!(interpolation_class(param), InterpolationClass::Circular);
        let halfway = interpolate_parameter_f32(param, 350.0, 10.0, 0.5);
        let off_north = halfway.min(360.0 - halfway); // angular distance from 0/360
        assert!(
            (0.0..360.0).contains(&halfway) && off_north < 5.0,
            "{param} 350 deg at one step and 010 deg at the next: halfway is {halfway} deg, \
             {off_north} deg away from north"
        );
        // a quarter of the way from 350 to 010 is 355
        let quarter = interpolate_parameter_f32(param, 350.0, 10.0, 0.25);
        assert!((quarter - 355.0).abs() < 0.2, "{param}: {quarter}");
        // no wrap involved: same as linear
        let plain = interpolate_parameter_f32(param, 90.0, 100.0, 0.5);
        assert!((plain - 95.0).abs() < 0.01, "{param}: {plain}");
    }
    // a scalar is still blended linearly
    assert_eq!(interpolate_parameter_f32("TMP", 350.0, 10.0, 0.5), 180.0);
}

/// F-MET-08 (same mechanism). Category flags and codes were blended too: `CRAIN`/`CSNOW` 0/1 flags
/// and MRMS `PRECIP_FLAG` codes (0 none, 3 snow, 7 hail, ...). grid-processor takes care never to
/// blend them in space (`is_categorical_parameter`); in time the nearer step is now taken.
#[test]
fn bug_a_category_code_interpolated_in_time_is_a_code_that_was_never_there() {
    // PRECIP_FLAG 1 (warm stratiform rain) at one step, 7 (hail) at the next
    let halfway = interpolate_parameter_f32("PRECIP_FLAG", 1.0, 7.0, 0.5);
    assert!(
        halfway == 1.0 || halfway == 7.0,
        "between code 1 and code 7 the answer is {halfway}: code 4 is a different category"
    );
    assert_eq!(interpolate_parameter_f32("PRECIP_FLAG", 1.0, 7.0, 0.2), 1.0);
    assert_eq!(interpolate_parameter_f32("PRECIP_FLAG", 1.0, 7.0, 0.8), 7.0);
    for flag in ["CRAIN", "CSNOW", "CFRZR", "CICEP"] {
        let v = interpolate_parameter_f32(flag, 0.0, 1.0, 0.4);
        assert!(v == 0.0 || v == 1.0, "{flag}: {v}");
    }
}

/// F-MET-08 (same mechanism). Accumulations, period extremes and period probabilities are valid
/// for the period ENDING at their step: an instant between two steps lies inside the later
/// step's period and gets that value, not a blend of two different periods' totals.
#[test]
fn a_period_quantity_between_two_steps_is_the_value_of_the_period_containing_the_instant() {
    for param in [
        "APCP", "APCP06", "QPE_01H", "TMAX", "TMIN", "POP12", "ASNOW06",
    ] {
        assert_eq!(
            interpolation_class(param),
            InterpolationClass::Period,
            "{param}"
        );
        // 0 mm in the period ending 06Z, 12 mm in the one ending 12Z; at 09Z it is the latter
        assert_eq!(
            interpolate_parameter_f32(param, 0.0, 12.0, 0.5),
            12.0,
            "{param}"
        );
        assert_eq!(
            interpolate_parameter_f32(param, 0.0, 12.0, 0.01),
            12.0,
            "{param}"
        );
        assert_eq!(
            interpolate_parameter_f32(param, 0.0, 12.0, 0.0),
            0.0,
            "{param}"
        );
    }
}

/// F-MET-08 (fallback arms). With one neighbouring step missing the handler used to answer with
/// the other step's value under the interpolated instant. Now there is no answer.
#[test]
fn a_missing_neighbour_is_not_replaced_by_the_other_steps_value() {
    assert_eq!(
        interpolate_parameter_in_time("TMP", Some(280.0), None, 0.5),
        None
    );
    assert_eq!(
        interpolate_parameter_in_time("TMP", None, Some(286.0), 0.5),
        None
    );
    assert_eq!(
        interpolate_parameter_in_time("WDIR", Some(350.0), None, 0.5),
        None
    );
    assert_eq!(interpolate_parameter_in_time("TMP", None, None, 0.5), None);
    assert_eq!(
        interpolate_parameter_in_time("TMP", Some(280.0), Some(286.0), 0.5),
        Some(283.0)
    );
    // a category takes the nearer step; if that one is missing there is no answer
    assert_eq!(
        interpolate_parameter_in_time("CRAIN", Some(1.0), None, 0.25),
        Some(1.0)
    );
    assert_eq!(
        interpolate_parameter_in_time("CRAIN", Some(1.0), None, 0.75),
        None
    );
}

/// F-MET-09. `step` is parsed by `parse_iso8601_duration`, which only knows D, H, M and S and
/// returns `Some(0)` for anything else it does not recognise instead of `None`. A zero step makes
/// `expand_interval_with_step` return just the start, so `step=P1W` or `step=P1M` silently
/// answers with ONE instant instead of a 400.
#[test]
fn bug_unsupported_durations_parse_as_zero_instead_of_being_rejected() {
    let mut wrong = Vec::new();
    for s in ["P1W", "P1M", "P1Y", "PT5X", "P", "PT", "Pgarbage"] {
        if let Some(d) = parse_iso8601_duration(s) {
            if d == Duration::zero() {
                wrong.push(format!("{s} -> zero"));
            }
        }
    }
    // a negative step is accepted as well
    if let Some(d) = parse_iso8601_duration("PT-10M") {
        wrong.push(format!("PT-10M -> {} s", d.num_seconds()));
    }
    // and the consequence for a request
    let times = expand_interval_with_step(t(0, 0), t(6, 0), parse_iso8601_duration("P1W").unwrap());
    eprintln!(
        "step=P1W over a 6 h interval gives {} instant(s)",
        times.len()
    );
    assert!(wrong.is_empty(), "accepted: {}", wrong.join(", "));
}

/// F-MET-10. A `datetime` LIST with an instant the collection does not hold (and no
/// `interpolation`): the handler drops that instant from its query plan
/// (`handlers/position.rs:746-749`, "silently dropped") but builds the time axis from ALL
/// requested instants (`time_strings`, line 753, used at line 953). The range then has fewer
/// values than the axis and every value after the gap sits under the wrong time.
///
/// This reproduces the handler's two steps with the public pieces it uses.
#[test]
fn bug_a_list_with_an_unavailable_instant_shifts_the_values_under_the_wrong_times() {
    let available = [t(0, 0), t(1, 0), t(2, 0)];
    let requested = [t(0, 0), t(0, 30), t(2, 0)]; // 00:30 is not a step

    // The handler's own plan (WX-062): this test used to re-implement the old, buggy plan by
    // hand (a filter that dropped the instant), which no fix of the handler could turn green.
    let plan = edr_api::handlers::position::plan_time_queries(
        &requested,
        &available,
        edr_protocol::queries::TemporalInterpolationMethod::None,
    );
    // the t axis: all requested instants
    let time_strings: Vec<String> = requested
        .iter()
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .collect();
    // one value per plan entry (here: the hour as the value), null for an unavailable instant
    let values: Vec<Option<f32>> = plan
        .iter()
        .map(|(_, strategy)| match strategy {
            edr_api::handlers::position::QueryStrategy::Exact(t) => {
                Some(chrono::Timelike::hour(t) as f32)
            }
            _ => None,
        })
        .collect();
    assert_eq!(values, vec![Some(0.0), None, Some(2.0)]);

    let coverage = CoverageJson::point_series(-105.0, 40.0, time_strings, None).with_time_series(
        "TMP",
        CovJsonParameter::new("TMP"),
        values,
    );
    let json = serde_json::to_value(&coverage).unwrap();
    let axis = json["domain"]["axes"]["t"]["values"].as_array().unwrap();
    let range = json["ranges"]["TMP"]["values"].as_array().unwrap();
    eprintln!("t axis: {axis:?}\nvalues: {range:?}");
    assert_eq!(
        axis.len(),
        range.len(),
        "the t axis has {} instants but the range {} values: the value for {} is at index 1, \
         under {}",
        axis.len(),
        range.len(),
        axis[2],
        axis[1]
    );
}

/// F-MET-15. The astro handler used to expand `datetime=start/end` with `step` into a `Vec` of
/// every instant FIRST (`expand_interval_with_step`) and only then reject more than 1000 of them.
/// Nothing bounded the interval or the step, so the expansion itself was the cost: two days at
/// `step=PT1S` is 172 801 instants; `1970-01-01/2026-01-01` at PT1S is 1.77e9 instants = 21 GB.
///
/// Fix (WX-091): the handlers (astro, position) call `expand_interval_bounded`, which counts
/// the instants arithmetically and refuses before allocating. This test now drives that
/// function, with the handler's own limit; `expand_interval_with_step` remains as the documented
/// unbounded helper and is no longer reachable from a request.
#[test]
fn bug_an_interval_is_fully_materialised_before_the_1000_step_limit_is_applied() {
    const ASTRO_LIMIT: usize = edr_api::handlers::astro::MAX_TIME_STEPS;
    assert_eq!(ASTRO_LIMIT, 1000);
    let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let end = Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap();
    let step = parse_iso8601_duration("PT1S").unwrap();
    assert_eq!(interval_step_count(start, end, step), Some(172_801));
    assert_eq!(
        expand_interval_bounded(start, end, step, ASTRO_LIMIT),
        Err(IntervalExpansionError::TooManySteps {
            requested: 172_801,
            max: ASTRO_LIMIT
        }),
        "a request limited to {ASTRO_LIMIT} instants must be refused without expanding it"
    );

    // the sizes the finding quotes are refused in no time and with no allocation to speak of
    let started = std::time::Instant::now();
    for (from, to) in [(1970, 2026), (2000, 2100), (1970, 9999)] {
        let start = Utc.with_ymd_and_hms(from, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(to, 12, 31, 0, 0, 0).unwrap();
        let err = expand_interval_bounded(start, end, step, ASTRO_LIMIT).unwrap_err();
        assert!(
            matches!(err, IntervalExpansionError::TooManySteps { requested, .. } if requested > 1_000_000_000),
            "{err:?}"
        );
    }
    assert!(started.elapsed() < std::time::Duration::from_millis(200));

    // and a request within the limit still gets every instant, both ends included
    let times = expand_interval_bounded(start, end, Duration::hours(1), ASTRO_LIMIT).unwrap();
    assert_eq!(times.len(), 49);
    assert_eq!((times[0], times[48]), (start, end));
}
