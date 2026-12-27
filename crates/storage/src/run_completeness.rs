//! Which run of a forecast model is "complete", and what follows from it (WX-133).
//!
//! OWNER DECISION: only a fully ingested run becomes the default; retention never deletes
//! the newest complete run.
//!
//! # Definition
//!
//! A run (one `reference_time` of a model) is **complete** when the catalog holds at least
//! one available dataset for every forecast hour the model's config schedules for that
//! cycle: `schedule.forecast_hours` (`{start, end, step}` or `{ranges: [...]}`), or
//! `schedule.extended_forecast_hours` for the cycles listed in `schedule.extended_cycles`
//! (HRRR: 49 hours at 00/06/12/18Z, 19 otherwise). It is counted as
//! `COUNT(DISTINCT forecast_hour) >= expected`, over all parameters of the model: a
//! parameter that legitimately has no f000 (accumulations) does not make a run incomplete,
//! and neither does a single parameter missing from one file.
//!
//! A model without a readable `schedule.forecast_hours` (observation models, static data)
//! has no expectation: every run counts as complete and nothing changes for it.
//!
//! ## `schedule.complete_through_hour` (OWNER DECISION 2)
//!
//! A model may set `schedule.complete_through_hour: N`. Its run is then complete as soon as
//! every scheduled forecast hour `<= N` has data; the hours beyond `N` may still be
//! arriving. Both sides of the comparison are restricted to hours `<= N`: the catalog
//! counts `COUNT(DISTINCT forecast_hour) FILTER (WHERE forecast_hour <= N)`. Models without
//! the key keep the strict all-hours rule. Retention uses the same definition.
//!
//! Such a run becomes the default while its tail is missing, so a default request for a
//! valid time the run does not reach yet is answered from the newest older run that does
//! reach it ([`choose_run_for_valid_time`]), until the new run catches up.
//!
//! # Partial runs
//!
//! - **Default selection** ([`choose_default_run`]): requests that name no time or run are
//!   answered from the newest COMPLETE run among the [`DEFAULT_RUN_LOOKBACK`] newest runs.
//!   A newer, still-arriving run is ignored by defaults until its last expected hour is
//!   in; it stays fully addressable by explicit time / run. If none of those newest runs
//!   is complete (an upstream that never publishes some hour, a long ingest outage), the
//!   newest run is used as before, so defaults can lag by at most that many runs and never
//!   freeze on an old one.
//! - **Retention** ([`runs_to_protect`]): the `keep_latest_runs` newest runs are protected
//!   whatever they contain (unchanged), and so is the newest complete run even when it is
//!   older than those and past its retention age.

use chrono::{DateTime, Timelike, Utc};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Defaults look for a complete run among this many newest runs before falling back to the
/// newest run.
pub const DEFAULT_RUN_LOOKBACK: usize = 4;

/// The forecast hours a model's config schedules per run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunExpectation {
    base_hours: BTreeSet<u32>,
    extended_cycles: Vec<u32>,
    extended_hours: Option<BTreeSet<u32>>,
    /// `DEV_MAX_FORECAST_HOURS`: the downloader fetches nothing beyond it.
    max_hour: Option<u32>,
    /// `schedule.complete_through_hour`: hours beyond it are not needed for completeness.
    complete_through: Option<u32>,
}

fn hours_of(value: &serde_yaml::Value) -> Option<BTreeSet<u32>> {
    let range = |v: &serde_yaml::Value| -> Option<Vec<u32>> {
        let start = v.get("start").and_then(|s| s.as_u64()).unwrap_or(0) as u32;
        let end = v.get("end")?.as_u64()? as u32;
        let step = (v.get("step").and_then(|s| s.as_u64()).unwrap_or(1) as u32).max(1);
        (end >= start).then(|| (start..=end).step_by(step as usize).collect())
    };
    let mut hours = BTreeSet::new();
    match value.get("ranges").and_then(|r| r.as_sequence()) {
        Some(ranges) => {
            for r in ranges {
                hours.extend(range(r)?);
            }
        }
        None => hours.extend(range(value)?),
    }
    (!hours.is_empty()).then_some(hours)
}

impl RunExpectation {
    /// From a parsed `config/models/<model>.yaml`; `None` when it schedules no forecast hours.
    pub fn from_model_yaml(yaml: &serde_yaml::Value) -> Option<Self> {
        let schedule = yaml.get("schedule")?;
        let base_hours = hours_of(schedule.get("forecast_hours")?)?;
        let extended_cycles = schedule
            .get("extended_cycles")
            .and_then(|c| c.as_sequence())
            .map(|c| {
                c.iter()
                    .filter_map(|h| h.as_u64())
                    .map(|h| h as u32)
                    .collect()
            })
            .unwrap_or_default();
        let extended_hours = schedule.get("extended_forecast_hours").and_then(hours_of);
        Some(Self {
            base_hours,
            extended_cycles,
            extended_hours,
            max_hour: None,
            complete_through: schedule
                .get("complete_through_hour")
                .and_then(|h| h.as_u64())
                .map(|h| h as u32),
        })
    }

    /// Hours above `max_hour` are not expected (development limit of the downloader).
    pub fn capped_at(mut self, max_hour: Option<u32>) -> Self {
        self.max_hour = max_hour;
        self
    }

    /// `schedule.complete_through_hour`, when the model sets it. The catalog must count a
    /// run's available hours only up to this hour before asking [`Self::is_complete`].
    pub fn complete_through_hour(&self) -> Option<u32> {
        self.complete_through
    }

    /// Number of distinct forecast hours the run started at `reference_time` needs to be
    /// complete: the scheduled hours, up to `complete_through_hour` when set.
    pub fn expected_hours(&self, reference_time: DateTime<Utc>) -> u32 {
        let hours = match &self.extended_hours {
            Some(extended) if self.extended_cycles.contains(&reference_time.hour()) => extended,
            _ => &self.base_hours,
        };
        let limit = match (self.max_hour, self.complete_through) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match limit {
            Some(cap) => hours.iter().filter(|h| **h <= cap).count() as u32,
            None => hours.len() as u32,
        }
    }

    /// Whether a run with `distinct_forecast_hours` available hours is complete. For a
    /// model with `complete_through_hour` the count must be of hours up to it only.
    pub fn is_complete(&self, reference_time: DateTime<Utc>, distinct_forecast_hours: i64) -> bool {
        distinct_forecast_hours >= self.expected_hours(reference_time) as i64
    }
}

/// The `models` directory of the service's config: `$CONFIG_DIR/models`, else
/// `config/models`, else `/app/config/models` (the defaults the services use).
pub fn models_dir_from_env() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::var("CONFIG_DIR") {
        candidates.push(PathBuf::from(dir));
    }
    candidates.push(PathBuf::from("config"));
    candidates.push(PathBuf::from("/app/config"));
    candidates
        .into_iter()
        .map(|c| c.join("models"))
        .find(|p| p.is_dir())
}

/// Expectations of every model config in `models_dir`, by `model.id`. Files that cannot be
/// read or schedule no forecast hours are left out (their models keep the old behaviour).
pub fn load_run_expectations(models_dir: &Path) -> HashMap<String, RunExpectation> {
    let max_hour = std::env::var("DEV_MAX_FORECAST_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok());
    let mut out = HashMap::new();
    let Ok(entries) = std::fs::read_dir(models_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
            continue;
        };
        let Some(id) = yaml
            .get("model")
            .and_then(|m| m.get("id"))
            .and_then(|i| i.as_str())
        else {
            continue;
        };
        if let Some(expectation) = RunExpectation::from_model_yaml(&yaml) {
            out.insert(id.to_string(), expectation.capped_at(max_hour));
        }
    }
    out
}

/// The run defaults are answered from. `runs` = (reference_time, distinct available forecast
/// hours), in any order. See the module documentation for the rule.
pub fn choose_default_run(
    runs: &[(DateTime<Utc>, i64)],
    expectation: Option<&RunExpectation>,
) -> Option<DateTime<Utc>> {
    let mut newest_first: Vec<(DateTime<Utc>, i64)> = runs.to_vec();
    newest_first.sort_by(|a, b| b.0.cmp(&a.0));
    let newest = newest_first.first()?.0;
    let Some(expectation) = expectation else {
        return Some(newest);
    };
    Some(
        newest_first
            .iter()
            .take(DEFAULT_RUN_LOOKBACK)
            .find(|(run, hours)| expectation.is_complete(*run, *hours))
            .map(|(run, _)| *run)
            .unwrap_or(newest),
    )
}

/// The run a default request for the valid time `target` is answered from, for models with
/// `schedule.complete_through_hour` (their default run may not reach `target` yet).
///
/// `runs` = (reference_time, latest available valid time) of the requested parameter, in
/// any order; `default_run` as returned by [`choose_default_run`] (`None`: no bound). The
/// answer is the newest run not after `default_run` that reaches `target`; when none
/// does (a time beyond every run), the newest run not after `default_run`, whose nearest
/// step is then used as before. The catalog's SQL implements the same rule.
pub fn choose_run_for_valid_time(
    runs: &[(DateTime<Utc>, DateTime<Utc>)],
    default_run: Option<DateTime<Utc>>,
    target: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let eligible = || {
        runs.iter()
            .filter(|(run, _)| default_run.is_none_or(|d| *run <= d))
    };
    eligible()
        .filter(|(_, last_valid)| *last_valid >= target)
        .map(|(run, _)| *run)
        .max()
        .or_else(|| eligible().map(|(run, _)| *run).max())
}

/// A run retention must not expire, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtectedRun {
    pub reference_time: DateTime<Utc>,
    /// All scheduled forecast hours are available (always `true` without an expectation).
    pub is_complete: bool,
    /// `true`: one of the `keep_latest_runs` newest; `false`: kept only because it is the
    /// newest complete run.
    pub among_latest: bool,
}

/// The runs retention keeps whatever their age: the `keep_latest` newest, plus the newest
/// complete run when it is not one of them. `runs` as for [`choose_default_run`].
pub fn runs_to_protect(
    runs: &[(DateTime<Utc>, i64)],
    keep_latest: usize,
    expectation: Option<&RunExpectation>,
) -> Vec<ProtectedRun> {
    let mut newest_first: Vec<(DateTime<Utc>, i64)> = runs.to_vec();
    newest_first.sort_by(|a, b| b.0.cmp(&a.0));
    let complete = |run: DateTime<Utc>, hours: i64| match expectation {
        Some(e) => e.is_complete(run, hours),
        None => true,
    };
    let mut protected: Vec<ProtectedRun> = newest_first
        .iter()
        .take(keep_latest)
        .map(|(run, hours)| ProtectedRun {
            reference_time: *run,
            is_complete: complete(*run, *hours),
            among_latest: true,
        })
        .collect();
    if !protected.iter().any(|p| p.is_complete) {
        if let Some((run, _)) = newest_first
            .iter()
            .skip(keep_latest)
            .find(|(run, hours)| complete(*run, *hours))
        {
            protected.push(ProtectedRun {
                reference_time: *run,
                is_complete: true,
                among_latest: false,
            });
        }
    }
    protected
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
    }

    fn expectation(yaml: &str) -> RunExpectation {
        RunExpectation::from_model_yaml(&serde_yaml::from_str(yaml).unwrap()).unwrap()
    }

    fn real(model: &str) -> RunExpectation {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models");
        let text = std::fs::read_to_string(dir.join(format!("{model}.yaml"))).unwrap();
        RunExpectation::from_model_yaml(&serde_yaml::from_str(&text).unwrap()).unwrap()
    }

    #[test]
    fn expected_hours_follow_the_real_model_configs() {
        // HRRR: 0..=18 hourly, 0..=48 on the synoptic cycles
        let hrrr = real("hrrr");
        assert_eq!(hrrr.expected_hours(at(26, 13)), 19);
        assert_eq!(hrrr.expected_hours(at(26, 12)), 49);
        // GFS: hourly to 120, 3-hourly to 384
        // (GFS sets complete_through_hour: 120, so only the hourly part is required)
        assert_eq!(real("gfs").expected_hours(at(26, 0)), 121);
        // NBM CONUS: 1..=60, 63..=189 by 3, 192..=264 by 6
        assert_eq!(real("nbm-conus").expected_hours(at(26, 0)), 60 + 43 + 13);
        // the development cap of the downloader is honoured
        assert_eq!(
            real("gfs").capped_at(Some(12)).expected_hours(at(26, 0)),
            13
        );
        assert!(hrrr.is_complete(at(26, 13), 19));
        assert!(!hrrr.is_complete(at(26, 12), 19));
    }

    #[test]
    fn every_shipped_forecast_model_has_an_expectation_and_observation_models_none() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models");
        let all = load_run_expectations(&dir);
        for model in [
            "gfs",
            "hrrr",
            "hrrr-subh",
            "nbm-conus",
            "nbm-alaska",
            "gfswave",
        ] {
            assert!(all.contains_key(model), "{model}");
        }
        assert!(
            !all.contains_key("mrms"),
            "observation model: no expectation"
        );
        assert!(RunExpectation::from_model_yaml(
            &serde_yaml::from_str("model: {id: x}\nschedule: {type: observation}").unwrap()
        )
        .is_none());
    }

    #[test]
    fn complete_through_hour_makes_a_run_complete_before_its_tail_arrives() {
        // WX-133 OWNER DECISION 2. GFS ships with 120: 121 hourly steps are required, the
        // 88 three-hourly ones beyond are not.
        let gfs = real("gfs");
        assert_eq!(gfs.complete_through_hour(), Some(120));
        assert_eq!(gfs.expected_hours(at(26, 0)), 121);
        assert!(gfs.is_complete(at(26, 0), 121));
        assert!(!gfs.is_complete(at(26, 0), 120));
        // the development cap still applies when it is lower, and never raises the need
        assert_eq!(
            gfs.clone().capped_at(Some(12)).expected_hours(at(26, 0)),
            13
        );
        assert_eq!(gfs.capped_at(Some(200)).expected_hours(at(26, 0)), 121);
        // every other shipped model stays strict
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models");
        for (model, e) in load_run_expectations(&dir) {
            assert_eq!(
                e.complete_through_hour().is_some(),
                model == "gfs",
                "{model}"
            );
        }
        // the selector: 18Z has f000..f120 (121 hours counted up to 120) -> default
        let e = real("gfs");
        let runs = [(at(26, 18), 121), (at(26, 12), 121)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 18)));
        let runs = [(at(26, 18), 120), (at(26, 12), 121)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 12)));
        // retention: the same definition
        let protected = runs_to_protect(&[(at(26, 18), 121), (at(26, 12), 100)], 1, Some(&e));
        assert_eq!(protected.len(), 1);
        assert!(protected[0].is_complete);
        // a threshold on a model with a short schedule
        let e = expectation(
            "schedule: { complete_through_hour: 3, forecast_hours: { start: 0, end: 6, step: 1 } }",
        );
        assert_eq!(e.expected_hours(at(26, 0)), 4);
        // a model without the key: unchanged, all hours
        assert_eq!(expectation(SIX_HOURS).complete_through_hour(), None);
        assert_eq!(expectation(SIX_HOURS).expected_hours(at(26, 0)), 7);
    }

    #[test]
    fn a_valid_time_beyond_the_new_run_falls_back_to_the_previous_run_that_has_it() {
        // 18Z is the default (complete through f120) and so far reaches f150; 12Z is whole.
        let h = chrono::Duration::hours;
        let runs = [
            (at(26, 18), at(26, 18) + h(150)),
            (at(26, 12), at(26, 12) + h(384)),
            (at(26, 6), at(26, 6) + h(384)),
        ];
        let default = Some(at(26, 18));
        let chosen = |runs: &[(DateTime<Utc>, DateTime<Utc>)], default, t| {
            choose_run_for_valid_time(runs, default, t)
        };
        // inside the new run: the new run
        assert_eq!(
            chosen(&runs, default, at(26, 18) + h(100)),
            Some(at(26, 18))
        );
        assert_eq!(
            chosen(&runs, default, at(26, 18) + h(150)),
            Some(at(26, 18))
        );
        // beyond what it has yet: the previous run that has it
        let t = at(26, 18) + h(200);
        assert_eq!(chosen(&runs, default, t), Some(at(26, 12)));
        // once the new run has caught up it answers again
        let caught_up = [(at(26, 18), at(26, 18) + h(384)), runs[1], runs[2]];
        assert_eq!(chosen(&caught_up, default, t), Some(at(26, 18)));
        // beyond every run: the default run (its nearest step), as before
        assert_eq!(
            chosen(&runs, default, at(26, 18) + h(500)),
            Some(at(26, 18))
        );
        // a run newer than the default (still below its threshold) is never used
        let t = at(26, 18) + h(10);
        assert_eq!(chosen(&runs, Some(at(26, 12)), t), Some(at(26, 12)));
        // no bound; no runs
        assert_eq!(chosen(&runs, None, t), Some(at(26, 18)));
        assert_eq!(chosen(&[], default, t), None);
    }

    const SIX_HOURS: &str = "schedule: { forecast_hours: { start: 0, end: 6, step: 1 } }";

    #[test]
    fn the_default_is_the_newest_complete_run() {
        let e = expectation(SIX_HOURS); // 7 hours per run
                                        // the repo's captured case: GFS 18Z mid-ingest, files arriving out of order
        let runs = [(at(26, 18), 3), (at(26, 12), 7), (at(26, 6), 7)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 12)));
        // the moment the last hour lands the new run takes over
        let runs = [(at(26, 18), 7), (at(26, 12), 7)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 18)));
        // order of the input does not matter
        let runs = [(at(26, 6), 7), (at(26, 18), 3), (at(26, 12), 7)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 12)));
        // nothing at all
        assert_eq!(choose_default_run(&[], Some(&e)), None);
    }

    #[test]
    fn defaults_never_freeze_on_an_old_run() {
        let e = expectation(SIX_HOURS);
        // only partial runs exist: the newest, as before
        let runs = [(at(26, 18), 3), (at(26, 12), 5)];
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(26, 18)));
        // the last complete run is further back than the look-back: the newest again
        let runs = [
            (at(27, 6), 1),
            (at(27, 0), 6),
            (at(26, 18), 6),
            (at(26, 12), 6),
            (at(26, 6), 7),
        ];
        assert_eq!(DEFAULT_RUN_LOOKBACK, 4);
        assert_eq!(choose_default_run(&runs, Some(&e)), Some(at(27, 6)));
        // a model without an expectation: the newest run, whatever it holds
        assert_eq!(choose_default_run(&runs, None), Some(at(27, 6)));
    }

    #[test]
    fn retention_keeps_the_newest_complete_run_behind_partial_newer_ones() {
        // F-PIPE-05's example: nbm-alaska, keep 2. The ingester was down; the first files of
        // the 18Z and 17Z cycles have just landed; 08Z is the last complete run.
        let e = expectation(SIX_HOURS);
        let runs = [
            (at(26, 18), 1),
            (at(26, 17), 1),
            (at(26, 8), 7),
            (at(26, 7), 7),
        ];
        let protected = runs_to_protect(&runs, 2, Some(&e));
        let times: Vec<_> = protected.iter().map(|p| p.reference_time).collect();
        assert_eq!(times, [at(26, 18), at(26, 17), at(26, 8)]);
        assert_eq!(
            protected.iter().map(|p| p.is_complete).collect::<Vec<_>>(),
            [false, false, true],
            "partial runs are reported as partial"
        );
        assert!(!protected[2].among_latest);
        // 07Z, an older complete run, is not kept on top
        assert!(!times.contains(&at(26, 7)));

        // normal operation: a complete run among the newest N, nothing extra is kept
        let runs = [(at(26, 18), 3), (at(26, 17), 7), (at(26, 16), 7)];
        let protected = runs_to_protect(&runs, 2, Some(&e));
        assert_eq!(protected.len(), 2);
        // no expectation: the newest N, all reported complete (the old behaviour)
        let protected = runs_to_protect(&runs, 2, None);
        assert_eq!(protected.len(), 2);
        assert!(protected.iter().all(|p| p.is_complete && p.among_latest));
        // keep 0 still keeps the newest complete run
        let protected = runs_to_protect(&runs, 0, Some(&e));
        assert_eq!(protected.len(), 1);
        assert_eq!(protected[0].reference_time, at(26, 17));
    }
}
