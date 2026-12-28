//! Data retention and storage-reconciliation background tasks.
//!
//! This crate handles automatic cleanup of expired datasets based on
//! retention settings in model configuration files, plus reconciliation
//! between the database catalog and object storage.
//!
//! # Why this is a standalone crate
//!
//! These tasks previously ran inside `wms-api`. In Aug 2026 a Redis outage
//! prevented `wms-api` from starting, which silently stopped retention for
//! ~3 weeks: object storage grew 165 GB -> 623 GB, the disk hit 100%, Postgres
//! died mid-WAL-redo and every API returned 502.
//!
//! Retention is now hosted by the `ingester`, which has a much smaller
//! dependency surface (no Redis) and is already essential to the ingest
//! pipeline. `wms-api` still links this crate to serve its admin endpoints,
//! but no longer runs the background loops.
//!
//! See `docs/incident-2026-08-disk-exhaustion.md`.
//!
//! # Retention Safeguards
//!
//! The cleanup system includes safeguards to prevent data loss during ingestion outages:
//!
//! ## Forecast Models (HRRR, GFS)
//! - `keep_latest_runs` protects the N most recent model runs, complete or not
//! - A run is "complete" when every forecast hour its config schedules for that cycle has
//!   at least one dataset (`storage::run_completeness`)
//! - The newest complete run is never expired: when none of the N most recent runs is
//!   complete (new cycles have only just begun to arrive after an outage), the newest
//!   complete run behind them is protected as well
//!
//! ## Observation Models (MRMS, GOES)
//! - Uses `keep_latest_observations` to always keep the N most recent observations
//! - Prevents deletion even if data exceeds retention hours
//!
//! # Deleting expired data
//!
//! Marking datasets `expired` is cheap; removing their files is not. The deletion
//! phase of [`CleanupTask::run_once`] therefore
//!
//! - deletes each expired `.zarr` directory with one bulk prefix delete
//!   (`ObjectStorage::delete_prefix`), keeping per-zarr prefixes because listing a
//!   whole run directory is far too slow on RustFS,
//! - runs up to `CLEANUP_DELETE_CONCURRENCY` (default 16) of those at once,
//! - removes a path's database rows only after its files are gone, in batches as it
//!   goes, so a restart mid-cycle keeps its progress and a path whose storage delete
//!   failed stays `expired` and is retried next cycle, and
//! - skips (and logs) a model whose marking fails instead of aborting the cycle.
//!
//! A serial per-object delete managed ~4 s per zarr in production; with 65k expired
//! paths queued that was days of work, slower than ingest added data, and the disk
//! filled.

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::time::{interval_at, Duration as TokioDuration, Instant, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use storage::{Catalog, ObjectStorage};

/// Everything the retention tasks need to do their job.
///
/// Deliberately minimal: just the database catalog and object storage. Keeping
/// this small is what allows retention to run in any service (it is hosted by
/// the ingester) rather than being tied to one service's full application
/// state.
///
/// Cloning is cheap: `Catalog` shares its connection pool and `ObjectStorage`
/// is behind an `Arc`.
#[derive(Clone)]
pub struct RetentionContext {
    /// Database catalog (dataset records, expiry marking, deletion).
    pub catalog: Catalog,
    /// Object storage holding the zarr grids.
    pub storage: Arc<ObjectStorage>,
}

impl RetentionContext {
    /// Create a context from a catalog and object storage handle.
    pub fn new(catalog: Catalog, storage: Arc<ObjectStorage>) -> Self {
        Self { catalog, storage }
    }
}

/// Model type for determining retention behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    /// Forecast model with runs and forecast hours (e.g., HRRR, GFS)
    Forecast,
    /// Observation model with time-based data (e.g., MRMS, GOES)
    Observation,
    /// Static dataset that never expires (e.g., VIIRS nighttime lights)
    Static,
}

impl Default for ModelType {
    fn default() -> Self {
        ModelType::Forecast
    }
}

/// Per-model retention settings.
#[derive(Debug, Clone)]
pub struct ModelRetentionConfig {
    /// Retention hours (time-based cutoff)
    pub hours: u32,
    /// Model type (forecast or observation)
    pub model_type: ModelType,
    /// For forecast models: number of complete runs to always keep
    pub keep_latest_runs: u32,
    /// For observation models: number of observations to always keep
    pub keep_latest_observations: u32,
    /// For forecast models: expected number of forecast hours per run
    pub expected_forecast_hours: Option<u32>,
}

impl Default for ModelRetentionConfig {
    fn default() -> Self {
        Self {
            hours: 24,
            model_type: ModelType::Forecast,
            keep_latest_runs: 1,
            keep_latest_observations: 1,
            expected_forecast_hours: None,
        }
    }
}

/// Configuration for the cleanup task.
#[derive(Debug, Clone)]
pub struct CleanupConfig {
    /// Whether cleanup is enabled
    pub enabled: bool,
    /// How often to run cleanup (in seconds)
    pub interval_secs: u64,
    /// Per-model retention settings (full config)
    pub model_configs: HashMap<String, ModelRetentionConfig>,
    /// Default retention if model not specified (in hours)
    pub default_retention_hours: u32,
    /// How many expired storage paths (zarr directories) are deleted from
    /// object storage at the same time (`CLEANUP_DELETE_CONCURRENCY`).
    pub delete_concurrency: usize,
    /// Models whose retention settings could not be read (model id and config file stem, with
    /// the reason). Nothing of theirs is ever expired or treated as an orphan: a config with a
    /// typo must not turn into a guessed policy. See [`CleanupConfig::hold_reason`].
    pub held_models: HashMap<String, String>,
    /// Set when the model config directory was missing, unreadable or held no usable file.
    /// Then no model's policy is known and every model is held, not only the listed ones.
    pub hold_all_reason: Option<String>,
}

/// Retention period reported for a held model: long enough that nothing expires, short enough
/// that subtracting it from a date cannot overflow.
const HELD_RETENTION_HOURS: u32 = 100 * 365 * 24;

/// The settings reported for a model whose real ones are unknown: never expires.
fn held_retention_config() -> ModelRetentionConfig {
    ModelRetentionConfig {
        hours: HELD_RETENTION_HOURS,
        model_type: ModelType::Static,
        keep_latest_runs: u32::MAX,
        keep_latest_observations: u32::MAX,
        expected_forecast_hours: None,
    }
}

/// Default for [`CleanupConfig::delete_concurrency`].
pub const DEFAULT_DELETE_CONCURRENCY: usize = 16;

/// Parse `CLEANUP_DELETE_CONCURRENCY`; unset, unparsable or zero falls back to
/// [`DEFAULT_DELETE_CONCURRENCY`] (zero would stall the delete stream).
fn parse_delete_concurrency(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_DELETE_CONCURRENCY)
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 3600, // Run every hour
            model_configs: HashMap::new(),
            default_retention_hours: 24, // 24 hours default
            delete_concurrency: DEFAULT_DELETE_CONCURRENCY,
            held_models: HashMap::new(),
            hold_all_reason: None,
        }
    }
}

/// Structure matching retention section in model YAML files.
#[derive(Debug, Deserialize)]
struct ModelConfigRetention {
    hours: Option<u32>,
    keep_latest_runs: Option<u32>,
    keep_latest_observations: Option<u32>,
    /// If true, data never expires (for static datasets like VIIRS)
    #[serde(rename = "static")]
    is_static: Option<bool>,
    /// If true and the model is `model.enabled: false`, everything it left in
    /// the catalog is purged on the next cycle (see [`purge_if_disabled`]).
    /// Opt-in: a model that is disabled for another reason (e.g. NLDAS, off
    /// until its upstream request is fixed) keeps its normal retention.
    purge_when_disabled: Option<bool>,
}

/// Structure matching dimensions section in model YAML files.
#[derive(Debug, Deserialize)]
struct ModelConfigDimensions {
    #[serde(rename = "type")]
    dimension_type: Option<String>,
}

/// Structure matching schedule section in model YAML files.
#[derive(Debug, Deserialize)]
struct ModelConfigSchedule {
    forecast_hours: Option<ForecastHoursConfig>,
}

/// Structure matching forecast_hours in schedule section.
/// Supports both the legacy single-range form ({start, end, step}) and the
/// multi-range form ({ranges: [{start, end, step}, ...]}).
#[derive(Debug, Deserialize)]
struct ForecastHoursConfig {
    start: Option<u32>,
    end: Option<u32>,
    step: Option<u32>,
    ranges: Option<Vec<ForecastRangeConfig>>,
}

#[derive(Debug, Deserialize)]
struct ForecastRangeConfig {
    start: Option<u32>,
    end: Option<u32>,
    step: Option<u32>,
}

impl ForecastHoursConfig {
    /// Total number of expected forecast hours (deduplicated across ranges).
    fn expected_count(&self) -> Option<u32> {
        if let Some(ref ranges) = self.ranges {
            let mut hours: Vec<u32> = Vec::new();
            for r in ranges {
                let start = r.start.unwrap_or(0);
                let end = r.end?;
                let step = r.step.unwrap_or(1).max(1);
                hours.extend((start..=end).step_by(step as usize));
            }
            hours.sort_unstable();
            hours.dedup();
            Some(hours.len() as u32)
        } else {
            let start = self.start.unwrap_or(0);
            let end = self.end?;
            let step = self.step.unwrap_or(1);
            if step > 0 {
                Some((end - start) / step + 1)
            } else {
                None
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelConfigFile {
    model: ModelConfigModel,
    dimensions: Option<ModelConfigDimensions>,
    schedule: Option<ModelConfigSchedule>,
    retention: Option<ModelConfigRetention>,
}

#[derive(Debug, Deserialize)]
struct ModelConfigModel {
    id: String,
    /// `model.enabled`; absent means enabled.
    enabled: Option<bool>,
}

/// What [`CleanupConfig::load_models`] found.
struct LoadedModels {
    configs: HashMap<String, ModelRetentionConfig>,
    held: HashMap<String, String>,
    hold_all_reason: Option<String>,
}

/// Record that the model config at `path` could not be used, under every name the model may
/// have in the catalog: the file stem (files are named after their model) and, when the YAML
/// is at least well-formed, its `model.id`.
fn hold_unreadable_model(
    held: &mut HashMap<String, String>,
    path: &Path,
    contents: Option<&str>,
    problem: &str,
) {
    let reason = format!("{}: {problem}", path.display());
    let mut names: Vec<String> = Vec::new();
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        names.push(stem.to_string());
    }
    let id = contents
        .and_then(|c| serde_yaml::from_str::<serde_yaml::Value>(c).ok())
        .and_then(|v| v.get("model")?.get("id")?.as_str().map(str::to_string));
    if let Some(id) = id {
        if !names.contains(&id) {
            names.push(id);
        }
    }
    error!(
        models = ?names,
        reason = %reason,
        "Model config cannot be read - its retention policy is unknown, so nothing of this \
         model will be expired until the file is fixed"
    );
    for name in names {
        held.insert(name, reason.clone());
    }
}

/// Retention settings for a model that was switched off to be purged.
///
/// Only applies when the model has both `model.enabled: false` and
/// `retention.purge_when_disabled: true`. Being disabled alone changes
/// nothing: several models are disabled for reasons that have nothing to do
/// with reclaiming their data (NLDAS is off until GES DISC accepts the request
/// again, VIIRS is ingested by hand) and must keep their normal retention.
///
/// A purged model is not downloaded or ingested any more, so nothing will ever
/// refresh or supersede what it left in the catalog. The usual safeguards
/// would then pin that data forever: `keep_latest_runs` /
/// `keep_latest_observations` always keep the newest N runs/observations, and
/// `hours` keeps the rest until it ages out. To reclaim the space everything is
/// expired on the next cycle (cutoff = now, nothing protected).
///
/// Re-enabling the model (`enabled: true`) restores the retention settings
/// written in its YAML, which are left untouched.
fn purge_if_disabled(
    enabled: bool,
    purge_when_disabled: bool,
    config: ModelRetentionConfig,
) -> ModelRetentionConfig {
    if enabled || !purge_when_disabled {
        return config;
    }
    ModelRetentionConfig {
        hours: 0,
        keep_latest_runs: 0,
        keep_latest_observations: 0,
        ..config
    }
}

/// Parse an on/off setting such as `ENABLE_CLEANUP`.
///
/// `true/1/yes/on/enabled` and `false/0/no/off/disabled` in any case, with surrounding
/// spaces. Anything else is not a decision to switch a deletion task off (it used to be:
/// `ENABLE_CLEANUP=yes` stopped retention with one info line), so it keeps `default` and warns.
fn parse_enabled(name: &str, raw: Option<&str>, default: bool) -> bool {
    let Some(raw) = raw else {
        return default;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "enabled" => true,
        "false" | "0" | "no" | "off" | "disabled" => false,
        _ => {
            warn!(
                name,
                value = %raw,
                default,
                "Not a recognised on/off value, using the default"
            );
            default
        }
    }
}

/// Parse a task period in seconds such as `CLEANUP_INTERVAL_SECS`. Unparsable or zero keeps
/// `default` and warns: a zero period panics the tokio interval inside the spawned task, which
/// stops the task while the service stays up and healthy.
fn parse_interval_secs(name: &str, raw: Option<&str>, default: u64) -> u64 {
    let Some(raw) = raw else {
        return default;
    };
    match raw.trim().parse::<u64>() {
        Ok(secs) if secs > 0 => secs,
        _ => {
            warn!(
                name,
                value = %raw,
                default,
                "Not a positive number of seconds, using the default"
            );
            default
        }
    }
}

impl CleanupConfig {
    /// Load cleanup configuration from environment and model config files.
    pub fn from_env_and_configs(config_dir: &str) -> Self {
        let enabled = parse_enabled(
            "ENABLE_CLEANUP",
            std::env::var("ENABLE_CLEANUP").ok().as_deref(),
            true, // Enabled by default
        );

        let interval_secs = parse_interval_secs(
            "CLEANUP_INTERVAL_SECS",
            std::env::var("CLEANUP_INTERVAL_SECS").ok().as_deref(),
            3600, // 1 hour default
        );

        let default_retention_hours = std::env::var("DEFAULT_RETENTION_HOURS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(24); // 24 hours default

        let delete_concurrency =
            parse_delete_concurrency(std::env::var("CLEANUP_DELETE_CONCURRENCY").ok().as_deref());

        // Load model retention settings from config files
        let loaded = Self::load_models(config_dir);

        Self {
            enabled,
            interval_secs,
            model_configs: loaded.configs,
            default_retention_hours,
            delete_concurrency,
            held_models: loaded.held,
            hold_all_reason: loaded.hold_all_reason,
        }
    }

    /// Load retention settings from model YAML files (the parsed ones only).
    #[cfg(test)]
    fn load_model_configs(config_dir: &str) -> HashMap<String, ModelRetentionConfig> {
        Self::load_models(config_dir).configs
    }

    /// Load retention settings from model YAML files, and note what could not be read.
    fn load_models(config_dir: &str) -> LoadedModels {
        let mut configs = HashMap::new();
        let mut held: HashMap<String, String> = HashMap::new();
        let models_dir = Path::new(config_dir).join("models");

        let entries = match std::fs::read_dir(&models_dir) {
            Ok(entries) => entries,
            Err(e) => {
                let reason = format!("model config directory {models_dir:?} cannot be read: {e}");
                error!(
                    "{reason} - retention policies are unknown, so NOTHING will be expired \
                     until this is fixed"
                );
                return LoadedModels {
                    configs,
                    held,
                    hold_all_reason: Some(reason),
                };
            }
        };

        // Read all YAML files in the models directory
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "yaml" || e == "yml") {
                    let contents = match std::fs::read_to_string(&path) {
                        Ok(contents) => contents,
                        Err(e) => {
                            hold_unreadable_model(&mut held, &path, None, &e.to_string());
                            continue;
                        }
                    };
                    {
                        match serde_yaml::from_str::<ModelConfigFile>(&contents) {
                            Ok(config) => {
                                let model_id = config.model.id.clone();

                                // Get retention settings first to check for static flag
                                let retention = config.retention.as_ref();
                                let is_static_retention =
                                    retention.and_then(|r| r.is_static).unwrap_or(false);

                                // Determine model type from dimensions.type or retention.static
                                let model_type = if is_static_retention {
                                    // retention.static: true takes precedence
                                    ModelType::Static
                                } else {
                                    config
                                        .dimensions
                                        .as_ref()
                                        .and_then(|d| d.dimension_type.as_ref())
                                        .map(|t| match t.as_str() {
                                            "observation" => ModelType::Observation,
                                            "static" => ModelType::Static,
                                            _ => ModelType::Forecast,
                                        })
                                        .unwrap_or(ModelType::Forecast)
                                };

                                // Calculate expected forecast hours from schedule
                                // (handles both single-range and multi-range forms)
                                let expected_forecast_hours = config
                                    .schedule
                                    .as_ref()
                                    .and_then(|s| s.forecast_hours.as_ref())
                                    .and_then(|fh| fh.expected_count());

                                // Get hours setting (not used for static models but kept for config consistency)
                                let hours = retention.and_then(|r| r.hours).unwrap_or(24);

                                // Get safeguard settings with defaults
                                let keep_latest_runs =
                                    retention.and_then(|r| r.keep_latest_runs).unwrap_or(1); // Default: always keep at least 1 run

                                let keep_latest_observations = retention
                                    .and_then(|r| r.keep_latest_observations)
                                    .unwrap_or(1); // Default: always keep at least 1 observation

                                let model_config = purge_if_disabled(
                                    config.model.enabled.unwrap_or(true),
                                    retention
                                        .and_then(|r| r.purge_when_disabled)
                                        .unwrap_or(false),
                                    ModelRetentionConfig {
                                        hours,
                                        model_type,
                                        keep_latest_runs,
                                        keep_latest_observations,
                                        expected_forecast_hours,
                                    },
                                );

                                info!(
                                    model = %model_id,
                                    enabled = config.model.enabled.unwrap_or(true),
                                    retention_hours = model_config.hours,
                                    model_type = ?model_config.model_type,
                                    keep_latest_runs = model_config.keep_latest_runs,
                                    keep_latest_observations = model_config.keep_latest_observations,
                                    expected_forecast_hours = ?model_config.expected_forecast_hours,
                                    "Loaded retention config"
                                );

                                configs.insert(model_id, model_config);
                            }
                            Err(e) => {
                                hold_unreadable_model(
                                    &mut held,
                                    &path,
                                    Some(&contents),
                                    &e.to_string(),
                                );
                            }
                        }
                    }
                }
            }
        }

        // A model that is both parsed (from one file) and held (from another) stays held.
        let hold_all_reason = (configs.is_empty()).then(|| {
            let reason = format!("no usable model config in {models_dir:?}");
            error!(
                "{reason} - retention policies are unknown, so NOTHING will be expired until \
                 this is fixed"
            );
            reason
        });

        LoadedModels {
            configs,
            held,
            hold_all_reason,
        }
    }

    /// Why nothing of `model` may be deleted, if its retention settings are unknown: its
    /// config file did not parse, or no model config could be loaded at all.
    pub fn hold_reason(&self, model: &str) -> Option<&str> {
        self.held_models
            .get(model)
            .or(self.hold_all_reason.as_ref())
            .map(String::as_str)
    }

    /// Get retention config for a model.
    ///
    /// A model that is held (see [`CleanupConfig::hold_reason`]) is reported as static with an
    /// effectively endless retention, so no caller can expire it by accident. A model that
    /// simply has no config file gets `default_retention_hours`.
    pub fn get_model_config(&self, model: &str) -> ModelRetentionConfig {
        if self.hold_reason(model).is_some() {
            return held_retention_config();
        }
        self.model_configs
            .get(model)
            .cloned()
            .unwrap_or(ModelRetentionConfig {
                hours: self.default_retention_hours,
                ..Default::default()
            })
    }

    /// Get retention hours for a model (for backward compatibility).
    pub fn get_retention_hours(&self, model: &str) -> u32 {
        self.get_model_config(model).hours
    }

    /// For backward compatibility: get model_retentions as HashMap<String, u32>
    pub fn model_retentions(&self) -> HashMap<String, u32> {
        self.model_configs
            .iter()
            .map(|(k, v)| (k.clone(), v.hours))
            .collect()
    }
}

/// Configuration for the sync task.
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// Whether sync is enabled
    pub enabled: bool,
    /// How often to run sync (in seconds)
    pub interval_secs: u64,
    /// Grace period (in seconds): objects written / rows ingested within this
    /// window are never treated as orphans. This prevents a race where data
    /// ingested while a sync cycle is in flight (bucket listings can take
    /// tens of seconds on large buckets) is wrongly deleted.
    pub grace_secs: u64,
    /// Ceiling on one pass (`SYNC_MAX_DELETE_FRACTION`, default 0.2): a side whose orphans are
    /// more than this share of everything on that side is not touched at all. A healthy
    /// system has a handful of orphans; a large share means one of the two snapshots is wrong
    /// (restored or truncated database, wrong bucket), not that the data is. See
    /// [`plan_sync_deletions`].
    pub max_delete_fraction: f64,
    /// Models whose rows and objects sync never deletes: static datasets and models whose
    /// retention config could not be read. Filled by [`SyncConfig::protecting`].
    pub protected_models: HashSet<String>,
    /// Set when no model's policy is known (see [`CleanupConfig::hold_all_reason`]): sync then
    /// deletes nothing.
    pub hold_all_reason: Option<String>,
}

/// Default for [`SyncConfig::max_delete_fraction`].
pub const DEFAULT_SYNC_MAX_DELETE_FRACTION: f64 = 0.2;

/// A pass that deletes at most this many paths on a side is not subject to the fraction, so
/// that a small (development) catalog can still be reconciled.
const SYNC_CEILING_MIN_ORPHANS: usize = 20;

/// Parse `SYNC_MAX_DELETE_FRACTION`: a number above 0 and at most 1, else the default.
fn parse_max_delete_fraction(raw: Option<&str>) -> f64 {
    match raw {
        None => DEFAULT_SYNC_MAX_DELETE_FRACTION,
        Some(v) => match v.trim().parse::<f64>() {
            Ok(f) if f > 0.0 && f <= 1.0 => f,
            _ => {
                warn!(
                    value = %v,
                    default = DEFAULT_SYNC_MAX_DELETE_FRACTION,
                    "Invalid SYNC_MAX_DELETE_FRACTION (want 0 < x <= 1), using default"
                );
                DEFAULT_SYNC_MAX_DELETE_FRACTION
            }
        },
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 3600, // Reconciliation job - hourly is plenty
            grace_secs: 900,     // 15 minutes
            max_delete_fraction: DEFAULT_SYNC_MAX_DELETE_FRACTION,
            protected_models: HashSet::new(),
            hold_all_reason: None,
        }
    }
}

impl SyncConfig {
    /// Load sync configuration from environment.
    pub fn from_env() -> Self {
        let enabled = parse_enabled(
            "ENABLE_SYNC",
            std::env::var("ENABLE_SYNC").ok().as_deref(),
            true, // Enabled by default
        );

        let interval_secs = parse_interval_secs(
            "SYNC_INTERVAL_SECS",
            std::env::var("SYNC_INTERVAL_SECS").ok().as_deref(),
            3600, // 1 hour default
        );

        let grace_secs = std::env::var("SYNC_GRACE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(900); // 15 minute default

        Self {
            enabled,
            interval_secs,
            grace_secs,
            max_delete_fraction: parse_max_delete_fraction(
                std::env::var("SYNC_MAX_DELETE_FRACTION").ok().as_deref(),
            ),
            protected_models: HashSet::new(),
            hold_all_reason: None,
        }
    }

    /// Exempt from sync what retention itself never deletes: static models (VIIRS is ingested
    /// by hand and nothing would bring it back) and models whose config could not be read.
    pub fn protecting(mut self, cleanup: &CleanupConfig) -> Self {
        self.protected_models.extend(
            cleanup
                .model_configs
                .iter()
                .filter(|(_, c)| c.model_type == ModelType::Static)
                .map(|(model, _)| model.clone()),
        );
        self.protected_models
            .extend(cleanup.held_models.keys().cloned());
        if self.hold_all_reason.is_none() {
            self.hold_all_reason = cleanup.hold_all_reason.clone();
        }
        self
    }
}

/// The model a storage path belongs to: the directory under `grids/`, `shredded/` or `raw/`.
fn model_of_storage_path(path: &str) -> Option<&str> {
    let mut parts = path.split('/');
    match parts.next() {
        Some("grids" | "shredded" | "raw") => parts.next().filter(|model| !model.is_empty()),
        _ => None,
    }
}

/// What one sync pass may delete.
#[derive(Debug, Default, Clone, PartialEq)]
struct SyncPlan {
    /// Catalog rows (by storage path) to delete
    delete_db: Vec<String>,
    /// Storage paths to delete
    delete_minio: Vec<String>,
    /// Orphans left alone because their model is protected
    protected_skipped: u64,
    /// Why a side (or everything) is left alone this pass
    refusals: Vec<String>,
}

/// Apply the safety rules to the orphans a pass found. Sync deletes whatever one side lacks
/// from the other, so a wrong snapshot of either side would empty the other; these rules
/// make it stop instead:
///
/// 1. nothing at all when no model's retention policy is known;
/// 2. nothing that belongs to a protected (static or held) model;
/// 3. an empty side is never authoritative: no rows are deleted against an empty listing and
///    no objects against an empty table;
/// 4. a side whose orphans exceed `max_delete_fraction` of what that side holds (and
///    [`SYNC_CEILING_MIN_ORPHANS`]) is left alone entirely.
///
/// `db_paths` / `minio_paths` are how many distinct storage paths the table and the listing
/// (`grids/` and `shredded/`) hold.
fn plan_sync_deletions(
    orphan_db: Vec<String>,
    orphan_minio: Vec<String>,
    db_paths: u64,
    minio_paths: u64,
    config: &SyncConfig,
) -> SyncPlan {
    let mut plan = SyncPlan::default();

    if let Some(reason) = &config.hold_all_reason {
        if !orphan_db.is_empty() || !orphan_minio.is_empty() {
            plan.refusals.push(format!(
                "retention policies are unknown ({reason}): not deleting {} orphan row path(s) \
                 or {} orphan object path(s)",
                orphan_db.len(),
                orphan_minio.len()
            ));
        }
        return plan;
    }

    let mut unprotected = |paths: Vec<String>| -> Vec<String> {
        let (keep, skip): (Vec<String>, Vec<String>) = paths.into_iter().partition(|path| {
            !model_of_storage_path(path).is_some_and(|m| config.protected_models.contains(m))
        });
        plan.protected_skipped += skip.len() as u64;
        keep
    };
    let orphan_db = unprotected(orphan_db);
    let orphan_minio = unprotected(orphan_minio);

    let over_ceiling = |orphans: usize, total: u64| {
        orphans > SYNC_CEILING_MIN_ORPHANS
            && orphans as f64 > config.max_delete_fraction * total as f64
    };

    if !orphan_db.is_empty() {
        if minio_paths == 0 {
            plan.refusals.push(format!(
                "the storage listing is empty: not deleting {} catalog row path(s) on its word \
                 (wrong bucket or endpoint?)",
                orphan_db.len()
            ));
        } else if over_ceiling(orphan_db.len(), db_paths) {
            plan.refusals.push(format!(
                "{} of {} catalog row paths have no objects, more than the {:.0}% a pass may \
                 delete: not deleting any (is the storage listing complete?)",
                orphan_db.len(),
                db_paths,
                config.max_delete_fraction * 100.0
            ));
        } else {
            plan.delete_db = orphan_db;
        }
    }

    if !orphan_minio.is_empty() {
        if db_paths == 0 {
            plan.refusals.push(format!(
                "the datasets table is empty: not deleting {} storage path(s) on its word \
                 (restored, truncated or fresh database?)",
                orphan_minio.len()
            ));
        } else if over_ceiling(orphan_minio.len(), minio_paths) {
            plan.refusals.push(format!(
                "{} of {} storage paths have no catalog row, more than the {:.0}% a pass may \
                 delete: not deleting any (is the datasets table complete?)",
                orphan_minio.len(),
                minio_paths,
                config.max_delete_fraction * 100.0
            ));
        } else {
            plan.delete_minio = orphan_minio;
        }
    }

    plan
}

/// Information about a protected run (for admin visibility).
#[derive(Debug, Clone, Serialize)]
pub struct ProtectedRunInfo {
    pub reference_time: DateTime<Utc>,
    pub dataset_count: i64,
    pub is_complete: bool,
    pub reason: String,
}

/// Background cleanup task.
pub struct CleanupTask {
    ctx: RetentionContext,
    config: CleanupConfig,
}

impl CleanupTask {
    /// Create a new cleanup task.
    pub fn new(ctx: RetentionContext, config: CleanupConfig) -> Self {
        Self { ctx, config }
    }

    /// Get the cleanup configuration.
    pub fn config(&self) -> &CleanupConfig {
        &self.config
    }

    /// Run the cleanup task once.
    ///
    /// Phase 1 marks datasets past retention as `expired`, model by model; a
    /// model whose marking fails is logged and skipped so it cannot block the
    /// others. Phase 2 deletes the files of every expired dataset (including
    /// ones marked by earlier cycles) concurrently and removes each database
    /// row only once its files are gone, so an interrupted or partially failed
    /// cycle keeps its progress and the leftovers are retried next time.
    pub async fn run_once(&self) -> Result<CleanupStats> {
        let mut stats = CleanupStats::default();

        info!("Starting cleanup cycle");

        // Get list of models from the database
        let models = self.ctx.catalog.list_models().await?;

        for model in &models {
            // Unknown policy: touch nothing, and say so every cycle until it is fixed.
            if let Some(reason) = self.config.hold_reason(model) {
                error!(
                    model = %model,
                    reason = %reason,
                    "Retention policy unknown - NOT expiring anything for this model; \
                     fix its config and restart"
                );
                stats.models_held += 1;
                continue;
            }

            let model_config = self.config.get_model_config(model);

            // Skip static models - they never expire
            if model_config.model_type == ModelType::Static {
                debug!(
                    model = %model,
                    "Skipping cleanup for static dataset (never expires)"
                );
                continue;
            }

            let cutoff = Utc::now() - Duration::hours(model_config.hours as i64);

            info!(
                model = %model,
                retention_hours = model_config.hours,
                model_type = ?model_config.model_type,
                cutoff = %cutoff,
                "Checking for expired datasets"
            );

            let marked = match model_config.model_type {
                ModelType::Forecast => {
                    self.cleanup_forecast_model(model, &model_config, cutoff)
                        .await
                }
                ModelType::Observation => {
                    self.cleanup_observation_model(model, &model_config, cutoff)
                        .await
                }
                ModelType::Static => {
                    // Already handled above with continue, but need for exhaustive match
                    Ok(0)
                }
            };

            match marked {
                Ok(0) => {}
                Ok(count) => {
                    info!(model = %model, count, "Marked datasets as expired");
                    stats.marked_expired += count;
                }
                Err(e) => {
                    // One model's failure must not stop the others being
                    // marked, nor the deletion phase below.
                    warn!(
                        model = %model,
                        error = %e,
                        "Failed to mark expired datasets for model; skipping it this cycle"
                    );
                    stats.mark_errors += 1;
                }
            }
        }

        // Get storage paths of expired datasets
        let expired_paths = self.ctx.catalog.get_expired_storage_paths().await?;

        if !expired_paths.is_empty() {
            info!(
                count = expired_paths.len(),
                concurrency = self.config.delete_concurrency,
                "Deleting expired files from storage"
            );

            let storage = &self.ctx.storage;
            let catalog = &self.ctx.catalog;
            let outcome = purge_expired_paths(
                expired_paths,
                self.config.delete_concurrency,
                DB_DELETE_BATCH_SIZE,
                |path| async move {
                    // WX-137: the list of expired paths is a snapshot that can be hours old
                    // by the time a path's turn comes; a file re-ingested since then has an
                    // `available` row again and must keep its objects.
                    delete_if_still_expired(
                        path,
                        |p| async move { catalog.is_path_still_expired(&p).await },
                        |p| async move { delete_storage_path(storage, &p).await },
                    )
                    .await
                },
                |paths| async move { Ok(catalog.delete_expired_by_paths(&paths).await?) },
            )
            .await?;

            stats.files_deleted = outcome.paths_deleted;
            stats.objects_deleted = outcome.objects_deleted;
            stats.delete_errors = outcome.delete_errors;
            stats.records_deleted = outcome.records_deleted;

            // NOTE: this previously invalidated wms-api's in-process
            // GetCapabilities cache. Retention now runs outside wms-api, so
            // that is no longer reachable - and it is not needed: the
            // capabilities cache has a short TTL (CAPABILITIES_CACHE_TTL_SECS,
            // default 120s), so documents refresh on their own shortly after
            // data is removed.
        }

        info!(
            marked = stats.marked_expired,
            mark_errors = stats.mark_errors,
            files = stats.files_deleted,
            objects = stats.objects_deleted,
            records = stats.records_deleted,
            errors = stats.delete_errors,
            "Cleanup cycle complete"
        );

        Ok(stats)
    }

    /// Cleanup logic for forecast models (HRRR, GFS).
    ///
    /// Protected whatever their age: the `keep_latest_runs` newest runs (complete or not),
    /// and the newest COMPLETE run when none of those is complete (an outage followed by the
    /// first files of new cycles must not expire the last usable run). "Complete" is
    /// defined in `storage::run_completeness` from the model's scheduled forecast hours.
    async fn cleanup_forecast_model(
        &self,
        model: &str,
        config: &ModelRetentionConfig,
        cutoff: DateTime<Utc>,
    ) -> Result<u64> {
        // Get all runs for this model, sorted by reference_time DESC
        let runs = self
            .ctx
            .catalog
            .get_model_runs_with_hour_counts(model)
            .await?;

        if runs.is_empty() {
            debug!(model = %model, "No runs found, skipping cleanup");
            return Ok(0);
        }

        let hour_counts: Vec<(DateTime<Utc>, i64)> =
            runs.iter().map(|(run, _, hours)| (*run, *hours)).collect();
        let protected = storage::run_completeness::runs_to_protect(
            &hour_counts,
            config.keep_latest_runs as usize,
            self.ctx.catalog.run_expectation(model),
        );
        let runs_to_protect: Vec<DateTime<Utc>> =
            protected.iter().map(|p| p.reference_time).collect();

        info!(
            model = %model,
            protected_runs = ?runs_to_protect.iter().map(|r| r.to_rfc3339()).collect::<Vec<_>>(),
            kept_as_newest_complete = ?protected
                .iter()
                .filter(|p| !p.among_latest)
                .map(|p| p.reference_time.to_rfc3339())
                .collect::<Vec<_>>(),
            total_runs = runs.len(),
            keep_latest_runs = config.keep_latest_runs,
            "Protecting most recent runs from cleanup"
        );

        // Mark expired datasets where reference_time < cutoff, except protected runs
        self.ctx
            .catalog
            .mark_model_expired_except_runs(model, cutoff, &runs_to_protect)
            .await
            .map_err(Into::into)
    }

    /// Cleanup logic for observation models (MRMS, GOES).
    /// Always keeps the latest N observations regardless of age.
    async fn cleanup_observation_model(
        &self,
        model: &str,
        config: &ModelRetentionConfig,
        cutoff: DateTime<Utc>,
    ) -> Result<u64> {
        // For observation models, each reference_time is essentially one observation
        let observations = self.ctx.catalog.get_model_runs_with_counts(model).await?;

        if observations.is_empty() {
            debug!(model = %model, "No observations found, skipping cleanup");
            return Ok(0);
        }

        // Sort by time descending (newest first)
        let mut sorted_obs: Vec<DateTime<Utc>> = observations.iter().map(|(t, _)| *t).collect();
        sorted_obs.sort_by(|a, b| b.cmp(a));

        // Protect the latest N observations
        let protected_obs: Vec<DateTime<Utc>> = sorted_obs
            .iter()
            .take(config.keep_latest_observations as usize)
            .cloned()
            .collect();

        info!(
            model = %model,
            total_observations = observations.len(),
            protected_count = protected_obs.len(),
            keep_latest = config.keep_latest_observations,
            "Protecting latest observations from cleanup"
        );

        // Mark expired datasets, but exclude protected observations
        self.ctx
            .catalog
            .mark_model_expired_except_runs(model, cutoff, &protected_obs)
            .await
            .map_err(Into::into)
    }

    /// Get information about protected runs for a model (for admin API).
    pub async fn get_protected_runs(&self, model: &str) -> Result<Vec<ProtectedRunInfo>> {
        let model_config = self.config.get_model_config(model);
        // Runs are already sorted by reference_time DESC from the query
        let runs = self.ctx.catalog.get_model_runs_with_counts(model).await?;

        if runs.is_empty() {
            return Ok(vec![]);
        }

        match model_config.model_type {
            ModelType::Forecast => {
                // The same selection the cleanup makes, with each run's real completeness
                let with_hours = self
                    .ctx
                    .catalog
                    .get_model_runs_with_hour_counts(model)
                    .await?;
                let hour_counts: Vec<(DateTime<Utc>, i64)> = with_hours
                    .iter()
                    .map(|(run, _, hours)| (*run, *hours))
                    .collect();
                let protected: Vec<ProtectedRunInfo> = storage::run_completeness::runs_to_protect(
                    &hour_counts,
                    model_config.keep_latest_runs as usize,
                    self.ctx.catalog.run_expectation(model),
                )
                .into_iter()
                .enumerate()
                .map(|(idx, p)| ProtectedRunInfo {
                    reference_time: p.reference_time,
                    dataset_count: with_hours
                        .iter()
                        .find(|(run, _, _)| *run == p.reference_time)
                        .map(|(_, datasets, _)| *datasets)
                        .unwrap_or(0),
                    is_complete: p.is_complete,
                    reason: if p.among_latest {
                        format!(
                            "Recent run #{}, protected by keep_latest_runs={}",
                            idx + 1,
                            model_config.keep_latest_runs
                        )
                    } else {
                        "Newest complete run (the more recent runs are still partial)".to_string()
                    },
                })
                .collect();

                Ok(protected)
            }
            ModelType::Observation => {
                let protected: Vec<ProtectedRunInfo> = runs
                    .iter()
                    .take(model_config.keep_latest_observations as usize)
                    .map(|(ref_time, count)| ProtectedRunInfo {
                        reference_time: *ref_time,
                        dataset_count: *count,
                        is_complete: true,
                        reason: format!(
                            "Latest observation, protected by keep_latest_observations={}",
                            model_config.keep_latest_observations
                        ),
                    })
                    .collect();

                Ok(protected)
            }
            ModelType::Static => {
                // All data in a static dataset is protected (never expires)
                let protected: Vec<ProtectedRunInfo> = runs
                    .iter()
                    .map(|(ref_time, count)| ProtectedRunInfo {
                        reference_time: *ref_time,
                        dataset_count: *count,
                        is_complete: true,
                        reason: "Static dataset - never expires".to_string(),
                    })
                    .collect();

                Ok(protected)
            }
        }
    }

    /// Run the cleanup task in a loop.
    pub async fn run_forever(self) {
        if !self.config.enabled {
            info!("Cleanup task disabled");
            return;
        }

        info!(
            interval_secs = self.config.interval_secs,
            "Starting cleanup background task"
        );

        run_now_then_every(
            TokioDuration::from_secs(self.config.interval_secs),
            || async {
                if let Err(e) = self.run_once().await {
                    error!(error = %e, "Cleanup cycle failed");
                }
            },
        )
        .await;
    }
}

/// Statistics from a cleanup run.
#[derive(Debug, Default, Clone, Serialize)]
pub struct CleanupStats {
    /// Number of datasets marked as expired
    pub marked_expired: u64,
    /// Number of models whose expiry marking failed (skipped for this cycle)
    pub mark_errors: u64,
    /// Number of storage paths (zarr directories / single files) deleted from storage
    pub files_deleted: u64,
    /// Number of individual objects removed from storage
    pub objects_deleted: u64,
    /// Number of database records deleted
    pub records_deleted: u64,
    /// Number of storage paths whose delete failed (their rows are kept for retry)
    pub delete_errors: u64,
    /// Number of catalog models left untouched because their retention policy is unknown
    /// (unparsable config; see [`CleanupConfig::hold_reason`])
    pub models_held: u64,
}

/// Expired rows are removed from the database in batches of this many
/// successfully deleted paths, so a restart mid-cycle loses little progress.
const DB_DELETE_BATCH_SIZE: usize = 500;

/// Log a progress line every this many processed paths.
const PROGRESS_LOG_EVERY: usize = 1000;

/// Delete everything stored for one catalog `storage_path`; returns how many
/// objects were removed.
///
/// A `.zarr` path is a directory of objects (7-11 for HRRR/GOES) removed with
/// one prefix delete. The trailing slash keeps it inside that directory. Only
/// per-zarr prefixes are used: listing a whole run directory is far too slow
/// on RustFS.
async fn delete_storage_path(storage: &ObjectStorage, path: &str) -> Result<u64> {
    if path.ends_with(".zarr") {
        Ok(storage.delete_prefix(&format!("{}/", path)).await?)
    } else {
        storage.delete(path).await?;
        Ok(1)
    }
}

/// Result of [`purge_expired_paths`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PurgeOutcome {
    /// Paths whose storage delete succeeded.
    paths_deleted: u64,
    /// Objects removed from storage across those paths.
    objects_deleted: u64,
    /// Paths whose storage delete failed; their rows were NOT deleted.
    delete_errors: u64,
    /// Database rows deleted.
    records_deleted: u64,
}

/// Delete a path's files unless one of its catalog rows is no longer `expired` (WX-137).
///
/// Retention deletes from a snapshot of expired paths, and a purge of tens of thousands of
/// paths takes a long time. If the downloader's pending-file retry re-ingests a file in the
/// meantime, the upsert makes its row `available` again and rewrites its objects; deleting
/// the path then would leave that row pointing at nothing. So the row state is read again
/// immediately before the delete: a revived path is left alone (`Ok(0)`: nothing deleted,
/// and `delete_expired_by_paths` afterwards removes expired rows only, so the revived row
/// stays). If the state cannot be read the path is not deleted either (`Err`: counted and
/// retried next cycle).
///
/// What remains is the instant between this check and the delete itself (milliseconds
/// instead of hours); closing it completely needs a row-level claim in the catalog.
async fn delete_if_still_expired<C, CF, CE, D, DF>(
    path: String,
    still_expired: C,
    delete: D,
) -> Result<u64>
where
    C: FnOnce(String) -> CF,
    CF: Future<Output = std::result::Result<bool, CE>>,
    CE: Display,
    D: FnOnce(String) -> DF,
    DF: Future<Output = Result<u64>>,
{
    match still_expired(path.clone()).await {
        Ok(true) => delete(path).await,
        Ok(false) => {
            info!(path = %path, "Expired path was re-ingested meanwhile; keeping its files");
            Ok(0)
        }
        Err(e) => Err(anyhow::anyhow!(
            "could not confirm that {path} is still expired: {e}"
        )),
    }
}

/// Delete expired storage paths concurrently and their database rows
/// incrementally.
///
/// - `delete_path(path)` removes a path's files from storage and returns how
///   many objects it removed. Up to `concurrency` calls run at once.
/// - `delete_rows(paths)` removes the database rows of paths whose files are
///   gone and returns how many rows it deleted. It is called with at most
///   `batch_size` paths, whenever that many have accumulated and once more at
///   the end for the remainder.
///
/// A path whose `delete_path` failed is logged and counted, and is never
/// passed to `delete_rows`, so its row stays `expired` and is retried by the
/// next cycle. A `delete_rows` failure aborts the run (the database is
/// unusable); the files of the unflushed paths are already gone, which makes
/// their retry next cycle a cheap no-op.
async fn purge_expired_paths<D, DF, DE, R, RF>(
    paths: Vec<String>,
    concurrency: usize,
    batch_size: usize,
    delete_path: D,
    delete_rows: R,
) -> Result<PurgeOutcome>
where
    D: Fn(String) -> DF,
    DF: Future<Output = std::result::Result<u64, DE>>,
    DE: Display,
    R: Fn(Vec<String>) -> RF,
    RF: Future<Output = Result<u64>>,
{
    let total = paths.len();
    let batch_size = batch_size.max(1);
    let started = Instant::now();
    let mut outcome = PurgeOutcome::default();
    let mut done_paths: Vec<String> = Vec::with_capacity(batch_size);
    let mut processed = 0usize;

    let mut results = stream::iter(paths)
        .map(|path| {
            let deleting = delete_path(path.clone());
            async move { (path, deleting.await) }
        })
        .buffer_unordered(concurrency.max(1));

    while let Some((path, result)) = results.next().await {
        processed += 1;
        match result {
            Ok(objects) => {
                outcome.paths_deleted += 1;
                outcome.objects_deleted += objects;
                done_paths.push(path);
                if done_paths.len() >= batch_size {
                    outcome.records_deleted += flush_rows(&delete_rows, &mut done_paths).await?;
                }
            }
            Err(e) => {
                // Keep the row: the next cycle retries this path.
                warn!(path = %path, error = %e, "Failed to delete file");
                outcome.delete_errors += 1;
            }
        }

        if processed % PROGRESS_LOG_EVERY == 0 && processed < total {
            let elapsed = started.elapsed().as_secs_f64();
            info!(
                done = processed,
                total,
                deleted = outcome.paths_deleted,
                errors = outcome.delete_errors,
                rate_per_sec = format!("{:.1}", processed as f64 / elapsed.max(f64::EPSILON)),
                "Expired file deletion progress"
            );
        }
    }

    outcome.records_deleted += flush_rows(&delete_rows, &mut done_paths).await?;

    let elapsed = started.elapsed();
    info!(
        total,
        files_deleted = outcome.paths_deleted,
        objects_deleted = outcome.objects_deleted,
        delete_errors = outcome.delete_errors,
        records_deleted = outcome.records_deleted,
        elapsed_secs = format!("{:.1}", elapsed.as_secs_f64()),
        rate_per_sec = format!(
            "{:.1}",
            total as f64 / elapsed.as_secs_f64().max(f64::EPSILON)
        ),
        "Finished deleting expired files"
    );

    Ok(outcome)
}

/// Delete the database rows of the accumulated, already-deleted paths.
async fn flush_rows<R, RF>(delete_rows: &R, done_paths: &mut Vec<String>) -> Result<u64>
where
    R: Fn(Vec<String>) -> RF,
    RF: Future<Output = Result<u64>>,
{
    if done_paths.is_empty() {
        return Ok(0);
    }
    let batch = std::mem::take(done_paths);
    let batch_len = batch.len();
    match delete_rows(batch).await {
        Ok(rows) => {
            debug!(
                paths = batch_len,
                rows, "Deleted expired records from database"
            );
            Ok(rows)
        }
        Err(e) => {
            error!(paths = batch_len, error = %e, "Failed to delete expired records from database");
            Err(e)
        }
    }
}

/// Statistics from a sync operation.
#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncStats {
    /// Number of database records checked
    pub db_records_checked: u64,
    /// Number of MinIO objects checked
    pub minio_objects_checked: u64,
    /// Number of orphan DB records found (no file in MinIO)
    pub orphan_db_records: u64,
    /// Number of orphan MinIO objects found (no DB record)
    pub orphan_minio_objects: u64,
    /// Number of orphan DB records deleted
    pub orphan_db_deleted: u64,
    /// Number of orphan MinIO objects deleted
    pub orphan_minio_deleted: u64,
    /// Errors encountered during sync
    pub errors: Vec<String>,
    /// Orphans left alone because their model is static or its config could not be read
    pub protected_skipped: u64,
    /// Why this pass refused to delete a side (empty snapshot, or more orphans than the
    /// ceiling allows). Each is also in `errors`.
    pub refusals: Vec<String>,
}

/// Detailed preview of what will be synced.
#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncPreview {
    /// Paths in database but not in MinIO storage
    pub orphan_db_paths: Vec<String>,
    /// Paths in MinIO storage but not in database
    pub orphan_minio_paths: Vec<String>,
    /// Total database records checked
    pub db_records_checked: u64,
    /// Total MinIO objects checked
    pub minio_objects_checked: u64,
}

/// Result of comparing DB and MinIO state (orphan candidates after
/// grace-period filtering).
#[derive(Debug, Default, Clone)]
struct SyncAnalysis {
    /// Paths in database but not in MinIO storage
    orphan_db_paths: Vec<String>,
    /// Paths in MinIO storage but not in database
    orphan_minio_paths: Vec<String>,
    /// Total database records checked
    db_records_checked: u64,
    /// Total MinIO objects checked
    minio_objects_checked: u64,
    /// Distinct storage paths the catalog holds
    db_paths: u64,
    /// Distinct logical paths listed under `grids/` and `shredded/`
    minio_paths: u64,
}

/// Run `task` now, then once every `period`, forever.
///
/// A tokio interval's first tick completes immediately, so "run once, then loop on
/// `interval(period)`" ran the task twice at startup: after every ingester restart the sync
/// listed the whole bucket (~20 minutes) twice back to back. The ticker starts one period out
/// instead, and a run that overruns its period skips the missed ticks rather than firing them
/// in a burst.
async fn run_now_then_every<F, Fut>(period: TokioDuration, mut task: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // `interval_at` panics on a zero period. The env parsing rejects zero, but the configs
    // are plain structs anyone can build.
    let period = period.max(TokioDuration::from_secs(1));
    let mut ticker = interval_at(Instant::now() + period, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    task().await;
    loop {
        ticker.tick().await;
        task().await;
    }
}

/// Decide which DB rows and MinIO objects are orphans.
///
/// - `minio`: logical path -> newest last-modified, from a listing that began at `listing_started`.
/// - `db_rows`: (storage path, newest ingested_at), snapshotted after the listing finished.
///
/// A DB row is an orphan only if its path is missing from the listing AND it was ingested more
/// than `grace` before the listing *started*. Anything written after that may have landed under
/// a prefix the lister had already passed, so its absence from the listing proves nothing. (The
/// grace used to be measured back from the snapshot, but the listing takes longer than the
/// grace: rows ingested in the listing's first minutes were deleted with their objects intact.)
///
/// A MinIO object is an orphan if no row references it at snapshot time and it was last
/// modified more than `grace` before `now`. Only `shredded/` and `grids/` count; `raw/` files
/// may be awaiting processing.
fn find_orphans(
    minio: &HashMap<String, DateTime<Utc>>,
    db_rows: &[(String, DateTime<Utc>)],
    listing_started: DateTime<Utc>,
    now: DateTime<Utc>,
    grace: Duration,
) -> (Vec<String>, Vec<String>) {
    let row_cutoff = listing_started - grace;
    let orphan_db: Vec<String> = db_rows
        .iter()
        .filter(|(path, ingested_at)| *ingested_at < row_cutoff && !minio.contains_key(path))
        .map(|(path, _)| path.clone())
        .collect();

    let db_paths: std::collections::HashSet<&str> =
        db_rows.iter().map(|(path, _)| path.as_str()).collect();
    let orphan_minio: Vec<String> = minio
        .iter()
        .filter(|(path, newest_modified)| {
            (path.starts_with("shredded/") || path.starts_with("grids/"))
                && !db_paths.contains(path.as_str())
                && now.signed_duration_since(**newest_modified) > grace
        })
        .map(|(path, _)| path.clone())
        .collect();

    (orphan_db, orphan_minio)
}

/// Sync task for reconciling database and MinIO storage.
pub struct SyncTask {
    ctx: RetentionContext,
    config: SyncConfig,
}

impl SyncTask {
    /// Create a new sync task.
    pub fn new(ctx: RetentionContext, config: SyncConfig) -> Self {
        Self { ctx, config }
    }

    /// Create a new sync task with default config (for admin API use).
    pub fn new_default(ctx: RetentionContext) -> Self {
        Self {
            ctx,
            config: SyncConfig::default(),
        }
    }

    /// Run the sync task in a loop.
    pub async fn run_forever(self) {
        if !self.config.enabled {
            info!("Sync task disabled");
            return;
        }

        info!(
            interval_secs = self.config.interval_secs,
            "Starting sync background task"
        );

        run_now_then_every(
            TokioDuration::from_secs(self.config.interval_secs),
            || async {
                if let Err(e) = self.run().await {
                    error!(error = %e, "Sync cycle failed");
                }
            },
        )
        .await;
    }

    /// Perform a dry-run sync to identify orphans without deleting.
    pub async fn dry_run(&self) -> Result<SyncStats> {
        self.run_sync(false).await
    }

    /// Perform a sync and delete orphans.
    pub async fn run(&self) -> Result<SyncStats> {
        self.run_sync(true).await
    }

    /// Get detailed preview of orphan paths without deleting anything.
    pub async fn preview(&self) -> Result<SyncPreview> {
        info!("Generating sync preview");

        let analysis = self.analyze().await?;

        Ok(SyncPreview {
            orphan_db_paths: analysis.orphan_db_paths,
            orphan_minio_paths: analysis.orphan_minio_paths,
            db_records_checked: analysis.db_records_checked,
            minio_objects_checked: analysis.minio_objects_checked,
        })
    }

    /// Analyze DB and MinIO state and compute orphan candidates.
    ///
    /// # Race-safety
    ///
    /// The ingester uploads zarr objects to MinIO *before* registering the
    /// catalog row, and listing a large bucket takes a long time (18 minutes
    /// for 950k objects in production). A naive snapshot comparison therefore
    /// deletes freshly ingested data (observed in production: MRMS, ingesting
    /// every 2 min, was wiped continuously once the bucket grew large enough).
    ///
    /// The MinIO listing is taken first and the DB snapshot after it, and
    /// [`find_orphans`] applies the grace period; see there for the rules.
    async fn analyze(&self) -> Result<SyncAnalysis> {
        let grace = Duration::seconds(self.config.grace_secs as i64);
        let listing_started = Utc::now();

        // Step 1: Get all objects from MinIO (with last-modified timestamps).
        // Need to check shredded/ (legacy GRIB2 data), raw/ (GOES NetCDF data),
        // and grids/ (Zarr data). This listing is taken BEFORE the DB snapshot
        // (see race-safety notes above).
        let mut minio_paths = self.ctx.storage.list_with_modified("shredded/").await?;
        let raw_paths = self.ctx.storage.list_with_modified("raw/").await?;
        minio_paths.extend(raw_paths);
        let grid_paths = self.ctx.storage.list_with_modified("grids/").await?;
        minio_paths.extend(grid_paths);

        // For Zarr directories, we need to extract the parent .zarr path from
        // individual files, e.g. "grids/mrms/123/foo.zarr/c/0/0" -> "grids/mrms/123/foo.zarr".
        // Track the NEWEST last_modified per logical path so that a zarr
        // directory still being uploaded is protected by the grace period.
        let mut minio_path_ages: HashMap<String, DateTime<Utc>> = HashMap::new();
        for (path, modified) in &minio_paths {
            let logical_path = if let Some(zarr_idx) = path.find(".zarr/") {
                path[..zarr_idx + 5].to_string() // +5 for ".zarr"
            } else {
                path.clone()
            };
            minio_path_ages
                .entry(logical_path)
                .and_modify(|newest| {
                    if modified > newest {
                        *newest = *modified;
                    }
                })
                .or_insert(*modified);
        }
        let minio_objects_checked = minio_paths.len() as u64;

        info!(
            count = minio_paths.len(),
            unique_paths = minio_path_ages.len(),
            listing_secs = (Utc::now() - listing_started).num_seconds(),
            "Retrieved MinIO objects (shredded + raw + grids)"
        );

        // Step 2: DB snapshot, taken AFTER the MinIO listing completed.
        let db_rows = self
            .ctx
            .catalog
            .get_storage_paths_with_ingested_at()
            .await?;
        let db_records_checked = db_rows.len() as u64;

        info!(count = db_rows.len(), "Retrieved database storage paths");

        let (orphan_db_paths, orphan_minio_paths) = find_orphans(
            &minio_path_ages,
            &db_rows,
            listing_started,
            Utc::now(),
            grace,
        );

        Ok(SyncAnalysis {
            orphan_db_paths,
            orphan_minio_paths,
            db_records_checked,
            minio_objects_checked,
            db_paths: db_rows.len() as u64,
            minio_paths: minio_path_ages
                .keys()
                .filter(|path| path.starts_with("shredded/") || path.starts_with("grids/"))
                .count() as u64,
        })
    }

    /// Core sync logic.
    async fn run_sync(&self, delete: bool) -> Result<SyncStats> {
        let mut stats = SyncStats::default();

        info!(
            delete = delete,
            grace_secs = self.config.grace_secs,
            "Starting database/storage sync"
        );

        let analysis = self.analyze().await?;
        stats.db_records_checked = analysis.db_records_checked;
        stats.minio_objects_checked = analysis.minio_objects_checked;
        stats.orphan_db_records = analysis.orphan_db_paths.len() as u64;
        stats.orphan_minio_objects = analysis.orphan_minio_paths.len() as u64;

        // What may actually be deleted. Also worked out for a dry run, so that the admin
        // preview shows a refusal before anyone presses the button.
        let plan = plan_sync_deletions(
            analysis.orphan_db_paths,
            analysis.orphan_minio_paths,
            analysis.db_paths,
            analysis.minio_paths,
            &self.config,
        );
        stats.protected_skipped = plan.protected_skipped;
        if plan.protected_skipped > 0 {
            info!(
                count = plan.protected_skipped,
                "Orphans of static or held models left alone"
            );
        }
        for refusal in &plan.refusals {
            error!(
                delete = delete,
                "SYNC REFUSED TO DELETE: {refusal}. Nothing on that side was touched; \
                 investigate before the next pass"
            );
            stats.errors.push(format!("refused: {refusal}"));
        }
        stats.refusals = plan.refusals;

        let orphan_db_paths = plan.delete_db;

        if !orphan_db_paths.is_empty() {
            info!(
                count = orphan_db_paths.len(),
                "Found orphan database records (missing from MinIO)"
            );

            if orphan_db_paths.len() <= 20 {
                for path in &orphan_db_paths {
                    info!(path = %path, "Orphan DB record");
                }
            }

            if delete {
                match self
                    .ctx
                    .catalog
                    .delete_orphan_records(&orphan_db_paths)
                    .await
                {
                    Ok(deleted) => {
                        stats.orphan_db_deleted = deleted;
                        info!(count = deleted, "Deleted orphan database records");
                    }
                    Err(e) => {
                        let msg = format!("Failed to delete orphan DB records: {}", e);
                        error!("{}", msg);
                        stats.errors.push(msg);
                    }
                }
            }
        }

        let orphan_minio_paths = plan.delete_minio;

        if !orphan_minio_paths.is_empty() {
            info!(
                count = orphan_minio_paths.len(),
                "Found orphan MinIO objects (missing from database)"
            );

            if orphan_minio_paths.len() <= 20 {
                for path in &orphan_minio_paths {
                    info!(path = %path, "Orphan MinIO object");
                }
            }

            if delete {
                for path in &orphan_minio_paths {
                    // Use delete_prefix for Zarr directories to delete all files
                    let result = if path.ends_with(".zarr") {
                        // Add trailing slash to ensure we only delete within the zarr directory
                        let prefix = format!("{}/", path);
                        self.ctx.storage.delete_prefix(&prefix).await.map(|_| ())
                    } else {
                        self.ctx.storage.delete(path).await
                    };

                    match result {
                        Ok(()) => {
                            stats.orphan_minio_deleted += 1;
                        }
                        Err(e) => {
                            let msg = format!("Failed to delete MinIO object {}: {}", path, e);
                            warn!("{}", msg);
                            stats.errors.push(msg);
                        }
                    }
                }
                info!(
                    count = stats.orphan_minio_deleted,
                    "Deleted orphan MinIO objects"
                );
            }
        }

        info!(
            db_checked = stats.db_records_checked,
            minio_checked = stats.minio_objects_checked,
            orphan_db = stats.orphan_db_records,
            orphan_minio = stats.orphan_minio_objects,
            deleted_db = stats.orphan_db_deleted,
            deleted_minio = stats.orphan_minio_deleted,
            errors = stats.errors.len(),
            "Sync complete"
        );

        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Once at startup, then once per period: not twice at startup (the immediate first tick of
    /// a plain `interval`), and after a run that overran its period one catch-up run rather than
    /// one per missed tick.
    #[tokio::test(start_paused = true)]
    async fn a_periodic_task_runs_once_at_startup_then_once_per_period() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let period = TokioDuration::from_secs(3600);
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let task = tokio::spawn(run_now_then_every(period, move || {
            let counter = Arc::clone(&counter);
            async move {
                // The third run overruns by 2.5 periods, like a sync stuck behind a slow listing.
                if counter.fetch_add(1, SeqCst) == 2 {
                    tokio::time::sleep(period * 5 / 2).await;
                }
            }
        }));
        let at =
            |secs: u64| tokio::time::sleep_until(Instant::now() + TokioDuration::from_secs(secs));

        at(1).await;
        assert_eq!(runs.load(SeqCst), 1, "exactly one run at startup");
        at(3598).await; // t = 3599 s
        assert_eq!(runs.load(SeqCst), 1, "nothing more before a full period");
        at(2).await; // t = 3601 s
        assert_eq!(runs.load(SeqCst), 2);
        at(3600).await; // t = 7201 s: third run starts and overruns until t = 16200 s
        assert_eq!(runs.load(SeqCst), 3);
        at(9000).await; // t = 16201 s: the overrun just ended
                        // One catch-up run for the overdue tick; Burst would fire both missed ticks (10800 and
                        // 14400 s) back to back.
        assert_eq!(runs.load(SeqCst), 4, "one catch-up run, not a burst");
        at(1798).await; // t = 17999 s
        assert_eq!(runs.load(SeqCst), 4, "then the original schedule");
        at(2).await; // t = 18001 s: the next scheduled tick (18000 s)
        assert_eq!(runs.load(SeqCst), 5);
        task.abort();
    }

    /// The 2026-10-25 production sync: the listing ran 21:36:34 -> 21:54:53, the snapshot was at
    /// 21:54:56, and 10 gfswave rows ingested at 21:37:33 (after the lister had passed
    /// `grids/gfswave/`) were deleted as orphans although their objects were in MinIO.
    #[test]
    fn find_orphans_never_deletes_a_row_written_after_the_listing_started() {
        let t = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let listing_started = t("2026-10-25T21:36:34Z");
        let now = t("2026-10-25T21:54:56Z");
        let grace = Duration::minutes(15);

        let minio: HashMap<String, DateTime<Utc>> = [
            ("grids/gfs/kept.zarr", "2026-10-25T19:00:00Z"),
            ("grids/old/orphan.zarr", "2026-10-25T20:00:00Z"),
            ("grids/new/uploading.zarr", "2026-10-25T21:50:00Z"),
            ("raw/goes/pending.nc", "2026-10-25T18:00:00Z"),
        ]
        .into_iter()
        .map(|(p, m)| (p.to_string(), t(m)))
        .collect();
        let db_rows: Vec<(String, DateTime<Utc>)> = [
            // written mid-listing, missed by it: the production case
            (
                "grids/gfswave/20261025_12z/htsgw_surface_f006.zarr",
                "2026-10-25T21:37:33Z",
            ),
            // written shortly before the listing began (inside the grace): still protected
            ("grids/hrrr/recent.zarr", "2026-10-25T21:30:00Z"),
            // long-standing row whose objects really are gone
            ("grids/hrrr/gone.zarr", "2026-10-25T19:00:00Z"),
            // long-standing row whose objects are listed
            ("grids/gfs/kept.zarr", "2026-10-25T19:00:00Z"),
        ]
        .into_iter()
        .map(|(p, i)| (p.to_string(), t(i)))
        .collect();

        let (mut orphan_db, mut orphan_minio) =
            find_orphans(&minio, &db_rows, listing_started, now, grace);
        orphan_db.sort();
        orphan_minio.sort();

        assert_eq!(orphan_db, ["grids/hrrr/gone.zarr"]);
        // Old and unreferenced: orphan. Recently modified, raw/, or referenced: not.
        assert_eq!(orphan_minio, ["grids/old/orphan.zarr"]);
    }

    // ------------------------------------------------------------------
    // Sync deletion ceiling (`plan_sync_deletions`)
    // ------------------------------------------------------------------

    fn orphans(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}/run/{i}.zarr")).collect()
    }

    #[test]
    fn sync_deletes_a_few_orphans_on_both_sides() {
        let plan = plan_sync_deletions(
            orphans("grids/hrrr", 3),
            orphans("grids/gfs", 5),
            10_000,
            10_005,
            &SyncConfig::default(),
        );
        assert_eq!(plan.delete_db.len(), 3);
        assert_eq!(plan.delete_minio.len(), 5);
        assert!(plan.refusals.is_empty());
        assert_eq!(plan.protected_skipped, 0);
    }

    /// A `TRUNCATE datasets`, a restore from an old dump or a fresh database: every object
    /// older than the grace looks like an orphan.
    #[test]
    fn sync_does_not_empty_the_bucket_for_an_empty_or_stale_table() {
        let config = SyncConfig::default();

        let plan = plan_sync_deletions(vec![], orphans("grids/hrrr", 5), 0, 5, &config);
        assert!(
            plan.delete_minio.is_empty(),
            "an empty table is not authoritative"
        );
        assert!(
            plan.refusals[0].contains("datasets table is empty"),
            "{:?}",
            plan.refusals
        );

        // A new database that has ingested a little since: 9 000 of 9 050 paths unreferenced.
        let plan = plan_sync_deletions(vec![], orphans("grids/hrrr", 9_000), 50, 9_050, &config);
        assert!(plan.delete_minio.is_empty());
        assert!(
            plan.refusals[0].contains("9000 of 9050"),
            "{:?}",
            plan.refusals
        );
    }

    /// A wrong bucket or endpoint, or a fresh volume: every row older than the grace looks
    /// like an orphan.
    #[test]
    fn sync_does_not_empty_the_table_for_an_empty_or_partial_listing() {
        let config = SyncConfig::default();

        let plan = plan_sync_deletions(orphans("grids/hrrr", 5), vec![], 5, 0, &config);
        assert!(
            plan.delete_db.is_empty(),
            "an empty listing is not authoritative"
        );
        assert!(
            plan.refusals[0].contains("storage listing is empty"),
            "{:?}",
            plan.refusals
        );

        let plan =
            plan_sync_deletions(orphans("grids/hrrr", 4_000), vec![], 10_000, 6_000, &config);
        assert!(plan.delete_db.is_empty());
        assert!(
            plan.refusals[0].contains("4000 of 10000"),
            "{:?}",
            plan.refusals
        );
    }

    #[test]
    fn the_sync_ceiling_is_per_side_configurable_and_spares_small_passes() {
        let config = SyncConfig::default();
        // One side over the ceiling does not stop the other.
        let plan = plan_sync_deletions(
            orphans("grids/hrrr", 4),
            orphans("grids/gfs", 500),
            1_000,
            1_000,
            &config,
        );
        assert_eq!(plan.delete_db.len(), 4);
        assert!(plan.delete_minio.is_empty());
        assert_eq!(plan.refusals.len(), 1);

        // Exactly at the fraction is allowed, one more is not (20% of 1000).
        let at = plan_sync_deletions(orphans("grids/hrrr", 200), vec![], 1_000, 1_000, &config);
        assert_eq!(at.delete_db.len(), 200);
        let over = plan_sync_deletions(orphans("grids/hrrr", 201), vec![], 1_000, 1_000, &config);
        assert!(over.delete_db.is_empty());

        // A handful is always reconciled, whatever share of a small catalog it is.
        let small = plan_sync_deletions(orphans("grids/hrrr", 20), vec![], 30, 30, &config);
        assert_eq!(small.delete_db.len(), 20);
        let not_small = plan_sync_deletions(orphans("grids/hrrr", 21), vec![], 30, 30, &config);
        assert!(not_small.delete_db.is_empty());

        // The operator can raise the ceiling.
        let lenient = SyncConfig {
            max_delete_fraction: 1.0,
            ..SyncConfig::default()
        };
        let plan = plan_sync_deletions(orphans("grids/hrrr", 900), vec![], 1_000, 1_000, &lenient);
        assert_eq!(plan.delete_db.len(), 900);
        // ... but never past an empty side.
        let plan = plan_sync_deletions(vec![], orphans("grids/hrrr", 900), 0, 900, &lenient);
        assert!(plan.delete_minio.is_empty());
    }

    #[test]
    fn sync_never_deletes_what_belongs_to_a_static_or_held_model() {
        let mut model_configs = HashMap::new();
        model_configs.insert(
            "viirs".to_string(),
            ModelRetentionConfig {
                model_type: ModelType::Static,
                ..ModelRetentionConfig::default()
            },
        );
        model_configs.insert("hrrr".to_string(), ModelRetentionConfig::default());
        let cleanup = CleanupConfig {
            model_configs,
            held_models: HashMap::from([("mrms-qpe".to_string(), "typo".to_string())]),
            ..CleanupConfig::default()
        };
        let config = SyncConfig::default().protecting(&cleanup);
        assert!(config.protected_models.contains("viirs"));
        assert!(config.protected_models.contains("mrms-qpe"));
        assert!(!config.protected_models.contains("hrrr"));

        let plan = plan_sync_deletions(
            vec![
                "grids/viirs/nightlights.zarr".to_string(),
                "grids/hrrr/20261226_00z/tmp_2m_f001.zarr".to_string(),
            ],
            vec![
                "grids/viirs/nightlights.zarr".to_string(),
                "grids/mrms-qpe/20261226_0000z/qpe_f000.zarr".to_string(),
                "shredded/viirs/old.grib2".to_string(),
                // a model that merely starts with a protected name is not protected
                "grids/viirs-test/x.zarr".to_string(),
            ],
            1_000,
            1_000,
            &config,
        );
        assert_eq!(plan.delete_db, ["grids/hrrr/20261226_00z/tmp_2m_f001.zarr"]);
        assert_eq!(plan.delete_minio, ["grids/viirs-test/x.zarr"]);
        assert_eq!(plan.protected_skipped, 4);
        assert!(plan.refusals.is_empty());
    }

    #[test]
    fn sync_deletes_nothing_when_no_retention_policy_is_known() {
        let cleanup = CleanupConfig {
            hold_all_reason: Some("config directory missing".to_string()),
            ..CleanupConfig::default()
        };
        let config = SyncConfig::default().protecting(&cleanup);
        let plan = plan_sync_deletions(
            orphans("grids/hrrr", 2),
            orphans("grids/gfs", 2),
            1_000,
            1_000,
            &config,
        );
        assert!(plan.delete_db.is_empty() && plan.delete_minio.is_empty());
        assert!(plan.refusals[0].contains("config directory missing"));
        // Nothing to delete, nothing to complain about.
        assert!(plan_sync_deletions(vec![], vec![], 1_000, 1_000, &config)
            .refusals
            .is_empty());
    }

    #[test]
    fn model_of_storage_path_is_the_directory_under_the_data_prefix() {
        assert_eq!(
            model_of_storage_path("grids/hrrr/20261226_00z/a.zarr"),
            Some("hrrr")
        );
        assert_eq!(model_of_storage_path("shredded/gfs/x"), Some("gfs"));
        assert_eq!(model_of_storage_path("raw/goes18/f.nc"), Some("goes18"));
        assert_eq!(model_of_storage_path("tiles/hrrr/1/2/3.png"), None);
        assert_eq!(model_of_storage_path("grids"), None);
        assert_eq!(model_of_storage_path("grids//x"), None);
    }

    #[test]
    fn max_delete_fraction_parsing_rejects_values_that_would_disable_the_ceiling_by_accident() {
        assert_eq!(
            parse_max_delete_fraction(None),
            DEFAULT_SYNC_MAX_DELETE_FRACTION
        );
        assert_eq!(parse_max_delete_fraction(Some(" 0.5 ")), 0.5);
        assert_eq!(parse_max_delete_fraction(Some("1")), 1.0);
        for bad in ["0", "-0.1", "1.5", "20", "20%", "NaN", "inf", ""] {
            assert_eq!(
                parse_max_delete_fraction(Some(bad)),
                DEFAULT_SYNC_MAX_DELETE_FRACTION,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn on_off_settings_accept_the_usual_spellings_and_keep_the_default_otherwise() {
        for on in ["true", "TRUE ", "1", "yes", "On", " enabled"] {
            assert!(parse_enabled("X", Some(on), false), "{on:?}");
        }
        for off in ["false", "False", "0", "no", "OFF", "disabled "] {
            assert!(!parse_enabled("X", Some(off), true), "{off:?}");
        }
        for unknown in ["", "flase", "2", "y es"] {
            assert!(parse_enabled("X", Some(unknown), true), "{unknown:?}");
            assert!(!parse_enabled("X", Some(unknown), false), "{unknown:?}");
        }
        assert!(parse_enabled("X", None, true));
        assert!(!parse_enabled("X", None, false));
    }

    #[test]
    fn a_task_period_of_zero_or_garbage_falls_back_to_the_default() {
        assert_eq!(parse_interval_secs("X", None, 3600), 3600);
        assert_eq!(parse_interval_secs("X", Some(" 600 "), 3600), 600);
        for bad in ["0", "-1", "1h", "", "3.5"] {
            assert_eq!(parse_interval_secs("X", Some(bad), 3600), 3600, "{bad:?}");
        }
    }

    /// A config built in code with a zero period must not panic the loop either.
    #[tokio::test(start_paused = true)]
    async fn a_zero_period_does_not_panic_the_periodic_task() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let task = tokio::spawn(run_now_then_every(TokioDuration::ZERO, move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, SeqCst);
            }
        }));
        tokio::time::sleep(TokioDuration::from_millis(3500)).await;
        assert!(!task.is_finished(), "the task died");
        assert_eq!(runs.load(SeqCst), 4, "once at start, then once a second");
        task.abort();
    }

    #[test]
    fn test_cleanup_config_default() {
        let config = CleanupConfig::default();
        assert!(config.enabled);
        assert_eq!(config.interval_secs, 3600);
        assert_eq!(config.default_retention_hours, 24);
    }

    #[test]
    fn test_sync_config_default() {
        let config = SyncConfig::default();
        assert!(config.enabled);
        assert_eq!(config.interval_secs, 3600);
        assert_eq!(config.grace_secs, 900);
    }

    #[test]
    fn test_model_type_static() {
        // Test that static model type is properly recognized
        let config = ModelRetentionConfig {
            hours: 24,
            model_type: ModelType::Static,
            keep_latest_runs: 1,
            keep_latest_observations: 1,
            expected_forecast_hours: None,
        };
        assert_eq!(config.model_type, ModelType::Static);
    }

    #[test]
    fn test_static_retention_config_parsing() {
        // Test that retention.static: true is parsed correctly
        let yaml = r#"
model:
  id: test-static
dimensions:
  type: static
retention:
  static: true
"#;
        let config: ModelConfigFile = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.model.id, "test-static");
        assert!(config.retention.as_ref().unwrap().is_static.unwrap());
        assert_eq!(
            config.dimensions.as_ref().unwrap().dimension_type,
            Some("static".to_string())
        );
    }

    #[test]
    fn test_static_from_retention_flag() {
        // Test that retention.static: true overrides dimensions.type
        let yaml = r#"
model:
  id: test-override
dimensions:
  type: forecast
retention:
  static: true
  hours: 48
"#;
        let config: ModelConfigFile = serde_yaml::from_str(yaml).unwrap();
        let retention = config.retention.as_ref();
        let is_static = retention.and_then(|r| r.is_static).unwrap_or(false);

        // retention.static: true should make this a Static model
        let model_type = if is_static {
            ModelType::Static
        } else {
            config
                .dimensions
                .as_ref()
                .and_then(|d| d.dimension_type.as_ref())
                .map(|t| match t.as_str() {
                    "observation" => ModelType::Observation,
                    "static" => ModelType::Static,
                    _ => ModelType::Forecast,
                })
                .unwrap_or(ModelType::Forecast)
        };

        assert_eq!(model_type, ModelType::Static);
    }

    #[test]
    fn test_static_from_dimensions_type() {
        // Test that dimensions.type: static works without retention.static
        let yaml = r#"
model:
  id: test-dims-static
dimensions:
  type: static
retention:
  hours: 24
"#;
        let config: ModelConfigFile = serde_yaml::from_str(yaml).unwrap();
        let retention = config.retention.as_ref();
        let is_static = retention.and_then(|r| r.is_static).unwrap_or(false);

        let model_type = if is_static {
            ModelType::Static
        } else {
            config
                .dimensions
                .as_ref()
                .and_then(|d| d.dimension_type.as_ref())
                .map(|t| match t.as_str() {
                    "observation" => ModelType::Observation,
                    "static" => ModelType::Static,
                    _ => ModelType::Forecast,
                })
                .unwrap_or(ModelType::Forecast)
        };

        assert_eq!(model_type, ModelType::Static);
    }

    #[test]
    fn test_cleanup_config_get_model_config_returns_static() {
        // Test that CleanupConfig properly returns Static model type
        let mut model_configs = HashMap::new();
        model_configs.insert(
            "viirs".to_string(),
            ModelRetentionConfig {
                hours: 24, // Doesn't matter for static
                model_type: ModelType::Static,
                keep_latest_runs: 1,
                keep_latest_observations: 1,
                expected_forecast_hours: None,
            },
        );

        let config = CleanupConfig {
            enabled: true,
            interval_secs: 3600,
            model_configs,
            default_retention_hours: 24,
            delete_concurrency: DEFAULT_DELETE_CONCURRENCY,
            ..CleanupConfig::default()
        };

        let viirs_config = config.get_model_config("viirs");
        assert_eq!(viirs_config.model_type, ModelType::Static);

        // Unknown model should default to Forecast, not Static
        let unknown_config = config.get_model_config("unknown-model");
        assert_eq!(unknown_config.model_type, ModelType::Forecast);
    }

    // ------------------------------------------------------------------
    // Unreadable model configs are held, not guessed
    // ------------------------------------------------------------------

    fn scratch_models_dir(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("retention_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("models")).unwrap();
        for (file, body) in files {
            std::fs::write(dir.join("models").join(file), body).unwrap();
        }
        dir
    }

    fn config_from(dir: &Path) -> CleanupConfig {
        let loaded = CleanupConfig::load_models(dir.to_str().unwrap());
        CleanupConfig {
            model_configs: loaded.configs,
            held_models: loaded.held,
            hold_all_reason: loaded.hold_all_reason,
            ..CleanupConfig::default()
        }
    }

    #[test]
    fn a_model_whose_yaml_does_not_parse_is_held_and_the_others_are_unaffected() {
        let dir = scratch_models_dir(
            "held",
            &[
                // a unit suffix on a number: the whole file fails to deserialize
                (
                    "mrms-qpe.yaml",
                    "model: { id: mrms-qpe }\ndimensions: { type: observation }\nretention: { hours: 72h }\n",
                ),
                // the file is named differently from its model id: both names are held
                (
                    "nightlights.yaml",
                    "model: { id: viirs }\nretention: { static: yes please }\n",
                ),
                // not YAML at all: only the file name is known
                ("gfs.yaml", "model: [unterminated\n"),
                ("hrrr.yaml", "model: { id: hrrr }\nretention: { hours: 24, keep_latest_runs: 4 }\n"),
            ],
        );
        let config = config_from(&dir);

        for held in ["mrms-qpe", "viirs", "nightlights", "gfs"] {
            let reason = config
                .hold_reason(held)
                .unwrap_or_else(|| panic!("{held} not held"));
            assert!(reason.contains(".yaml"), "{reason}");
            let c = config.get_model_config(held);
            assert_eq!(c.model_type, ModelType::Static, "{held}");
            assert!(c.hours >= 24 * 365, "{held}: {} h", c.hours);
        }
        // The cutoff a caller might compute from it does not overflow.
        let _ = Utc::now() - Duration::hours(config.get_model_config("gfs").hours as i64);

        assert_eq!(config.hold_reason("hrrr"), None);
        assert_eq!(config.get_model_config("hrrr").keep_latest_runs, 4);
        // A model with no file at all still gets the documented default policy.
        assert_eq!(config.hold_reason("no-such-model"), None);
        assert_eq!(config.get_model_config("no-such-model").hours, 24);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_any_usable_model_config_every_model_is_held() {
        // The directory is missing (a config volume that did not mount).
        let missing =
            std::env::temp_dir().join(format!("retention_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let config = config_from(&missing);
        assert!(config
            .hold_reason("hrrr")
            .unwrap()
            .contains("cannot be read"));
        assert_eq!(
            config.get_model_config("viirs").model_type,
            ModelType::Static
        );

        // The directory is there but nothing in it parses.
        let dir = scratch_models_dir("all_broken", &[("hrrr.yaml", "retention: { hours: 24 }\n")]);
        let config = config_from(&dir);
        assert!(config.hold_reason("hrrr").unwrap().contains("hrrr.yaml"));
        assert!(config
            .hold_reason("gfs")
            .unwrap()
            .contains("no usable model config"));
        let _ = std::fs::remove_dir_all(&dir);

        // A config built in code (tests, tools) holds nothing.
        assert_eq!(CleanupConfig::default().hold_reason("hrrr"), None);
    }

    #[test]
    fn every_shipped_model_config_parses() {
        let config_path = format!("{}/../../config", env!("CARGO_MANIFEST_DIR"));
        if !Path::new(&config_path).join("models/viirs.yaml").exists() {
            eprintln!("Skipping test: config/models not found at {config_path}");
            return;
        }
        let loaded = CleanupConfig::load_models(&config_path);
        assert!(loaded.held.is_empty(), "held models: {:#?}", loaded.held);
        assert_eq!(loaded.hold_all_reason, None);
    }

    #[test]
    fn test_viirs_like_config_parsing() {
        // Test parsing a config that matches the actual VIIRS config structure
        let yaml = r#"
model:
  id: viirs
  name: "VIIRS Nighttime Lights"
dimensions:
  type: static
  time: false
  elevation: false
schedule:
  type: static
retention:
  static: true
"#;
        let config: ModelConfigFile = serde_yaml::from_str(yaml).unwrap();

        // Verify the config was parsed correctly
        assert_eq!(config.model.id, "viirs");
        assert_eq!(
            config.dimensions.as_ref().unwrap().dimension_type,
            Some("static".to_string())
        );
        assert!(config.retention.as_ref().unwrap().is_static.unwrap());

        // Simulate the logic from load_model_configs
        let retention = config.retention.as_ref();
        let is_static_retention = retention.and_then(|r| r.is_static).unwrap_or(false);

        let model_type = if is_static_retention {
            ModelType::Static
        } else {
            config
                .dimensions
                .as_ref()
                .and_then(|d| d.dimension_type.as_ref())
                .map(|t| match t.as_str() {
                    "observation" => ModelType::Observation,
                    "static" => ModelType::Static,
                    _ => ModelType::Forecast,
                })
                .unwrap_or(ModelType::Forecast)
        };

        assert_eq!(
            model_type,
            ModelType::Static,
            "VIIRS-like config should be recognized as Static"
        );
    }

    #[test]
    fn test_static_model_skipped_in_cleanup_logic() {
        // Test the skip logic that would be used in run_once()
        // This tests the condition without needing a full database mock

        let static_config = ModelRetentionConfig {
            hours: 24,
            model_type: ModelType::Static,
            keep_latest_runs: 1,
            keep_latest_observations: 1,
            expected_forecast_hours: None,
        };

        let forecast_config = ModelRetentionConfig {
            hours: 24,
            model_type: ModelType::Forecast,
            keep_latest_runs: 1,
            keep_latest_observations: 1,
            expected_forecast_hours: None,
        };

        // Static models should be skipped (continue in the loop)
        let should_skip_static = static_config.model_type == ModelType::Static;
        assert!(
            should_skip_static,
            "Static models should be skipped in cleanup"
        );

        // Forecast models should NOT be skipped
        let should_skip_forecast = forecast_config.model_type == ModelType::Static;
        assert!(
            !should_skip_forecast,
            "Forecast models should NOT be skipped in cleanup"
        );
    }

    #[test]
    fn test_load_viirs_config_from_disk() {
        // Integration test: load the actual VIIRS config from disk
        // This ensures the real config file is parsed correctly

        let config_dir = std::env::var("CARGO_MANIFEST_DIR")
            .map(|dir| format!("{}/../..", dir))
            .unwrap_or_else(|_| ".".to_string());
        let config_path = format!("{}/config", config_dir);

        // Skip test if config directory doesn't exist (CI environment)
        if !Path::new(&config_path).join("models/viirs.yaml").exists() {
            eprintln!(
                "Skipping test: viirs.yaml not found at {}/models/viirs.yaml",
                config_path
            );
            return;
        }

        let configs = CleanupConfig::load_model_configs(&config_path);

        // Verify VIIRS was loaded and is Static
        let viirs_config = configs.get("viirs");
        assert!(
            viirs_config.is_some(),
            "VIIRS config should be loaded from disk"
        );

        let viirs = viirs_config.unwrap();
        assert_eq!(
            viirs.model_type,
            ModelType::Static,
            "VIIRS should be recognized as Static model type"
        );
    }

    #[test]
    fn test_load_model_configs_sets_static_for_retention_flag() {
        // Test that load_model_configs correctly sets Static when retention.static: true
        use std::io::Write;

        // Create a temp directory with a test config
        let temp_dir = std::env::temp_dir().join("cleanup_test_configs");
        let models_dir = temp_dir.join("models");
        std::fs::create_dir_all(&models_dir).unwrap();

        let test_yaml = r#"
model:
  id: test-static-model
dimensions:
  type: forecast
retention:
  static: true
  hours: 48
"#;
        let config_path = models_dir.join("test-static.yaml");
        let mut file = std::fs::File::create(&config_path).unwrap();
        file.write_all(test_yaml.as_bytes()).unwrap();

        // Load configs from temp directory
        let configs = CleanupConfig::load_model_configs(temp_dir.to_str().unwrap());

        // Verify the static model was loaded correctly
        let test_config = configs.get("test-static-model");
        assert!(test_config.is_some(), "Test config should be loaded");

        let config = test_config.unwrap();
        assert_eq!(
            config.model_type,
            ModelType::Static,
            "retention.static: true should result in ModelType::Static"
        );

        // Cleanup
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    // ------------------------------------------------------------------
    // Disabled models: only an explicit opt-in purges the leftovers
    // ------------------------------------------------------------------

    fn protected(model_type: ModelType) -> ModelRetentionConfig {
        ModelRetentionConfig {
            hours: 48,
            model_type,
            keep_latest_runs: 2,
            keep_latest_observations: 18,
            expected_forecast_hours: Some(65),
        }
    }

    #[test]
    fn enabled_model_keeps_its_retention_settings_even_with_the_flag() {
        let c = purge_if_disabled(true, true, protected(ModelType::Forecast));
        assert_eq!(
            (c.hours, c.keep_latest_runs, c.keep_latest_observations),
            (48, 2, 18)
        );
        assert_eq!(c.expected_forecast_hours, Some(65));
    }

    #[test]
    fn disabled_model_without_the_flag_keeps_its_retention_settings() {
        for t in [
            ModelType::Forecast,
            ModelType::Observation,
            ModelType::Static,
        ] {
            let c = purge_if_disabled(false, false, protected(t));
            assert_eq!(
                (c.hours, c.keep_latest_runs, c.keep_latest_observations),
                (48, 2, 18),
                "{t:?}: disabled alone must not purge"
            );
        }
    }

    #[test]
    fn disabled_model_with_the_flag_expires_everything() {
        for t in [ModelType::Forecast, ModelType::Observation] {
            let c = purge_if_disabled(false, true, protected(t));
            assert_eq!(c.hours, 0, "{t:?}: cutoff must be now");
            assert_eq!(c.keep_latest_runs, 0, "{t:?}: no run may be protected");
            assert_eq!(
                c.keep_latest_observations, 0,
                "{t:?}: no observation may be protected"
            );
            assert_eq!(c.model_type, t, "{t:?}: model type is unchanged");
        }
    }

    #[test]
    fn load_model_configs_purges_only_models_that_opt_in() {
        use std::io::Write;
        let temp_dir =
            std::env::temp_dir().join(format!("cleanup_disabled_{}", std::process::id()));
        let models_dir = temp_dir.join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let write = |name: &str, yaml: &str| {
            std::fs::File::create(models_dir.join(name))
                .unwrap()
                .write_all(yaml.as_bytes())
                .unwrap();
        };
        // Disabled and opted in: purged.
        write(
            "off-purge.yaml",
            "model: {id: off-purge, enabled: false}\ndimensions: {type: forecast}\nretention: {hours: 48, keep_latest_runs: 2, purge_when_disabled: true}\n",
        );
        // Disabled without the flag (like nldas): keeps its retention.
        write(
            "off-keep.yaml",
            "model: {id: off-keep, enabled: false}\ndimensions: {type: observation}\nretention: {hours: 720}\n",
        );
        // Disabled, no retention section at all: defaults, not a purge.
        write(
            "off-bare.yaml",
            "model: {id: off-bare, enabled: false}\ndimensions: {type: observation}\n",
        );
        // Enabled with the flag: the flag only matters once disabled.
        write(
            "on-purge.yaml",
            "model: {id: on-purge, enabled: true}\ndimensions: {type: forecast}\nretention: {hours: 48, keep_latest_runs: 2, purge_when_disabled: true}\n",
        );
        write(
            "no-flag.yaml",
            "model: {id: no-flag}\ndimensions: {type: observation}\nretention: {hours: 3, keep_latest_observations: 36}\n",
        );
        write(
            "off-static.yaml",
            "model: {id: off-static, enabled: false}\ndimensions: {type: static}\nretention: {static: true}\n",
        );

        let configs = CleanupConfig::load_model_configs(temp_dir.to_str().unwrap());
        std::fs::remove_dir_all(&temp_dir).ok();

        let purge = &configs["off-purge"];
        assert_eq!(
            (
                purge.hours,
                purge.keep_latest_runs,
                purge.keep_latest_observations
            ),
            (0, 0, 0)
        );
        let keep = &configs["off-keep"];
        assert_eq!((keep.hours, keep.keep_latest_observations), (720, 1));
        assert_eq!(configs["off-bare"].hours, 24, "default retention applies");
        let on = &configs["on-purge"];
        assert_eq!((on.hours, on.keep_latest_runs), (48, 2));
        let no_flag = &configs["no-flag"];
        assert_eq!((no_flag.hours, no_flag.keep_latest_observations), (3, 36));
        assert_eq!(configs["off-static"].model_type, ModelType::Static);
    }

    /// Every `model.enabled: false` model in the shipped config, split by
    /// whether its data is meant to be purged. Pins the owner's decision: only
    /// the four data-diet models purge; NLDAS (off until GES DISC accepts the
    /// request again) keeps its 720 h and VIIRS (ingested by hand) stays static.
    #[test]
    fn real_configs_purge_only_the_data_diet_models() {
        let config_path = format!("{}/../../config", env!("CARGO_MANIFEST_DIR"));
        if !Path::new(&config_path).join("models/aigfs.yaml").exists() {
            eprintln!("Skipping test: config/models not found at {config_path}");
            return;
        }
        let configs = CleanupConfig::load_model_configs(&config_path);
        for id in ["aigfs", "aigefs", "goes18-fulldisk", "goes19-fulldisk"] {
            let c = configs
                .get(id)
                .unwrap_or_else(|| panic!("{id} must still have a retention config"));
            assert_eq!(
                (c.hours, c.keep_latest_runs, c.keep_latest_observations),
                (0, 0, 0),
                "{id} is disabled for the data diet: its leftovers must be purged, not protected"
            );
        }
        for id in ["nldas-forcing", "nldas-noah"] {
            let c = configs
                .get(id)
                .unwrap_or_else(|| panic!("{id} must still have a retention config"));
            assert_eq!(
                c.hours, 720,
                "{id} is disabled only until its upstream request is fixed: its data must not be purged"
            );
            assert_eq!(c.keep_latest_observations, 1, "{id}: safeguard untouched");
        }
        for id in ["goes18", "goes19"] {
            let c = &configs[id];
            assert_eq!(
                (c.hours, c.keep_latest_observations),
                (3, 36),
                "{id} is still ingested"
            );
        }
        assert_eq!(
            configs["viirs"].model_type,
            ModelType::Static,
            "VIIRS must stay static"
        );
    }

    // ------------------------------------------------------------------
    // Bulk, concurrent storage deletion (`purge_expired_paths`)
    // ------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Mutex;

    fn paths(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("grids/hrrr/20261029_12z/p{:03}.zarr", i))
            .collect()
    }

    /// WX-137: a path re-ingested after the expired-path snapshot keeps its files and its
    /// (revived) row; only paths that are still expired are deleted.
    #[tokio::test]
    async fn a_path_re_ingested_during_the_purge_keeps_its_files_and_its_row() {
        // p001 was re-ingested (row `available` again) while the purge worked on p000
        let revived = "grids/hrrr/20261029_12z/p001.zarr";
        let deleted_from_storage: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let row_batches: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        let outcome = purge_expired_paths(
            paths(3),
            1,
            10,
            |path: String| {
                let deleted = &deleted_from_storage;
                async move {
                    delete_if_still_expired(
                        path,
                        |p| async move { Ok::<bool, String>(p != revived) },
                        |p| async move {
                            deleted.lock().unwrap().push(p);
                            Ok(7)
                        },
                    )
                    .await
                }
            },
            |batch: Vec<String>| {
                let row_batches = &row_batches;
                async move {
                    // like Catalog::delete_expired_by_paths: only rows still `expired` go
                    let rows = batch.iter().filter(|p| *p != revived).count() as u64;
                    row_batches.lock().unwrap().push(batch);
                    Ok(rows)
                }
            },
        )
        .await
        .unwrap();
        let deleted = deleted_from_storage.into_inner().unwrap();
        assert_eq!(deleted.len(), 2);
        assert!(!deleted.iter().any(|p| p == revived), "{deleted:?}");
        assert_eq!(outcome.objects_deleted, 14);
        assert_eq!(outcome.records_deleted, 2, "the revived row is not deleted");
        assert_eq!(outcome.delete_errors, 0);
    }

    #[tokio::test]
    async fn a_path_whose_state_cannot_be_read_is_not_deleted() {
        let deleted = AtomicUsize::new(0);
        let result = delete_if_still_expired(
            "grids/hrrr/20261029_12z/p000.zarr".to_string(),
            |_| async { Err::<bool, String>("connection refused".to_string()) },
            |_| async {
                deleted.fetch_add(1, SeqCst);
                Ok(1)
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(deleted.load(SeqCst), 0);
    }

    /// `purge_expired_paths` with a storage that fails every path containing "bad", and a row
    /// store that records each batch it is asked to delete. Returns the outcome and the batches.
    async fn purge_with_failures(
        all: Vec<String>,
        concurrency: usize,
        batch_size: usize,
    ) -> (PurgeOutcome, Vec<Vec<String>>) {
        let batches: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        let outcome = purge_expired_paths(
            all,
            concurrency,
            batch_size,
            |path: String| async move {
                if path.contains("bad") {
                    Err(format!("storage unavailable for {}", path))
                } else {
                    Ok(10u64)
                }
            },
            |batch: Vec<String>| {
                let batches = &batches;
                async move {
                    let n = batch.len() as u64;
                    batches.lock().unwrap().push(batch);
                    Ok(n)
                }
            },
        )
        .await
        .expect("purge should succeed");
        (outcome, batches.into_inner().unwrap())
    }

    #[tokio::test]
    async fn rows_are_deleted_only_for_paths_whose_storage_delete_succeeded() {
        let mut all = paths(40);
        let bad: Vec<String> = (0..7).map(|i| format!("grids/gfs/bad{}.zarr", i)).collect();
        all.extend(bad.clone());

        let (outcome, batches) = purge_with_failures(all, 8, 16).await;

        assert_eq!(outcome.paths_deleted, 40);
        assert_eq!(outcome.objects_deleted, 400);
        assert_eq!(outcome.delete_errors, 7);
        assert_eq!(outcome.records_deleted, 40);

        let mut deleted_rows: Vec<String> = batches.into_iter().flatten().collect();
        deleted_rows.sort();
        assert_eq!(deleted_rows, paths(40), "exactly the successful paths");
        assert!(
            deleted_rows.iter().all(|p| !bad.contains(p)),
            "a failed path's row must be kept so the next cycle retries it"
        );
    }

    #[tokio::test]
    async fn the_database_is_not_touched_when_every_storage_delete_fails() {
        let all: Vec<String> = (0..5).map(|i| format!("grids/bad{}.zarr", i)).collect();

        let (outcome, batches) = purge_with_failures(all, 4, 2).await;

        assert_eq!(outcome.delete_errors, 5);
        assert_eq!(outcome.paths_deleted, 0);
        assert_eq!(outcome.records_deleted, 0);
        assert!(batches.is_empty(), "no row deletes: {:?}", batches);
    }

    #[tokio::test]
    async fn nothing_to_purge_is_a_no_op() {
        let (outcome, batches) = purge_with_failures(Vec::new(), 4, 2).await;
        assert_eq!(outcome, PurgeOutcome::default());
        assert!(batches.is_empty());
    }

    /// Rows go out in batches as the work progresses, not in one go at the end: that is what
    /// preserves progress when the ingester restarts mid-cycle.
    #[tokio::test]
    async fn rows_are_deleted_incrementally_in_batches() {
        let events: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let outcome = purge_expired_paths(
            paths(25),
            1, // sequential, so the interleaving is deterministic
            10,
            |path: String| {
                let events = &events;
                async move {
                    events.lock().unwrap().push(format!("del {}", path));
                    Ok::<u64, String>(1)
                }
            },
            |batch: Vec<String>| {
                let events = &events;
                async move {
                    events.lock().unwrap().push(format!("rows {}", batch.len()));
                    Ok(batch.len() as u64)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.records_deleted, 25);

        let events = events.into_inner().unwrap();
        let summary: Vec<&str> = events
            .iter()
            .map(|e| {
                if e.starts_with("del") {
                    "del"
                } else {
                    e.as_str()
                }
            })
            .collect();
        let mut expected = Vec::new();
        expected.extend(vec!["del"; 10]);
        expected.push("rows 10");
        expected.extend(vec!["del"; 10]);
        expected.push("rows 10");
        expected.extend(vec!["del"; 5]);
        expected.push("rows 5");
        assert_eq!(summary, expected);
    }

    /// Deletes really overlap (virtual time: 20 paths x 100 ms at 4 at a time = 500 ms, versus
    /// 2 s sequentially) and never exceed the configured bound.
    #[tokio::test(start_paused = true)]
    async fn storage_deletes_run_concurrently_up_to_the_configured_bound() {
        let in_flight = AtomicUsize::new(0);
        let max_in_flight = AtomicUsize::new(0);
        let started = Instant::now();

        let outcome = purge_expired_paths(
            paths(20),
            4,
            500,
            |_path: String| {
                let (in_flight, max_in_flight) = (&in_flight, &max_in_flight);
                async move {
                    let now = in_flight.fetch_add(1, SeqCst) + 1;
                    max_in_flight.fetch_max(now, SeqCst);
                    tokio::time::sleep(TokioDuration::from_millis(100)).await;
                    in_flight.fetch_sub(1, SeqCst);
                    Ok::<u64, String>(1)
                }
            },
            |batch: Vec<String>| async move { Ok(batch.len() as u64) },
        )
        .await
        .unwrap();

        assert_eq!(outcome.paths_deleted, 20);
        assert_eq!(max_in_flight.load(SeqCst), 4);
        assert_eq!(started.elapsed(), TokioDuration::from_millis(500));
    }

    #[tokio::test]
    async fn zero_concurrency_is_treated_as_one_instead_of_hanging() {
        let result = tokio::time::timeout(
            TokioDuration::from_secs(5),
            purge_with_failures(paths(3), 0, 0),
        )
        .await
        .expect("must not hang");
        assert_eq!(result.0.paths_deleted, 3);
    }

    /// A database failure aborts the run, but batches already committed stay committed.
    #[tokio::test]
    async fn a_database_failure_aborts_the_purge_and_keeps_earlier_batches() {
        let committed: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let calls = AtomicUsize::new(0);

        let result = purge_expired_paths(
            paths(30),
            1,
            10,
            |_path: String| async move { Ok::<u64, String>(1) },
            |batch: Vec<String>| {
                let (committed, calls) = (&committed, &calls);
                async move {
                    if calls.fetch_add(1, SeqCst) == 1 {
                        anyhow::bail!("connection reset");
                    }
                    committed.lock().unwrap().push(batch.len());
                    Ok(batch.len() as u64)
                }
            },
        )
        .await;

        let err = result.expect_err("a failed row delete must surface");
        assert!(err.to_string().contains("connection reset"), "{err}");
        assert_eq!(
            *committed.lock().unwrap(),
            vec![10],
            "first batch committed"
        );
    }

    #[test]
    fn delete_concurrency_comes_from_the_environment_with_a_safe_default() {
        assert_eq!(parse_delete_concurrency(None), 16);
        assert_eq!(parse_delete_concurrency(Some("32")), 32);
        assert_eq!(parse_delete_concurrency(Some(" 4 ")), 4);
        // zero would stall the delete stream; junk falls back to the default
        assert_eq!(parse_delete_concurrency(Some("0")), 16);
        assert_eq!(parse_delete_concurrency(Some("many")), 16);
        assert_eq!(parse_delete_concurrency(Some("-3")), 16);
        assert_eq!(CleanupConfig::default().delete_concurrency, 16);
    }
}
