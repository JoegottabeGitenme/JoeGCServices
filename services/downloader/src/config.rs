//! Configuration loading for model download schedules.
//!
//! Loads model configurations from YAML files in config/models/
//!
//! Note: `#[allow(dead_code)]` is used on structs because they are deserialized
//! from YAML via serde. The compiler can't see field access through deserialization,
//! so it incorrectly reports them as unused. All fields must remain for YAML parsing.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::{debug, info, warn};

/// Root configuration loaded from a model YAML file.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    pub model: ModelInfo,
    pub source: SourceConfig,
    pub grid: GridConfig,
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub retention: RetentionConfig,
    #[serde(default)]
    pub parameters: Vec<ParameterConfig>,
    #[serde(default)]
    pub composites: Vec<CompositeConfig>,
}

/// Basic model identification.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// Data source configuration.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct SourceConfig {
    #[serde(rename = "type")]
    pub source_type: String,
    /// S3 bucket name (for aws_s3 types)
    #[serde(default)]
    pub bucket: String,
    /// Base URL for HTTP sources (e.g., `https://tgftp.nws.noaa.gov`)
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub prefix_template: String,
    #[serde(default)]
    pub file_pattern: String,
    #[serde(default)]
    pub path_pattern: String,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default)]
    pub compression: Option<String>,
    /// GOES-specific: product name (e.g., "ABI-L2-CMIPC")
    #[serde(default)]
    pub product: Option<String>,
    /// GOES-specific: band numbers to download
    #[serde(default)]
    pub bands: Option<Vec<u32>>,
    /// File types to expand in the pattern (e.g., ["pres", "sfc"] for AIGFS).
    /// When set, {file_type} in file_pattern is replaced with each value,
    /// generating multiple files per forecast hour.
    #[serde(default)]
    pub file_types: Option<Vec<String>>,
    /// Data format hint (e.g., "ndfd_grib2" for NDFD files with WMO headers)
    #[serde(default)]
    pub format: Option<String>,
    /// Skip Content-Length validation after download.
    /// Useful for sources like NDFD where files are updated in-place during download.
    #[serde(default)]
    pub skip_size_validation: bool,
    /// Always re-download files even if URL was previously downloaded.
    /// Useful for sources like NDFD where files have static URLs but content changes.
    /// When enabled, old download records are expired based on retention.hours.
    #[serde(default)]
    pub always_redownload: bool,
    /// Enable selective download via .idx index files.
    /// When enabled, downloads only the GRIB messages for configured parameters
    /// instead of the entire file. Falls back to full download if index unavailable.
    #[serde(default)]
    pub use_index_file: bool,
    /// Index file suffix (default: ".idx")
    #[serde(default = "default_index_suffix")]
    pub index_suffix: String,
    /// Station metadata URL (for NDBC activestations.xml).
    #[serde(default)]
    pub stations_url: Option<String>,
    /// Per-station data base URL (for DART realtime2 data files).
    /// Individual station files are at `{data_base_url}/{STATION_ID}.dart`
    #[serde(default)]
    pub data_base_url: Option<String>,
    /// First year to backfill (for storm_events_csv sources).
    #[serde(default)]
    pub backfill_start_year: Option<i32>,
    /// NWS alerts (`nws_alerts`): `User-Agent` sent to api.weather.gov (NWS requires a
    /// descriptive one with contact details).
    #[serde(default)]
    pub user_agent: Option<String>,
    /// NWS alerts: zone geometry fetches in flight at once (default 4).
    #[serde(default)]
    pub zone_fetch_concurrency: Option<usize>,
    /// NWS alerts: pause after each zone request, per lane (default 100 ms).
    #[serde(default)]
    pub zone_request_delay_ms: Option<u64>,
    /// GLM-specific (`aws_s3_glm`): the platform id in the file names, e.g. `G19`.
    #[serde(default)]
    pub satellite: Option<String>,
    /// GLM-specific: how far back each poll looks. This is deliberately NOT
    /// `retention.hours` (24 h of lightning is ~8,600 files, ~2.8 GB, for both
    /// satellites -- far too much to re-fetch on every restart): it only needs
    /// to cover downtime worth recovering and the poll cadence.
    #[serde(default)]
    pub backfill_minutes: Option<u32>,
}

fn default_index_suffix() -> String {
    ".idx".to_string()
}

fn default_region() -> String {
    "us-east-1".to_string()
}

/// Grid specification.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GridConfig {
    pub projection: String,
    pub resolution: String,
    pub bbox: BBox,
    #[serde(default)]
    pub lon_convention: Option<String>,
    #[serde(default)]
    pub projection_params: Option<ProjectionParams>,
    #[serde(default)]
    pub dimensions: Option<Dimensions>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct BBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ProjectionParams {
    pub lat1: Option<f64>,
    pub lon1: Option<f64>,
    pub lov: Option<f64>,
    pub latin1: Option<f64>,
    pub latin2: Option<f64>,
    pub dx: Option<f64>,
    pub dy: Option<f64>,
    pub nx: Option<u32>,
    pub ny: Option<u32>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Dimensions {
    pub x: u32,
    pub y: u32,
}

/// Schedule configuration for downloads.
///
/// Unknown keys are an error (WX-126): `poll_interval_sec: 300`, `cycle_lookbak: 3` or
/// `delay_hour: 4` used to load without complaint as 3600 s / 0 / 0.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    /// Schedule type: "forecast" (default) or "observation"
    #[serde(rename = "type", default = "default_schedule_type")]
    pub schedule_type: String,
    /// Cycles for forecast models (e.g., [0, 6, 12, 18])
    #[serde(default)]
    pub cycles: Vec<u32>,
    /// Forecast hours configuration
    #[serde(default)]
    pub forecast_hours: Option<ForecastHoursConfig>,
    /// Polling interval in seconds
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// How many *previous* cycles (beyond the newest) every poll revisits.
    ///
    /// A cycle's files do not all appear at once: HRRR's 48 h synoptic runs publish f00 about
    /// 50 minutes after the cycle but f48 after about 2 h 05 m. A runner that looked at each
    /// cycle exactly once therefore kept whatever existed at that single moment and never came
    /// back for the rest. With a lookback each poll re-examines the last `cycle_lookback + 1`
    /// cycles; files already downloaded cost no network request, so only genuinely missing
    /// hours are probed. `0` (the default) keeps the old one-cycle behaviour.
    #[serde(default)]
    pub cycle_lookback: u32,
    /// Cycles that publish a longer forecast than `forecast_hours` (e.g. HRRR 00/06/12/18Z run
    /// to 48 h while the other hourly cycles stop at 18 h). Requires `extended_forecast_hours`.
    #[serde(default)]
    pub extended_cycles: Vec<u32>,
    /// Forecast hours for the cycles in `extended_cycles`; every other cycle uses
    /// `forecast_hours`.
    #[serde(default)]
    pub extended_forecast_hours: Option<ForecastHoursConfig>,
    /// A run counts as complete (becomes the default, is protected by retention) once
    /// every scheduled forecast hour up to this one has data (WX-133). Read by
    /// `storage::run_completeness`; the downloader itself does not use it. Absent: all
    /// scheduled hours are required.
    #[serde(default)]
    pub complete_through_hour: Option<u32>,
    /// Hours after cycle time that data becomes available
    #[serde(default)]
    pub delay_hours: u32,
    /// For observation data: how far back to look (minutes)
    #[serde(default)]
    pub lookback_minutes: u32,
    /// Maximum concurrent downloads for this model.
    /// Each model always gets at least 1 guaranteed slot.
    /// Additional slots (up to this limit) come from a shared pool.
    #[serde(default = "default_model_max_concurrent")]
    pub max_concurrent: usize,
}

fn default_model_max_concurrent() -> usize {
    2
}

fn default_schedule_type() -> String {
    "forecast".to_string()
}

fn default_poll_interval() -> u64 {
    3600
}

/// Forecast hours configuration.
///
/// Two YAML forms are supported:
///
/// Single range (legacy):
/// ```yaml
/// forecast_hours:
///   start: 0
///   end: 120
///   step: 1
/// ```
///
/// Multiple ranges — for models whose native output cadence changes with
/// lead time (e.g. GFS is hourly to 120h then 3-hourly to 384h; NBM is
/// hourly to 36h, 3-hourly to 192h, 6-hourly to 264h):
/// ```yaml
/// forecast_hours:
///   ranges:
///     - { start: 0, end: 120, step: 1 }
///     - { start: 123, end: 384, step: 3 }
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ForecastHoursConfig {
    /// Multiple ranges with independent steps
    Ranges { ranges: Vec<ForecastRange> },
    /// Single contiguous range (legacy form)
    Single(ForecastRange),
}

/// A single contiguous forecast-hour range.
#[derive(Debug, Clone, Deserialize)]
pub struct ForecastRange {
    pub start: u32,
    pub end: u32,
    #[serde(default = "default_forecast_step")]
    pub step: u32,
}

fn default_forecast_step() -> u32 {
    1
}

impl ForecastRange {
    fn hours_iter(&self) -> impl Iterator<Item = u32> + '_ {
        (self.start..=self.end).step_by(self.step.max(1) as usize)
    }
}

impl ForecastHoursConfig {
    /// Generate the sorted, deduplicated list of forecast hours.
    pub fn hours(&self) -> Vec<u32> {
        let mut hours: Vec<u32> = match self {
            Self::Single(range) => range.hours_iter().collect(),
            Self::Ranges { ranges } => ranges.iter().flat_map(|r| r.hours_iter()).collect(),
        };
        hours.sort_unstable();
        hours.dedup();
        hours
    }

    /// Maximum forecast hour across all ranges.
    pub fn max_hour(&self) -> u32 {
        match self {
            Self::Single(range) => range.end,
            Self::Ranges { ranges } => ranges.iter().map(|r| r.end).max().unwrap_or(0),
        }
    }

    /// Cap all ranges at the given maximum hour (dev limits).
    /// Ranges that start beyond the cap are dropped entirely.
    pub fn cap(&mut self, max: u32) {
        match self {
            Self::Single(range) => {
                if range.end > max {
                    range.end = max;
                }
            }
            Self::Ranges { ranges } => {
                ranges.retain(|r| r.start <= max);
                for r in ranges.iter_mut() {
                    if r.end > max {
                        r.end = max;
                    }
                }
            }
        }
    }
}

/// Data retention settings.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RetentionConfig {
    #[serde(default = "default_retention_hours")]
    pub hours: u32,
}

/// One default whether `retention:` is omitted or written as `{}` (it used to be 0 for the
/// former and 168 for the latter, WX-126).
impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            hours: default_retention_hours(),
        }
    }
}

/// The retention task's own default for a model without `retention.hours`
/// (`crates/retention`): data older than this is deleted, so looking further back would
/// only download what is removed again.
fn default_retention_hours() -> u32 {
    24
}

/// Parameter configuration (for reference, not used in downloader).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ParameterConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub levels: Vec<LevelConfig>,
    #[serde(default)]
    pub units: Option<String>,
    #[serde(default)]
    pub product: Option<String>,
    /// MRMS only: a second product to use for any hour whose `product` file is still
    /// missing after `MRMS_FALLBACK_GRACE_MINUTES` (e.g. QPE_01H Pass2 falls back to
    /// Pass1, which is more complete but has fewer gauges). Same parameter, same
    /// dataset key: a later `product` file replaces the fallback grid.
    #[serde(default)]
    pub fallback_product: Option<String>,
    /// File identifier for HTTP sources (e.g., "temp" for ds.temp.bin in NDFD)
    #[serde(default)]
    pub file: Option<String>,
    /// The parameter's short name in the `.idx` (wgrib2) inventory when it is not `name`
    /// (`APCP06` is `APCP` there).
    #[serde(default)]
    pub idx_name: Option<String>,
    /// Statistical window of the wanted message (`{type: accumulation, hours: 6}`); read by
    /// the ingester and by `ParamFilter::for_parameter`, which validates it.
    #[serde(default)]
    pub time_range: Option<serde_yaml::Value>,
    /// Probability / percentile / ensemble statistic wanted instead of the quantity itself.
    #[serde(default)]
    pub product_kind: Option<serde_yaml::Value>,
}

/// Level configuration for a parameter.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct LevelConfig {
    /// Level type name (e.g., "height_above_ground", "isobaric", "surface")
    #[serde(rename = "type")]
    pub level_type: Option<String>,
    /// GRIB2 level type code
    pub level_code: Option<u8>,
    /// Single level value (for height_above_ground, etc.)
    pub value: Option<u32>,
    /// Multiple level values. Careful with isobaric levels: `build_param_filters` reads a list
    /// as millibars (x100) while a single `value` and the ingester are pascals, so isobaric
    /// levels are written as one `value:` each, in Pa (hrrr.yaml, gfs.yaml).
    pub values: Option<Vec<u32>>,
    /// Display name (e.g., "2 m above ground")
    pub display: Option<String>,
    /// Display template for multiple values (e.g., "{value} mb")
    pub display_template: Option<String>,
    /// Explicit .idx level string override for selective download matching.
    ///
    /// Needed when the idx string cannot be derived from a single numeric
    /// value — e.g. GRIB2 code 106 depth layers: GFS uses layer strings
    /// ("0-0.1 m below ground") while HRRR uses point strings
    /// ("0.04-0.04 m below ground").
    pub idx_level: Option<String>,
    /// Second fixed surface of a LAYER (`layer_to: { level_code, value }`), read by the
    /// ingester (`ingestion::tables`): the entry then matches only messages over that
    /// layer. The downloader matches the `.idx` level text, so such an entry also carries
    /// an `idx_level` ("surface - 610 m above ground").
    #[serde(default)]
    pub layer_to: Option<serde_yaml::Value>,
}

/// Composite layer configuration.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct CompositeConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub renderer: Option<String>,
}

impl ModelConfig {
    /// Load a model configuration from a YAML file.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let mut config: ModelConfig = serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        // Validate and fix max_concurrent - must be at least 1 to avoid deadlock
        if config.schedule.max_concurrent == 0 {
            warn!(
                model = %config.model.id,
                "max_concurrent cannot be 0, setting to 1"
            );
            config.schedule.max_concurrent = 1;
        }

        config
            .validate_schedule()
            .with_context(|| format!("Invalid schedule in {}", path.display()))?;

        // An idx_name / time_range / product_kind that cannot be read must stop the load, not
        // silently drop the parameter from every selective download
        if config.source.use_index_file {
            config
                .build_idx_filters()
                .with_context(|| format!("Invalid parameter selector in {}", path.display()))?;
        }

        debug!(model = %config.model.id, path = %path.display(), "Loaded model config");
        Ok(config)
    }

    /// Reject schedules whose extended-cycle settings cannot work, rather than silently
    /// downloading the wrong hours.
    fn validate_schedule(&self) -> Result<()> {
        let s = &self.schedule;
        match (s.extended_cycles.is_empty(), s.extended_forecast_hours.is_some()) {
            (true, false) | (false, true) => {}
            (true, true) => anyhow::bail!(
                "extended_forecast_hours is set but extended_cycles is empty, so it would never apply"
            ),
            (false, false) => anyhow::bail!(
                "extended_cycles is set but extended_forecast_hours is missing"
            ),
        }
        if let Some(stray) = s.extended_cycles.iter().find(|c| !s.cycles.contains(c)) {
            anyhow::bail!("extended_cycles contains {stray}, which is not in cycles");
        }
        Ok(())
    }

    /// Get the base forecast hours as a Vec (the hours of every cycle that is not extended).
    ///
    /// Use [`forecast_hours_for_cycle`](Self::forecast_hours_for_cycle) when the cycle is known.
    pub fn forecast_hours(&self) -> Vec<u32> {
        self.schedule
            .forecast_hours
            .as_ref()
            .map(|fh| fh.hours())
            .unwrap_or_default()
    }

    /// Forecast hours published by a particular cycle: the extended list for
    /// `extended_cycles`, the base list for everything else.
    pub fn forecast_hours_for_cycle(&self, cycle: u32) -> Vec<u32> {
        if self.schedule.extended_cycles.contains(&cycle) {
            if let Some(fh) = self.schedule.extended_forecast_hours.as_ref() {
                return fh.hours();
            }
        }
        self.forecast_hours()
    }

    /// Check if this is an observation-type data source (vs forecast).
    pub fn is_observation(&self) -> bool {
        self.schedule.schedule_type == "observation"
    }

    /// Get the lookback period in minutes for observation data.
    /// Uses retention.hours converted to minutes for observation models.
    /// Falls back to schedule.lookback_minutes if retention is not set or zero.
    pub fn lookback_minutes(&self) -> u32 {
        if self.is_observation() {
            // Use retention hours as the lookback period
            let retention_minutes = self.retention.hours * 60;
            if retention_minutes > 0 {
                retention_minutes
            } else {
                // Fallback to schedule.lookback_minutes if retention not configured
                self.schedule.lookback_minutes
            }
        } else {
            // For forecast models, use the configured lookback_minutes (usually 0)
            self.schedule.lookback_minutes
        }
    }

    /// Build parameter filters for selective download from .idx files.
    ///
    /// One filter per configured (parameter, level), built with
    /// [`ParamFilter::for_parameter`](crate::grib_index::ParamFilter::for_parameter) from the
    /// keys the ingester identifies its message by: the `.idx` name is `idx_name` when given
    /// (`APCP01` is `APCP` in the index), and `time_range` / `product_kind` pick the one
    /// line the ingester will keep (a 6 h accumulation rather than the 1 h one, the
    /// probability rather than the amount). A selector that cannot be read is an error.
    pub fn build_idx_filters(&self) -> Result<Vec<crate::grib_index::ParamFilter>> {
        self.level_filters()
            .into_iter()
            .map(|(pi, level)| {
                let param = &self.parameters[pi];
                crate::grib_index::ParamFilter::for_parameter(
                    &param.name,
                    param.idx_name.as_deref(),
                    level,
                    param.time_range.as_ref(),
                    param.product_kind.as_ref(),
                )
            })
            .collect()
    }

    /// `(configured parameter name, .idx level string)` of every selective-download filter.
    /// The NAME here is the config's (`APCP06`), not the `.idx` one: see
    /// [`Self::build_idx_filters`] for what is actually matched.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn build_param_filters(&self) -> Vec<(String, String)> {
        let mut filters: Vec<(String, String)> = self
            .level_filters()
            .into_iter()
            .map(|(pi, level)| (self.parameters[pi].name.clone(), level))
            .collect();
        filters.sort();
        filters.dedup();
        filters
    }

    /// `(index into self.parameters, .idx level string)` for every configured level.
    fn level_filters(&self) -> Vec<(usize, String)> {
        use crate::grib_index::level_to_idx_string;

        let mut filters = Vec::new();

        for (pi, param) in self.parameters.iter().enumerate() {
            let param_name = &param.name;

            for level in &param.levels {
                // Explicit .idx level string override takes precedence —
                // used where the idx string can't be derived from the value
                // (e.g. depth-below-ground layers, code 106)
                if let Some(ref idx_level) = level.idx_level {
                    filters.push((pi, idx_level.clone()));
                    continue;
                }

                // Try to get the level code
                let (level_code, level_type_unknown) = if let Some(code) = level.level_code {
                    (code, false)
                } else {
                    // Map level type name to code if not specified
                    match level.level_type.as_deref() {
                        Some("surface") => (1, false),
                        Some("isobaric") => (100, false),
                        Some("mean_sea_level") => (101, false),
                        Some("height_above_ground") => (103, false),
                        Some("entire_atmosphere") => (200, false),
                        Some("cloud_layer") | Some("low_cloud_layer") => (214, false),
                        Some("middle_cloud_layer") => (224, false),
                        Some("high_cloud_layer") => (234, false),
                        Some(unknown_type) => {
                            warn!(
                                model = %self.model.id,
                                param = %param_name,
                                level_type = %unknown_type,
                                "Unknown level type, parameter may not be included in selective download"
                            );
                            (0, true)
                        }
                        None => (0, true),
                    }
                };

                // If we have multiple values (e.g., isobaric levels)
                if let Some(ref values) = level.values {
                    for &value in values {
                        // For isobaric levels a `values:` list is read as mb, but .idx uses Pa
                        // Convert to what level_to_idx_string expects (Pa). The ingester reads
                        // the same list as Pa, so isobaric levels must not be written as a list.
                        let value_for_idx = if level_code == 100 {
                            // Config stores mb values, multiply by 100 for Pa
                            value * 100
                        } else {
                            value
                        };

                        if let Some(level_str) =
                            level_to_idx_string(level_code, Some(value_for_idx))
                        {
                            filters.push((pi, level_str));
                        } else if level_type_unknown {
                            // Already warned above
                        } else {
                            warn!(
                                model = %self.model.id,
                                param = %param_name,
                                level_code = level_code,
                                value = value,
                                "Could not convert level to .idx string"
                            );
                        }
                    }
                } else if let Some(value) = level.value {
                    // Single value
                    if let Some(level_str) = level_to_idx_string(level_code, Some(value)) {
                        filters.push((pi, level_str));
                    } else if !level_type_unknown {
                        warn!(
                            model = %self.model.id,
                            param = %param_name,
                            level_code = level_code,
                            value = value,
                            "Could not convert level to .idx string"
                        );
                    }
                } else {
                    // No value (surface, entire_atmosphere, etc.)
                    if let Some(level_str) = level_to_idx_string(level_code, None) {
                        filters.push((pi, level_str));
                    } else if let Some(ref display) = level.display {
                        // Use display string directly if we can't derive it
                        filters.push((pi, display.clone()));
                    } else if !level_type_unknown {
                        warn!(
                            model = %self.model.id,
                            param = %param_name,
                            level_code = level_code,
                            "Could not convert level to .idx string and no display fallback"
                        );
                    }
                }
            }
        }

        // Deduplicate filters
        filters.sort();
        filters.dedup();

        debug!(
            model = %self.model.id,
            filter_count = filters.len(),
            "Built parameter filters for selective download"
        );

        filters
    }
}

/// Development environment limits for local testing.
/// These environment variables cap the forecast hours, retention, and cycles
/// to reduce data volume during local development.
#[derive(Debug, Default)]
struct DevLimits {
    /// Maximum forecast hours (caps forecast_hours.end)
    max_forecast_hours: Option<u32>,
    /// Maximum retention hours (caps retention.hours)
    max_retention_hours: Option<u32>,
    /// Maximum number of cycles (truncates cycles list)
    max_cycles: Option<usize>,
}

impl DevLimits {
    /// Load development limits from environment variables.
    fn from_env() -> Self {
        let max_forecast_hours = std::env::var("DEV_MAX_FORECAST_HOURS")
            .ok()
            .and_then(|v| v.parse().ok());

        let max_retention_hours = std::env::var("DEV_MAX_RETENTION_HOURS")
            .ok()
            .and_then(|v| v.parse().ok());

        let max_cycles = std::env::var("DEV_MAX_CYCLES")
            .ok()
            .and_then(|v| v.parse().ok());

        Self {
            max_forecast_hours,
            max_retention_hours,
            max_cycles,
        }
    }

    /// Check if any limits are configured.
    fn is_active(&self) -> bool {
        self.max_forecast_hours.is_some()
            || self.max_retention_hours.is_some()
            || self.max_cycles.is_some()
    }

    /// Apply limits to a model configuration.
    fn apply(&self, config: &mut ModelConfig) {
        // Cap forecast hours
        if let Some(max_hours) = self.max_forecast_hours {
            if let Some(ref mut fh) = config.schedule.forecast_hours {
                if fh.max_hour() > max_hours {
                    debug!(
                        model = %config.model.id,
                        original = fh.max_hour(),
                        capped = max_hours,
                        "Capping forecast_hours due to DEV_MAX_FORECAST_HOURS"
                    );
                    fh.cap(max_hours);
                }
            }
            if let Some(ref mut fh) = config.schedule.extended_forecast_hours {
                if fh.max_hour() > max_hours {
                    fh.cap(max_hours);
                }
            }
        }

        // Cap retention hours.
        // Skip for high-latency sources (nasa_gesdisc) where retention must exceed
        // the data delay (e.g., NLDAS has 96h delay + 720h retention). Capping
        // retention below delay_hours makes the discovery window empty.
        if let Some(max_hours) = self.max_retention_hours {
            let skip_retention_cap = config.source.source_type == "nasa_gesdisc";
            if skip_retention_cap {
                debug!(
                    model = %config.model.id,
                    retention = config.retention.hours,
                    delay_hours = config.schedule.delay_hours,
                    "Skipping DEV_MAX_RETENTION_HOURS for high-latency source (nasa_gesdisc)"
                );
            } else if config.retention.hours > max_hours {
                debug!(
                    model = %config.model.id,
                    original = config.retention.hours,
                    capped = max_hours,
                    "Capping retention.hours due to DEV_MAX_RETENTION_HOURS"
                );
                config.retention.hours = max_hours;
            }
        }

        // Truncate cycles list
        if let Some(max_cycles) = self.max_cycles {
            if config.schedule.cycles.len() > max_cycles {
                debug!(
                    model = %config.model.id,
                    original = config.schedule.cycles.len(),
                    capped = max_cycles,
                    "Truncating cycles list due to DEV_MAX_CYCLES"
                );
                config.schedule.cycles.truncate(max_cycles);
            }
        }
    }
}

/// Load all enabled model configurations from a directory.
pub fn load_model_configs(config_dir: &Path) -> Result<Vec<ModelConfig>> {
    let models_dir = config_dir.join("models");

    if !models_dir.exists() {
        warn!(path = %models_dir.display(), "Models config directory not found");
        return Ok(Vec::new());
    }

    // Load development limits from environment
    let dev_limits = DevLimits::from_env();
    if dev_limits.is_active() {
        info!(
            max_forecast_hours = ?dev_limits.max_forecast_hours,
            max_retention_hours = ?dev_limits.max_retention_hours,
            max_cycles = ?dev_limits.max_cycles,
            "Development limits active - capping config values"
        );
    }

    let mut configs = Vec::new();

    for entry in std::fs::read_dir(&models_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path
            .extension()
            .is_some_and(|ext| ext == "yaml" || ext == "yml")
        {
            match ModelConfig::load(&path) {
                Ok(mut config) => {
                    if config.model.enabled {
                        // Apply dev limits if configured
                        if dev_limits.is_active() {
                            dev_limits.apply(&mut config);
                        }

                        info!(
                            model = %config.model.id,
                            name = %config.model.name,
                            cycles = ?config.schedule.cycles.len(),
                            forecast_hours = ?config.forecast_hours().len(),
                            retention_hours = config.retention.hours,
                            "Loaded model configuration"
                        );
                        configs.push(config);
                    } else {
                        debug!(model = %config.model.id, "Skipping disabled model");
                    }
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Failed to load model config");
                }
            }
        }
    }

    info!(count = configs.len(), "Loaded model configurations");
    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forecast_hours() {
        let fh = ForecastHoursConfig::Single(ForecastRange {
            start: 0,
            end: 12,
            step: 3,
        });
        assert_eq!(fh.hours(), vec![0, 3, 6, 9, 12]);
        assert_eq!(fh.max_hour(), 12);
    }

    #[test]
    fn test_forecast_hours_multi_range() {
        let yaml = r#"
ranges:
  - { start: 0, end: 12, step: 1 }
  - { start: 15, end: 48, step: 3 }
  - { start: 54, end: 120, step: 6 }
"#;
        let fh: ForecastHoursConfig = serde_yaml::from_str(yaml).unwrap();
        let hours = fh.hours();
        // hourly 0-12 (13) + 3-hourly 15-48 (12) + 6-hourly 54-120 (12)
        assert_eq!(hours.len(), 13 + 12 + 12);
        assert_eq!(hours[0], 0);
        assert_eq!(*hours.last().unwrap(), 120);
        assert!(hours.contains(&11));
        assert!(hours.contains(&45));
        assert!(hours.contains(&114));
        assert!(!hours.contains(&13)); // between ranges
        assert!(!hours.contains(&50)); // not on 3-hourly grid
        assert_eq!(fh.max_hour(), 120);
    }

    #[test]
    fn test_forecast_hours_single_range_yaml_backward_compat() {
        let yaml = "{ start: 0, end: 24, step: 6 }";
        let fh: ForecastHoursConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(fh.hours(), vec![0, 6, 12, 18, 24]);
    }

    #[test]
    fn test_forecast_hours_overlapping_ranges_dedup() {
        let yaml = r#"
ranges:
  - { start: 0, end: 12, step: 3 }
  - { start: 12, end: 24, step: 6 }
"#;
        let fh: ForecastHoursConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(fh.hours(), vec![0, 3, 6, 9, 12, 18, 24]);
    }

    #[test]
    fn test_forecast_hours_cap() {
        let yaml = r#"
ranges:
  - { start: 0, end: 120, step: 1 }
  - { start: 123, end: 384, step: 3 }
"#;
        let mut fh: ForecastHoursConfig = serde_yaml::from_str(yaml).unwrap();
        fh.cap(24);
        assert_eq!(fh.max_hour(), 24);
        assert_eq!(fh.hours().len(), 25); // second range dropped entirely

        let mut single = ForecastHoursConfig::Single(ForecastRange {
            start: 0,
            end: 120,
            step: 1,
        });
        single.cap(48);
        assert_eq!(single.max_hour(), 48);
    }

    #[test]
    fn test_forecast_range_default_step() {
        let yaml = "{ start: 0, end: 3 }";
        let fh: ForecastHoursConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(fh.hours(), vec![0, 1, 2, 3]);
    }

    fn model_yaml(schedule_extra: &str) -> String {
        format!(
            r#"
model:
  id: hrrrlike
  name: "HRRR-like"
  enabled: true
source:
  type: aws_s3
  bucket: b
  prefix_template: "p.{{date}}"
  file_pattern: "f{{cycle:02}}.{{forecast:02}}"
grid:
  projection: geographic
  resolution: "0.25deg"
  bbox: {{ min_lon: 0.0, min_lat: -90.0, max_lon: 360.0, max_lat: 90.0 }}
schedule:
  cycles: [0, 1, 2, 3, 6]
  forecast_hours: {{ start: 0, end: 18, step: 1 }}
{schedule_extra}
"#
        )
    }

    /// A file that fails to load is logged and SKIPPED by `load_model_configs`, i.e. the model
    /// silently stops downloading. With unknown schedule keys now rejected and the parameter
    /// selectors validated at load (WX-126, WX-110), every shipped config must still load.
    #[test]
    fn every_shipped_model_config_loads() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models");
        let mut loaded = 0;
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            if let Err(e) = ModelConfig::load(&path) {
                panic!("{} does not load: {e:#}", path.display());
            }
            loaded += 1;
        }
        assert!(loaded >= 25, "only {loaded} model configs found");
    }

    #[test]
    fn selective_download_filters_carry_the_idx_name_window_and_product_kind() {
        // WX-110: `APCP06` is `APCP` in the index, and only its 6 h accumulation is wanted
        let parameters = "\
parameters:
  - name: APCP06
    idx_name: APCP
    time_range: { type: accumulation, hours: 6 }
    levels: [ { type: surface, level_code: 1 } ]
  - name: POP06
    idx_name: APCP
    time_range: { type: accumulation, hours: 6 }
    product_kind: { type: probability, above: 0.254 }
    levels: [ { type: surface, level_code: 1 } ]
  - name: TMP
    levels: [ { type: height_above_ground, level_code: 103, value: 2 } ]
";
        let yaml = model_yaml("") + parameters;
        let m: ModelConfig = serde_yaml::from_str(&yaml).unwrap();
        let filters = m.build_idx_filters().unwrap();
        assert_eq!(filters.len(), 3);
        let idx = crate::grib_index::GribIndex::parse(
            "1:0:d=2026122600:APCP:surface:5-6 hour acc fcst:prob >0.254:prob fcst 255/255\n\
             2:100:d=2026122600:APCP:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255\n\
             3:200:d=2026122600:APCP:surface:5-6 hour acc fcst:\n\
             4:300:d=2026122600:APCP:surface:0-6 hour acc fcst:\n\
             5:400:d=2026122600:TMP:2 m above ground:6 hour fcst:\n\
             6:500:d=2026122600:TMP:2 m above ground:6 hour fcst:ens std dev\n",
            Some(600),
        )
        .unwrap();
        let picked = |i: usize| -> Vec<u32> {
            idx.find_matching_entries(&filters[i..=i])
                .iter()
                .map(|e| e.message_number)
                .collect()
        };
        assert_eq!(filters[0].parameter, "APCP");
        assert_eq!(picked(0), [4], "APCP06: the 0-6 h amount");
        assert_eq!(picked(1), [2], "POP06: the 0-6 h probability");
        assert_eq!(picked(2), [5], "TMP: the field, not its spread");
        // the names as configured are still what the tuple form reports
        assert!(m
            .build_param_filters()
            .contains(&("APCP06".to_string(), "surface".to_string())));

        // a selector that cannot be read is an error, not a silently unfiltered parameter
        let bad = yaml.replace(
            "type: accumulation, hours: 6 }\n    levels",
            "type: sum }\n    levels",
        );
        assert_ne!(bad, yaml);
        let m: ModelConfig = serde_yaml::from_str(&bad).unwrap();
        let error = format!("{:#}", m.build_idx_filters().unwrap_err());
        assert!(
            error.contains("APCP06") && error.contains("time_range"),
            "{error}"
        );
    }

    #[test]
    fn extended_cycles_get_the_extended_hours_and_the_rest_the_base_hours() {
        let yaml = model_yaml(
            "  extended_cycles: [0, 6]\n  extended_forecast_hours: { start: 0, end: 48, step: 1 }",
        );
        let m: ModelConfig = serde_yaml::from_str(&yaml).unwrap();
        m.validate_schedule().unwrap();
        assert_eq!(m.forecast_hours_for_cycle(6).len(), 49);
        assert_eq!(m.forecast_hours_for_cycle(0).last(), Some(&48));
        assert_eq!(m.forecast_hours_for_cycle(1).len(), 19);
        assert_eq!(m.forecast_hours_for_cycle(3).last(), Some(&18));
        // the unqualified accessor is the base list
        assert_eq!(m.forecast_hours().last(), Some(&18));
    }

    #[test]
    fn a_model_without_extended_cycles_is_unchanged() {
        let m: ModelConfig = serde_yaml::from_str(&model_yaml("")).unwrap();
        m.validate_schedule().unwrap();
        assert_eq!(
            m.schedule.cycle_lookback, 0,
            "default keeps one-cycle behaviour"
        );
        for c in [0, 1, 6] {
            assert_eq!(m.forecast_hours_for_cycle(c), m.forecast_hours());
        }
    }

    #[test]
    fn inconsistent_extended_settings_are_rejected_at_load() {
        // hours without cycles would never apply; cycles without hours would silently fall back
        // to the short list; a cycle that is not scheduled can never run
        for (extra, why) in [
            (
                "  extended_forecast_hours: { start: 0, end: 48 }",
                "hours without cycles",
            ),
            ("  extended_cycles: [0]", "cycles without hours"),
            (
                "  extended_cycles: [5]\n  extended_forecast_hours: { start: 0, end: 48 }",
                "cycle 5 is not in cycles",
            ),
        ] {
            let m: ModelConfig = serde_yaml::from_str(&model_yaml(extra)).unwrap();
            assert!(m.validate_schedule().is_err(), "should reject: {why}");
        }
    }

    #[test]
    fn load_refuses_a_file_with_an_inconsistent_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.yaml");
        std::fs::write(&bad, model_yaml("  extended_cycles: [0]")).unwrap();
        let err = ModelConfig::load(&bad).unwrap_err();
        assert!(
            format!("{err:#}").contains("extended_forecast_hours"),
            "{err:#}"
        );

        let good = dir.path().join("good.yaml");
        std::fs::write(&good, model_yaml("")).unwrap();
        ModelConfig::load(&good).unwrap();
    }

    #[test]
    fn dev_hour_cap_also_caps_the_extended_hours() {
        let yaml = model_yaml(
            "  extended_cycles: [0]\n  extended_forecast_hours: { start: 0, end: 48, step: 1 }",
        );
        let mut m: ModelConfig = serde_yaml::from_str(&yaml).unwrap();
        DevLimits {
            max_forecast_hours: Some(6),
            max_retention_hours: None,
            max_cycles: None,
        }
        .apply(&mut m);
        assert_eq!(m.forecast_hours_for_cycle(0).last(), Some(&6));
        assert_eq!(m.forecast_hours_for_cycle(1).last(), Some(&6));
    }

    #[test]
    fn test_parse_gfs_config() {
        let yaml = r#"
model:
  id: gfs
  name: "GFS - Global Forecast System"
  enabled: true

source:
  type: aws_s3
  bucket: noaa-gfs-bdp-pds
  prefix_template: "gfs.{date}/{cycle:02}/atmos"
  file_pattern: "gfs.t{cycle:02}z.pgrb2.{resolution}.f{forecast:03}"
  region: us-east-1

grid:
  projection: geographic
  resolution: "0.25deg"
  bbox:
    min_lon: 0.0
    min_lat: -90.0
    max_lon: 360.0
    max_lat: 90.0

schedule:
  cycles: [0, 6, 12, 18]
  forecast_hours:
    start: 0
    end: 24
    step: 3
  poll_interval_secs: 3600
  delay_hours: 4
"#;

        let config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.model.id, "gfs");
        assert_eq!(config.schedule.cycles, vec![0, 6, 12, 18]);
        assert_eq!(
            config.forecast_hours(),
            vec![0, 3, 6, 9, 12, 15, 18, 21, 24]
        );
    }

    #[test]
    fn test_observation_lookback_uses_retention() {
        let yaml = r#"
model:
  id: mrms
  name: "MRMS"
  enabled: true

source:
  type: aws_s3
  bucket: noaa-mrms-pds

grid:
  projection: latlon
  resolution: "0.01deg"
  bbox:
    min_lon: -130.0
    min_lat: 20.0
    max_lon: -60.0
    max_lat: 55.0

schedule:
  type: observation
  poll_interval_secs: 120
  lookback_minutes: 30

retention:
  hours: 2
"#;

        let config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.model.id, "mrms");
        assert!(config.is_observation());
        // For observation models, lookback_minutes should use retention.hours * 60
        assert_eq!(config.lookback_minutes(), 120); // 2 hours * 60 = 120 minutes
    }

    #[test]
    fn test_forecast_lookback_uses_schedule() {
        let yaml = r#"
model:
  id: gfs
  name: "GFS"
  enabled: true

source:
  type: aws_s3
  bucket: noaa-gfs-bdp-pds

grid:
  projection: geographic
  resolution: "0.25deg"
  bbox:
    min_lon: 0.0
    min_lat: -90.0
    max_lon: 360.0
    max_lat: 90.0

schedule:
  type: forecast
  cycles: [0, 6, 12, 18]
  poll_interval_secs: 3600
  lookback_minutes: 60
"#;

        let config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.model.id, "gfs");
        assert!(!config.is_observation());
        // For forecast models, lookback_minutes should use schedule.lookback_minutes
        assert_eq!(config.lookback_minutes(), 60);
    }

    #[test]
    fn test_observation_fallback_to_schedule_lookback() {
        let yaml = r#"
model:
  id: test
  name: "Test"
  enabled: true

source:
  type: aws_s3
  bucket: test

grid:
  projection: latlon
  resolution: "1deg"
  bbox:
    min_lon: 0.0
    min_lat: 0.0
    max_lon: 1.0
    max_lat: 1.0

schedule:
  type: observation
  poll_interval_secs: 120
  lookback_minutes: 45

retention:
  hours: 0
"#;

        let config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.is_observation());
        // When retention.hours is 0, should fallback to schedule.lookback_minutes
        assert_eq!(config.lookback_minutes(), 45);
    }

    #[test]
    fn test_dev_limits_skip_retention_for_nasa_gesdisc() {
        let yaml = r#"
model:
  id: nldas-noah
  name: "NLDAS-2 Noah"
  enabled: true

source:
  type: nasa_gesdisc
  base_url: "https://hydro1.gesdisc.eosdis.nasa.gov/data/NLDAS/NLDAS_NOAH0125_H.2.0"

grid:
  projection: geographic
  resolution: "0.125deg"
  bbox:
    min_lon: -125.0
    min_lat: 25.0
    max_lon: -67.0
    max_lat: 53.0

schedule:
  type: observation
  poll_interval_secs: 3600
  delay_hours: 96

retention:
  hours: 720
"#;

        let mut config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.retention.hours, 720);

        // Apply dev limits with a low retention cap
        let dev_limits = DevLimits {
            max_forecast_hours: None,
            max_retention_hours: Some(2),
            max_cycles: None,
        };
        dev_limits.apply(&mut config);

        // nasa_gesdisc sources should NOT have retention capped
        assert_eq!(
            config.retention.hours, 720,
            "nasa_gesdisc models should skip DEV_MAX_RETENTION_HOURS"
        );
    }

    #[test]
    fn test_dev_limits_still_cap_regular_models() {
        let yaml = r#"
model:
  id: mrms
  name: "MRMS"
  enabled: true

source:
  type: aws_s3
  bucket: noaa-mrms-pds

grid:
  projection: latlon
  resolution: "0.01deg"
  bbox:
    min_lon: -130.0
    min_lat: 20.0
    max_lon: -60.0
    max_lat: 55.0

schedule:
  type: observation
  poll_interval_secs: 120

retention:
  hours: 48
"#;

        let mut config: ModelConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.retention.hours, 48);

        let dev_limits = DevLimits {
            max_forecast_hours: None,
            max_retention_hours: Some(2),
            max_cycles: None,
        };
        dev_limits.apply(&mut config);

        // Regular models should still get capped
        assert_eq!(
            config.retention.hours, 2,
            "Regular models should be capped by DEV_MAX_RETENTION_HOURS"
        );
    }
    // ------------------------------------------------------------------
    // The real MRMS configs (config/models/mrms.yaml, mrms-qpe.yaml)
    // ------------------------------------------------------------------

    fn real_models() -> Vec<ModelConfig> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        load_model_configs(&dir).expect("load real configs")
    }

    fn real_model(id: &str) -> ModelConfig {
        real_models()
            .into_iter()
            .find(|m| m.model.id == id)
            .unwrap_or_else(|| panic!("model {id} not found or not enabled"))
    }

    // ------------------------------------------------------------------
    // Hourly-cycle models: every cycle is revisited, HRRR's tiers are explicit
    // ------------------------------------------------------------------

    #[test]
    fn hrrr_short_cycles_stop_at_18h_and_the_synoptic_cycles_reach_48h() {
        // Measured against NOMADS: t17z.wrfprsf18 exists and wrfprsf19 is 404, while
        // t18z.wrfprsf48 exists.
        let m = real_model("hrrr");
        for c in 0..24u32 {
            let hours = m.forecast_hours_for_cycle(c);
            let want_last = if [0, 6, 12, 18].contains(&c) { 48 } else { 18 };
            assert_eq!(hours.first(), Some(&0), "cycle {c}");
            assert_eq!(hours.last(), Some(&want_last), "cycle {c}");
            assert_eq!(
                hours.len() as u32,
                want_last + 1,
                "cycle {c}: hourly, no holes"
            );
        }
    }

    #[test]
    fn every_hourly_cycle_model_revisits_recent_cycles() {
        // A poll that looked at one cycle once lost whole cycles (the period drifted) and the
        // tail of every long run (published after the poll). All seven models that run every hour
        // need the lookback; 3 previous cycles outlast HRRR's ~2 h 05 m publication of f48.
        let models = real_models();
        let hourly: Vec<&ModelConfig> = models
            .iter()
            .filter(|m| !m.is_observation() && m.schedule.cycles.len() == 24)
            .collect();
        let mut ids: Vec<&str> = hourly.iter().map(|m| m.model.id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                "hrrr",
                "hrrr-subh",
                "nbm-alaska",
                "nbm-conus",
                "nbm-guam",
                "nbm-hawaii",
                "nbm-puertorico"
            ]
        );
        for m in hourly {
            assert_eq!(m.schedule.cycle_lookback, 3, "{}", m.model.id);
        }
    }

    #[test]
    fn every_forecast_model_yields_hours_for_every_cycle() {
        for m in real_models().iter().filter(|m| !m.is_observation()) {
            for &c in &m.schedule.cycles {
                assert!(
                    !m.forecast_hours_for_cycle(c).is_empty(),
                    "{} cycle {c} has no forecast hours",
                    m.model.id
                );
            }
        }
    }

    #[test]
    fn mrms_keeps_two_hours_of_radar_and_no_precipitation_accumulations() {
        let m = real_model("mrms");
        assert_eq!(m.retention.hours, 2);
        assert_eq!(m.lookback_minutes(), 120, "2 h lookback = 2 h retention");
        let names: Vec<&str> = m.parameters.iter().map(|p| p.name.as_str()).collect();
        // the 2-minute products only; the hourly QPE accumulations are model `mrms-qpe`
        assert_eq!(names, ["REFL", "PRECIP_RATE", "PRECIP_FLAG", "MESH"]);
        assert!(!names.iter().any(|n| n.starts_with("QPE")));
        assert!(
            m.parameters.iter().all(|p| p.fallback_product.is_none()),
            "radar products have no fallback"
        );
    }

    #[test]
    fn mrms_qpe_keeps_72_hours_and_the_downloader_looks_back_exactly_that_far() {
        let m = real_model("mrms-qpe");
        assert!(m.is_observation());
        assert_eq!(m.retention.hours, 72);
        // For observation models the startup lookback IS retention.hours: if cleanup kept
        // less than the downloader fetches, every poll would re-download what cleanup deleted.
        assert_eq!(m.lookback_minutes(), 72 * 60);
        assert_eq!(m.source.bucket, "noaa-mrms-pds");
    }

    #[test]
    fn mrms_qpe_products_and_the_one_pass1_fallback() {
        let m = real_model("mrms-qpe");
        let find = |n: &str| m.parameters.iter().find(|p| p.name == n).unwrap();
        assert_eq!(
            find("QPE_01H").product.as_deref(),
            Some("MultiSensor_QPE_01H_Pass2_00.00")
        );
        assert_eq!(
            find("QPE_01H").fallback_product.as_deref(),
            Some("MultiSensor_QPE_01H_Pass1_00.00")
        );
        assert_eq!(
            find("QPE_24H").product.as_deref(),
            Some("MultiSensor_QPE_24H_Pass2_00.00")
        );
        assert_eq!(
            find("QPE_72H").product.as_deref(),
            Some("MultiSensor_QPE_72H_Pass2_00.00")
        );
        assert!(find("QPE_24H").fallback_product.is_none());
        assert!(find("QPE_72H").fallback_product.is_none());
        assert_eq!(m.parameters.len(), 3);
    }

    #[test]
    fn no_product_is_fetched_by_two_models() {
        // Two models listing the same S3 prefix would race for each URL (downloads are
        // de-duplicated by URL), so the file's model would depend on which polled first.
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for m in real_models()
            .into_iter()
            .filter(|m| m.model.id.starts_with("mrms"))
        {
            for p in &m.parameters {
                for product in p.product.iter().chain(p.fallback_product.iter()) {
                    if let Some(other) = seen.insert(product.clone(), m.model.id.clone()) {
                        panic!("{product} is configured in both {other} and {}", m.model.id);
                    }
                }
            }
        }
        assert!(seen.len() >= 6, "{seen:?}");
    }
    // ------------------------------------------------------------------
    // HRRR selective download: the .idx strings must be ones HRRR really publishes
    // ------------------------------------------------------------------

    #[test]
    fn hrrr_selective_download_asks_for_the_idx_lines_hrrr_really_has() {
        // Strings copied from a live hrrr.t23z.wrfprsf02.grib2.idx:
        //   REFC:entire atmosphere   TCDC:entire atmosphere   MSLMA:mean sea level
        let filters = real_model("hrrr").build_param_filters();
        let has = |p: &str, l: &str| filters.iter().any(|(fp, fl)| fp == p && fl == l);
        assert!(
            has("REFC", "entire atmosphere"),
            "REFC filter missing: level 10 has no derived idx string, so idx_level must carry it"
        );
        assert!(has("TCDC", "entire atmosphere"));
        assert!(has("MSLMA", "mean sea level"));
        // PWAT's real line is the long form; the plain "entire atmosphere" matches nothing
        assert!(has(
            "PWAT",
            "entire atmosphere (considered as a single layer)"
        ));
        assert!(!has("PWAT", "entire atmosphere"));
        // HRRR has no PRMSL line: asking for it only produced a "not found in index" warning per file
        assert!(!filters.iter().any(|(p, _)| p == "PRMSL"), "{filters:?}");
    }

    #[test]
    fn mrms_downloads_the_precipitation_type_and_hail_products() {
        let m = real_model("mrms");
        let products: Vec<&str> = m
            .parameters
            .iter()
            .filter_map(|p| p.product.as_deref())
            .collect();
        assert_eq!(
            products,
            [
                "SeamlessHSR_00.00",
                "PrecipRate_00.00",
                "PrecipFlag_00.00",
                "MESH_00.50"
            ]
        );
        // still the 2-hour, 2-minute radar model
        assert_eq!(m.retention.hours, 2);
        assert_eq!(m.lookback_minutes(), 120);
    }

    #[test]
    fn every_hrrr_selective_download_filter_matches_a_line_hrrr_really_publishes() {
        // `ParamFilter::matches` needs the parameter AND level strings to equal an index line
        // exactly, so a filter that is merely close selects nothing and the parameter is silently
        // never downloaded: PWAT (long-form level), REFC/TCDC (level type 10 has no derived string)
        // and PRMSL (HRRR has MSLMA) were all like that. `hrrr.t23z.wrfprsf02.grib2.idx` is a real
        // index file, committed as a fixture.
        let idx = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/hrrr.t23z.wrfprsf02.grib2.idx"),
        )
        .expect("fixture");
        let published: std::collections::HashSet<(String, String)> = idx
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split(':').collect();
                (p.len() > 4).then(|| (p[3].to_string(), p[4].to_string()))
            })
            .collect();
        assert!(
            published.len() > 500,
            "fixture looks truncated: {}",
            published.len()
        );

        let m = real_model("hrrr");
        let filters = m.build_param_filters();
        let dead: Vec<_> = filters.iter().filter(|f| !published.contains(*f)).collect();
        assert!(
            dead.is_empty(),
            "filters that match no HRRR index line: {dead:?}"
        );

        // and the converse: every configured parameter produced at least one filter, i.e. it can
        // be downloaded at all
        for p in &m.parameters {
            assert!(
                filters.iter().any(|(name, _)| *name == p.name),
                "{} is configured but yields no selective-download filter",
                p.name
            );
        }
    }

    // ------------------------------------------------------------------
    // GFS pressure levels: written in pascals, requested in millibars
    // ------------------------------------------------------------------

    fn gfs_idx() -> String {
        // gfs.t12z.pgrb2.0p25.f000.idx, 2026-10-29: every line of the real index (696 messages)
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/gfs.t12z.pgrb2.0p25.f000.idx"),
        )
        .expect("fixture")
    }

    /// `(parameter, level string)` of every isobaric filter: the ones ending in " mb".
    fn isobaric_filters(m: &ModelConfig) -> Vec<(String, String)> {
        m.build_param_filters()
            .into_iter()
            .filter(|(_, l)| l.ends_with(" mb"))
            .collect()
    }

    #[test]
    fn gfs_config_value_50000_pa_selects_the_500_mb_idx_line() {
        let filters = isobaric_filters(&real_model("gfs"));
        for p in ["TMP", "HGT", "UGRD", "VGRD", "RH"] {
            assert!(
                filters.contains(&(p.to_string(), "500 mb".to_string())),
                "{p} 500 mb missing"
            );
            // the millibar-for-pascal mix-up asked for 1000 -> "10 mb", 500 -> "5 mb"
            assert!(
                !filters.contains(&(p.to_string(), "5 mb".to_string())),
                "{p}"
            );
        }
        // 100000 Pa is the surface-most level, not the stratosphere
        assert!(filters.contains(&("TMP".to_string(), "1000 mb".to_string())));
        assert!(filters.contains(&("TMP".to_string(), "10 mb".to_string())));
        // 64 = TMP 17 + HGT 14 + UGRD 12 + VGRD 12 + RH 9, none twice
        assert_eq!(filters.len(), 64);
    }

    #[test]
    fn every_gfs_pressure_level_filter_selects_exactly_one_line_of_the_real_index() {
        use crate::grib_index::{GribIndex, ParamFilter};
        let idx = gfs_idx();
        let published: std::collections::HashSet<(String, String)> = idx
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split(':').collect();
                (p.len() > 4).then(|| (p[3].to_string(), p[4].to_string()))
            })
            .collect();
        assert!(published.len() > 600, "fixture looks truncated");

        let filters = isobaric_filters(&real_model("gfs"));
        let dead: Vec<_> = filters.iter().filter(|f| !published.contains(*f)).collect();
        assert!(
            dead.is_empty(),
            "filters that match no GFS index line: {dead:?}"
        );

        // matched by (parameter, level) text, so "10 mb" must not also take "0.1 mb" or "100 mb":
        // one filter, one message
        let index = GribIndex::parse(&idx, Some(493_963_081)).unwrap();
        let pf: Vec<ParamFilter> = real_model("gfs")
            .build_idx_filters()
            .unwrap()
            .into_iter()
            .filter(|f| f.level.ends_with(" mb"))
            .collect();
        assert_eq!(pf.len(), filters.len());
        assert_eq!(index.find_matching_entries(&pf).len(), filters.len());
    }

    #[test]
    fn every_enabled_models_isobaric_levels_are_requested_as_the_millibars_the_config_writes_in_pa()
    {
        // The config number is pascals for the ingester (and for the label). The downloader must
        // ask the index for the same level: 85000 -> "850 mb". A `values:` list of pascals would
        // be multiplied by 100 again and request "85000 mb"; a list of millibars (the old
        // gfs.yaml) requests the right level but the ingester then reads it as pascals.
        for m in real_models() {
            let mut want = std::collections::BTreeSet::new();
            for p in &m.parameters {
                for l in p.levels.iter().filter(|l| l.level_code == Some(100)) {
                    assert!(
                        l.values.is_none(),
                        "{} {}: write isobaric levels as one `value:` in Pa each, not a list",
                        m.model.id,
                        p.name
                    );
                    if let Some(pa) = l.value {
                        want.insert((p.name.clone(), format!("{} mb", pa / 100)));
                    }
                }
            }
            let got: std::collections::BTreeSet<_> = isobaric_filters(&m).into_iter().collect();
            assert_eq!(got, want, "{}", m.model.id);
        }
    }

    // ------------------------------------------------------------------
    // hrrr-subh: 15-minute output (wrfsubhf files)
    // ------------------------------------------------------------------

    fn subhourly_idx() -> String {
        // hrrr.t18z.wrfsubhf01.grib2.idx, 2026-10-11: 15/30/45/60 minutes past the cycle
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/hrrr.t18z.wrfsubhf01.grib2.idx"),
        )
        .expect("fixture")
    }

    #[test]
    fn hrrr_subh_reads_the_subhourly_file_for_all_eighteen_hours_of_every_cycle() {
        let m = real_model("hrrr-subh");
        assert!(
            m.source.file_pattern.contains("wrfsubhf{forecast:02}"),
            "{}",
            m.source.file_pattern
        );
        assert_eq!(m.source.bucket, "noaa-hrrr-bdp-pds");
        assert_eq!(m.schedule.cycles.len(), 24);
        assert!(m.schedule.extended_cycles.is_empty());
        for c in 0..24u32 {
            // wrfsubhf00 is the analysis, wrfsubhf01..18 hold the 18 hours of 15-minute steps;
            // wrfsubhf19 is 404, so 18 is the most NCEP publishes
            assert_eq!(
                m.forecast_hours_for_cycle(c),
                (0..=18).collect::<Vec<u32>>(),
                "cycle {c}"
            );
        }
        assert_eq!(m.retention.hours, 12);
        assert!(!m.is_observation());
    }

    #[test]
    fn hrrr_subh_filters_each_match_a_line_the_subhourly_file_really_has() {
        let idx = subhourly_idx();
        let published: std::collections::HashSet<(String, String)> = idx
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split(':').collect();
                (p.len() > 4).then(|| (p[3].to_string(), p[4].to_string()))
            })
            .collect();
        assert!(published.len() > 30, "fixture looks truncated");
        let m = real_model("hrrr-subh");
        let filters = m.build_param_filters();
        let dead: Vec<_> = filters.iter().filter(|f| !published.contains(*f)).collect();
        assert!(
            dead.is_empty(),
            "filters matching no wrfsubhf line: {dead:?}"
        );
        let names: std::collections::BTreeSet<&str> =
            filters.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["CFRZR", "CICEP", "CRAIN", "CSNOW", "PRATE", "REFC", "SBT124"]
        );
    }

    #[test]
    fn hrrr_subh_selective_download_takes_all_four_time_steps_and_little_else() {
        use crate::grib_index::{GribIndex, ParamFilter};
        let m = real_model("hrrr-subh");
        let filters: Vec<ParamFilter> = m.build_idx_filters().unwrap();
        // the real file is 234,766,844 bytes (S3 Content-Length)
        let index = GribIndex::parse(&subhourly_idx(), Some(234_766_844)).unwrap();
        let ranges = index.get_byte_ranges(&filters);
        // 7 parameters x 4 steps, not just the first message of each parameter
        assert_eq!(ranges.len(), 28);
        let total: u64 = ranges.iter().map(|r| r.size()).sum();
        // ~2.8 MB for the six radar/precipitation parameters, plus four ~1.6 MB SBT124 messages
        assert!(
            total < 10_000_000,
            "selected {total} bytes of a 234 MB file; expected ~9.4 MB"
        );
        let steps: std::collections::BTreeSet<String> = index
            .find_matching_entries(&filters)
            .iter()
            .map(|e| e.forecast_type.clone())
            .collect();
        assert_eq!(
            steps.into_iter().collect::<Vec<_>>(),
            ["15 min fcst", "30 min fcst", "45 min fcst", "60 min fcst"]
        );
    }

    #[test]
    fn hrrr_subh_takes_exactly_one_simulated_infrared_message_per_fifteen_minute_step() {
        use crate::grib_index::{GribIndex, ParamFilter};
        // wrfsubhf01 lists four simulated bands per step (SBT123, SBT124, SBT113, SBT114, all at
        // "top of atmosphere"); only SBT124 is wanted
        let idx = subhourly_idx();
        assert_eq!(idx.lines().filter(|l| l.contains(":SBT1")).count(), 16);
        let m = real_model("hrrr-subh");
        let sbt: Vec<ParamFilter> = m
            .build_idx_filters()
            .unwrap()
            .into_iter()
            .filter(|f| f.parameter == "SBT124")
            .collect();
        assert_eq!(sbt.len(), 1, "one filter: {sbt:?}");
        assert_eq!(sbt[0].level, "top of atmosphere");

        let index = GribIndex::parse(&idx, Some(234_766_844)).unwrap();
        let entries = index.find_matching_entries(&sbt);
        let steps: Vec<&str> = entries.iter().map(|e| e.forecast_type.as_str()).collect();
        assert_eq!(
            steps,
            ["15 min fcst", "30 min fcst", "45 min fcst", "60 min fcst"]
        );
        assert!(entries.iter().all(|e| e.parameter == "SBT124"));

        // each message is a ~1.6 MB range of its own (the next message is SBT113, not wanted)
        let ranges = index.get_byte_ranges(&sbt);
        assert_eq!(ranges.len(), 4);
        for r in &ranges {
            assert!(
                (1_000_000..2_500_000).contains(&r.size()),
                "SBT124 message of {} bytes",
                r.size()
            );
        }
    }

    #[test]
    fn hrrr_hourly_takes_one_simulated_infrared_message_from_the_pressure_file() {
        use crate::grib_index::{GribIndex, ParamFilter};
        let idx = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/hrrr.t23z.wrfprsf02.grib2.idx"),
        )
        .expect("fixture");
        let filters = real_model("hrrr").build_param_filters();
        assert!(filters
            .iter()
            .any(|(p, l)| p == "SBT124" && l == "top of atmosphere"));
        let sbt: Vec<ParamFilter> = real_model("hrrr")
            .build_idx_filters()
            .unwrap()
            .into_iter()
            .filter(|f| f.parameter == "SBT124")
            .collect();
        let index = GribIndex::parse(&idx, None).unwrap();
        let entries = index.find_matching_entries(&sbt);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].forecast_type, "2 hour fcst");
    }
}
