//! Which model run answers a forecast request, and at which of its times (WX-078, WX-084).
//!
//! # The rules
//!
//! 1. **A request that names a run is answered from that run only.** The run is named by the
//!    `/instances/{run}/` path or by the `run` query parameter (the same thing; naming both
//!    with different values is a 400).
//!    - `run` + `forecast-hour`: exactly those hours of the run that it holds, as a series when
//!      there is more than one (`datetime` is ignored);
//!    - `run` alone: every forecast hour the run holds;
//!    - `run` + `datetime` (no `forecast-hour`): `datetime` selects among the run's own times.
//! 2. **A forecast time series that names no run is answered from ONE run** (it used to take,
//!    per valid time, the newest run that had it, with nothing in the response marking the
//!    seams; for run-total accumulations a seam is a jump). The run is *the newest run that
//!    covers the request*, see [`series_run`]. The response says which:
//!    `X-EDR-Reference-Time` header and a `referenceTime` member of the body.
//!    `stitch-runs=true` asks for the old behaviour (newest run per valid time; no single
//!    reference time, the header says `stitched`).
//! 3. A single instant with no run named is the newest run that holds that valid time, as
//!    before (one run by construction).
//!
//! Observation collections have no runs; none of this applies to them.

use chrono::{DateTime, Duration, Utc};
use edr_protocol::queries::DateTimeQuery;
use edr_protocol::ForecastHourQuery;
use std::collections::BTreeMap;

/// The valid times of each run, ascending and unique, keyed by reference time.
pub type RunTimes = BTreeMap<DateTime<Utc>, Vec<DateTime<Utc>>>;

/// Group the catalog's `(reference_time, valid_time)` pairs by run.
pub fn valid_times_by_run(pairs: &[(DateTime<Utc>, DateTime<Utc>)]) -> RunTimes {
    let mut runs = RunTimes::new();
    for (reference, valid) in pairs {
        runs.entry(*reference).or_default().push(*valid);
    }
    for times in runs.values_mut() {
        times.sort_unstable();
        times.dedup();
    }
    runs
}

/// The run a request names: the instance of the path or the `run` parameter.
///
/// Both may be given only if they are the same run.
pub fn named_run(
    instance: Option<DateTime<Utc>>,
    run: Option<DateTime<Utc>>,
) -> Result<Option<DateTime<Utc>>, String> {
    match (instance, run) {
        (Some(instance), Some(run)) if instance != run => Err(format!(
            "The run parameter ({}) names a different run than the instance of the path ({})",
            rfc3339(run),
            rfc3339(instance)
        )),
        (instance, run) => Ok(instance.or(run)),
    }
}

/// Why `run` / `forecast-hour` cannot be answered.
#[derive(Debug, PartialEq)]
pub enum RunHoursError {
    /// The run holds nothing (404)
    NoSuchRun(DateTime<Utc>),
    /// None of the requested hours is in the run (400)
    NoneOfTheHours {
        run: DateTime<Utc>,
        available: Vec<i32>,
    },
}

impl std::fmt::Display for RunHoursError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunHoursError::NoSuchRun(run) => {
                write!(f, "No data available for run {}", rfc3339(*run))
            }
            RunHoursError::NoneOfTheHours { run, available } => write!(
                f,
                "None of the requested forecast hours are available for run {}. \
                 Available hours: {:?}",
                rfc3339(*run),
                available
            ),
        }
    }
}

/// The valid times `run` + `forecast-hour` select: one per requested hour the run holds, in
/// ascending hour order; every hour of the run when `hours` is `None`.
///
/// ALL of them are returned (the handler used to answer with the first only).
pub fn run_hour_times(
    run: DateTime<Utc>,
    hours: Option<&ForecastHourQuery>,
    available_hours: &[i32],
) -> Result<Vec<DateTime<Utc>>, RunHoursError> {
    if available_hours.is_empty() {
        return Err(RunHoursError::NoSuchRun(run));
    }
    let mut selected = match hours {
        Some(hours) => hours.expand(available_hours),
        None => available_hours.to_vec(),
    };
    selected.sort_unstable();
    selected.dedup();
    if selected.is_empty() {
        return Err(RunHoursError::NoneOfTheHours {
            run,
            available: available_hours.to_vec(),
        });
    }
    Ok(selected
        .into_iter()
        .map(|hour| run + Duration::hours(hour as i64))
        .collect())
}

/// What a time-series request asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum SeriesSpan {
    /// `start/end`, either side open
    Interval(Option<DateTime<Utc>>, Option<DateTime<Utc>>),
    /// A list of instants
    Instants(Vec<DateTime<Utc>>),
}

impl SeriesSpan {
    /// The span of a `datetime` value (an instant is a list of one).
    pub fn of(datetime: &DateTimeQuery) -> Self {
        let parse = |s: &String| {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|t| t.with_timezone(&Utc))
        };
        match datetime {
            DateTimeQuery::Interval { start, end } => {
                SeriesSpan::Interval(start.as_ref().and_then(parse), end.as_ref().and_then(parse))
            }
            DateTimeQuery::Instant(instant) => {
                SeriesSpan::Instants(parse(instant).into_iter().collect())
            }
            DateTimeQuery::List(list) => {
                SeriesSpan::Instants(list.iter().filter_map(parse).collect())
            }
        }
    }
}

/// The run a forecast time series is answered from when the request names none: **the newest
/// run that covers the request**.
///
/// A run holds nothing before its own reference time, so what a run can cover of a request is
/// its forecast horizon: a run covers the request when its last valid time reaches the end of
/// the request (the end clipped to the latest valid time any run holds; for a list of
/// instants, the last of them) and it holds at least one time inside the request.
///
/// - The NEWEST run that covers the request is taken. So the newest run answers whenever it
///   reaches as far as the request does; a run still being ingested (its first hours only)
///   loses to the complete one before it; and a request beyond the short cycles (HRRR 18 h)
///   goes to the last long cycle (48 h).
/// - When no run reaches the end, the run that reaches furthest is taken (the newest of
///   several).
///
/// The response holds only what the chosen run has: the part of an interval before the run's
/// reference time or after its last hour is absent, and the instants of a list that it lacks
/// are null. (History across runs is what `stitch-runs=true` or the per-run instances give.)
///
/// `None` when no run has any time in the request.
pub fn series_run(runs: &RunTimes, span: &SeriesSpan) -> Option<DateTime<Utc>> {
    let earliest = runs.values().filter_map(|t| t.first()).min().copied()?;
    let latest = runs.values().filter_map(|t| t.last()).max().copied()?;
    let (from, to) = match span {
        SeriesSpan::Interval(start, end) => (
            start.map_or(earliest, |s| s.max(earliest)),
            end.map_or(latest, |e| e.min(latest)),
        ),
        SeriesSpan::Instants(instants) => (
            (*instants.iter().min()?).max(earliest),
            (*instants.iter().max()?).min(latest),
        ),
    };

    runs.iter()
        .filter(|(_, times)| times.iter().any(|t| *t >= from && *t <= to))
        .filter_map(|(run, times)| {
            // how far towards the end of the request this run gets
            let reach = (*times.last()?).min(to);
            Some((reach, *run))
        })
        // furthest reach first, then the newest run
        .max()
        .map(|(_, run)| run)
}

/// `time` as RFC 3339 UTC to the second.
pub fn rfc3339(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Add the run a response was answered from to a serialised CoverageJSON / GeoJSON body, as a
/// top-level `referenceTime` member (both formats allow members of their own).
pub fn with_reference_time(mut body: serde_json::Value, run: DateTime<Utc>) -> serde_json::Value {
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "referenceTime".to_string(),
            serde_json::Value::String(rfc3339(run)),
        );
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
    }

    /// A run at `reference` holding forecast hours `0..=hours` every `step` hours.
    fn run(reference: DateTime<Utc>, hours: i64, step: i64) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        (0..=hours)
            .step_by(step as usize)
            .map(|h| (reference, reference + Duration::hours(h)))
            .collect()
    }

    /// HRRR-like: 48 h runs at 00/06/12/18Z, 18 h runs in between; newest is 14Z, and 15Z is
    /// being ingested (3 hours so far).
    fn hrrr() -> RunTimes {
        let mut pairs = Vec::new();
        for hour in 6..=14 {
            pairs.extend(run(t(26, hour), if hour % 6 == 0 { 48 } else { 18 }, 1));
        }
        pairs.extend(run(t(26, 15), 2, 1));
        valid_times_by_run(&pairs)
    }

    // ---- WX-078 ----

    #[test]
    fn run_and_forecast_hours_select_every_requested_hour_of_that_run() {
        let available: Vec<i32> = (0..=18).collect();
        let hours = ForecastHourQuery::parse("0,6,12").unwrap();
        let times = run_hour_times(t(26, 12), Some(&hours), &available).unwrap();
        // all three, not the first only
        assert_eq!(times, vec![t(26, 12), t(26, 18), t(27, 0)]);

        let range = ForecastHourQuery::parse("0/6").unwrap();
        assert_eq!(
            run_hour_times(t(26, 12), Some(&range), &available)
                .unwrap()
                .len(),
            7
        );
    }

    #[test]
    fn run_alone_selects_every_hour_the_run_holds() {
        let times = run_hour_times(t(26, 12), None, &[0, 3, 6]).unwrap();
        assert_eq!(times, vec![t(26, 12), t(26, 15), t(26, 18)]);
    }

    #[test]
    fn hours_the_run_lacks_are_left_out_and_none_at_all_is_an_error() {
        let hours = ForecastHourQuery::parse("0,6,99").unwrap();
        assert_eq!(
            run_hour_times(t(26, 12), Some(&hours), &[0, 6, 12]).unwrap(),
            vec![t(26, 12), t(26, 18)]
        );
        let beyond = ForecastHourQuery::parse("99").unwrap();
        assert_eq!(
            run_hour_times(t(26, 12), Some(&beyond), &[0, 6, 12]),
            Err(RunHoursError::NoneOfTheHours {
                run: t(26, 12),
                available: vec![0, 6, 12]
            })
        );
        assert_eq!(
            run_hour_times(t(26, 12), None, &[]),
            Err(RunHoursError::NoSuchRun(t(26, 12)))
        );
    }

    #[test]
    fn the_run_parameter_and_the_instance_path_name_the_same_run_or_it_is_an_error() {
        assert_eq!(named_run(None, None), Ok(None));
        assert_eq!(named_run(Some(t(26, 12)), None), Ok(Some(t(26, 12))));
        assert_eq!(named_run(None, Some(t(26, 12))), Ok(Some(t(26, 12))));
        assert_eq!(
            named_run(Some(t(26, 12)), Some(t(26, 12))),
            Ok(Some(t(26, 12)))
        );
        assert!(named_run(Some(t(26, 12)), Some(t(26, 6))).is_err());
    }

    // ---- WX-084 ----

    #[test]
    fn a_short_request_is_answered_by_the_newest_run_that_reaches_its_end() {
        // 15Z..20Z: the 15Z run (being ingested) has 15-17Z only; 14Z covers it all
        let span = SeriesSpan::Interval(Some(t(26, 15)), Some(t(26, 20)));
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 14)));
        // 15Z..17Z: the newest run covers it entirely
        let span = SeriesSpan::Interval(Some(t(26, 15)), Some(t(26, 17)));
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 15)));
    }

    #[test]
    fn a_request_beyond_the_short_cycles_goes_to_the_last_long_cycle() {
        // 15Z today .. 12Z in two days: only the 12Z run (48 h) reaches the end
        let span = SeriesSpan::Interval(Some(t(26, 15)), Some(t(28, 12)));
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 12)));
        // an end beyond everything the collection holds is clipped to it
        let span = SeriesSpan::Interval(Some(t(26, 15)), Some(t(30, 0)));
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 12)));
        // open-ended: the same
        let span = SeriesSpan::Interval(Some(t(26, 15)), None);
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 12)));
    }

    #[test]
    fn a_request_that_starts_in_the_past_still_gets_the_newest_run_reaching_its_end() {
        let runs = hrrr();
        // 10Z .. 06Z next day: 12Z, 13Z and 14Z all reach 06Z; the newest is taken, and the
        // answer starts at its reference time (a run holds nothing earlier)
        let span = SeriesSpan::Interval(Some(t(26, 10)), Some(t(27, 6)));
        let chosen = series_run(&runs, &span).unwrap();
        assert_eq!(chosen, t(26, 14));
        let times = &runs[&chosen];
        assert!(times.last().unwrap() >= &t(27, 6));
        // never an 8-hour-old run just because it also holds the hours already past
        assert_ne!(chosen, t(26, 6));
    }

    #[test]
    fn a_request_entirely_in_the_past_or_outside_the_data() {
        // 06Z..10Z: the newest run with a time in it that reaches 10Z
        let span = SeriesSpan::Interval(Some(t(26, 6)), Some(t(26, 10)));
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 10)));
        // before anything the collection holds: nothing
        let span = SeriesSpan::Interval(Some(t(20, 0)), Some(t(21, 0)));
        assert_eq!(series_run(&hrrr(), &span), None);
    }

    #[test]
    fn a_list_goes_to_the_newest_run_reaching_its_last_instant() {
        let span = SeriesSpan::Instants(vec![t(26, 16), t(26, 20), t(27, 2)]);
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 14)));
        let span = SeriesSpan::Instants(vec![t(26, 16), t(27, 20)]);
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 12)));
        // order of the list does not matter
        let span = SeriesSpan::Instants(vec![t(27, 20), t(26, 16)]);
        assert_eq!(series_run(&hrrr(), &span), Some(t(26, 12)));
    }

    #[test]
    fn when_no_run_reaches_the_end_the_one_reaching_furthest_is_taken() {
        // two runs, neither holding 12Z on the 30th; the request end is clipped to the latest
        // time held, which only the older, longer run reaches
        let mut pairs = run(t(26, 12), 18, 1);
        pairs.extend(run(t(26, 6), 48, 1));
        let runs = valid_times_by_run(&pairs);
        let span = SeriesSpan::Interval(Some(t(26, 14)), Some(t(30, 12)));
        assert_eq!(series_run(&runs, &span), Some(t(26, 6)));
    }

    #[test]
    fn no_runs_or_no_times_is_no_run() {
        assert_eq!(
            series_run(&RunTimes::new(), &SeriesSpan::Interval(None, None)),
            None
        );
        assert_eq!(series_run(&hrrr(), &SeriesSpan::Instants(Vec::new())), None);
    }

    #[test]
    fn the_span_of_a_datetime_query() {
        let q = DateTimeQuery::parse("2026-12-26T15:00:00Z/..").unwrap();
        assert_eq!(
            SeriesSpan::of(&q),
            SeriesSpan::Interval(Some(t(26, 15)), None)
        );
        let q = DateTimeQuery::parse("2026-12-26T15:00:00Z,2026-12-26T18:00:00Z").unwrap();
        assert_eq!(
            SeriesSpan::of(&q),
            SeriesSpan::Instants(vec![t(26, 15), t(26, 18)])
        );
    }

    #[test]
    fn the_reference_time_is_a_member_of_the_body() {
        let body = serde_json::json!({"type": "Coverage", "domain": {}});
        let body = with_reference_time(body, t(26, 12));
        assert_eq!(body["referenceTime"], "2026-12-26T12:00:00Z");
        assert_eq!(body["type"], "Coverage");
    }
}
