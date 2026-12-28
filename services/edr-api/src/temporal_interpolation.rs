//! Temporal interpolation utilities for EDR API queries.
//!
//! This module provides functions to interpolate weather data values between
//! available timesteps, enabling users to request data at arbitrary times
//! even when the underlying data is only available at discrete intervals.

use chrono::{DateTime, Duration, Utc};

/// Find the two times that bracket a target time in a sorted list of available times.
///
/// Returns `(before, after)` where:
/// - `before` is the latest time <= target
/// - `after` is the earliest time > target
///
/// Returns `(None, None)` if the available times list is empty.
/// Returns `(Some(time), None)` if target is at or after the last available time.
/// Returns `(None, Some(time))` if target is before the first available time.
pub fn find_bracketing_times(
    target: DateTime<Utc>,
    available_times: &[DateTime<Utc>],
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    if available_times.is_empty() {
        return (None, None);
    }

    // Find the first time that is > target
    let after_idx = available_times.iter().position(|&t| t > target);

    match after_idx {
        None => {
            // Target is at or after all available times
            (available_times.last().copied(), None)
        }
        Some(0) => {
            // Target is before all available times
            (None, Some(available_times[0]))
        }
        Some(idx) => {
            // Target is between two times
            (Some(available_times[idx - 1]), Some(available_times[idx]))
        }
    }
}

/// Calculate the interpolation weight for a target time between two bracketing times.
///
/// Returns a value between 0.0 and 1.0 representing the relative position of
/// the target time within the interval [before_time, after_time].
///
/// - Returns 0.0 if target == before_time
/// - Returns 1.0 if target == after_time
/// - Returns 0.5 if target is exactly halfway between
///
/// Panics if before_time >= after_time.
pub fn calculate_weight(
    before_time: DateTime<Utc>,
    after_time: DateTime<Utc>,
    target_time: DateTime<Utc>,
) -> f64 {
    assert!(before_time < after_time, "before_time must be < after_time");

    let total_duration = (after_time - before_time).num_seconds();
    let target_offset = (target_time - before_time).num_seconds();

    if total_duration == 0 {
        return 0.0;
    }

    (target_offset as f64) / (total_duration as f64)
}

/// Linearly interpolate between two f32 values.
///
/// Returns: `before_value * (1 - weight) + after_value * weight`
///
/// The weight should be between 0.0 and 1.0:
/// - weight = 0.0 returns before_value
/// - weight = 1.0 returns after_value
/// - weight = 0.5 returns the average
///
/// If either value is NaN or infinite, returns NaN.
pub fn linear_interpolate_f32(before_value: f32, after_value: f32, weight: f64) -> f32 {
    // Handle NaN and infinite values
    if !before_value.is_finite() || !after_value.is_finite() {
        return f32::NAN;
    }

    let before_weight = 1.0 - weight;
    (before_value as f64 * before_weight + after_value as f64 * weight) as f32
}

/// How a parameter's values may be combined when a value is wanted between two samples
/// (two forecast steps in time, or neighbouring grid cells in space).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpolationClass {
    /// Instantaneous scalar quantity (temperature, pressure, wind speed, ...): weighted mean.
    Linear,
    /// Direction in degrees, 0..360 wrapping through north (wind/wave direction): the weighted
    /// mean of the unit vectors, never of the numbers (350 and 010 average to 000, not 180).
    Circular,
    /// Category code or on/off flag (precipitation type, weather code): a blend is a code that
    /// was never there, so one of the samples is picked (the nearest).
    Categorical,
    /// Quantity that belongs to a whole period ending at its valid time: accumulations
    /// (`APCP06` = precipitation over the 6 h before the valid time), period extremes
    /// (`TMAX`/`TMIN`), period probabilities (`POP12`) and period averages. It is not a sample
    /// of a continuous signal, so it is not blended in time; an instant inside the period is
    /// answered with that period's value. (In space it behaves like `Linear`.)
    Period,
}

/// Direction parameters (degrees clockwise from north), compared case-insensitively.
/// GFS-Wave `WDIR`, `WVDIR`, `DIRPW`, `SWDIR`; NBM/NDFD `WDIR`; observation collections
/// `wind_direction`, `mean_wave_direction`. Any name ending in `_direction` or `_dir` also counts.
const CIRCULAR_PARAMETERS: &[&str] = &[
    "WDIR",
    "WVDIR",
    "DIRPW",
    "SWDIR",
    "DIRSW",
    "WIND_DIRECTION",
    "MEAN_WAVE_DIRECTION",
];

/// Category codes beyond grid-processor's `is_categorical_parameter` list
/// (`PRECIP_FLAG`, `CRAIN`, `CSNOW`, `CFRZR`, `CICEP`).
const CATEGORICAL_PARAMETERS: &[&str] = &["PTYPE", "WX", "WEATHER", "FLIGHT_CATEGORY", "ALERT"];

/// Period quantities by exact name: period extremes.
const PERIOD_PARAMETERS: &[&str] = &["TMAX", "TMIN", "MAXRH", "MINRH"];

/// Period quantities by name prefix: accumulations and period probabilities as the model configs
/// name them (`time_range: {type: accumulation}` in `config/models/*.yaml`): `APCP`, `APCP01`,
/// `APCP06`, MRMS `QPE_01H`.., `ASNOW06`, `FZRA06`, `PSNOW06`, `PFZRA06`, `POP01/06/12`, `PTSTM12`.
const PERIOD_PREFIXES: &[&str] = &[
    "APCP", "QPE_", "ASNOW", "FZRA", "PSNOW", "PFZRA", "POP", "PTSTM",
];

/// Period quantities by name suffix: LDAS accumulated (`Qs_acc`) and time-averaged
/// (`Rainf_tavg`) fields.
const PERIOD_SUFFIXES: &[&str] = &["_ACC", "_TAVG"];

/// Classify a parameter by name (case-insensitive) for interpolation.
///
/// The EDR collections carry no per-parameter interpolation metadata, so this is the single
/// documented name list (see the constants above); anything not named is `Linear`.
pub fn interpolation_class(parameter: &str) -> InterpolationClass {
    let name = parameter.trim().to_ascii_uppercase();
    if CIRCULAR_PARAMETERS.contains(&name.as_str())
        || name.ends_with("_DIRECTION")
        || name.ends_with("_DIR")
    {
        return InterpolationClass::Circular;
    }
    if grid_processor::downsample::is_categorical_parameter(&name)
        || CATEGORICAL_PARAMETERS.contains(&name.as_str())
    {
        return InterpolationClass::Categorical;
    }
    if PERIOD_PARAMETERS.contains(&name.as_str())
        || PERIOD_PREFIXES.iter().any(|p| name.starts_with(p))
        || PERIOD_SUFFIXES.iter().any(|s| name.ends_with(s))
    {
        return InterpolationClass::Period;
    }
    InterpolationClass::Linear
}

/// Weighted circular mean of directions in degrees: `(value, weight)` pairs are summed as unit
/// vectors and the direction of the resultant is returned in `[0, 360)`.
///
/// Returns NaN if any value is not finite, or if the resultant vanishes (e.g. 090 and 270 with
/// equal weights: every direction is equally right, so there is no answer).
pub fn circular_mean_deg(samples: &[(f32, f64)]) -> f32 {
    let (mut x, mut y, mut total) = (0.0f64, 0.0f64, 0.0f64);
    for &(value, weight) in samples {
        if !value.is_finite() {
            return f32::NAN;
        }
        let rad = (value as f64).to_radians();
        x += weight * rad.cos();
        y += weight * rad.sin();
        total += weight;
    }
    if total <= 0.0 || x.hypot(y) < 1e-9 * total {
        return f32::NAN;
    }
    let deg = y.atan2(x).to_degrees().rem_euclid(360.0) as f32;
    // -1e-9 degrees becomes 360.0 after the f32 cast
    if deg >= 360.0 {
        0.0
    } else {
        deg
    }
}

/// Value of `parameter` at a time between two steps, by the parameter's
/// [`InterpolationClass`]. `weight` is the position of the instant in the interval
/// (0 = the before step, 1 = the after step; see [`calculate_weight`]).
///
/// - `Linear`: [`linear_interpolate_f32`].
/// - `Circular`: along the shorter arc ([`circular_mean_deg`]); for two exactly opposite
///   directions at the midpoint, the nearer step's value.
/// - `Categorical`: the nearer step's value (the earlier one on a tie).
/// - `Period`: the after step's value, whose period `(before, after]` contains the instant;
///   the before step's value only at `weight == 0`.
///
/// Returns NaN when a value the answer needs is NaN/infinite: a missing neighbour is never
/// replaced by the other one.
pub fn interpolate_parameter_f32(
    parameter: &str,
    before_value: f32,
    after_value: f32,
    weight: f64,
) -> f32 {
    let weight = weight.clamp(0.0, 1.0);
    let pick = |value: f32| if value.is_finite() { value } else { f32::NAN };
    let nearest = || {
        if weight <= 0.5 {
            pick(before_value)
        } else {
            pick(after_value)
        }
    };
    match interpolation_class(parameter) {
        InterpolationClass::Linear => linear_interpolate_f32(before_value, after_value, weight),
        InterpolationClass::Circular => {
            if !before_value.is_finite() || !after_value.is_finite() {
                return f32::NAN;
            }
            let mean = circular_mean_deg(&[(before_value, 1.0 - weight), (after_value, weight)]);
            if mean.is_nan() {
                nearest()
            } else {
                mean
            }
        }
        InterpolationClass::Categorical => nearest(),
        InterpolationClass::Period => {
            if weight <= 0.0 {
                pick(before_value)
            } else {
                pick(after_value)
            }
        }
    }
}

/// [`interpolate_parameter_f32`] over optional samples, as the position handler holds them:
/// `None` is a step with no data. The result is `None` when a step the answer needs is missing
/// (it is not silently replaced by the other step's value).
pub fn interpolate_parameter_in_time(
    parameter: &str,
    before_value: Option<f32>,
    after_value: Option<f32>,
    weight: f64,
) -> Option<f32> {
    let value = interpolate_parameter_f32(
        parameter,
        before_value.unwrap_or(f32::NAN),
        after_value.unwrap_or(f32::NAN),
        weight,
    );
    value.is_finite().then_some(value)
}

/// Why an interval could not be expanded by [`expand_interval_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntervalExpansionError {
    /// The step is zero or negative.
    NonPositiveStep,
    /// The interval holds more instants than the caller allows. Nothing was allocated.
    TooManySteps {
        /// Instants the interval would expand to (saturated at `u64::MAX`).
        requested: u64,
        /// The caller's limit.
        max: usize,
    },
}

impl std::fmt::Display for IntervalExpansionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonPositiveStep => write!(f, "step must be greater than zero"),
            Self::TooManySteps { requested, max } => write!(
                f,
                "Too many time steps requested: {}. Maximum is {}.",
                requested, max
            ),
        }
    }
}

impl std::error::Error for IntervalExpansionError {}

/// Exact length of a duration in nanoseconds (no overflow: i128).
fn duration_nanos(d: Duration) -> i128 {
    d.num_seconds() as i128 * 1_000_000_000 + d.subsec_nanos() as i128
}

/// Number of instants `start, start + step, ...` that are `<= end`, computed arithmetically
/// (nothing is allocated, whatever the interval).
///
/// Returns 0 if `start > end` and `None` if `step` is zero or negative. Saturates at `u64::MAX`.
pub fn interval_step_count(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: Duration,
) -> Option<u64> {
    let step_ns = duration_nanos(step);
    if step_ns <= 0 {
        return None;
    }
    if start > end {
        return Some(0);
    }
    let span_ns = duration_nanos(end.signed_duration_since(start));
    Some(u64::try_from(span_ns / step_ns + 1).unwrap_or(u64::MAX))
}

/// Expand `start..=end` at `step` intervals, refusing BEFORE allocating anything when the
/// result would hold more than `max_steps` instants.
///
/// This is the variant request handlers must use: `start`, `end` and `step` come from the
/// query string, and `1970-01-01/9999-12-31` at `PT1S` is 2.5e11 instants.
/// An empty vector is returned if `start > end`.
pub fn expand_interval_bounded(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: Duration,
    max_steps: usize,
) -> Result<Vec<DateTime<Utc>>, IntervalExpansionError> {
    let count =
        interval_step_count(start, end, step).ok_or(IntervalExpansionError::NonPositiveStep)?;
    if count > max_steps as u64 {
        return Err(IntervalExpansionError::TooManySteps {
            requested: count,
            max: max_steps,
        });
    }
    let mut times = Vec::with_capacity(count as usize);
    let mut current = start;
    for _ in 0..count {
        times.push(current);
        // `current + step` panics when the sum leaves chrono's range; the last iteration's sum
        // may be past `end` by up to one (arbitrarily large) step.
        match current.checked_add_signed(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(times)
}

/// Expand a datetime interval into a list of times at regular step intervals.
///
/// **Unbounded**: the vector grows with `(end - start) / step`. Never call this with values
/// taken from a request; use [`expand_interval_bounded`] (or check [`interval_step_count`]
/// first).
///
/// Given a start time, end time, and step duration, this generates a list of
/// times starting at `start`, incrementing by `step`, up to and including `end`.
///
/// # Arguments
/// * `start` - The start of the interval
/// * `end` - The end of the interval (inclusive)
/// * `step` - The duration between each generated time
///
/// # Returns
/// A vector of DateTime values at step intervals. If step is zero or negative,
/// returns just the start time. If start > end, returns an empty vector.
///
/// # Example
/// ```
/// use chrono::{Duration, TimeZone, Utc};
/// use edr_api::temporal_interpolation::expand_interval_with_step;
///
/// // Generate times every 10 minutes from 00:00 to 00:30
/// let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
/// let end = Utc.with_ymd_and_hms(2026, 1, 13, 0, 30, 0).unwrap();
/// let step = Duration::minutes(10);
/// let times = expand_interval_with_step(start, end, step);
/// assert_eq!(times.len(), 4);
/// // Result: [00:00, 00:10, 00:20, 00:30]
/// ```
pub fn expand_interval_with_step(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: Duration,
) -> Vec<DateTime<Utc>> {
    if start > end {
        return vec![];
    }

    if step <= Duration::zero() {
        return vec![start];
    }

    let mut times = Vec::new();
    let mut current = start;

    while current <= end {
        times.push(current);
        // checked: `current + step` panics when the sum leaves chrono's representable range
        match current.checked_add_signed(step) {
            Some(next) => current = next,
            None => break,
        }
    }

    times
}

/// Parse an ISO 8601 duration string into a chrono::Duration.
///
/// Supports the fixed-length designators, each at most once and in this order:
/// `P[nW][nD][T[nH][nM][nS]]`, with unsigned integer values. For example:
/// - PT10M (10 minutes)
/// - PT1H30M (1 hour 30 minutes)
/// - P1D (1 day), P1DT12H (1 day 12 hours)
/// - P1W (7 days), P1W2D (9 days)
///
/// # Returns
/// `Some(duration)` only if the WHOLE string is a duration of that form and its total is
/// greater than zero. `None` for anything else, in particular:
/// - calendar units (`P1M`, `P1Y`): their length is not fixed, so they are refused rather
///   than read as zero;
/// - unknown designators, stray characters, repeated or misordered components (`PT5X`,
///   `Pgarbage`, `PT1M1H`);
/// - no component at all (`P`, `PT`, `P1DT`), signs or fractions (`PT-10M`, `PT+5M`, `PT0.5S`);
/// - a zero total (`PT0S`): a step or window of no length is not a usable duration;
/// - totals that overflow (`PT9999999999999999S`, `P999999999999999D`).
pub fn parse_iso8601_duration(duration_str: &str) -> Option<Duration> {
    let s = duration_str.trim().strip_prefix('P')?;

    let (date_part, time_part) = match s.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (s, None),
    };

    let mut total_seconds = 0i64;
    let mut components = 0usize;

    // Reads `<digits><designator>` items from `part`; designators must appear in the order
    // given, each at most once, and nothing else may be present.
    let mut read_part = |part: &str, designators: &[(char, i64)]| -> Option<()> {
        let mut rest = part;
        let mut next_allowed = 0usize;
        while !rest.is_empty() {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None; // sign, fraction, letter without a number, ...
            }
            let value: i64 = rest[..digits].parse().ok()?; // None on overflow
            let designator = rest[digits..].chars().next()?;
            let position = designators[next_allowed..]
                .iter()
                .position(|(d, _)| *d == designator)?;
            let seconds_per_unit = designators[next_allowed + position].1;
            total_seconds = total_seconds.checked_add(value.checked_mul(seconds_per_unit)?)?;
            components += 1;
            next_allowed += position + 1;
            rest = &rest[digits + designator.len_utf8()..];
        }
        Some(())
    };

    read_part(date_part, &[('W', 604_800), ('D', 86_400)])?;
    if let Some(time_part) = time_part {
        if time_part.is_empty() {
            return None; // "PT", "P1DT"
        }
        read_part(time_part, &[('H', 3_600), ('M', 60), ('S', 1)])?;
    }

    if components == 0 || total_seconds <= 0 {
        return None;
    }
    // `Duration::seconds` panics beyond i64::MAX milliseconds
    Duration::try_seconds(total_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_find_bracketing_times() {
        let times = vec![
            Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 13, 3, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 13, 6, 0, 0).unwrap(),
        ];

        // Target in the middle
        let target = Utc.with_ymd_and_hms(2026, 1, 13, 4, 0, 0).unwrap();
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, Some(times[1]));
        assert_eq!(after, Some(times[2]));

        // Target before all
        let target = Utc.with_ymd_and_hms(2026, 1, 12, 23, 0, 0).unwrap();
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, None);
        assert_eq!(after, Some(times[0]));

        // Target after all
        let target = Utc.with_ymd_and_hms(2026, 1, 13, 12, 0, 0).unwrap();
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, Some(times[2]));
        assert_eq!(after, None);

        // Target exactly on a time (should return that time as before, next as after)
        let target = times[1];
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, Some(times[1])); // Latest time <= target is the time itself
        assert_eq!(after, Some(times[2]));
    }

    #[test]
    fn test_calculate_weight() {
        let before = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let after = Utc.with_ymd_and_hms(2026, 1, 13, 3, 0, 0).unwrap();

        // Target at start
        let target = before;
        assert!((calculate_weight(before, after, target) - 0.0).abs() < 1e-6);

        // Target at end
        let target = after;
        assert!((calculate_weight(before, after, target) - 1.0).abs() < 1e-6);

        // Target in middle
        let target = Utc.with_ymd_and_hms(2026, 1, 13, 1, 30, 0).unwrap();
        assert!((calculate_weight(before, after, target) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_linear_interpolate_f32() {
        // Basic interpolation
        assert!((linear_interpolate_f32(0.0, 10.0, 0.0) - 0.0).abs() < 1e-6);
        assert!((linear_interpolate_f32(0.0, 10.0, 1.0) - 10.0).abs() < 1e-6);
        assert!((linear_interpolate_f32(0.0, 10.0, 0.5) - 5.0).abs() < 1e-6);
        assert!((linear_interpolate_f32(0.0, 10.0, 0.25) - 2.5).abs() < 1e-6);

        // NaN handling
        assert!(linear_interpolate_f32(f32::NAN, 10.0, 0.5).is_nan());
        assert!(linear_interpolate_f32(0.0, f32::NAN, 0.5).is_nan());
    }

    #[test]
    fn test_expand_interval_with_step() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 1, 13, 0, 30, 0).unwrap();
        let step = Duration::minutes(10);

        let times = expand_interval_with_step(start, end, step);
        assert_eq!(times.len(), 4);
        assert_eq!(
            times[0],
            Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap()
        );
        assert_eq!(
            times[1],
            Utc.with_ymd_and_hms(2026, 1, 13, 0, 10, 0).unwrap()
        );
        assert_eq!(
            times[2],
            Utc.with_ymd_and_hms(2026, 1, 13, 0, 20, 0).unwrap()
        );
        assert_eq!(
            times[3],
            Utc.with_ymd_and_hms(2026, 1, 13, 0, 30, 0).unwrap()
        );
    }

    #[test]
    fn test_interval_step_count_is_arithmetic() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 1, 13, 0, 30, 0).unwrap();
        assert_eq!(
            interval_step_count(start, end, Duration::minutes(10)),
            Some(4)
        );
        assert_eq!(
            interval_step_count(start, end, Duration::minutes(7)),
            Some(5)
        );
        assert_eq!(interval_step_count(start, end, Duration::hours(1)), Some(1));
        assert_eq!(
            interval_step_count(start, start, Duration::hours(1)),
            Some(1)
        );
        assert_eq!(interval_step_count(end, start, Duration::hours(1)), Some(0));
        assert_eq!(interval_step_count(start, end, Duration::zero()), None);
        assert_eq!(
            interval_step_count(start, end, Duration::minutes(-10)),
            None
        );
        // the whole representable range at one nanosecond: counted, not allocated
        let huge = interval_step_count(
            DateTime::<Utc>::MIN_UTC,
            DateTime::<Utc>::MAX_UTC,
            Duration::nanoseconds(1),
        )
        .unwrap();
        assert!(huge > 1u64 << 62);
        // agrees with the loop wherever the loop is affordable
        for minutes in [1, 3, 7, 11, 30, 31] {
            let step = Duration::minutes(minutes);
            assert_eq!(
                interval_step_count(start, end, step),
                Some(expand_interval_with_step(start, end, step).len() as u64)
            );
        }
    }

    #[test]
    fn test_expand_interval_bounded_refuses_before_allocating() {
        let start = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(9999, 12, 31, 0, 0, 0).unwrap();
        let started = std::time::Instant::now();
        let err = expand_interval_bounded(start, end, Duration::seconds(1), 1000).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        match err {
            IntervalExpansionError::TooManySteps { requested, max } => {
                assert_eq!(max, 1000);
                assert_eq!(requested, 253_402_214_400 + 1);
            }
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().contains("Too many time steps"));

        // exactly at the limit is fine, one more is not
        let end = start + Duration::seconds(999);
        let times = expand_interval_bounded(start, end, Duration::seconds(1), 1000).unwrap();
        assert_eq!(times.len(), 1000);
        assert_eq!(times.last(), Some(&end));
        assert!(expand_interval_bounded(start, end, Duration::seconds(1), 999).is_err());

        assert_eq!(
            expand_interval_bounded(start, end, Duration::zero(), 1000),
            Err(IntervalExpansionError::NonPositiveStep)
        );
        assert_eq!(
            expand_interval_bounded(end, start, Duration::seconds(1), 1000),
            Ok(vec![])
        );
    }

    /// `current + step` used to panic once the sum left chrono's range (F-PANIC-03).
    #[test]
    fn test_expand_interval_with_a_step_that_overflows_the_calendar_does_not_panic() {
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
        let step = Duration::seconds(9_000_000_000_000_000);
        assert_eq!(expand_interval_with_step(start, end, step), vec![start]);
        assert_eq!(
            expand_interval_bounded(start, end, step, 10),
            Ok(vec![start])
        );
        let end = DateTime::<Utc>::MAX_UTC;
        assert_eq!(
            expand_interval_bounded(start, end, step, 10),
            Ok(vec![start])
        );
    }

    #[test]
    fn test_parse_iso8601_duration() {
        assert_eq!(parse_iso8601_duration("PT10M"), Some(Duration::minutes(10)));
        assert_eq!(parse_iso8601_duration("PT30M"), Some(Duration::minutes(30)));
        assert_eq!(parse_iso8601_duration("PT1H"), Some(Duration::hours(1)));
        assert_eq!(
            parse_iso8601_duration("PT1H30M"),
            Some(Duration::minutes(90))
        );
        assert_eq!(parse_iso8601_duration("P1D"), Some(Duration::days(1)));
        assert_eq!(parse_iso8601_duration("P1DT12H"), Some(Duration::hours(36)));
        assert_eq!(parse_iso8601_duration("invalid"), None);
    }

    // =========================================================================
    // Additional edge case tests
    // =========================================================================

    #[test]
    fn test_find_bracketing_times_empty() {
        let times: Vec<DateTime<Utc>> = vec![];
        let target = Utc::now();
        let (before, after) = find_bracketing_times(target, &times);
        assert!(before.is_none());
        assert!(after.is_none());
    }

    #[test]
    fn test_find_bracketing_times_single_element() {
        let times = vec![Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap()];

        // Target before
        let target = Utc.with_ymd_and_hms(2026, 1, 12, 23, 0, 0).unwrap();
        let (before, after) = find_bracketing_times(target, &times);
        assert!(before.is_none());
        assert_eq!(after, Some(times[0]));

        // Target after
        let target = Utc.with_ymd_and_hms(2026, 1, 13, 1, 0, 0).unwrap();
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, Some(times[0]));
        assert!(after.is_none());

        // Target exactly on
        let target = times[0];
        let (before, after) = find_bracketing_times(target, &times);
        assert_eq!(before, Some(times[0]));
        assert!(after.is_none());
    }

    #[test]
    fn test_linear_interpolate_f32_infinity() {
        // Infinite values should return NaN
        assert!(linear_interpolate_f32(f32::INFINITY, 10.0, 0.5).is_nan());
        assert!(linear_interpolate_f32(0.0, f32::NEG_INFINITY, 0.5).is_nan());
        assert!(linear_interpolate_f32(f32::INFINITY, f32::NEG_INFINITY, 0.5).is_nan());
    }

    #[test]
    fn test_linear_interpolate_f32_negative_values() {
        // Negative values should work correctly
        assert!((linear_interpolate_f32(-10.0, 10.0, 0.5) - 0.0).abs() < 1e-6);
        assert!((linear_interpolate_f32(-10.0, 10.0, 0.0) - (-10.0)).abs() < 1e-6);
        assert!((linear_interpolate_f32(-10.0, 10.0, 1.0) - 10.0).abs() < 1e-6);
    }

    #[test]
    fn test_expand_interval_start_equals_end() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let end = start; // Same as start
        let step = Duration::minutes(10);

        let times = expand_interval_with_step(start, end, step);
        assert_eq!(times.len(), 1);
        assert_eq!(times[0], start);
    }

    #[test]
    fn test_expand_interval_start_after_end() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 1, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap(); // Before start
        let step = Duration::minutes(10);

        let times = expand_interval_with_step(start, end, step);
        assert!(times.is_empty());
    }

    #[test]
    fn test_expand_interval_zero_step() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 1, 13, 1, 0, 0).unwrap();
        let step = Duration::zero();

        // Zero step should return just start to avoid infinite loop
        let times = expand_interval_with_step(start, end, step);
        assert_eq!(times.len(), 1);
        assert_eq!(times[0], start);
    }

    #[test]
    fn test_expand_interval_negative_step() {
        let start = Utc.with_ymd_and_hms(2026, 1, 13, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 1, 13, 1, 0, 0).unwrap();
        let step = Duration::minutes(-10);

        // Negative step should return just start
        let times = expand_interval_with_step(start, end, step);
        assert_eq!(times.len(), 1);
        assert_eq!(times[0], start);
    }

    #[test]
    fn test_parse_iso8601_duration_seconds() {
        assert_eq!(parse_iso8601_duration("PT30S"), Some(Duration::seconds(30)));
        assert_eq!(parse_iso8601_duration("PT90S"), Some(Duration::seconds(90)));
    }

    #[test]
    fn test_parse_iso8601_duration_complex() {
        // 1 hour, 30 minutes, 45 seconds
        assert_eq!(
            parse_iso8601_duration("PT1H30M45S"),
            Some(Duration::seconds(5445))
        );

        // 2 days, 6 hours
        assert_eq!(parse_iso8601_duration("P2DT6H"), Some(Duration::hours(54)));
    }

    #[test]
    fn test_parse_iso8601_duration_invalid_formats() {
        // Missing P prefix
        assert_eq!(parse_iso8601_duration("T10M"), None);
        // Non-numeric values
        assert_eq!(parse_iso8601_duration("PTxM"), None);
        // Nothing after P / T used to parse as a zero duration (and a zero step silently
        // answered with one instant); so did every unit the parser does not know
        for s in [
            "",
            "P",
            "PT",
            "P1DT",
            "P1M",
            "P1Y",
            "P1Y2M",
            "PT5X",
            "Pgarbage",
            "P1",
            "PT1",
            "1H",
            "PT1H garbage",
            "PT1HH",
            "PT1M1H",
            "PT1S1M",
            "P1D1W",
            "P1H",
            "PT1D",
            "PTT1H",
            "PT1H1H",
            "PT-10M",
            "PT+10M",
            "P-1D",
            "PT0.5S",
            "PT1.5H",
            "PT 1H",
            "pt1h",
            "PT1h",
        ] {
            assert_eq!(parse_iso8601_duration(s), None, "{s:?}");
        }
        // A zero total is not a usable step or window
        for s in ["PT0S", "PT0M", "P0D", "P0DT0H0M0S", "P0W"] {
            assert_eq!(parse_iso8601_duration(s), None, "{s:?}");
        }
    }

    #[test]
    fn test_parse_iso8601_duration_weeks() {
        assert_eq!(parse_iso8601_duration("P1W"), Some(Duration::days(7)));
        assert_eq!(
            parse_iso8601_duration("P2W3DT4H"),
            Some(Duration::hours(17 * 24 + 4))
        );
    }

    /// F-PANIC-03: each of these used to panic (debug: multiplication overflow; any build:
    /// `Duration::seconds` out of bounds) on a value taken straight from the query string.
    #[test]
    fn test_parse_iso8601_duration_overflow_is_none_not_a_panic() {
        for s in [
            "PT9999999999999999S",
            "PT9223372036854775807S",
            "PT99999999999999999999999999S",
            "P999999999999999D",
            "P9223372036854775807W",
            "PT9223372036854775807H",
            "PT9223372036854775807M",
            "P106751991167DT9223372036854775807S",
        ] {
            assert_eq!(parse_iso8601_duration(s), None, "{s:?}");
        }
        // the largest whole number of days chrono can hold still parses
        assert_eq!(
            parse_iso8601_duration("P106751991167D"),
            Some(Duration::days(106_751_991_167))
        );
    }

    #[test]
    fn test_interpolation_class_by_name() {
        use InterpolationClass::*;
        for (name, class) in [
            ("TMP", Linear),
            ("WIND", Linear),
            ("GUST", Linear),
            ("PRATE", Linear),
            ("WEASD", Linear),
            ("PRES", Linear),
            ("WDIR", Circular),
            ("wdir", Circular),
            ("WVDIR", Circular),
            ("DIRPW", Circular),
            ("wind_direction", Circular),
            ("mean_wave_direction", Circular),
            ("PRECIP_FLAG", Categorical),
            ("CSNOW", Categorical),
            ("flight_category", Categorical),
            ("APCP", Period),
            ("APCP01", Period),
            ("QPE_24H", Period),
            ("POP06", Period),
            ("PTSTM12", Period),
            ("TMAX", Period),
            ("MINRH", Period),
            ("Qs_acc", Period),
            ("Rainf_tavg", Period),
        ] {
            assert_eq!(interpolation_class(name), class, "{name}");
        }
    }

    #[test]
    fn test_circular_mean_deg() {
        let near = |a: f32, b: f32| ((a - b + 540.0).rem_euclid(360.0) - 180.0).abs() < 0.01;
        assert!(near(circular_mean_deg(&[(350.0, 0.5), (10.0, 0.5)]), 0.0));
        assert!(near(circular_mean_deg(&[(10.0, 0.5), (350.0, 0.5)]), 0.0));
        assert!(near(
            circular_mean_deg(&[(170.0, 0.5), (190.0, 0.5)]),
            180.0
        ));
        assert!(near(circular_mean_deg(&[(0.0, 0.5), (90.0, 0.5)]), 45.0));
        assert!(near(circular_mean_deg(&[(270.0, 1.0), (10.0, 0.0)]), 270.0));
        let v = circular_mean_deg(&[(359.9, 0.5), (0.1, 0.5)]);
        assert!((0.0..360.0).contains(&v), "{v}");
        // opposite directions have no mean; NaN in gives NaN out
        assert!(circular_mean_deg(&[(90.0, 0.5), (270.0, 0.5)]).is_nan());
        assert!(circular_mean_deg(&[(f32::NAN, 0.5), (270.0, 0.5)]).is_nan());
        assert!(circular_mean_deg(&[]).is_nan());
        // ... and the time interpolation then takes the nearer step
        assert_eq!(interpolate_parameter_f32("WDIR", 90.0, 270.0, 0.5), 90.0);
    }

    #[test]
    fn test_parse_iso8601_duration_whitespace() {
        // Should handle leading/trailing whitespace
        assert_eq!(
            parse_iso8601_duration("  PT10M  "),
            Some(Duration::minutes(10))
        );
    }
}
