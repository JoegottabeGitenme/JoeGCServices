//! GRIB2 table builder and ingestion filter from model configuration files.
//!
//! Builds `Grib2Tables` by parsing model YAML configs and extracting
//! parameter codes and level mappings.
//!
//! Also builds `IngestionFilter` to determine which parameter/level
//! combinations should be ingested for each model, and provides valid_range
//! for converting sentinel values to NaN during ingestion.

use crate::error::IngestionError;
use grib2_parser::{Grib2Tables, LevelDescription, ProductKind, StatisticalRange};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, error, warn};

// ============================================================================
// Ingestion Filter Types
// ============================================================================

/// Valid data range for a parameter. Values outside this range are converted to NaN.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidRange {
    /// Minimum valid value (inclusive).
    pub min: f32,
    /// Maximum valid value (inclusive).
    pub max: f32,
}

impl ValidRange {
    /// Create a new valid range.
    pub fn new(min: f32, max: f32) -> Self {
        Self { min, max }
    }

    /// Check if a value is within the valid range.
    #[inline]
    pub fn is_valid(&self, value: f32) -> bool {
        value >= self.min && value <= self.max
    }
}

/// Filter criteria for a single parameter at a specific level type.
#[derive(Debug, Clone)]
pub struct LevelFilter {
    /// Specific values allowed (e.g., `[2]` for "2m only", `[1000, 850, 500]` for pressure levels).
    /// If None, accept all values for this level type.
    pub allowed_values: Option<HashSet<u32>>,
}

/// Which product of a GRIB2 code a parameter is (`product_kind:` in the model config).
///
/// NBM publishes the precipitation amount, the probability of exceeding 0.254 mm, percentiles
/// and the ensemble standard deviation all as 0/1/8 at the surface. Without `product_kind:` a
/// parameter is the quantity itself.
#[derive(Debug, Clone, PartialEq)]
pub enum ProductSelector {
    /// The quantity itself: a deterministic field, or failing that the ensemble mean.
    /// Never a probability, percentile, spread or single ensemble member.
    Deterministic,
    /// Probability of exceeding `threshold` (Code Table 4.9 types 1 and 3).
    ProbabilityAbove(f64),
    /// Probability of being below `threshold` (types 0 and 4).
    ProbabilityBelow(f64),
    /// Probability of being in `[lower, upper)` (type 2: between the limits, the lower one
    /// included). NBM's precipitation-type probabilities: `prob >=5 <7` is snow.
    ProbabilityBetween(f64, f64),
    /// A percentile of the forecast distribution.
    Percentile(u8),
    /// Ensemble standard deviation / spread (Code Table 4.7 types 2, 3, 4).
    EnsembleSpread,
}

impl ProductSelector {
    /// `Some(rank)` when a message of `kind` is this product; lower ranks are preferred.
    fn rank(&self, kind: &ProductKind) -> Option<u32> {
        let near = |a: f64, b: f64| (a - b).abs() <= 1e-6 * b.abs().max(1.0);
        match (self, kind) {
            (ProductSelector::Deterministic, ProductKind::Deterministic) => Some(0),
            (ProductSelector::Deterministic, k) if k.is_ensemble_mean() => Some(1),
            (
                ProductSelector::ProbabilityAbove(t),
                ProductKind::Probability {
                    probability_type,
                    lower_limit,
                    upper_limit,
                },
            ) => match probability_type {
                1 if near(*upper_limit, *t) => Some(0),
                3 if near(*lower_limit, *t) => Some(0),
                _ => None,
            },
            (
                ProductSelector::ProbabilityBelow(t),
                ProductKind::Probability {
                    probability_type,
                    lower_limit,
                    upper_limit,
                },
            ) => match probability_type {
                0 if near(*lower_limit, *t) => Some(0),
                4 if near(*upper_limit, *t) => Some(0),
                _ => None,
            },
            (
                ProductSelector::ProbabilityBetween(lower, upper),
                ProductKind::Probability {
                    probability_type: 2,
                    lower_limit,
                    upper_limit,
                },
            ) => (near(*lower_limit, *lower) && near(*upper_limit, *upper)).then_some(0),
            (ProductSelector::Percentile(p), ProductKind::Percentile { percentile }) => {
                (p == percentile).then_some(0)
            }
            (
                ProductSelector::EnsembleSpread,
                ProductKind::DerivedEnsemble {
                    derived_type: 2..=4,
                },
            ) => Some(0),
            _ => None,
        }
    }
}

/// Which time window of a parameter to keep (`time_range:` in the model config).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSelector {
    /// `hours: N`: a window exactly N hours long ending at the forecast time.
    Hours(u32),
    /// `window: run_total`: a window that starts at the reference time (0-N hours).
    RunTotal,
    /// `window: bucket` with `hours: N`: the accumulation since the last multiple of N hours
    /// of lead time, i.e. the window `[N * floor((end - 1) / N), end]`. This is GFS's first
    /// APCP message (N = 6): 0-3, 0-6, 6-7, 6-9, 6-12, 12-13 ... It is 1 to N hours long
    /// depending on the forecast hour, so clients must difference it across the resets.
    Bucket(u32),
    /// `type: instantaneous`: no statistical processing at all.
    Instantaneous,
}

/// `time_range:` of a parameter: the statistical process (Code Table 4.10: 0 average,
/// 1 accumulation, 2 maximum, 3 minimum) and the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRangeSelector {
    /// `None` accepts any process (only possible for `type: instantaneous`).
    pub process: Option<u8>,
    pub window: WindowSelector,
}

/// How good a match a message is for a parameter; the lowest `Preference` of the messages
/// competing for one dataset is ingested, and on a tie the first in the file.
///
/// Order: product rank (deterministic before ensemble mean), then the time range. With an
/// explicit `time_range:` only messages of that window match at all. WITHOUT one the documented
/// default is: an instantaneous field first; otherwise the LONGEST window (for accumulations
/// that is the run total `0-N`, the same quantity at every forecast hour, unlike GFS's first
/// APCP message whose 6-hourly bucket is 1 to 6 hours long depending on the hour).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Preference {
    product: u32,
    statistical: bool,
    shorter_by_minutes: u32,
}

/// One `parameters:` block of a model config: a name, the GRIB2 code(s) it is read from, the
/// levels it is wanted at and which product / time window of that code it means.
#[derive(Debug, Clone)]
struct ParameterEntry {
    name: String,
    codes: Vec<(u8, u8, u8)>,
    /// level code -> allowed values (`None` = any value)
    levels: HashMap<u8, Option<HashSet<u32>>>,
    product: ProductSelector,
    time_range: Option<TimeRangeSelector>,
    /// `valid_range` of THIS block. The same name can appear in several blocks with different
    /// levels and ranges (GFS `TMP` at 2 m, on pressure levels and at the surface).
    valid_range: Option<ValidRange>,
    /// `units` of this block.
    units: Option<String>,
    /// `downsample:` of this block, as written in the config.
    downsample: Option<String>,
    /// Level entries that name a second fixed surface (`layer_to:`), i.e. layers.
    layers: Vec<LayerEntry>,
}

/// A `levels:` entry with `layer_to:`: the layer between two fixed surfaces.
#[derive(Debug, Clone)]
struct LayerEntry {
    /// First fixed surface: type and allowed encoded values (`None` = any).
    level_code: u8,
    values: Option<HashSet<u32>>,
    /// Second fixed surface: (type, encoded value).
    to: (u8, u32),
    /// Level name the dataset is stored under (the entry's `display`).
    name: String,
}

/// How a message's level matched a parameter block.
enum LevelMatch<'a> {
    /// A plain entry: the level name is the message's own description (as always).
    Level,
    /// A `layer_to:` entry: the dataset is stored under this level name.
    Layer(&'a str),
}

impl ParameterEntry {
    /// How this block lists the message's level, if it does. A `layer_to:` entry matches
    /// only a message with exactly that second fixed surface; a plain entry matches by the
    /// first surface alone, whatever the second (the behaviour before `layer_to` existed).
    fn match_level(
        &self,
        level_type: u8,
        level_value: u32,
        second: Option<(u8, u32)>,
    ) -> Option<LevelMatch<'_>> {
        if let Some(second) = second {
            let layer = self.layers.iter().find(|l| {
                l.level_code == level_type
                    && l.to == second
                    && l.values.as_ref().is_none_or(|v| v.contains(&level_value))
            });
            if let Some(layer) = layer {
                return Some(LevelMatch::Layer(&layer.name));
            }
        }
        self.accepts_level(level_type, level_value)
            .then_some(LevelMatch::Level)
    }

    /// Whether this block lists the level (type, and value when the block names values).
    fn accepts_level(&self, level_type: u8, level_value: u32) -> bool {
        match self.levels.get(&level_type) {
            Some(None) => true,
            Some(Some(values)) => values.contains(&level_value),
            None => false,
        }
    }
}

/// The parameter a GRIB2 message is ingested as (see [`IngestionFilter::select`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Selection<'a> {
    /// Parameter name the dataset is stored under.
    pub name: &'a str,
    /// Lower is better among messages competing for the same dataset.
    pub preference: Preference,
    /// Valid range of the parameter AT THIS LEVEL (the config block that matched), `None`
    /// when that block has none.
    pub valid_range: Option<ValidRange>,
    /// Units of the matched config block ("unknown" when not given).
    pub units: &'a str,
    /// `downsample:` of the matched block (`mean`, `max`, `min`, `nearest`), as written.
    pub downsample: Option<&'a str>,
    /// Level name to store the dataset under when the block's matching level entry names a
    /// second fixed surface (`layer_to:`); `None` = the message's own level description.
    pub level_name: Option<&'a str>,
}

/// Ingestion filter built from model configuration.
///
/// Determines which parameter/level combinations should be ingested,
/// and provides valid_range for converting sentinel values to NaN.
/// Built from the `parameters` section of model YAML config files.
#[derive(Debug, Clone, Default)]
pub struct IngestionFilter {
    /// Map: (parameter_name, level_code) → LevelFilter
    filters: HashMap<(String, u8), LevelFilter>,
    /// Every parameter block in config order, for [`select`](Self::select).
    entries: Vec<ParameterEntry>,
    /// Map: parameter_name → ValidRange for sentinel value conversion.
    /// Values outside valid_range are converted to NaN during ingestion.
    valid_ranges: HashMap<String, ValidRange>,
    /// Map: parameter_name → units string (e.g., "K", "%", "m/s").
    units: HashMap<String, String>,
    /// Take each message's own forecast lead time (hour and minute) from the GRIB2 product
    /// definition instead of one hour from the file name. Needed by sub-hourly files, where one
    /// file holds several lead times of the same parameter. Off for every other model: their
    /// accumulation/average templates put something else in the same octets.
    lead_time_from_messages: bool,
}

impl IngestionFilter {
    /// Create a new empty ingestion filter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Check if a parameter/level combination should be ingested.
    ///
    /// Returns `true` if:
    /// - The parameter name and level type are in the filter, AND
    /// - Either no specific values are required, OR the level_value is in the allowed set
    ///
    /// Returns `false` if the parameter/level combination is not defined in the config.
    pub fn should_ingest(&self, param: &str, level_type: u8, level_value: u32) -> bool {
        match self.filters.get(&(param.to_string(), level_type)) {
            Some(filter) => match &filter.allowed_values {
                Some(values) => values.contains(&level_value),
                None => true, // No specific values = accept all
            },
            None => false, // Not in filter = don't ingest
        }
    }

    /// Decide which configured parameter, if any, a GRIB2 message is.
    ///
    /// A message is identified by its GRIB2 code, its level, its product kind (deterministic,
    /// probability, percentile, ensemble statistic) and its statistical time range, never by
    /// code and level alone: a probability is not ingested under a deterministic parameter's
    /// name, and a parameter with a `time_range:` only takes the window it names.
    ///
    /// Several messages of one file can be the same parameter and level (GFS carries two
    /// `APCP:surface` accumulations, the 6-hourly bucket and the run total). The caller keeps
    /// the one with the lowest [`Preference`], and on a tie the first in the file.
    pub fn select(
        &self,
        code: (u8, u8, u8),
        level_type: u8,
        level_value: u32,
        product: &ProductKind,
        time_range: Option<&StatisticalRange>,
    ) -> Option<Selection<'_>> {
        self.select_layer(code, level_type, level_value, None, product, time_range)
    }

    /// [`select`](Self::select) for a message whose second fixed surface is known:
    /// `second_level` = (type, encoded value) of a LAYER's second surface, `None` for a
    /// level. A config level entry with `layer_to:` matches only that layer, and the
    /// selection then carries the level name to store ([`Selection::level_name`]); entries
    /// without `layer_to` match as they always did, by the first surface alone.
    pub fn select_layer(
        &self,
        code: (u8, u8, u8),
        level_type: u8,
        level_value: u32,
        second_level: Option<(u8, u32)>,
        product: &ProductKind,
        time_range: Option<&StatisticalRange>,
    ) -> Option<Selection<'_>> {
        let mut best: Option<Selection<'_>> = None;
        for entry in &self.entries {
            if !entry.codes.contains(&code) {
                continue;
            }
            let Some(level_match) = entry.match_level(level_type, level_value, second_level) else {
                continue;
            };
            let Some(product_rank) = entry.product.rank(product) else {
                continue;
            };
            let preference = match (entry.time_range, time_range) {
                (Some(wanted), got) => {
                    if !wanted.matches(got) {
                        continue;
                    }
                    Preference {
                        product: product_rank,
                        statistical: got.is_some(),
                        shorter_by_minutes: 0,
                    }
                }
                (None, None) => Preference {
                    product: product_rank,
                    statistical: false,
                    shorter_by_minutes: 0,
                },
                (None, Some(range)) => Preference {
                    product: product_rank,
                    statistical: true,
                    shorter_by_minutes: u32::MAX - range.length_minutes(),
                },
            };
            if best.is_none_or(|b| preference < b.preference) {
                best = Some(Selection {
                    name: &entry.name,
                    preference,
                    valid_range: entry.valid_range,
                    units: entry.units.as_deref().unwrap_or("unknown"),
                    downsample: entry.downsample.as_deref(),
                    level_name: match level_match {
                        LevelMatch::Layer(name) => Some(name),
                        LevelMatch::Level => None,
                    },
                });
            }
        }
        best
    }

    /// Get the valid range for a parameter by NAME alone.
    ///
    /// A name can be configured in several blocks with different levels and ranges; this
    /// returns the range of the LAST block of that name and is only right for parameters
    /// configured once (the NetCDF models). GRIB2 ingestion uses the range of the block that
    /// matched the message's level: [`Selection::valid_range`] /
    /// [`valid_range_at`](Self::valid_range_at).
    ///
    /// Returns `None` if no valid_range is configured (which should be treated as an error
    /// since valid_range is now required for all parameters).
    pub fn get_valid_range(&self, param: &str) -> Option<ValidRange> {
        self.valid_ranges.get(param).copied()
    }

    /// The valid range of `param` at one level: that of the first config block of that name
    /// which lists the level. GFS `TMP` is [150, 350] K at 2 m and on pressure levels and
    /// [220, 330] K at the surface; keyed by name alone, the surface block's range masked
    /// every stratospheric temperature below 220 K.
    pub fn valid_range_at(
        &self,
        param: &str,
        level_type: u8,
        level_value: u32,
    ) -> Option<ValidRange> {
        self.entries
            .iter()
            .find(|e| e.name == param && e.accepts_level(level_type, level_value))
            .and_then(|e| e.valid_range)
    }

    /// Get the units for a parameter.
    ///
    /// Returns the configured units string (e.g., "K", "%", "m/s").
    /// Returns "unknown" if no units are configured.
    pub fn get_units(&self, param: &str) -> &str {
        self.units
            .get(param)
            .map(|s| s.as_str())
            .unwrap_or("unknown")
    }

    /// Whether each message's own lead time (not the file name's hour) labels its dataset.
    pub fn lead_time_from_messages(&self) -> bool {
        self.lead_time_from_messages
    }

    /// Returns true if this filter has any parameters defined.
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Number of parameter/level type combinations in the filter.
    pub fn len(&self) -> usize {
        self.filters.len()
    }

    /// Insert or merge a filter entry for a parameter/level combination.
    ///
    /// If an entry already exists for this (param, level_code) pair, the allowed_values
    /// are merged together. This allows multiple level definitions with the same
    /// level_code but different values (e.g., multiple isobaric levels).
    fn insert(&mut self, param: String, level_code: u8, filter: LevelFilter) {
        let key = (param, level_code);
        if let Some(existing) = self.filters.get_mut(&key) {
            // Merge allowed_values
            match (&mut existing.allowed_values, filter.allowed_values) {
                (Some(existing_values), Some(new_values)) => {
                    // Merge the new values into existing set
                    existing_values.extend(new_values);
                }
                (None, Some(new_values)) => {
                    // Existing accepts all, new has specific values - stay permissive
                    // Actually, this shouldn't happen in practice
                    existing.allowed_values = Some(new_values);
                }
                (Some(_), None) => {
                    // Existing has specific values, new accepts all - stay permissive
                    existing.allowed_values = None;
                }
                (None, None) => {
                    // Both accept all - no change needed
                }
            }
        } else {
            // No existing entry, just insert
            self.filters.insert(key, filter);
        }
    }

    /// Set the valid range for a parameter.
    fn set_valid_range(&mut self, param: String, range: ValidRange) {
        self.valid_ranges.insert(param, range);
    }

    /// Set the units for a parameter.
    fn set_units(&mut self, param: String, units: String) {
        self.units.insert(param, units);
    }
}

impl TimeRangeSelector {
    /// Whether a message's statistical time range (`None` = instantaneous) is this window.
    fn matches(&self, range: Option<&StatisticalRange>) -> bool {
        match (self.window, range) {
            (WindowSelector::Instantaneous, None) => true,
            (WindowSelector::Instantaneous, Some(_)) => false,
            (_, None) => false,
            (window, Some(r)) => {
                if self.process.is_some_and(|p| p != r.process) {
                    return false;
                }
                match window {
                    WindowSelector::Hours(h) => r.length_minutes() == h * 60,
                    WindowSelector::RunTotal => r.start_minutes == 0,
                    WindowSelector::Bucket(h) => {
                        let step = h * 60;
                        r.end_minutes > r.start_minutes
                            && r.start_minutes == (r.end_minutes - 1) / step * step
                    }
                    WindowSelector::Instantaneous => false,
                }
            }
        }
    }

    /// Parse `time_range: { type: accumulation, hours: 6 }` /
    /// `{ type: accumulation, window: run_total }` /
    /// `{ type: accumulation, window: bucket, hours: 6 }` / `{ type: instantaneous }`.
    fn from_yaml(value: &serde_yaml::Value) -> Result<Self, String> {
        let kind = value
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or("time_range needs a 'type'")?;
        let process = match kind {
            "instantaneous" => {
                return Ok(Self {
                    process: None,
                    window: WindowSelector::Instantaneous,
                })
            }
            "average" => 0,
            "accumulation" => 1,
            "maximum" => 2,
            "minimum" => 3,
            other => {
                return Err(format!(
                    "unknown time_range type '{other}' (accumulation, average, maximum, \
                     minimum or instantaneous)"
                ))
            }
        };
        let hours = value
            .get("hours")
            .map(|h| {
                h.as_u64()
                    .filter(|h| *h > 0 && *h <= 10_000)
                    .map(|h| h as u32)
                    .ok_or("time_range hours must be a positive whole number")
            })
            .transpose()?;
        let window = match (hours, value.get("window").map(|w| w.as_str())) {
            (Some(h), None) => WindowSelector::Hours(h),
            (None, Some(Some("run_total"))) => WindowSelector::RunTotal,
            (Some(h), Some(Some("bucket"))) => WindowSelector::Bucket(h),
            (None, Some(Some("bucket"))) => {
                return Err("time_range window 'bucket' needs 'hours'".to_string())
            }
            (Some(_), Some(Some("run_total"))) => {
                return Err("time_range window 'run_total' takes no 'hours'".to_string())
            }
            (_, Some(other)) => {
                return Err(format!(
                    "unknown time_range window {other:?} (run_total or bucket)"
                ))
            }
            (None, None) => {
                return Err("time_range needs 'hours' and/or 'window'".to_string());
            }
        };
        Ok(Self {
            process: Some(process),
            window,
        })
    }
}

impl ProductSelector {
    /// Parse `product_kind: { type: probability, above: 0.254 }` / `{ type: probability, below: X }`
    /// / `{ type: probability, at_least: 5, below: 7 }` (the range `[5, 7)`)
    /// / `{ type: percentile, value: 50 }` / `{ type: ensemble_spread }` /
    /// `{ type: deterministic }`.
    fn from_yaml(value: &serde_yaml::Value) -> Result<Self, String> {
        let kind = value
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or("product_kind needs a 'type'")?;
        match kind {
            "deterministic" => Ok(Self::Deterministic),
            "ensemble_spread" => Ok(Self::EnsembleSpread),
            "percentile" => value
                .get("value")
                .and_then(|v| v.as_u64())
                .filter(|v| *v <= 100)
                .map(|v| Self::Percentile(v as u8))
                .ok_or_else(|| "percentile product needs 'value' (0-100)".to_string()),
            "probability" => {
                let num = |key: &str| value.get(key).and_then(|v| v.as_f64());
                match (num("above"), num("at_least"), num("below")) {
                    (Some(t), None, None) => Ok(Self::ProbabilityAbove(t)),
                    (None, None, Some(t)) => Ok(Self::ProbabilityBelow(t)),
                    (None, Some(lower), Some(upper)) if lower < upper => {
                        Ok(Self::ProbabilityBetween(lower, upper))
                    }
                    _ => Err(
                        "probability product needs exactly one of 'above' or 'below', or \
                         'at_least' with a larger 'below' (a range)"
                            .to_string(),
                    ),
                }
            }
            other => Err(format!(
                "unknown product_kind type '{other}' (deterministic, probability, percentile or \
                 ensemble_spread)"
            )),
        }
    }
}

// ============================================================================
// Ingestion Filter Builder
// ============================================================================

/// Build an ingestion filter from a model's YAML configuration.
///
/// This reads the `parameters` section from the model's config file and builds
/// a filter that determines which parameter/level combinations to ingest.
///
/// # Errors
///
/// Returns an error (and logs a CRITICAL message) if:
/// - The model config file does not exist
/// - The YAML is invalid or malformed
/// - No parameters are defined in the config
///
/// Callers should treat errors as fatal startup errors.
///
/// # Example
///
/// ```text
/// let filter = build_filter_for_model("gfs")?;
/// if filter.should_ingest("TMP", 103, 2) {
///     // Ingest 2m temperature
/// }
/// ```
pub fn build_filter_for_model(model: &str) -> Result<Arc<IngestionFilter>, IngestionError> {
    let config_path = get_models_dir().join(format!("{}.yaml", model));

    if !config_path.exists() {
        error!(
            model = %model,
            path = ?config_path,
            "CRITICAL: Model configuration file not found. Ingestion cannot proceed. \
             Please ensure the model config exists at the expected path."
        );
        return Err(IngestionError::InvalidConfig(format!(
            "Model config not found: {}. Expected at {:?}",
            model, config_path
        )));
    }

    let mut filter = IngestionFilter::new();
    load_filter_from_config(&config_path, &mut filter).map_err(|e| {
        error!(
            model = %model,
            path = ?config_path,
            error = %e,
            "CRITICAL: Failed to load model configuration. Ingestion cannot proceed."
        );
        e
    })?;

    if filter.is_empty() {
        error!(
            model = %model,
            path = ?config_path,
            "CRITICAL: Model config has no parameters defined for ingestion. \
             Add parameters to the 'parameters' section in the config file."
        );
        return Err(IngestionError::InvalidConfig(format!(
            "Model {} has no parameters defined for ingestion in {:?}",
            model, config_path
        )));
    }

    debug!(
        model = %model,
        parameter_level_combos = filter.len(),
        "Built ingestion filter for model"
    );

    Ok(Arc::new(filter))
}

/// Keys of a `parameters:` entry of a model config that some service reads. A key outside
/// this list is almost certainly a typo (`acumulation`, `time_rnage`) and is logged: the
/// loader reads raw YAML, so it would otherwise be ignored without a trace.
const PARAMETER_KEYS: &[&str] = &[
    "name",
    "description",
    "grib2",
    "fallback_grib2",
    "levels",
    "units",
    "display_units",
    "conversion",
    "valid_range",
    "downsample",
    "accumulation",
    "time_range",
    "product_kind",
    "idx_name",
    "cf_name",
    "band",
    "requires",
    "renderer",
    "product",
    "fallback_product",
    "file",
];

/// Keys of a `levels:` entry (see [`PARAMETER_KEYS`]).
const LEVEL_KEYS: &[&str] = &[
    "type",
    "level_code",
    "value",
    "values",
    "display",
    "display_template",
    "idx_level",
    "layer_to",
];

/// The keys of a YAML mapping that are not in `known`.
fn unknown_keys(mapping: &serde_yaml::Value, known: &[&str]) -> Vec<String> {
    mapping
        .as_mapping()
        .map(|m| {
            m.keys()
                .filter_map(|k| k.as_str())
                .filter(|k| !known.contains(k))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Load ingestion filter criteria from a model config file.
fn load_filter_from_config(
    path: &Path,
    filter: &mut IngestionFilter,
) -> Result<(), IngestionError> {
    let contents = fs::read_to_string(path)
        .map_err(|e| IngestionError::InvalidConfig(format!("Cannot read {:?}: {}", path, e)))?;

    let yaml: serde_yaml::Value = serde_yaml::from_str(&contents)
        .map_err(|e| IngestionError::InvalidConfig(format!("Invalid YAML in {:?}: {}", path, e)))?;

    let parameters = yaml
        .get("parameters")
        .and_then(|p| p.as_sequence())
        .ok_or_else(|| {
            IngestionError::InvalidConfig(format!("Missing 'parameters' section in {:?}", path))
        })?;

    // `ingest: { lead_time_from_messages: true }` opts a model into per-message lead times
    filter.lead_time_from_messages = match yaml
        .get("ingest")
        .and_then(|i| i.get("lead_time_from_messages"))
    {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            IngestionError::InvalidConfig(format!(
                "ingest.lead_time_from_messages in {path:?} must be true or false, not {v:?}"
            ))
        })?,
    };

    // Track parameters missing valid_range for error reporting
    let mut missing_valid_range: Vec<String> = Vec::new();

    for param in parameters {
        let name = match param.get("name").and_then(|n| n.as_str()) {
            Some(n) => n.to_string(),
            None => continue, // Skip entries without a name
        };

        // Parse valid_range: [min, max] - required for sentinel value conversion
        for key in unknown_keys(param, PARAMETER_KEYS) {
            warn!(parameter = %name, key = %key, config = ?path, "Unknown key in a parameter of the model config (ignored)");
        }
        let mut entry_valid_range = None;
        if let Some(valid_range) = param.get("valid_range") {
            // present but unreadable is an error: without it nothing would be masked
            let bounds = valid_range
                .as_sequence()
                .filter(|s| s.len() == 2)
                .and_then(|s| Some((s[0].as_f64()?, s[1].as_f64()?)))
                .filter(|(min, max)| min <= max)
                .ok_or_else(|| {
                    IngestionError::InvalidConfig(format!(
                        "Parameter {name} in {path:?}: valid_range {valid_range:?} is not \
                         [min, max]"
                    ))
                })?;
            let range = ValidRange::new(bounds.0 as f32, bounds.1 as f32);
            entry_valid_range = Some(range);
            filter.set_valid_range(name.clone(), range);
        } else {
            // Track missing valid_range (only add once per param name)
            if !missing_valid_range.contains(&name) {
                missing_valid_range.push(name.clone());
            }
        }

        // Parse units string (e.g., "K", "%", "m/s")
        let entry_units = param
            .get("units")
            .and_then(|u| u.as_str())
            .map(str::to_string);
        if let Some(units) = &entry_units {
            filter.set_units(name.clone(), units.clone());
        }

        let levels = match param.get("levels").and_then(|l| l.as_sequence()) {
            Some(l) => l,
            None => continue, // Skip parameters without levels defined
        };

        // What `select` needs to tell this parameter from another with the same GRIB2 code
        let grib_code = |key: &str| {
            param.get(key).map(|g| {
                let n = |k: &str| g.get(k).and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                (n("discipline"), n("category"), n("number"))
            })
        };
        let codes: Vec<(u8, u8, u8)> = [grib_code("grib2"), grib_code("fallback_grib2")]
            .into_iter()
            .flatten()
            .collect();
        let selector_error = |key: &str, e: String| {
            IngestionError::InvalidConfig(format!("Parameter {name} in {path:?}: {key}: {e}"))
        };
        let time_range = param
            .get("time_range")
            .map(TimeRangeSelector::from_yaml)
            .transpose()
            .map_err(|e| selector_error("time_range", e))?;
        let product = param
            .get("product_kind")
            .map(ProductSelector::from_yaml)
            .transpose()
            .map_err(|e| selector_error("product_kind", e))?
            .unwrap_or(ProductSelector::Deterministic);
        let mut entry_levels: HashMap<u8, Option<HashSet<u32>>> = HashMap::new();
        let mut entry_layers: Vec<LayerEntry> = Vec::new();

        for level in levels {
            let level_error = |what: String| {
                IngestionError::InvalidConfig(format!("Parameter {name} in {path:?}: {what}"))
            };
            for key in unknown_keys(level, LEVEL_KEYS) {
                warn!(parameter = %name, key = %key, config = ?path, "Unknown key in a level entry of the model config (ignored)");
            }
            // A level value the loader cannot read must not silently widen the entry to
            // "every value of this level type" (`value: 0.5`, `value: "2"`, `values: [a]`)
            let whole = |v: &serde_yaml::Value| {
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| {
                        level_error(format!(
                            "level value {v:?} is not a non-negative whole number (the scaled \
                             value as encoded in the GRIB2 message)"
                        ))
                    })
            };
            let level_code = match level.get("level_code") {
                Some(code) => code
                    .as_u64()
                    .and_then(|c| u8::try_from(c).ok())
                    .ok_or_else(|| level_error(format!("level_code {code:?} is not 0-255")))?,
                // Levels without level_code are how non-GRIB parameters are written; on a
                // GRIB2 parameter the entry would simply never match
                None if codes.is_empty() => continue,
                None => return Err(level_error("a level entry has no level_code".to_string())),
            };

            // Check for single value or array of values
            let allowed_values = if let Some(value) = level.get("value") {
                // Single value: value: 2
                Some(HashSet::from([whole(value)?]))
            } else if let Some(values) = level.get("values") {
                // Array of values: values: [1000, 850, 500]
                let list = values
                    .as_sequence()
                    .filter(|l| !l.is_empty())
                    .ok_or_else(|| level_error("'values' must be a non-empty list".to_string()))?;
                Some(
                    list.iter()
                        .map(whole)
                        .collect::<Result<HashSet<u32>, _>>()?,
                )
            } else {
                // No value specified = accept all values for this level type
                None
            };

            // `layer_to: { level_code, value }`: the entry is the LAYER from its own surface to
            // this second one and matches only messages with that second fixed surface. It is
            // stored under its `display`, so that the level name says it is a layer.
            if let Some(layer_to) = level.get("layer_to") {
                let to_code = layer_to
                    .get("level_code")
                    .and_then(|c| c.as_u64())
                    .and_then(|c| u8::try_from(c).ok())
                    .ok_or_else(|| {
                        level_error(format!("layer_to {layer_to:?} needs a level_code (0-255)"))
                    })?;
                let to_value =
                    whole(layer_to.get("value").ok_or_else(|| {
                        level_error(format!("layer_to {layer_to:?} needs a value"))
                    })?)?;
                let display = level
                    .get("display")
                    .and_then(|d| d.as_str())
                    .filter(|d| !d.trim().is_empty() && !d.contains("{value"))
                    .ok_or_else(|| {
                        level_error(
                            "a level entry with layer_to needs a literal 'display': it is the \
                             level name the layer is stored under"
                                .to_string(),
                        )
                    })?;
                entry_layers.push(LayerEntry {
                    level_code,
                    values: allowed_values,
                    to: (to_code, to_value),
                    name: display.to_string(),
                });
                continue;
            }

            // Same merge rule as `insert`: a value-less level accepts every value
            match (entry_levels.get_mut(&level_code), &allowed_values) {
                (Some(Some(existing)), Some(new)) => existing.extend(new.iter().copied()),
                (Some(existing), None) => *existing = None,
                (Some(None), Some(_)) => {}
                (None, _) => {
                    entry_levels.insert(level_code, allowed_values.clone());
                }
            }
            filter.insert(name.clone(), level_code, LevelFilter { allowed_values });
        }

        if !codes.is_empty() && (!entry_levels.is_empty() || !entry_layers.is_empty()) {
            filter.entries.push(ParameterEntry {
                name: name.clone(),
                codes,
                levels: entry_levels,
                layers: entry_layers,
                product,
                time_range,
                valid_range: entry_valid_range,
                units: entry_units,
                downsample: param
                    .get("downsample")
                    .and_then(|d| d.as_str())
                    .map(str::to_string),
            });
        }
    }

    // Fail if any parameters are missing valid_range
    if !missing_valid_range.is_empty() {
        return Err(IngestionError::InvalidConfig(format!(
            "Parameters missing required 'valid_range' in {:?}: {}. \
             Add valid_range: [min, max] to each parameter for sentinel value handling.",
            path,
            missing_valid_range.join(", ")
        )));
    }

    Ok(())
}

// ============================================================================
// GRIB2 Tables Builder
// ============================================================================

/// Get the models config directory path.
///
/// Checks CONFIG_DIR environment variable first, falls back to "config/models".
fn get_models_dir() -> PathBuf {
    if let Ok(config_dir) = env::var("CONFIG_DIR") {
        PathBuf::from(config_dir).join("models")
    } else {
        PathBuf::from("config/models")
    }
}

/// Build Grib2Tables from all model configuration files in config/models/.
///
/// This reads all .yaml files in the models directory and extracts:
/// - Parameter mappings from `grib2: {discipline, category, number}` to parameter names
/// - Level mappings from `level_code` to display text (with {value} templates)
///
/// The config directory can be overridden via the CONFIG_DIR environment variable.
///
/// Returns an Arc-wrapped tables instance suitable for sharing across readers.
pub fn build_tables_from_configs() -> Arc<Grib2Tables> {
    let mut tables = Grib2Tables::new();
    let models_dir = get_models_dir();

    if !models_dir.exists() {
        warn!(path = ?models_dir, "Models config directory not found, using empty tables");
        return Arc::new(tables);
    }

    // Track seen parameters to avoid duplicates
    let mut seen_params: HashMap<(u8, u8, u8), String> = HashMap::new();
    let mut seen_levels: HashMap<u8, LevelDescription> = HashMap::new();
    let mut seen_level_values: HashMap<(u8, u32), String> = HashMap::new();

    // Read all model YAML files
    if let Ok(entries) = fs::read_dir(models_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("yaml") {
                if let Err(e) = load_model_config(
                    &path,
                    &mut seen_params,
                    &mut seen_levels,
                    &mut seen_level_values,
                ) {
                    warn!(path = ?path, error = %e, "Failed to load model config");
                }
            }
        }
    }

    // Add all collected mappings to tables
    for ((discipline, category, number), name) in seen_params {
        tables.add_parameter(discipline, category, number, name);
    }
    for (level_type, description) in seen_levels {
        tables.add_level(level_type, description);
    }
    for ((level_type, value), description) in seen_level_values {
        tables.add_level_value(level_type, value, description);
    }

    debug!(
        parameters = tables.parameter_count(),
        levels = tables.level_count(),
        "Built GRIB2 tables from model configs"
    );

    Arc::new(tables)
}

/// Load parameter and level mappings from a single model config file.
///
/// Level descriptions are collected two ways:
/// - `level_values`: one text per (level code, value) for every entry that names its value(s).
///   This is what labels an ingested message, so `UGRD` at 103/10 is "10 m above ground" even
///   though `TMP` at 103/2 ("2 m above ground") comes first in the file.
/// - `levels`: one text per level code, for messages whose value has no entry of its own. Only a
///   `{value}` template or the display of an entry WITHOUT a value may serve a whole level
///   type; a literal such as "2 m above ground" describes that one value and nothing else.
fn load_model_config(
    path: &Path,
    params: &mut HashMap<(u8, u8, u8), String>,
    levels: &mut HashMap<u8, LevelDescription>,
    level_values: &mut HashMap<(u8, u32), String>,
) -> anyhow::Result<()> {
    let contents = fs::read_to_string(path)?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;

    // Extract parameters array
    if let Some(parameters) = yaml.get("parameters").and_then(|p| p.as_sequence()) {
        for param in parameters {
            // Get parameter name
            let name = match param.get("name").and_then(|n| n.as_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };

            // Get grib2 codes
            if let Some(grib2) = param.get("grib2") {
                let discipline = grib2
                    .get("discipline")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u8;
                let category = grib2.get("category").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                let number = grib2.get("number").and_then(|v| v.as_u64()).unwrap_or(0) as u8;

                // Only add if not already seen (first config wins)
                params
                    .entry((discipline, category, number))
                    .or_insert(name.clone());
            }

            // A second GRIB2 code that means the same parameter. MRMS Pass1 and Pass2 hourly
            // QPE are the same quantity under different parameter numbers (30 vs 37); a file
            // whose code is not mapped is ingested as nothing at all.
            if let Some(grib2) = param.get("fallback_grib2") {
                let code = |key: &str| grib2.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                params
                    .entry((code("discipline"), code("category"), code("number")))
                    .or_insert(name.clone());
            }

            // Extract level definitions
            if let Some(param_levels) = param.get("levels").and_then(|l| l.as_sequence()) {
                for level in param_levels {
                    // A layer entry (`layer_to:`) carries its own stored name through the
                    // ingestion filter; its display must not become the description of
                    // every message at its first surface ("surface").
                    if level.get("layer_to").is_some() {
                        continue;
                    }
                    if let Some(level_code) = level.get("level_code").and_then(|v| v.as_u64()) {
                        let level_code = level_code as u8;

                        // Get display text - check both "display" and "display_template" fields
                        let display_text = level
                            .get("display")
                            .and_then(|d| d.as_str())
                            .or_else(|| level.get("display_template").and_then(|d| d.as_str()));
                        let Some(display) = display_text else {
                            continue;
                        };

                        // Check for any template placeholder ({value}, {value_mb}, etc.)
                        let is_template = display.contains("{value");
                        let description = if is_template {
                            LevelDescription::Template(display.to_string())
                        } else {
                            LevelDescription::Static(display.to_string())
                        };

                        // The value(s) this entry is about, read exactly as the ingestion
                        // filter reads them.
                        let mut values: Vec<u32> = Vec::new();
                        if let Some(v) = level.get("value").and_then(|v| v.as_u64()) {
                            values.push(v as u32);
                        } else if let Some(vs) = level.get("values").and_then(|v| v.as_sequence()) {
                            values.extend(vs.iter().filter_map(|v| v.as_u64()).map(|v| v as u32));
                        }
                        for value in &values {
                            // First entry for a (code, value) wins
                            level_values
                                .entry((level_code, *value))
                                .or_insert_with(|| description.format(*value));
                        }

                        // Per-code description: first eligible entry wins
                        if (is_template || values.is_empty()) && !levels.contains_key(&level_code) {
                            levels.insert(level_code, description);
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

/// Build tables for a specific model only.
///
/// This is useful when you know which model you're processing and want
/// to avoid loading configs for other models.
///
/// The config directory can be overridden via the CONFIG_DIR environment variable.
pub fn build_tables_for_model(model: &str) -> Arc<Grib2Tables> {
    let mut tables = Grib2Tables::new();
    let config_path = get_models_dir().join(format!("{}.yaml", model));

    if !config_path.exists() {
        debug!(model = %model, path = ?config_path, "Model config not found, using empty tables");
        return Arc::new(tables);
    }

    let mut params = HashMap::new();
    let mut levels = HashMap::new();
    let mut level_values = HashMap::new();

    if let Err(e) = load_model_config(&config_path, &mut params, &mut levels, &mut level_values) {
        warn!(model = %model, error = %e, "Failed to load model config");
        return Arc::new(tables);
    }

    for ((discipline, category, number), name) in params {
        tables.add_parameter(discipline, category, number, name);
    }
    for (level_type, description) in levels {
        tables.add_level(level_type, description);
    }
    for ((level_type, value), description) in level_values {
        tables.add_level_value(level_type, value, description);
    }

    debug!(
        model = %model,
        parameters = tables.parameter_count(),
        levels = tables.level_count(),
        "Built GRIB2 tables for model"
    );

    Arc::new(tables)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn create_test_config(dir: &Path, name: &str, content: &str) {
        let path = dir.join(format!("{}.yaml", name));
        let mut file = fs::File::create(path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn a_fallback_grib2_code_maps_to_the_same_parameter() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: QPE_01H
    grib2: { discipline: 209, category: 6, number: 37 }
    fallback_grib2: { discipline: 209, category: 6, number: 30 }
    levels:
      - { type: height_above_msl, level_code: 102, display: "0 m above MSL" }
  - name: QPE_24H
    grib2: { discipline: 209, category: 6, number: 41 }
    levels:
      - { type: height_above_msl, level_code: 102, display: "0 m above MSL" }
"#;
        create_test_config(dir.path(), "qpe", config);
        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &dir.path().join("qpe.yaml"),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            params.get(&(209, 6, 37)).map(String::as_str),
            Some("QPE_01H")
        );
        assert_eq!(
            params.get(&(209, 6, 30)).map(String::as_str),
            Some("QPE_01H")
        );
        assert_eq!(
            params.get(&(209, 6, 41)).map(String::as_str),
            Some("QPE_24H")
        );
        assert_eq!(params.len(), 3, "no other codes appear");
    }

    #[test]
    fn test_load_model_config_basic() {
        let dir = tempdir().unwrap();
        let config = r#"
model:
  id: test
  name: "Test Model"

parameters:
  - name: TMP
    grib2:
      discipline: 0
      category: 0
      number: 0
    levels:
      - type: surface
        level_code: 1
        display: "surface"
      - type: height_above_ground
        level_code: 103
        display: "{value} m above ground"
  - name: UGRD
    grib2:
      discipline: 0
      category: 2
      number: 2
    levels:
      - type: height_above_ground
        level_code: 103
        display: "{value} m above ground"
"#;
        create_test_config(dir.path(), "test", config);

        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &dir.path().join("test.yaml"),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();

        // Check parameters
        assert_eq!(params.get(&(0, 0, 0)), Some(&"TMP".to_string()));
        assert_eq!(params.get(&(0, 2, 2)), Some(&"UGRD".to_string()));

        // Check levels
        assert!(levels.contains_key(&1));
        assert!(levels.contains_key(&103));
    }

    #[test]
    fn test_level_description_formats() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TEST
    grib2:
      discipline: 0
      category: 0
      number: 0
    levels:
      - level_code: 1
        display: "surface"
      - level_code: 100
        display: "{value} mb"
      - level_code: 200
        display: "entire atmosphere"
"#;
        create_test_config(dir.path(), "test", config);

        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &dir.path().join("test.yaml"),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();

        // Static level
        match levels.get(&1) {
            Some(LevelDescription::Static(s)) => assert_eq!(s, "surface"),
            _ => panic!("Expected static description for surface"),
        }

        // Template level
        match levels.get(&100) {
            Some(LevelDescription::Template(t)) => assert_eq!(t, "{value} mb"),
            _ => panic!("Expected template description for isobaric"),
        }

        // Static level
        match levels.get(&200) {
            Some(LevelDescription::Static(s)) => assert_eq!(s, "entire atmosphere"),
            _ => panic!("Expected static description for entire atmosphere"),
        }
    }

    #[test]
    fn test_missing_grib2_section() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    levels:
      - level_code: 1
        display: "surface"
"#;
        create_test_config(dir.path(), "test", config);

        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &dir.path().join("test.yaml"),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();

        // Parameter should not be added without grib2 section
        assert!(params.is_empty());
        // But level should still be extracted
        assert!(levels.contains_key(&1));
    }

    #[test]
    fn test_first_config_wins() {
        // When the same parameter code appears in multiple configs,
        // the first one processed should win. Since we can't control
        // file order in read_dir, we test this with a single config
        // containing duplicate entries.
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: FIRST
    grib2:
      discipline: 0
      category: 0
      number: 0
  - name: SECOND
    grib2:
      discipline: 0
      category: 0
      number: 0
"#;
        create_test_config(dir.path(), "test", config);

        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &dir.path().join("test.yaml"),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();

        // First entry should win
        assert_eq!(params.get(&(0, 0, 0)), Some(&"FIRST".to_string()));
    }

    // ========================================================================
    // Ingestion Filter Tests
    // ========================================================================

    #[test]
    fn test_ingestion_filter_should_ingest_single_value() {
        let mut filter = IngestionFilter::new();
        filter.insert(
            "TMP".to_string(),
            103,
            LevelFilter {
                allowed_values: Some(HashSet::from([2])),
            },
        );

        // Should accept 2m temperature
        assert!(filter.should_ingest("TMP", 103, 2));

        // Should reject 10m temperature (not in allowed values)
        assert!(!filter.should_ingest("TMP", 103, 10));

        // Should reject different level type
        assert!(!filter.should_ingest("TMP", 100, 2));
    }

    #[test]
    fn test_ingestion_filter_should_ingest_multiple_values() {
        let mut filter = IngestionFilter::new();
        filter.insert(
            "TMP".to_string(),
            100,
            LevelFilter {
                allowed_values: Some(HashSet::from([1000, 850, 500, 300])),
            },
        );

        // Should accept defined pressure levels
        assert!(filter.should_ingest("TMP", 100, 1000));
        assert!(filter.should_ingest("TMP", 100, 850));
        assert!(filter.should_ingest("TMP", 100, 500));
        assert!(filter.should_ingest("TMP", 100, 300));

        // Should reject undefined pressure levels
        assert!(!filter.should_ingest("TMP", 100, 925));
        assert!(!filter.should_ingest("TMP", 100, 700));
    }

    #[test]
    fn test_ingestion_filter_should_ingest_any_value() {
        let mut filter = IngestionFilter::new();
        filter.insert(
            "TCDC".to_string(),
            200,
            LevelFilter {
                allowed_values: None, // Accept all values
            },
        );

        // Should accept any value for this level type
        assert!(filter.should_ingest("TCDC", 200, 0));
        assert!(filter.should_ingest("TCDC", 200, 100));
        assert!(filter.should_ingest("TCDC", 200, 99999));

        // Should still reject different level type
        assert!(!filter.should_ingest("TCDC", 103, 0));
    }

    #[test]
    fn test_ingestion_filter_rejects_unknown_param() {
        let mut filter = IngestionFilter::new();
        filter.insert(
            "TMP".to_string(),
            103,
            LevelFilter {
                allowed_values: Some(HashSet::from([2])),
            },
        );

        // Should reject unknown parameter
        assert!(!filter.should_ingest("UNKNOWN", 103, 2));
        assert!(!filter.should_ingest("UGRD", 103, 10));
    }

    #[test]
    fn test_ingestion_filter_is_empty() {
        let filter = IngestionFilter::new();
        assert!(filter.is_empty());
        assert_eq!(filter.len(), 0);

        let mut filter2 = IngestionFilter::new();
        filter2.insert(
            "TMP".to_string(),
            103,
            LevelFilter {
                allowed_values: None,
            },
        );
        assert!(!filter2.is_empty());
        assert_eq!(filter2.len(), 1);
    }

    #[test]
    fn test_load_filter_from_config_single_value() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    levels:
      - level_code: 103
        value: 2
        display: "2 m above ground"
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        assert!(filter.should_ingest("TMP", 103, 2));
        assert!(!filter.should_ingest("TMP", 103, 10));

        // Also check valid_range was parsed
        let range = filter.get_valid_range("TMP").unwrap();
        assert_eq!(range.min, 150.0);
        assert_eq!(range.max, 350.0);
    }

    #[test]
    fn test_load_filter_from_config_multiple_values() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    levels:
      - level_code: 100
        values: [1000, 850, 500, 300]
        display_template: "{value} mb"
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        assert!(filter.should_ingest("TMP", 100, 1000));
        assert!(filter.should_ingest("TMP", 100, 850));
        assert!(filter.should_ingest("TMP", 100, 500));
        assert!(filter.should_ingest("TMP", 100, 300));
        assert!(!filter.should_ingest("TMP", 100, 925)); // Not in list
    }

    #[test]
    fn test_load_filter_from_config_no_value_accepts_all() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TCDC
    valid_range: [0, 100]
    levels:
      - level_code: 200
        display: "entire atmosphere"
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        // Should accept any value when no value/values specified
        assert!(filter.should_ingest("TCDC", 200, 0));
        assert!(filter.should_ingest("TCDC", 200, 12345));
    }

    #[test]
    fn test_load_filter_from_config_multiple_params() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    levels:
      - level_code: 103
        value: 2
  - name: UGRD
    valid_range: [-200, 200]
    levels:
      - level_code: 103
        value: 10
  - name: VGRD
    valid_range: [-200, 200]
    levels:
      - level_code: 103
        value: 10
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        assert!(filter.should_ingest("TMP", 103, 2));
        assert!(filter.should_ingest("UGRD", 103, 10));
        assert!(filter.should_ingest("VGRD", 103, 10));
        assert!(!filter.should_ingest("TMP", 103, 10)); // Wrong value
        assert!(!filter.should_ingest("UGRD", 103, 2)); // Wrong value
    }

    #[test]
    fn test_load_filter_missing_parameters_section() {
        let dir = tempdir().unwrap();
        let config = r#"
model:
  id: test
  name: "Test Model"
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        let result = load_filter_from_config(&dir.path().join("test.yaml"), &mut filter);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, IngestionError::InvalidConfig(_)));
    }

    #[test]
    fn test_load_filter_invalid_yaml() {
        let dir = tempdir().unwrap();
        let config = "this is not valid yaml: [";
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        let result = load_filter_from_config(&dir.path().join("test.yaml"), &mut filter);

        assert!(result.is_err());
    }

    #[test]
    fn test_load_filter_param_without_levels_skipped() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    description: "Temperature without levels"
  - name: UGRD
    valid_range: [-200, 200]
    levels:
      - level_code: 103
        value: 10
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        // TMP should not be in filter (no levels)
        assert!(!filter.should_ingest("TMP", 103, 2));
        // UGRD should be in filter
        assert!(filter.should_ingest("UGRD", 103, 10));
    }

    #[test]
    fn test_load_filter_level_without_level_code_skipped() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    levels:
      - type: surface
        display: "surface"
      - level_code: 103
        value: 2
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        // Only level_code: 103 should be in filter
        assert!(filter.should_ingest("TMP", 103, 2));
        assert_eq!(filter.len(), 1);
    }

    #[test]
    fn test_load_filter_missing_valid_range_fails() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    levels:
      - level_code: 103
        value: 2
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        let result = load_filter_from_config(&dir.path().join("test.yaml"), &mut filter);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, IngestionError::InvalidConfig(_)));
        // Verify the error message mentions TMP
        let err_msg = format!("{}", err);
        assert!(err_msg.contains("TMP"));
        assert!(err_msg.contains("valid_range"));
    }

    // ------------------------------------------------------------------
    // select(): product kind and time window are part of a parameter's identity (WX-108)
    // ------------------------------------------------------------------

    fn filter_from(config: &str) -> Result<IngestionFilter, IngestionError> {
        let dir = tempdir().unwrap();
        create_test_config(dir.path(), "m", config);
        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("m.yaml"), &mut filter)?;
        Ok(filter)
    }

    fn range(process: u8, start_h: u32, end_h: u32) -> StatisticalRange {
        StatisticalRange {
            process,
            start_minutes: start_h * 60,
            end_minutes: end_h * 60,
            time_ranges: 1,
        }
    }

    const SELECT_CONFIG: &str = r#"
parameters:
  - name: TCDC
    grib2: { discipline: 0, category: 6, number: 1 }
    levels: [{ level_code: 10, display: "entire atmosphere" }]
    valid_range: [0, 100]
  - name: APCP01
    grib2: { discipline: 0, category: 1, number: 8 }
    time_range: { type: accumulation, hours: 1 }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 200]
  - name: APCP06
    grib2: { discipline: 0, category: 1, number: 8 }
    time_range: { type: accumulation, hours: 6 }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 500]
  - name: POP06
    grib2: { discipline: 0, category: 1, number: 8 }
    time_range: { type: accumulation, hours: 6 }
    product_kind: { type: probability, above: 0.254 }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 100]
  - name: TOTAL
    grib2: { discipline: 0, category: 1, number: 9 }
    time_range: { type: accumulation, window: run_total }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 500]
  - name: BUCKET
    grib2: { discipline: 0, category: 1, number: 10 }
    time_range: { type: accumulation, window: bucket, hours: 6 }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 500]
  - name: ANY
    grib2: { discipline: 0, category: 1, number: 11 }
    levels: [{ level_code: 1, display: "surface" }]
    valid_range: [0, 500]
  - name: TMP_SD
    grib2: { discipline: 0, category: 0, number: 0 }
    product_kind: { type: ensemble_spread }
    levels: [{ level_code: 103, value: 2, display: "2 m above ground" }]
    valid_range: [0, 50]
  - name: TMP
    grib2: { discipline: 0, category: 0, number: 0 }
    levels: [{ level_code: 103, value: 2, display: "2 m above ground" }]
    valid_range: [150, 350]
"#;

    #[test]
    fn select_tells_parameters_with_one_grib2_code_apart_by_window_and_product() {
        let f = filter_from(SELECT_CONFIG).unwrap();
        let det = ProductKind::Deterministic;
        let prob = ProductKind::Probability {
            probability_type: 1,
            lower_limit: f64::NAN,
            upper_limit: 0.254,
        };
        let name = |product: &ProductKind, r: Option<StatisticalRange>| {
            f.select((0, 1, 8), 1, 0, product, r.as_ref())
                .map(|s| s.name.to_string())
        };
        assert_eq!(name(&det, Some(range(1, 5, 6))).as_deref(), Some("APCP01"));
        assert_eq!(name(&det, Some(range(1, 0, 6))).as_deref(), Some("APCP06"));
        assert_eq!(name(&prob, Some(range(1, 0, 6))).as_deref(), Some("POP06"));
        // a probability is never an amount; no POP01 is configured, so nothing takes it
        assert_eq!(name(&prob, Some(range(1, 5, 6))), None);
        // other windows, other statistics, an instantaneous field: not configured
        assert_eq!(name(&det, Some(range(1, 3, 6))), None);
        assert_eq!(name(&det, Some(range(0, 5, 6))), None, "an average");
        assert_eq!(name(&det, None), None);
        // another threshold is another product
        let prob_1in = ProductKind::Probability {
            probability_type: 1,
            lower_limit: f64::NAN,
            upper_limit: 25.4,
        };
        assert_eq!(name(&prob_1in, Some(range(1, 0, 6))), None);
        // percentiles and single ensemble members are never the quantity either
        assert_eq!(
            name(
                &ProductKind::Percentile { percentile: 50 },
                Some(range(1, 0, 6))
            ),
            None
        );
        assert_eq!(
            name(
                &ProductKind::EnsembleMember {
                    member_type: 3,
                    number: 5
                },
                Some(range(1, 0, 6))
            ),
            None
        );
    }

    #[test]
    fn select_keeps_the_spread_out_of_the_deterministic_parameter() {
        let f = filter_from(SELECT_CONFIG).unwrap();
        let name = |product: &ProductKind| {
            f.select((0, 0, 0), 103, 2, product, None)
                .map(|s| s.name.to_string())
        };
        assert_eq!(name(&ProductKind::Deterministic).as_deref(), Some("TMP"));
        assert_eq!(
            name(&ProductKind::DerivedEnsemble { derived_type: 2 }).as_deref(),
            Some("TMP_SD")
        );
        // The ensemble mean is the quantity itself, but a deterministic field is preferred
        let mean = f
            .select(
                (0, 0, 0),
                103,
                2,
                &ProductKind::DerivedEnsemble { derived_type: 0 },
                None,
            )
            .unwrap();
        let det = f
            .select((0, 0, 0), 103, 2, &ProductKind::Deterministic, None)
            .unwrap();
        assert_eq!(mean.name, "TMP");
        assert!(det.preference < mean.preference);
        // level still matters
        assert_eq!(
            f.select((0, 0, 0), 103, 10, &ProductKind::Deterministic, None),
            None
        );
    }

    #[test]
    fn select_run_total_and_bucket_windows() {
        let f = filter_from(SELECT_CONFIG).unwrap();
        let det = ProductKind::Deterministic;
        let total = |s, e| {
            f.select((0, 1, 9), 1, 0, &det, Some(&range(1, s, e)))
                .is_some()
        };
        assert!(total(0, 3) && total(0, 9) && total(0, 384));
        assert!(!total(6, 9) && !total(5, 6));
        // GFS's first APCP message: the bucket since the last multiple of 6 h
        let bucket = |s, e| {
            f.select((0, 1, 10), 1, 0, &det, Some(&range(1, s, e)))
                .is_some()
        };
        for (s, e) in [
            (0, 1),
            (0, 3),
            (0, 6),
            (6, 7),
            (6, 9),
            (6, 12),
            (12, 13),
            (120, 123),
        ] {
            assert!(bucket(s, e), "{s}-{e} is a 6-hourly bucket");
        }
        for (s, e) in [(0, 7), (0, 9), (0, 12), (5, 6), (3, 6), (117, 123)] {
            assert!(!bucket(s, e), "{s}-{e} is not a 6-hourly bucket");
        }
    }

    #[test]
    fn without_a_time_range_the_default_is_instantaneous_then_the_longest_window() {
        let f = filter_from(SELECT_CONFIG).unwrap();
        let det = ProductKind::Deterministic;
        // TCDC: GFS has an instantaneous message and a 0-6 hour average
        let pref = |code, lt, r: Option<StatisticalRange>| {
            f.select(code, lt, 0, &det, r.as_ref()).unwrap().preference
        };
        assert!(pref((0, 6, 1), 10, None) < pref((0, 6, 1), 10, Some(range(0, 0, 6))));
        // no instantaneous message: the longest window wins, whatever the order
        let long = pref((0, 1, 11), 1, Some(range(1, 0, 9)));
        let short = pref((0, 1, 11), 1, Some(range(1, 6, 9)));
        assert!(long < short);
        // equal windows compare equal: the caller keeps the first in the file
        assert_eq!(long, pref((0, 1, 11), 1, Some(range(1, 0, 9))));
    }

    #[test]
    fn an_unknown_time_range_or_product_is_a_config_error_not_ignored() {
        let with = |extra: &str| {
            filter_from(&format!(
                "parameters:\n  - name: X\n    grib2: {{ discipline: 0, category: 1, number: 8 }}\n    {extra}\n    levels: [{{ level_code: 1, display: surface }}]\n    valid_range: [0, 1]\n"
            ))
        };
        assert!(with("time_range: { type: accumulation, hours: 6 }").is_ok());
        assert!(with("time_range: { type: accumulation, window: run_total }").is_ok());
        assert!(with("time_range: { type: accumulation, window: bucket, hours: 6 }").is_ok());
        assert!(with("time_range: { type: instantaneous }").is_ok());
        assert!(with("product_kind: { type: probability, above: 0.254 }").is_ok());
        assert!(with("product_kind: { type: probability, at_least: 5, below: 7 }").is_ok());
        assert!(with("product_kind: { type: percentile, value: 50 }").is_ok());
        for bad in [
            "time_range: { type: accumulated, hours: 6 }",
            "time_range: { type: accumulation }",
            "time_range: { type: accumulation, hours: 0 }",
            "time_range: { type: accumulation, hours: six }",
            "time_range: { type: accumulation, window: total }",
            "time_range: { type: accumulation, window: bucket }",
            "time_range: { hours: 6 }",
            "product_kind: { type: probability }",
            "product_kind: { type: probability, above: 1, below: 2 }",
            "product_kind: { type: probability, at_least: 1 }",
            "product_kind: { type: probability, at_least: 2, below: 1 }",
            "product_kind: { type: probability, above: 0, at_least: 1, below: 2 }",
            "product_kind: { type: prob, above: 1 }",
            "product_kind: { type: percentile }",
        ] {
            let err = with(bad).expect_err(bad).to_string();
            assert!(err.contains("Parameter X"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_level_entry_with_layer_to_matches_only_that_layer_and_names_it() {
        // WX-120
        let filter = filter_from(
            r#"
parameters:
  - name: HLCY
    grib2: { discipline: 0, category: 7, number: 8 }
    valid_range: [-5000, 5000]
    levels:
      - { level_code: 103, value: 3000, layer_to: { level_code: 103, value: 0 }, display: "3000-0 m above ground" }
      - { level_code: 103, value: 1000, layer_to: { level_code: 103, value: 0 }, display: "1000-0 m above ground" }
  - name: TMP
    grib2: { discipline: 0, category: 0, number: 0 }
    valid_range: [150, 350]
    levels:
      - { level_code: 103, value: 3000, display: "3000 m above ground" }
  - name: TSOIL
    grib2: { discipline: 2, category: 0, number: 2 }
    valid_range: [200, 350]
    levels:
      - { level_code: 106, value: 0, display: "0-10 cm below ground" }
"#,
        )
        .unwrap();
        let det = ProductKind::Deterministic;
        let pick = |code, level: (u8, u32), second| {
            filter
                .select_layer(code, level.0, level.1, second, &det, None)
                .map(|s| (s.name, s.level_name))
        };
        // the layer entry: only with its second surface, stored under its display
        let hlcy = (0, 7, 8);
        assert_eq!(
            pick(hlcy, (103, 3000), Some((103, 0))),
            Some(("HLCY", Some("3000-0 m above ground")))
        );
        assert_eq!(
            pick(hlcy, (103, 1000), Some((103, 0))),
            Some(("HLCY", Some("1000-0 m above ground")))
        );
        assert_eq!(
            pick(hlcy, (103, 3000), None),
            None,
            "a level, not the layer"
        );
        assert_eq!(pick(hlcy, (103, 3000), Some((103, 1000))), None);
        assert_eq!(pick(hlcy, (103, 2000), Some((103, 0))), None);
        // `select` (no second surface known) never returns a layer entry
        assert!(filter.select(hlcy, 103, 3000, &det, None).is_none());
        // entries WITHOUT layer_to match exactly as before: by the first surface alone,
        // level or layer, and keep the message's own level description
        let tmp = (0, 0, 0);
        assert_eq!(pick(tmp, (103, 3000), None), Some(("TMP", None)));
        assert_eq!(pick(tmp, (103, 3000), Some((103, 0))), Some(("TMP", None)));
        let tsoil = (2, 0, 2);
        assert_eq!(
            pick(tsoil, (106, 0), Some((106, 10))),
            Some(("TSOIL", None))
        );
        assert_eq!(pick(tsoil, (106, 0), None), Some(("TSOIL", None)));

        // a layer entry must be complete, and must name what it is stored as
        let with = |level: &str| {
            filter_from(&format!(
                "parameters:\n  - name: X\n    grib2: {{ discipline: 0, category: 2, number: 1 }}\n    valid_range: [0, 1]\n    levels:\n      - {level}\n"
            ))
        };
        assert!(with("{ level_code: 1, layer_to: { level_code: 103, value: 610 }, display: \"surface - 610 m above ground\" }").is_ok());
        for bad in [
            "{ level_code: 1, layer_to: { level_code: 103, value: 610 } }",
            "{ level_code: 1, layer_to: { level_code: 103 }, display: layer }",
            "{ level_code: 1, layer_to: { value: 610 }, display: layer }",
            "{ level_code: 1, layer_to: { level_code: 103, value: 0.5 }, display: layer }",
            "{ level_code: 1, layer_to: 610, display: layer }",
            "{ level_code: 1, layer_to: { level_code: 103, value: 610 }, display: \"{value} m\" }",
        ] {
            let err = with(bad).expect_err(bad).to_string();
            assert!(err.contains("Parameter X"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_layer_entry_does_not_rename_the_level_type_of_its_first_surface() {
        // WX-120: "surface - 610 m above ground" must not become the description of every
        // surface message, nor of surface value 0
        let dir = tempfile::tempdir().unwrap();
        create_test_config(
            dir.path(),
            "layers",
            r#"
parameters:
  - name: LLWS
    grib2: { discipline: 0, category: 2, number: 1 }
    levels:
      - { level_code: 1, layer_to: { level_code: 103, value: 610 }, display: "surface - 610 m above ground" }
  - name: PRES
    grib2: { discipline: 0, category: 3, number: 0 }
    levels:
      - { level_code: 1, display: "surface" }
"#,
        );
        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        let mut level_values = HashMap::new();
        load_model_config(
            &dir.path().join("layers.yaml"),
            &mut params,
            &mut levels,
            &mut level_values,
        )
        .unwrap();
        assert_eq!(levels.len(), 1);
        assert!(
            matches!(levels.get(&1), Some(LevelDescription::Static(s)) if s == "surface"),
            "{levels:?}"
        );
        assert!(level_values.is_empty(), "{level_values:?}");
    }

    #[test]
    fn test_valid_range_is_valid() {
        let range = ValidRange::new(0.0, 100.0);
        assert!(range.is_valid(0.0));
        assert!(range.is_valid(50.0));
        assert!(range.is_valid(100.0));
        assert!(!range.is_valid(-1.0));
        assert!(!range.is_valid(101.0));
        assert!(!range.is_valid(-999.0)); // Sentinel value
    }

    #[test]
    fn test_valid_range_negative_range() {
        // CIN is typically negative
        let range = ValidRange::new(-1000.0, 0.0);
        assert!(range.is_valid(-500.0));
        assert!(range.is_valid(-1000.0));
        assert!(range.is_valid(0.0));
        assert!(!range.is_valid(-1001.0));
        assert!(!range.is_valid(1.0));
    }

    #[test]
    fn test_load_filter_with_units() {
        let dir = tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    valid_range: [150, 350]
    units: "K"
    levels:
      - level_code: 103
        value: 2
  - name: RH
    valid_range: [0, 100]
    units: "%"
    levels:
      - level_code: 103
        value: 2
  - name: WIND
    valid_range: [0, 100]
    levels:
      - level_code: 103
        value: 10
"#;
        create_test_config(dir.path(), "test", config);

        let mut filter = IngestionFilter::new();
        load_filter_from_config(&dir.path().join("test.yaml"), &mut filter).unwrap();

        // Check units are correctly parsed
        assert_eq!(filter.get_units("TMP"), "K");
        assert_eq!(filter.get_units("RH"), "%");
        // Parameter without units should return "unknown"
        assert_eq!(filter.get_units("WIND"), "unknown");
        // Unknown parameter should also return "unknown"
        assert_eq!(filter.get_units("UNKNOWN"), "unknown");
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use tempfile::tempdir;

    fn create_test_config(dir: &Path, name: &str, content: &str) {
        fs::write(dir.join(format!("{name}.yaml")), content).unwrap();
    }

    #[test]
    fn test_hrrr_filter_from_real_config() {
        // This test uses the actual HRRR config file
        std::env::set_var("CONFIG_DIR", "../../config");

        let filter = build_filter_for_model("hrrr").expect("Should load HRRR config");

        // Check isobaric levels for TMP (100 = isobaric level code)
        // Values are in Pascals: 100000, 92500, 85000, 70000, 50000, 30000, 25000
        println!("Testing TMP isobaric levels...");
        assert!(
            filter.should_ingest("TMP", 100, 100000),
            "TMP at 1000 mb (100000 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 92500),
            "TMP at 925 mb (92500 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 85000),
            "TMP at 850 mb (85000 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 70000),
            "TMP at 700 mb (70000 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 50000),
            "TMP at 500 mb (50000 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 30000),
            "TMP at 300 mb (30000 Pa)"
        );
        assert!(
            filter.should_ingest("TMP", 100, 25000),
            "TMP at 250 mb (25000 Pa)"
        );

        // Check height_above_ground levels for TMP (103 = height above ground)
        println!("Testing TMP height above ground...");
        assert!(filter.should_ingest("TMP", 103, 2), "TMP at 2m");

        // Check that invalid levels are rejected
        assert!(
            !filter.should_ingest("TMP", 100, 80000),
            "TMP at invalid 800 mb"
        );

        // Check UGRD/VGRD at 10m (height above ground)
        println!("Testing UGRD/VGRD at 10m...");
        assert!(filter.should_ingest("UGRD", 103, 10), "UGRD at 10m");
        assert!(filter.should_ingest("VGRD", 103, 10), "VGRD at 10m");

        // REFC and TCDC are GRIB2 level type 10 ("entire atmosphere") in real HRRR messages. This
        // test used to assert level 200 (a different level, used by PWAT), i.e. it pinned the very
        // bug that made the filter reject every real REFC/TCDC message.
        println!("Testing REFC at entire atmosphere (level type 10)...");
        assert!(
            filter.should_ingest("REFC", 10, 0),
            "REFC at entire atmosphere"
        );
        assert!(
            !filter.should_ingest("REFC", 200, 0),
            "REFC is not level 200"
        );

        println!("Testing TCDC at entire atmosphere (level type 10)...");
        assert!(
            filter.should_ingest("TCDC", 10, 0),
            "TCDC at entire atmosphere"
        );
        assert!(
            !filter.should_ingest("TCDC", 200, 0),
            "TCDC is not level 200"
        );

        println!("All HRRR filter tests passed!");
    }

    #[test]
    fn test_units_from_real_config() {
        // This test uses the actual HRRR config file
        std::env::set_var("CONFIG_DIR", "../../config");

        let filter = build_filter_for_model("hrrr").expect("Should load HRRR config");

        // Check units for various parameters
        assert_eq!(
            filter.get_units("TMP"),
            "K",
            "Temperature should be in Kelvin"
        );
        assert_eq!(
            filter.get_units("RH"),
            "%",
            "Relative humidity should be in percent"
        );
        assert_eq!(filter.get_units("UGRD"), "m/s", "U-wind should be in m/s");
        assert_eq!(filter.get_units("VGRD"), "m/s", "V-wind should be in m/s");
        assert_eq!(
            filter.get_units("LCDC"),
            "%",
            "Low cloud cover should be in percent"
        );
        assert_eq!(
            filter.get_units("MCDC"),
            "%",
            "Medium cloud cover should be in percent"
        );
        assert_eq!(
            filter.get_units("HCDC"),
            "%",
            "High cloud cover should be in percent"
        );
        assert_eq!(
            filter.get_units("PWAT"),
            "kg/m^2",
            "Precipitable water should be in kg/m^2"
        );
        assert_eq!(
            filter.get_units("PRES"),
            "Pa",
            "Pressure should be in Pascals"
        );
        assert_eq!(
            filter.get_units("VIS"),
            "m",
            "Visibility should be in meters"
        );

        // Unknown parameter should return "unknown"
        assert_eq!(filter.get_units("UNKNOWN_PARAM"), "unknown");

        println!("All units tests passed!");
    }
    // ------------------------------------------------------------------
    // The real HRRR / MRMS configs: the level codes and GRIB numbers of real messages
    // ------------------------------------------------------------------

    fn real_models_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models")
    }

    fn real_filter(model: &str) -> IngestionFilter {
        let mut filter = IngestionFilter::new();
        load_filter_from_config(
            &real_models_dir().join(format!("{model}.yaml")),
            &mut filter,
        )
        .unwrap();
        filter
    }

    type RealTables = (HashMap<(u8, u8, u8), String>, HashMap<u8, LevelDescription>);

    fn real_tables(model: &str) -> RealTables {
        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        load_model_config(
            &real_models_dir().join(format!("{model}.yaml")),
            &mut params,
            &mut levels,
            &mut HashMap::new(),
        )
        .unwrap();
        (params, levels)
    }

    #[test]
    fn hrrr_composite_reflectivity_and_cloud_cover_are_accepted_at_level_type_10() {
        // Real wrfprs messages: REFC (0,16,196) and TCDC (0,6,1) are level type 10. The config said
        // 200, which is a different level (PWAT/COLMD/AOTK use it), so every message was dropped.
        let f = real_filter("hrrr");
        for p in ["REFC", "TCDC"] {
            assert!(f.should_ingest(p, 10, 0), "{p} at level type 10");
            assert!(
                !f.should_ingest(p, 200, 0),
                "{p} must not be keyed to level 200"
            );
        }
        // ... while the level-200 parameters keep working next to them
        assert!(f.should_ingest("PWAT", 200, 0));
    }

    #[test]
    fn only_the_subhourly_model_takes_its_lead_time_from_each_message() {
        // wrfsubhf files hold four lead times of every parameter, so each message must carry its
        // own; for every other model the octets in question mean something else (accumulation and
        // average templates), so switching it on there would mislabel their grids
        let dir = real_models_dir();
        let mut on = Vec::new();
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let mut filter = IngestionFilter::new();
            // observation/static configs without GRIB parameters are not loadable as filters
            if load_filter_from_config(&path, &mut filter).is_err() {
                continue;
            }
            checked += 1;
            if filter.lead_time_from_messages() {
                on.push(path.file_stem().unwrap().to_string_lossy().to_string());
            }
        }
        assert!(checked > 5, "only {checked} model configs loaded");
        assert_eq!(on, ["hrrr-subh"]);
    }

    #[test]
    fn hrrr_subh_ingests_reflectivity_rate_and_precipitation_type() {
        let f = real_filter("hrrr-subh");
        assert!(f.lead_time_from_messages());
        assert!(f.should_ingest("REFC", 10, 0), "REFC is level type 10");
        assert!(!f.should_ingest("REFC", 200, 0));
        for p in ["PRATE", "CRAIN", "CSNOW", "CFRZR", "CICEP"] {
            assert!(f.should_ingest(p, 1, 0), "{p} at the surface");
            assert!(f.get_valid_range(p).is_some(), "{p} valid_range");
        }
        // the sub-hourly file has dozens more; only the configured ones are kept
        assert!(!f.should_ingest("VIS", 1, 0));
        assert!(!f.should_ingest("TMP", 103, 2));
        let (params, _) = real_tables("hrrr-subh");
        assert_eq!(params.get(&(0, 16, 196)).map(String::as_str), Some("REFC"));
        assert_eq!(params.get(&(0, 1, 7)).map(String::as_str), Some("PRATE"));
    }

    #[test]
    fn hrrr_sea_level_pressure_is_mslma_not_prmsl() {
        let f = real_filter("hrrr");
        assert!(f.should_ingest("MSLMA", 101, 0));
        assert!(!f.should_ingest("PRMSL", 101, 0), "HRRR publishes no PRMSL");
        let (params, _) = real_tables("hrrr");
        assert_eq!(params.get(&(0, 3, 198)).map(String::as_str), Some("MSLMA"));
        assert_eq!(
            params.get(&(0, 3, 1)),
            None,
            "(0,3,1) is PRMSL, not an HRRR message"
        );
        assert_eq!(params.get(&(0, 16, 196)).map(String::as_str), Some("REFC"));
        assert_eq!(params.get(&(0, 6, 1)).map(String::as_str), Some("TCDC"));
        assert!(f.get_valid_range("MSLMA").is_some());
    }

    #[test]
    fn hrrr_level_type_10_is_described_as_the_entire_atmosphere() {
        let (_, levels) = real_tables("hrrr");
        assert_eq!(
            levels.get(&10).map(|d| d.format(0)).as_deref(),
            Some("entire atmosphere")
        );
        assert_eq!(
            levels.get(&101).map(|d| d.format(0)).as_deref(),
            Some("mean sea level")
        );
    }

    #[test]
    fn mrms_precipitation_type_and_hail_size_match_the_real_messages() {
        // Real granules: PrecipFlag (209,6,0) at 0 m, MESH (209,3,28) at 500 m, both level type 102.
        let f = real_filter("mrms");
        assert!(f.should_ingest("PRECIP_FLAG", 102, 0));
        assert!(
            !f.should_ingest("PRECIP_FLAG", 102, 500),
            "PrecipFlag is a 0 m product"
        );
        assert!(f.should_ingest("MESH", 102, 500));
        assert!(!f.should_ingest("MESH", 102, 0), "MESH is a 500 m product");
        // the radar products are untouched
        assert!(f.should_ingest("REFL", 102, 0));
        assert!(f.should_ingest("PRECIP_RATE", 102, 0));
        let (params, _) = real_tables("mrms");
        assert_eq!(
            params.get(&(209, 6, 0)).map(String::as_str),
            Some("PRECIP_FLAG")
        );
        assert_eq!(params.get(&(209, 3, 28)).map(String::as_str), Some("MESH"));
        // QPE moved to its own model; it must not be ingested by `mrms` any more
        assert!(!f.should_ingest("QPE_01H", 102, 0));
    }

    #[test]
    fn mrms_precipitation_type_keeps_no_coverage_out_and_hail_size_keeps_no_hail() {
        let f = real_filter("mrms");
        let flag = f.get_valid_range("PRECIP_FLAG").unwrap();
        assert!(
            !flag.is_valid(-3.0),
            "-3 = outside radar coverage must become null"
        );
        assert!(flag.is_valid(0.0) && flag.is_valid(96.0));
        let mesh = f.get_valid_range("MESH").unwrap();
        assert!(
            !mesh.is_valid(-3.0),
            "-3 = outside radar coverage must become null"
        );
        assert!(mesh.is_valid(-1.0), "-1 = covered, no hail, is kept");
        assert!(mesh.is_valid(19.3));
    }

    #[test]
    fn the_mrms_level_description_names_the_real_height_of_each_product() {
        // One description per level code serves every MRMS parameter, so it is a template: the 0 m
        // products keep the exact label they have always had, MESH (500 m) is not mislabelled "0 m".
        let (_, levels) = real_tables("mrms");
        let d = levels.get(&102).expect("level 102");
        assert_eq!(d.format(0), "0 m above MSL");
        assert_eq!(d.format(500), "500 m above MSL");
    }

    #[test]
    fn gfs_temperature_valid_range_follows_the_level() {
        // WX-109: gfs.yaml has three TMP blocks: 2 m [150, 350], pressure levels [150, 350]
        // and surface [220, 330]. The range was keyed by name, the last block won, and every
        // TMP below 220 K (the whole tropical tropopause and winter stratosphere at
        // 100-10 mb, about 180-219 K) was turned into NaN.
        let f = real_filter("gfs");
        let at = |level_type, value| f.valid_range_at("TMP", level_type, value).unwrap();
        for pa in [10000, 7000, 5000, 3000, 2000, 1000, 50000, 100000] {
            let r = at(100, pa);
            assert_eq!((r.min, r.max), (150.0, 350.0), "TMP at {pa} Pa");
            assert!(r.is_valid(195.0), "195 K at {pa} Pa is a real temperature");
        }
        let two_m = at(103, 2);
        assert_eq!((two_m.min, two_m.max), (150.0, 350.0));
        assert!(two_m.is_valid(215.0), "-58 C at 2 m happens in Siberia");
        let surface = at(1, 0);
        assert_eq!((surface.min, surface.max), (220.0, 330.0));
        // and what select() hands the ingester for a real identity is the same range
        let sel = f
            .select((0, 0, 0), 100, 1000, &ProductKind::Deterministic, None)
            .unwrap();
        assert_eq!(sel.name, "TMP");
        assert_eq!(sel.valid_range, Some(ValidRange::new(150.0, 350.0)));
        assert_eq!(sel.units, "K");
        // a level that is not configured has no range
        assert!(f.valid_range_at("TMP", 100, 12345).is_none());
        // What ingestion used before: the name-keyed lookup, i.e. the last TMP block (surface)
        let by_name = f.get_valid_range("TMP").unwrap();
        assert_eq!((by_name.min, by_name.max), (220.0, 330.0));
        assert!(!by_name.is_valid(195.0));
    }

    #[test]
    fn a_level_value_the_loader_cannot_read_is_an_error_not_every_value() {
        // WX-126: `value: 0.5` used to be dropped, which widened the entry to every value
        // of the level type; a level without level_code on a GRIB2 parameter never matched
        let load = |body: &str| {
            let dir = tempdir().unwrap();
            let config = format!(
                "parameters:\n  - name: TMP\n    grib2: {{ discipline: 0, category: 0, number: 0 }}\n    valid_range: [150, 350]\n{body}"
            );
            create_test_config(dir.path(), "test", &config);
            let mut filter = IngestionFilter::new();
            load_filter_from_config(&dir.path().join("test.yaml"), &mut filter)
                .map(|_| filter)
                .map_err(|e| e.to_string())
        };
        let ok = load("    levels:\n      - { level_code: 103, value: 2 }\n").unwrap();
        assert!(ok.should_ingest("TMP", 103, 2) && !ok.should_ingest("TMP", 103, 10));
        for (body, why) in [
            (
                "    levels:\n      - { level_code: 103, value: 0.5 }\n",
                "whole number",
            ),
            (
                "    levels:\n      - { level_code: 103, value: \"2\" }\n",
                "whole number",
            ),
            (
                "    levels:\n      - { level_code: 100, values: [50000, 850.5] }\n",
                "whole number",
            ),
            (
                "    levels:\n      - { level_code: 100, values: [] }\n",
                "non-empty",
            ),
            (
                "    levels:\n      - { level_code: 100, values: 500 }\n",
                "non-empty",
            ),
            (
                "    levels:\n      - { level_code: 999, value: 2 }\n",
                "0-255",
            ),
            (
                "    levels:\n      - { type: surface, display: surface }\n",
                "no level_code",
            ),
        ] {
            let err = load(body).expect_err(body);
            assert!(err.contains(why), "{body}: {err}");
        }
        // a malformed valid_range is an error too (it used to mean "no range")
        let dir = tempdir().unwrap();
        for range in ["[150]", "[350, 150]", "[a, b]", "150"] {
            let config = format!(
                "parameters:\n  - name: TMP\n    valid_range: {range}\n    levels:\n      - {{ level_code: 1 }}\n"
            );
            create_test_config(dir.path(), "test", &config);
            let err =
                load_filter_from_config(&dir.path().join("test.yaml"), &mut IngestionFilter::new())
                    .expect_err(range)
                    .to_string();
            assert!(err.contains("valid_range"), "{range}: {err}");
        }
        create_test_config(
            dir.path(),
            "test",
            "ingest: { lead_time_from_messages: yes please }\nparameters: []\n",
        );
        assert!(load_filter_from_config(
            &dir.path().join("test.yaml"),
            &mut IngestionFilter::new()
        )
        .is_err());
    }

    #[test]
    fn no_real_model_config_has_a_key_the_loader_does_not_know() {
        // The loader warns about unknown keys; this keeps PARAMETER_KEYS / LEVEL_KEYS in
        // step with the configs, so that a warning in production means a typo.
        assert_eq!(
            unknown_keys(
                &serde_yaml::from_str("{ name: X, acumulation: true, time_rnage: {} }").unwrap(),
                PARAMETER_KEYS
            ),
            ["acumulation", "time_rnage"]
        );
        let mut unknown = Vec::new();
        for entry in fs::read_dir(real_models_dir()).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("yaml") {
                continue;
            }
            let yaml: serde_yaml::Value =
                serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let Some(parameters) = yaml.get("parameters").and_then(|p| p.as_sequence()) else {
                continue;
            };
            for param in parameters {
                for key in unknown_keys(param, PARAMETER_KEYS) {
                    unknown.push(format!(
                        "{:?}: parameter key '{key}'",
                        path.file_name().unwrap()
                    ));
                }
                for level in param
                    .get("levels")
                    .and_then(|l| l.as_sequence())
                    .into_iter()
                    .flatten()
                {
                    for key in unknown_keys(level, LEVEL_KEYS) {
                        unknown.push(format!(
                            "{:?}: level key '{key}'",
                            path.file_name().unwrap()
                        ));
                    }
                }
            }
        }
        unknown.sort();
        unknown.dedup();
        assert!(unknown.is_empty(), "{unknown:#?}");
    }

    #[test]
    fn no_model_gives_one_parameter_name_two_ranges_at_the_same_level() {
        // The per-level range comes from the first block that lists the level; a second
        // block of the same name at the same level with another range would be silently
        // ignored, so the configs must not contain one.
        for entry in fs::read_dir(real_models_dir()).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("yaml") {
                continue;
            }
            let mut f = IngestionFilter::new();
            if load_filter_from_config(&path, &mut f).is_err() {
                continue; // not a parameter config (no `parameters:` etc.)
            }
            for (i, a) in f.entries.iter().enumerate() {
                for b in &f.entries[i + 1..] {
                    if a.name != b.name
                        || a.product != b.product
                        || a.time_range != b.time_range
                        || a.valid_range == b.valid_range
                    {
                        continue;
                    }
                    for (code, values) in &a.levels {
                        let Some(other) = b.levels.get(code) else {
                            continue;
                        };
                        let overlap = match (values, other) {
                            (Some(x), Some(y)) => !x.is_disjoint(y),
                            _ => true,
                        };
                        assert!(
                            !overlap,
                            "{path:?}: {} has two valid_ranges at level code {code}",
                            a.name
                        );
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Isobaric levels are pascals in every model config
    // ------------------------------------------------------------------

    /// Every isobaric (`level_code: 100`) value a model config lists, as `(parameter, value)`.
    /// Both `value:` and `values:` are collected; the unit is whatever the file wrote.
    fn isobaric_values(yaml: &serde_yaml::Value) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let params = yaml.get("parameters").and_then(|p| p.as_sequence());
        for param in params.into_iter().flatten() {
            let name = param.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let levels = param.get("levels").and_then(|l| l.as_sequence());
            for level in levels.into_iter().flatten() {
                if level.get("level_code").and_then(|c| c.as_u64()) != Some(100) {
                    continue;
                }
                let single = level.get("value").and_then(|v| v.as_u64());
                let list = level.get("values").and_then(|v| v.as_sequence());
                let list = list.into_iter().flatten().filter_map(|v| v.as_u64());
                out.extend(
                    single
                        .into_iter()
                        .chain(list)
                        .map(|v| (name.to_string(), v)),
                );
            }
        }
        out
    }

    /// The offenders in one config text: values that cannot be pascals of a pressure level.
    /// A level is whole millibars, so its pascal value is a multiple of 100 and at least 100.
    fn non_pascal_isobaric_values(config_text: &str) -> Vec<(String, u64)> {
        let yaml: serde_yaml::Value = serde_yaml::from_str(config_text).unwrap();
        isobaric_values(&yaml)
            .into_iter()
            .filter(|(_, v)| *v < 100 || v % 100 != 0)
            .collect()
    }

    #[test]
    fn the_guard_rejects_the_millibar_scale_gfs_config_that_shipped() {
        // gfs.yaml listed `values: [1000, 975, 950, ...]` meaning millibars, but the ingester
        // compares them with the GRIB2 level value, which is pascals: 1000 matched 10 mb and 975,
        // 850, 70 ... matched no level at all. This is that file's shape; the guard must refuse it.
        let old = r#"
parameters:
  - name: TMP
    levels:
      - type: isobaric
        level_code: 100
        values: [1000, 975, 925, 850, 500, 70, 10]
        display_template: "{value} mb"
"#;
        let bad = non_pascal_isobaric_values(old);
        let bad_values: Vec<u64> = bad.iter().map(|(_, v)| *v).collect();
        // 1000 and 500 are multiples of 100, so alone they would pass as 10 mb and 5 mb: it is the
        // rest of a millibar list (975, 925, 850, 70 ...) that gives it away
        assert_eq!(bad_values, [975, 925, 850, 70, 10]);
        // and a single `value:` in millibars is refused the same way
        let single =
            "parameters:\n  - name: RH\n    levels:\n      - level_code: 100\n        value: 850\n";
        assert_eq!(
            non_pascal_isobaric_values(single),
            [("RH".to_string(), 850)]
        );
        // pascals pass
        let ok = "parameters:\n  - name: RH\n    levels:\n      - level_code: 100\n        values: [100000, 85000, 1000]\n";
        assert!(non_pascal_isobaric_values(ok).is_empty());
    }

    #[test]
    fn isobaric_levels_in_every_model_config_are_pascals() {
        // The ingester matches `value`/`values` against the GRIB2 level value (pascals) and the
        // `{value_mb}` template divides by 100, exactly as HRRR writes `value: 85000 # 850 mb`.
        // A millibar number is not an error anywhere: it silently selects some other (usually
        // non-existent) level, or the wrong one labelled with the right name. Disabled models are
        // checked too, so a model cannot be re-enabled with the unit mistake still in it.
        let mut seen = 0;
        let mut offenders = Vec::new();
        for entry in fs::read_dir(real_models_dir()).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let yaml: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
            seen += isobaric_values(&yaml).len();
            for (param, v) in non_pascal_isobaric_values(&text) {
                offenders.push(format!(
                    "{}: {param} level_code 100 value {v}",
                    path.file_name().unwrap().to_string_lossy()
                ));
            }
        }
        assert!(
            seen > 100,
            "found only {seen} isobaric values: scan is broken"
        );
        assert!(
            offenders.is_empty(),
            "isobaric values must be pascals (850 mb = 85000), not millibars:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn every_isobaric_entry_in_the_gfs_config_carries_the_millibar_template() {
        // One description per level code serves a whole model and the first entry that has a
        // template wins, so each entry names `{value_mb}` itself rather than relying on order.
        let text = fs::read_to_string(real_models_dir().join("gfs.yaml")).unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        let mut n = 0;
        for param in yaml["parameters"].as_sequence().unwrap() {
            for level in param["levels"].as_sequence().unwrap() {
                if level["level_code"].as_u64() == Some(100) {
                    n += 1;
                    assert_eq!(
                        level["display_template"].as_str(),
                        Some("{value_mb} mb"),
                        "{} isobaric entry {:?}",
                        param["name"].as_str().unwrap(),
                        level
                    );
                }
            }
        }
        assert_eq!(n, 64, "TMP 17 + HGT 14 + UGRD 12 + VGRD 12 + RH 9");
    }

    #[test]
    fn gfs_500_mb_is_50000_pa_and_is_ingested_and_labelled_500_mb() {
        // GFS and HRRR now write isobaric levels the same way: 50000 Pa is 500 mb.
        let f = real_filter("gfs");
        for p in ["TMP", "HGT", "UGRD", "VGRD", "RH"] {
            assert!(f.should_ingest(p, 100, 50000), "{p} at 50000 Pa");
            assert!(
                !f.should_ingest(p, 100, 500),
                "{p}: 500 Pa is 5 mb, not wanted"
            );
        }
        let (_, levels) = real_tables("gfs");
        let d = levels.get(&100).expect("level 100");
        assert_eq!(d.format(50000), "500 mb");
        assert_eq!(d.format(100000), "1000 mb");
        assert_eq!(d.format(97500), "975 mb");
        assert_eq!(d.format(1000), "10 mb");
    }

    #[test]
    fn gfs_ten_millibars_is_no_longer_called_1000_mb() {
        // Production stored 10 mb temperature and height (~226 K, ~30,800 m) as "1000 mb", the
        // only isobaric rows GFS had. 1000 Pa is 10 mb and says so; 1000 mb is 100000 Pa.
        let f = real_filter("gfs");
        let (_, levels) = real_tables("gfs");
        let d = levels.get(&100).expect("level 100");
        assert_eq!(d.format(1000), "10 mb");
        assert_ne!(d.format(1000), "1000 mb");
        assert!(f.should_ingest("TMP", 100, 1000) && f.should_ingest("HGT", 100, 1000));
        // wind and humidity were never listed down to 10 mb, so 1000 Pa still is not ingested
        for p in ["UGRD", "VGRD", "RH"] {
            assert!(
                !f.should_ingest(p, 100, 1000),
                "{p} at 10 mb is not configured"
            );
        }
    }

    #[test]
    fn gfs_isobaric_levels_are_exactly_the_published_set() {
        // (parameter, levels in mb) as listed in config/models/gfs.yaml, in pascals there.
        let want: [(&str, &[u32]); 5] = [
            (
                "TMP",
                &[
                    1000, 975, 950, 925, 900, 850, 700, 500, 300, 250, 200, 100, 70, 50, 30, 20, 10,
                ],
            ),
            (
                "HGT",
                &[
                    1000, 925, 850, 700, 500, 300, 250, 200, 100, 70, 50, 30, 20, 10,
                ],
            ),
            (
                "UGRD",
                &[1000, 975, 950, 925, 900, 850, 700, 500, 300, 250, 200, 100],
            ),
            (
                "VGRD",
                &[1000, 975, 950, 925, 900, 850, 700, 500, 300, 250, 200, 100],
            ),
            ("RH", &[1000, 975, 950, 925, 900, 850, 700, 500, 300]),
        ];
        let f = real_filter("gfs");
        let (_, levels) = real_tables("gfs");
        let d = levels.get(&100).unwrap();
        for (param, mbs) in want {
            // every GRIB2 pressure GFS publishes (in pascals), 0.01 mb to 1000 mb
            let mut accepted = Vec::new();
            for pa in (1..=100_000u32).filter(|pa| pa % 100 == 0) {
                if f.should_ingest(param, 100, pa) {
                    accepted.push(pa / 100);
                }
            }
            accepted.sort_unstable_by(|a, b| b.cmp(a));
            assert_eq!(accepted, mbs, "{param}");
            for mb in mbs {
                assert_eq!(d.format(mb * 100), format!("{mb} mb"), "{param}");
            }
        }
    }

    // ------------------------------------------------------------------
    // HRRR simulated satellite (SBT124): GRIB2 discipline 3, the only parameter of that discipline
    // ------------------------------------------------------------------

    #[test]
    fn hrrr_simulated_infrared_is_accepted_at_level_type_8_in_both_hrrr_models() {
        // Real wrfprsf06 / wrfsubhf02 messages of 2026-11-04: discipline 3 (space products),
        // category 192, number 2, level type 8 ("top of atmosphere" in the .idx), Kelvin.
        for model in ["hrrr", "hrrr-subh"] {
            let f = real_filter(model);
            assert!(
                f.should_ingest("SBT124", 8, 0),
                "{model}: SBT124 at level 8"
            );
            for other in [10, 200, 1, 103] {
                assert!(
                    !f.should_ingest("SBT124", other, 0),
                    "{model}: SBT124 must not be keyed to level {other}"
                );
            }
            // the other three simulated bands NCEP publishes next to it are not taken
            for band in ["SBT123", "SBT113", "SBT114"] {
                assert!(!f.should_ingest(band, 8, 0), "{model}: {band}");
            }
            let range = f.get_valid_range("SBT124").expect("valid_range");
            assert!(range.is_valid(190.0) && range.is_valid(325.0), "{model}");
            assert!(!range.is_valid(179.0) && !range.is_valid(331.0), "{model}");
            assert_eq!(f.get_units("SBT124"), "K", "{model}");

            let (params, levels) = real_tables(model);
            assert_eq!(
                params.get(&(3, 192, 2)).map(String::as_str),
                Some("SBT124"),
                "{model}"
            );
            assert_eq!(
                levels.get(&8).map(|d| d.format(0)).as_deref(),
                Some("top of atmosphere"),
                "{model}"
            );
        }
        // the sub-hourly model still takes its lead time from each message, the hourly one does not
        assert!(real_filter("hrrr-subh").lead_time_from_messages());
        assert!(!real_filter("hrrr").lead_time_from_messages());
    }

    /// Tables for `model` from its real config, as `build_tables_for_model` makes them.
    fn real_grib2_tables(model: &str) -> Arc<Grib2Tables> {
        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        let mut level_values = HashMap::new();
        load_model_config(
            &real_models_dir().join(format!("{model}.yaml")),
            &mut params,
            &mut levels,
            &mut level_values,
        )
        .unwrap();
        let mut tables = Grib2Tables::new();
        for ((d, c, n), name) in params {
            tables.add_parameter(d, c, n, name);
        }
        for (level_type, description) in levels {
            tables.add_level(level_type, description);
        }
        for ((level_type, value), description) in level_values {
            tables.add_level_value(level_type, value, description);
        }
        Arc::new(tables)
    }

    #[test]
    fn ten_metre_wind_is_labelled_ten_metres_in_every_model() {
        // WX-107: GFS and NDFD listed "2 m above ground" first for level code 103 and every
        // 103 message, the 10 m wind included, was stored under that text.
        let gfs = real_grib2_tables("gfs");
        assert_eq!(gfs.get_level_description(103, 2), "2 m above ground");
        assert_eq!(gfs.get_level_description(103, 10), "10 m above ground");
        assert_eq!(gfs.get_level_description(100, 50000), "500 mb");
        assert_eq!(gfs.get_level_description(1, 0), "surface");
        let ndfd = real_grib2_tables("ndfd");
        assert_eq!(ndfd.get_level_description(103, 10), "10 m above ground");
        assert_eq!(ndfd.get_level_description(103, 2), "2 m above ground");
        let hrrr = real_grib2_tables("hrrr");
        assert_eq!(hrrr.get_level_description(103, 10), "10 m above ground");
        assert_eq!(hrrr.get_level_description(103, 2), "2 m above ground");
        // The NBM low-level wind shear is a LAYER from the surface (WX-120: it was configured
        // as the level 103/610 "0-2000 ft AGL", which no message has); its name comes from
        // the layer entry, and the surface keeps its description
        let nbm = real_grib2_tables("nbm-conus");
        assert_eq!(nbm.get_level_description(103, 610), "610 m above ground");
        assert_eq!(nbm.get_level_description(1, 0), "surface");
        assert_eq!(nbm.get_level_description(103, 10), "10 m above ground");
    }

    #[test]
    fn a_literal_display_with_a_value_never_describes_another_value() {
        let dir = tempfile::tempdir().unwrap();
        let config = r#"
parameters:
  - name: TMP
    grib2: { discipline: 0, category: 0, number: 0 }
    levels:
      - { level_code: 103, value: 2, display: "2 m above ground" }
      - { level_code: 1, display: "surface" }
  - name: UGRD
    grib2: { discipline: 0, category: 2, number: 2 }
    levels:
      - { level_code: 103, value: 10, display: "10 m above ground" }
      - { level_code: 100, values: [85000, 50000], display_template: "{value_mb} mb" }
"#;
        fs::write(dir.path().join("m.yaml"), config).unwrap();
        let mut params = HashMap::new();
        let mut levels = HashMap::new();
        let mut level_values = HashMap::new();
        load_model_config(
            &dir.path().join("m.yaml"),
            &mut params,
            &mut levels,
            &mut level_values,
        )
        .unwrap();
        assert_eq!(
            level_values.get(&(103, 2)).map(String::as_str),
            Some("2 m above ground")
        );
        assert_eq!(
            level_values.get(&(103, 10)).map(String::as_str),
            Some("10 m above ground")
        );
        assert_eq!(
            level_values.get(&(100, 85000)).map(String::as_str),
            Some("850 mb")
        );
        assert!(
            !levels.contains_key(&103),
            "a literal naming one value is not a description of level type 103"
        );
        assert!(levels.contains_key(&1) && levels.contains_key(&100));
    }

    /// The one message of a small fixture, read with the real config's tables.
    ///
    /// The fixtures are real SBT124 messages from NCEP's 12Z HRRR cycle of 2026-11-04, cut by
    /// wgrib2 to a 21 x 18 window of the 1799 x 1059 grid (i 450-470, j 655-672; four of its 378
    /// points are undefined in the message's bitmap) and repacked as template 5.3 with a bitmap,
    /// which is how NCEP writes them. The full messages are 1.7 MB each.
    fn read_fixture(model: &str, name: &str, dir: &str) -> grib2_parser::Grib2Message {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(dir)
            .join(name);
        let data = bytes::Bytes::from(std::fs::read(&path).unwrap());
        let mut reader = grib2_parser::Grib2Reader::new(data, real_grib2_tables(model));
        let msg = reader.next_message().unwrap().expect("one message");
        assert!(
            reader.next_message().unwrap().is_none(),
            "exactly one message"
        );
        msg
    }

    #[test]
    fn a_real_discipline_3_simulated_infrared_message_parses_and_decodes() {
        for (model, dir, name, lead_minutes) in [
            (
                "hrrr-subh",
                "hrrr-subh",
                "hrrr-subh_20261104_12z_f002_sbt124_small.grib2",
                75,
            ),
            (
                "hrrr",
                "hrrr",
                "hrrr_20261104_12z_f006_sbt124_small.grib2",
                360,
            ),
        ] {
            let msg = read_fixture(model, name, dir);
            assert_eq!(msg.indicator.discipline, 3, "{model}");
            let pd = &msg.product_definition;
            assert_eq!(
                (pd.parameter_category, pd.parameter_number),
                (192, 2),
                "{model}"
            );
            assert_eq!(msg.parameter(), "SBT124", "{model}");
            assert_eq!(pd.level_type, 8, "{model}");
            assert_eq!(msg.level(), "top of atmosphere", "{model}");
            assert_eq!(pd.lead_minutes, lead_minutes, "{model}");
            assert_eq!(
                msg.valid_time(),
                chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 11, 4, 12, 0, 0).unwrap()
                    + chrono::Duration::minutes(lead_minutes as i64),
                "{model}"
            );
            assert_eq!(
                (
                    msg.grid_definition.num_points_longitude,
                    msg.grid_definition.num_points_latitude
                ),
                (21, 18),
                "{model}"
            );

            // what the ingester does with it: filter on (name, level type), then valid_range
            let filter = real_filter(model);
            assert!(filter.should_ingest(msg.parameter(), pd.level_type, pd.level_value));
            let range = filter.get_valid_range("SBT124").unwrap();
            let values = msg
                .unpack_data()
                .expect("template 5.3 with a bitmap decodes");
            // 378 points is not a multiple of 8: the bitmap's padding bits must not become
            // extra values (the full grid, 1905141 points, decoded to 1905144 and was refused)
            assert_eq!(values.len(), 21 * 18, "{model}");
            // the bitmap's four undefined points are not valid Kelvin values, so the
            // valid_range step turns them to NaN like every other fill value
            let valid: Vec<f32> = values
                .iter()
                .copied()
                .filter(|v| range.is_valid(*v))
                .collect();
            assert_eq!(valid.len(), 21 * 18 - 4, "{model}: {values:?}");
            let (lo, hi) = valid
                .iter()
                .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            assert!(
                (200.0..=300.0).contains(&lo) && (200.0..=300.0).contains(&hi),
                "{model}: {lo}..{hi} K is not a cloud-top brightness temperature"
            );
        }
    }

    #[test]
    fn the_subhourly_fixture_decodes_to_the_values_wgrib2_reads() {
        // wgrib2 -text of the same file: first row starts 273.1, 273.1, 271.6, 268.2, 267.2 and the
        // window holds 251.1 .. 274.5 K
        let msg = read_fixture(
            "hrrr-subh",
            "hrrr-subh_20261104_12z_f002_sbt124_small.grib2",
            "hrrr-subh",
        );
        let values = msg.unpack_data().unwrap();
        for (got, want) in values.iter().zip([273.1f32, 273.1, 271.6, 268.2, 267.2]) {
            assert!((got - want).abs() < 0.06, "{got} vs {want}");
        }
        let range = real_filter("hrrr-subh").get_valid_range("SBT124").unwrap();
        let valid: Vec<f32> = values.into_iter().filter(|v| range.is_valid(*v)).collect();
        let lo = valid.iter().copied().fold(f32::MAX, f32::min);
        let hi = valid.iter().copied().fold(f32::MIN, f32::max);
        assert!(
            (lo - 251.1).abs() < 0.06 && (hi - 274.5).abs() < 0.06,
            "{lo}..{hi}"
        );
    }
}
