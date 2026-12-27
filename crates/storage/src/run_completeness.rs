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
        })
    }

    /// Hours above `max_hour` are not expected (development limit of the downloader).
    pub fn capped_at(mut self, max_hour: Option<u32>) -> Self {
        self.max_hour = max_hour;
        self
    }

    /// Number of distinct forecast hours scheduled for the run started at `reference_time`.
    pub fn expected_hours(&self, reference_time: DateTime<Utc>) -> u32 {
        let hours = match &self.extended_hours {
            Some(extended) if self.extended_cycles.contains(&reference_time.hour()) => extended,
            _ => &self.base_hours,
        };
        match self.max_hour {
            Some(cap) => hours.iter().filter(|h| **h <= cap).count() as u32,
            None => hours.len() as u32,
        }
    }

    /// Whether a run with `distinct_forecast_hours` available hours is complete.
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
        assert_eq!(real("gfs").expected_hours(at(26, 0)), 121 + 88);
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
