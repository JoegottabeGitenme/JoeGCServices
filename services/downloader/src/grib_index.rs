//! GRIB index file (.idx) parser for selective downloads.
//!
//! NOAA provides `.idx` files alongside GRIB2 files that list the byte offset
//! of each parameter/message. This module parses these files to enable
//! downloading only specific parameters via HTTP Range requests.
//!
//! # Index File Format
//!
//! Each line has the format:
//! ```text
//! message_number:byte_offset:d=YYYYMMDDHH:PARAMETER:level:type:
//! ```
//!
//! Example:
//! ```text
//! 1:0:d=2026011500:PRMSL:mean sea level:anl:
//! 580:407331265:d=2026011500:TMP:2 m above ground:anl:
//! ```
//!
//! # Usage
//!
//! ```ignore
//! let index = GribIndex::parse(idx_content, Some(file_size))?;
//! let filters = vec![
//!     ParamFilter::new("TMP", "2 m above ground"),
//!     ParamFilter::new("UGRD", "10 m above ground"),
//! ];
//! let ranges = index.get_byte_ranges(&filters);
//! ```

use anyhow::{anyhow, Context, Result};
use tracing::{debug, warn};

/// A single entry from a GRIB index file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// Message number (1-based line number in index)
    pub message_number: u32,
    /// Field within a multi-field message: 1, 2, ... for `N.1`, `N.2`; 0 for a plain `N`.
    pub submessage: u32,
    /// Byte offset where this message starts in the GRIB file
    pub byte_offset: u64,
    /// Reference date string (e.g., "d=2026011500")
    pub date: String,
    /// Parameter short name (e.g., "TMP", "UGRD")
    pub parameter: String,
    /// Level description (e.g., "2 m above ground", "850 mb")
    pub level: String,
    /// Forecast type (e.g., "anl", "6 hour fcst")
    pub forecast_type: String,
    /// Everything after the forecast type, colon-joined and without the trailing colon:
    /// empty for a plain field, else the product words (`prob >0.254:prob fcst 255/255`,
    /// `ens std dev`, `10% level`).
    pub extra: String,
}

impl IndexEntry {
    /// The time field, parsed.
    pub fn time(&self) -> IdxTime {
        IdxTime::parse(&self.forecast_type)
    }

    /// The product kind, from the fields after the time.
    pub fn product(&self) -> IdxProduct {
        IdxProduct::parse(&self.extra)
    }

    /// Parse a single line from an index file.
    ///
    /// Format: `message_number:byte_offset:d=YYYYMMDDHH:PARAMETER:level:type:`
    pub fn parse(line: &str) -> Result<Self> {
        let parts: Vec<&str> = line.split(':').collect();

        // Need at least 6 parts (last one may be empty after trailing colon)
        if parts.len() < 6 {
            return Err(anyhow!(
                "Invalid index line format: expected 6+ colon-separated fields, got {}",
                parts.len()
            ));
        }

        // wgrib2 numbers the fields of a multi-field message `N.1`, `N.2`, ...; they share
        // the message's byte offset
        let (number, submessage) = match parts[0].split_once('.') {
            Some((n, s)) => (
                n,
                s.parse::<u32>()
                    .context("Failed to parse submessage number")?,
            ),
            None => (parts[0], 0),
        };
        let message_number = number
            .parse::<u32>()
            .context("Failed to parse message number")?;

        let byte_offset = parts[1]
            .parse::<u64>()
            .context("Failed to parse byte offset")?;

        let date = parts[2].to_string();
        let parameter = parts[3].to_string();
        let level = parts[4].to_string();
        let forecast_type = parts[5].to_string();
        let extra = parts[6..].join(":").trim_end_matches(':').to_string();

        Ok(Self {
            message_number,
            submessage,
            byte_offset,
            date,
            parameter,
            level,
            forecast_type,
            extra,
        })
    }
}

/// Statistical process named in an `.idx` time field (`acc`, `ave`, `max`, `min`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdxStat {
    Average,
    Accumulation,
    Maximum,
    Minimum,
    /// Any other wgrib2 word (`missing`, `diff`, ...).
    Other,
}

/// The time field of an `.idx` line (6th field).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdxTime {
    /// `anl`, `6 hour fcst`, `75 min fcst`: an instantaneous field.
    Instant { lead_minutes: u32 },
    /// `0-6 hour acc fcst`, `6-9 hour ave fcst`, `45-60 min acc fcst`: a statistic over a window.
    Range {
        stat: IdxStat,
        start_minutes: u32,
        end_minutes: u32,
    },
    /// Anything this parser does not understand.
    Unknown,
}

impl IdxTime {
    /// Parse wgrib2's time wording.
    pub fn parse(text: &str) -> Self {
        let text = text.trim();
        if text == "anl" {
            return IdxTime::Instant { lead_minutes: 0 };
        }
        let mut words = text.split_whitespace();
        let (Some(amount), Some(unit)) = (words.next(), words.next()) else {
            return IdxTime::Unknown;
        };
        let unit_minutes: u32 = match unit {
            "min" => 1,
            "hour" => 60,
            "day" => 24 * 60,
            _ => return IdxTime::Unknown,
        };
        let minutes = |n: &str| n.parse::<u32>().ok()?.checked_mul(unit_minutes);
        match amount.split_once('-') {
            None => match (minutes(amount), words.next(), words.next()) {
                (Some(lead_minutes), Some("fcst"), None) => IdxTime::Instant { lead_minutes },
                _ => IdxTime::Unknown,
            },
            Some((start, end)) => {
                let (Some(start_minutes), Some(end_minutes)) = (minutes(start), minutes(end))
                else {
                    return IdxTime::Unknown;
                };
                // "acc", or "acc@(fcst,dt=6 hour),missing=0" for a statistic of statistics
                let stat = match words.next().map(|w| w.split('@').next().unwrap_or(w)) {
                    Some("ave") => IdxStat::Average,
                    Some("acc") => IdxStat::Accumulation,
                    Some("max") => IdxStat::Maximum,
                    Some("min") => IdxStat::Minimum,
                    Some(_) => IdxStat::Other,
                    None => return IdxTime::Unknown,
                };
                IdxTime::Range {
                    stat,
                    start_minutes,
                    end_minutes,
                }
            }
        }
    }

    /// The time the field is valid at, in minutes after the reference time (end of a window).
    fn valid_minutes(&self) -> Option<u32> {
        match self {
            IdxTime::Instant { lead_minutes } => Some(*lead_minutes),
            IdxTime::Range { end_minutes, .. } => Some(*end_minutes),
            IdxTime::Unknown => None,
        }
    }
}

/// What kind of product an `.idx` line is, from the fields after the time
/// (`prob >0.254`, `10% level`, `ens std dev`, ...).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IdxProduct {
    /// No product words: the quantity itself.
    Deterministic,
    /// `ens mean` / `wt ens mean`.
    EnsembleMean,
    /// `ens std dev`, `ens spread`.
    EnsembleSpread,
    /// `ENS=+3`, `ENS=low-res ctl`: one ensemble member.
    EnsembleMember,
    /// `prob >0.254`, `prob <152.4`, `prob >=1 <2`.
    Probability {
        above: Option<f64>,
        below: Option<f64>,
    },
    /// `10% level`.
    Percentile(u8),
    /// A derived product this parser has no name for (`unknown derived fcst`, ...).
    Other,
}

impl IdxProduct {
    /// Classify the extra fields of an `.idx` line. Words that say nothing about the product
    /// kind (`prob fcst 255/255`, and `probability forecast`, which wgrib2 prints for
    /// Section 1 "type of data" even on a plain forecast template) are ignored.
    pub fn parse(extra: &str) -> Self {
        for word in extra.split(':').map(str::trim) {
            if word.is_empty() || word.starts_with("prob fcst") || word == "probability forecast" {
                continue;
            }
            if let Some(limits) = word.strip_prefix("prob ") {
                let (mut above, mut below) = (None, None);
                for limit in limits.split_whitespace() {
                    let number = limit
                        .trim_start_matches(['>', '<', '='])
                        .parse::<f64>()
                        .ok();
                    if limit.starts_with('>') {
                        above = number;
                    } else if limit.starts_with('<') {
                        below = number;
                    }
                }
                return IdxProduct::Probability { above, below };
            }
            if let Some(p) = word.strip_suffix("% level") {
                return p
                    .trim()
                    .parse()
                    .map(IdxProduct::Percentile)
                    .unwrap_or(IdxProduct::Other);
            }
            if word == "ens mean" || word == "wt ens mean" {
                return IdxProduct::EnsembleMean;
            }
            if word.starts_with("ens std dev") || word.starts_with("ens spread") {
                return IdxProduct::EnsembleSpread;
            }
            if word.starts_with("ENS=") {
                return IdxProduct::EnsembleMember;
            }
            if word.contains("derived fcst") || word.starts_with("ens ") || word.contains("cluster")
            {
                return IdxProduct::Other;
            }
            // An unfamiliar word: leave the decision to the ingester rather than lose a field
        }
        IdxProduct::Deterministic
    }
}

/// Which product of a parameter a filter wants (`product_kind:` in the model config).
/// Mirrors `ingestion::tables::ProductSelector`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProductSelector {
    /// Every line with the right parameter and level, whatever its product words (the
    /// behaviour of a plain [`ParamFilter::new`]).
    Any,
    /// The quantity itself: a deterministic line, or failing that the ensemble mean.
    Deterministic,
    /// `product_kind: { type: probability, above: X }`
    ProbabilityAbove(f64),
    /// `product_kind: { type: probability, below: X }`
    ProbabilityBelow(f64),
    /// `product_kind: { type: probability, at_least: A, below: B }`: the range `[A, B)`,
    /// `prob >=A <B` in the index (NBM precipitation-type probabilities).
    ProbabilityBetween(f64, f64),
    /// `product_kind: { type: percentile, value: N }`
    Percentile(u8),
    /// `product_kind: { type: ensemble_spread }`
    EnsembleSpread,
}

impl ProductSelector {
    /// `Some(rank)` when the line is this product; lower ranks are preferred.
    fn rank(&self, product: IdxProduct) -> Option<u32> {
        let near = |a: f64, b: f64| (a - b).abs() <= 1e-6 * b.abs().max(1.0);
        match (*self, product) {
            (ProductSelector::Any, _) => Some(0),
            (ProductSelector::Deterministic, IdxProduct::Deterministic) => Some(0),
            (ProductSelector::Deterministic, IdxProduct::EnsembleMean) => Some(1),
            (
                ProductSelector::ProbabilityAbove(t),
                IdxProduct::Probability {
                    above: Some(a),
                    below: None,
                },
            ) if near(a, t) => Some(0),
            (
                ProductSelector::ProbabilityBelow(t),
                IdxProduct::Probability {
                    above: None,
                    below: Some(b),
                },
            ) if near(b, t) => Some(0),
            (
                ProductSelector::ProbabilityBetween(lower, upper),
                IdxProduct::Probability {
                    above: Some(a),
                    below: Some(b),
                },
            ) if near(a, lower) && near(b, upper) => Some(0),
            (ProductSelector::Percentile(want), IdxProduct::Percentile(got)) if want == got => {
                Some(0)
            }
            (ProductSelector::EnsembleSpread, IdxProduct::EnsembleSpread) => Some(0),
            _ => None,
        }
    }

    /// Parse the model config's `product_kind:` mapping (same rules as the ingester).
    pub fn from_yaml(value: &serde_yaml::Value) -> Result<Self> {
        let kind = value
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("product_kind needs a 'type'"))?;
        let number = |key: &str| value.get(key).and_then(|v| v.as_f64());
        match kind {
            "deterministic" => Ok(Self::Deterministic),
            "ensemble_spread" => Ok(Self::EnsembleSpread),
            "percentile" => value
                .get("value")
                .and_then(|v| v.as_u64())
                .filter(|v| *v <= 100)
                .map(|v| Self::Percentile(v as u8))
                .ok_or_else(|| anyhow!("percentile product_kind needs 'value' (0-100)")),
            "probability" => match (number("above"), number("at_least"), number("below")) {
                (Some(t), None, None) => Ok(Self::ProbabilityAbove(t)),
                (None, None, Some(t)) => Ok(Self::ProbabilityBelow(t)),
                (None, Some(lower), Some(upper)) if lower < upper => {
                    Ok(Self::ProbabilityBetween(lower, upper))
                }
                _ => Err(anyhow!(
                    "probability product_kind needs exactly one of 'above' or 'below', or \
                     'at_least' with a larger 'below' (a range)"
                )),
            },
            other => Err(anyhow!("unknown product_kind type '{other}'")),
        }
    }
}

/// Which window a filter wants. Mirrors `ingestion::tables::WindowSelector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSelector {
    /// `hours: N`: a window exactly N hours long.
    Hours(u32),
    /// `window: run_total`: a window starting at the reference time (`0-N hour`).
    RunTotal,
    /// `window: bucket` + `hours: N`: since the last multiple of N hours of lead time.
    Bucket(u32),
    /// `type: instantaneous`.
    Instantaneous,
}

/// `time_range:` of a parameter. Mirrors `ingestion::tables::TimeRangeSelector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRangeSelector {
    /// `None` only for `Instantaneous`.
    pub stat: Option<IdxStat>,
    pub window: WindowSelector,
}

impl TimeRangeSelector {
    fn matches(&self, time: IdxTime) -> bool {
        match (self.window, time) {
            (WindowSelector::Instantaneous, IdxTime::Instant { .. }) => true,
            (
                window,
                IdxTime::Range {
                    stat,
                    start_minutes,
                    end_minutes,
                },
            ) => {
                if self.stat.is_some_and(|s| s != stat) || end_minutes <= start_minutes {
                    return false;
                }
                match window {
                    WindowSelector::Hours(h) => end_minutes - start_minutes == h * 60,
                    WindowSelector::RunTotal => start_minutes == 0,
                    WindowSelector::Bucket(h) => {
                        let step = h * 60;
                        start_minutes == (end_minutes - 1) / step * step
                    }
                    WindowSelector::Instantaneous => false,
                }
            }
            _ => false,
        }
    }

    /// Parse the model config's `time_range:` mapping (same rules as the ingester).
    pub fn from_yaml(value: &serde_yaml::Value) -> Result<Self> {
        let kind = value
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("time_range needs a 'type'"))?;
        let stat = match kind {
            "instantaneous" => {
                return Ok(Self {
                    stat: None,
                    window: WindowSelector::Instantaneous,
                })
            }
            "average" => IdxStat::Average,
            "accumulation" => IdxStat::Accumulation,
            "maximum" => IdxStat::Maximum,
            "minimum" => IdxStat::Minimum,
            other => return Err(anyhow!("unknown time_range type '{other}'")),
        };
        let hours = match value.get("hours") {
            None => None,
            Some(h) => Some(
                h.as_u64()
                    .filter(|h| *h > 0 && *h <= 10_000)
                    .ok_or_else(|| anyhow!("time_range hours must be a positive whole number"))?
                    as u32,
            ),
        };
        let window = match (hours, value.get("window").map(|w| w.as_str())) {
            (Some(h), None) => WindowSelector::Hours(h),
            (None, Some(Some("run_total"))) => WindowSelector::RunTotal,
            (Some(h), Some(Some("bucket"))) => WindowSelector::Bucket(h),
            _ => {
                return Err(anyhow!(
                    "time_range needs 'hours', 'window: run_total' or 'window: bucket' + 'hours'"
                ))
            }
        };
        Ok(Self {
            stat: Some(stat),
            window,
        })
    }
}

/// Filter for matching parameters in the index.
///
/// A plain filter ([`ParamFilter::new`]) selects every line with its parameter and level.
/// That is a superset of what the ingester keeps: one file can hold several products with
/// the same parameter and level (two APCP accumulation windows; a field, its probabilities,
/// percentiles and ensemble spread in NBM). [`ParamFilter::for_parameter`] builds the filter
/// from the same `idx_name` / `time_range` / `product_kind` keys the ingester reads, and then
/// exactly the line the ingester will keep is selected.
#[derive(Debug, Clone)]
pub struct ParamFilter {
    /// Parameter short name to match (e.g., "TMP")
    pub parameter: String,
    /// Level string to match (e.g., "2 m above ground")
    pub level: String,
    /// Product kind wanted; `Any` for a plain filter.
    pub product: ProductSelector,
    /// Window wanted; `None` = no `time_range` in the config.
    pub time_range: Option<TimeRangeSelector>,
}

impl ParamFilter {
    /// Create a new parameter filter that matches on parameter and level only.
    #[cfg_attr(not(test), allow(dead_code))] // production filters come from `for_parameter`
    pub fn new(parameter: impl Into<String>, level: impl Into<String>) -> Self {
        Self {
            parameter: parameter.into(),
            level: level.into(),
            product: ProductSelector::Any,
            time_range: None,
        }
    }

    /// Build the filter for one level of a model-config parameter, from the keys the
    /// ingester uses to identify its message:
    ///
    /// - `name` / `idx_name`: the `.idx` (wgrib2) short name is `idx_name` when given
    ///   (`APCP01` is `APCP` in the index), else `name`;
    /// - `time_range`: the window (`{type: accumulation, hours: 6}` ...), if any;
    /// - `product_kind`: probability / percentile / ensemble spread; the quantity itself
    ///   when absent.
    ///
    /// The result selects, per valid time, the ONE line the ingester keeps (see
    /// [`GribIndex::find_matching_entries`]).
    pub fn for_parameter(
        name: &str,
        idx_name: Option<&str>,
        level: impl Into<String>,
        time_range: Option<&serde_yaml::Value>,
        product_kind: Option<&serde_yaml::Value>,
    ) -> Result<Self> {
        let time_range = time_range
            .map(TimeRangeSelector::from_yaml)
            .transpose()
            .with_context(|| format!("parameter {name}: time_range"))?;
        let product = product_kind
            .map(ProductSelector::from_yaml)
            .transpose()
            .with_context(|| format!("parameter {name}: product_kind"))?
            .unwrap_or(ProductSelector::Deterministic);
        Ok(Self {
            parameter: idx_name.unwrap_or(name).to_string(),
            level: level.into(),
            product,
            time_range,
        })
    }

    /// Whether this filter narrows to one product (built by `for_parameter`).
    fn is_selective(&self) -> bool {
        self.product != ProductSelector::Any || self.time_range.is_some()
    }

    /// `Some(preference)` when the entry matches; lower is better among the lines competing
    /// for one dataset. Same order as the ingester's: product rank, then (without a
    /// `time_range`) instantaneous before statistical and the longest window first.
    fn preference(&self, entry: &IndexEntry) -> Option<(u32, bool, u32)> {
        if entry.parameter != self.parameter || entry.level != self.level {
            return None;
        }
        let product_rank = self.product.rank(entry.product())?;
        let time = entry.time();
        match self.time_range {
            Some(wanted) => wanted.matches(time).then_some((
                product_rank,
                matches!(time, IdxTime::Range { .. }),
                0,
            )),
            None => Some(match time {
                IdxTime::Range {
                    start_minutes,
                    end_minutes,
                    ..
                } => (
                    product_rank,
                    true,
                    u32::MAX - end_minutes.saturating_sub(start_minutes),
                ),
                _ => (product_rank, false, 0),
            }),
        }
    }

    /// Check if an index entry matches this filter.
    pub fn matches(&self, entry: &IndexEntry) -> bool {
        self.preference(entry).is_some()
    }
}

/// A byte range to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// Start byte (inclusive)
    pub start: u64,
    /// End byte (inclusive)
    pub end: u64,
}

impl ByteRange {
    /// Create a new byte range.
    pub fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    /// Size of this range in bytes.
    pub fn size(&self) -> u64 {
        self.end - self.start + 1
    }

    /// Check if this range is adjacent to or overlaps with another.
    /// Two ranges are considered adjacent if they are within `gap_threshold` bytes.
    pub fn can_merge_with(&self, other: &ByteRange, gap_threshold: u64) -> bool {
        if self.end >= other.start {
            // Overlapping or adjacent
            true
        } else {
            // Check if gap is within threshold
            other.start - self.end <= gap_threshold + 1
        }
    }

    /// Merge this range with another, returning the combined range.
    pub fn merge(&self, other: &ByteRange) -> ByteRange {
        ByteRange {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    /// Format as HTTP Range header value.
    pub fn to_http_range(&self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

/// Parsed GRIB index file with utilities for selective downloading.
#[derive(Debug, Clone)]
pub struct GribIndex {
    /// All entries from the index file
    entries: Vec<IndexEntry>,
    /// Total file size (used to calculate last message's end byte)
    file_size: Option<u64>,
}

impl GribIndex {
    /// Parse index file content.
    ///
    /// # Arguments
    /// * `content` - Raw text content of the .idx file
    /// * `file_size` - Optional total size of the GRIB file (for last message range)
    pub fn parse(content: &str, file_size: Option<u64>) -> Result<Self> {
        let mut entries = Vec::new();
        let mut parse_errors = 0;

        for (line_num, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            match IndexEntry::parse(line) {
                Ok(entry) => entries.push(entry),
                Err(e) => {
                    parse_errors += 1;
                    debug!(
                        line_num = line_num + 1,
                        line = line,
                        error = %e,
                        "Failed to parse index line, skipping"
                    );
                }
            }
        }

        if entries.is_empty() {
            return Err(anyhow!("No valid entries found in index file"));
        }

        if parse_errors > 0 {
            warn!(
                parse_errors = parse_errors,
                total_lines = entries.len() + parse_errors,
                "Some index lines could not be parsed"
            );
        }

        // Sort by byte offset to ensure correct order
        entries.sort_by_key(|e| e.byte_offset);

        Ok(Self { entries, file_size })
    }

    /// Get number of entries in the index.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Check if index is empty.
    #[allow(dead_code)] // Used in tests and potentially useful for callers
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Find all entries matching the given filters.
    ///
    /// A plain filter ([`ParamFilter::new`]) contributes every line with its parameter and
    /// level. A filter built by [`ParamFilter::for_parameter`] contributes, for each valid
    /// time in the file, only its best line: the product and window it names, and among
    /// equals the first in the file. That is the message the ingester keeps for the
    /// parameter, so nothing else of that parameter is downloaded. (A sub-hourly file holds
    /// several valid times of one parameter; each keeps its own line.)
    pub fn find_matching_entries(&self, filters: &[ParamFilter]) -> Vec<&IndexEntry> {
        let mut keep = vec![false; self.entries.len()];
        for filter in filters {
            if !filter.is_selective() {
                for (i, entry) in self.entries.iter().enumerate() {
                    keep[i] |= filter.matches(entry);
                }
                continue;
            }
            // best (preference, position) per valid time; lines whose time cannot be parsed
            // are each their own group, so none is dropped on a guess
            type Best = (Option<u32>, (u32, bool, u32), usize);
            let mut best: Vec<Best> = Vec::new();
            for (i, entry) in self.entries.iter().enumerate() {
                let Some(preference) = filter.preference(entry) else {
                    continue;
                };
                let valid = entry.time().valid_minutes();
                match best
                    .iter_mut()
                    .find(|(v, _, _)| valid.is_some() && *v == valid)
                {
                    Some(slot) => {
                        if preference < slot.1 {
                            *slot = (valid, preference, i);
                        }
                    }
                    None => best.push((valid, preference, i)),
                }
            }
            for (_, _, i) in best {
                keep[i] = true;
            }
        }
        self.entries
            .iter()
            .zip(keep)
            .filter_map(|(entry, keep)| keep.then_some(entry))
            .collect()
    }

    /// Calculate byte ranges for the given parameter filters.
    ///
    /// Returns a list of byte ranges that cover all matching parameters.
    /// Each range corresponds to one GRIB message.
    pub fn get_byte_ranges(&self, filters: &[ParamFilter]) -> Vec<ByteRange> {
        let matching = self.find_matching_entries(filters);
        if matching.is_empty() {
            return Vec::new();
        }

        let mut ranges = Vec::new();

        for entry in &matching {
            // Find the end byte by looking at the next entry's start
            let end_byte = self.get_message_end_byte(entry);
            ranges.push(ByteRange::new(entry.byte_offset, end_byte));
        }

        // Sort ranges by start byte
        ranges.sort_by_key(|r| r.start);
        // Fields of one multi-field message (N.1, N.2) are one range
        ranges.dedup();

        ranges
    }

    /// Get byte ranges with adjacent ranges merged.
    ///
    /// # Arguments
    /// * `filters` - Parameter filters to match
    /// * `gap_threshold` - Maximum gap (bytes) between ranges to merge (0 = only merge adjacent)
    #[allow(dead_code)] // Useful utility method for future optimizations
    pub fn get_merged_byte_ranges(
        &self,
        filters: &[ParamFilter],
        gap_threshold: u64,
    ) -> Vec<ByteRange> {
        let ranges = self.get_byte_ranges(filters);
        Self::merge_ranges(ranges, gap_threshold)
    }

    /// Merge adjacent or nearby ranges.
    pub fn merge_ranges(mut ranges: Vec<ByteRange>, gap_threshold: u64) -> Vec<ByteRange> {
        if ranges.len() <= 1 {
            return ranges;
        }

        // Sort by start byte
        ranges.sort_by_key(|r| r.start);

        let mut merged = Vec::new();
        let mut current = ranges[0];

        for range in ranges.into_iter().skip(1) {
            if current.can_merge_with(&range, gap_threshold) {
                current = current.merge(&range);
            } else {
                merged.push(current);
                current = range;
            }
        }
        merged.push(current);

        merged
    }

    /// Get the end byte for a message.
    ///
    /// This is calculated as the byte before the next message starts,
    /// or the last byte of the file for the final message.
    ///
    /// Uses binary search for O(log n) performance since entries are sorted by byte_offset.
    fn get_message_end_byte(&self, entry: &IndexEntry) -> u64 {
        // The message ends where the next message begins: the first entry with a LARGER
        // offset (entries are sorted by offset; the fields of a multi-field message, N.1
        // and N.2, share one offset and must not end each other at offset - 1).
        let next = self
            .entries
            .partition_point(|e| e.byte_offset <= entry.byte_offset);
        if let Some(following) = self.entries.get(next) {
            return following.byte_offset.saturating_sub(1);
        }

        // This is the last message - use file size if available
        if let Some(size) = self.file_size {
            // Use saturating_sub to handle edge case where size is 0
            size.saturating_sub(1)
        } else {
            // If we don't know file size, we must estimate. Log a warning since
            // this could download too much or too little data.
            warn!(
                byte_offset = entry.byte_offset,
                "No file size available for last message, using 10MB estimate"
            );
            entry.byte_offset + 10_000_000 // 10MB estimate
        }
    }

    /// Get all unique parameters in the index.
    #[allow(dead_code)] // Useful for debugging and introspection
    pub fn parameters(&self) -> Vec<String> {
        let mut params: Vec<String> = self.entries.iter().map(|e| e.parameter.clone()).collect();
        params.sort();
        params.dedup();
        params
    }

    /// Get all unique levels for a given parameter.
    #[allow(dead_code)] // Useful for debugging and introspection
    pub fn levels_for_parameter(&self, parameter: &str) -> Vec<String> {
        let mut levels: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.parameter == parameter)
            .map(|e| e.level.clone())
            .collect();
        levels.sort();
        levels.dedup();
        levels
    }

    /// Get entries as a slice.
    #[allow(dead_code)] // Useful for debugging and introspection
    pub fn entries(&self) -> &[IndexEntry] {
        &self.entries
    }
}

/// Convert GRIB2 level code and value to index file level string.
///
/// This maps from our YAML config format to the string format used in .idx files.
pub fn level_to_idx_string(level_code: u8, level_value: Option<u32>) -> Option<String> {
    match level_code {
        // Surface
        1 => Some("surface".to_string()),

        // Isobaric (pressure level in Pa, display as mb)
        100 => {
            let mb = level_value? / 100;
            Some(format!("{} mb", mb))
        }

        // Mean sea level
        101 => Some("mean sea level".to_string()),

        // Height above mean sea level (NBM snow level: "0 m above mean sea level")
        102 => Some(format!("{} m above mean sea level", level_value?)),

        // Height above ground
        103 => {
            let height = level_value?;
            Some(format!("{} m above ground", height))
        }

        // Entire atmosphere
        200 => Some("entire atmosphere".to_string()),

        // Cloud layers
        214 => Some("low cloud layer".to_string()),
        224 => Some("middle cloud layer".to_string()),
        234 => Some("high cloud layer".to_string()),

        // Planetary boundary layer
        220 => Some("planetary boundary layer".to_string()),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_INDEX: &str = r#"
1:0:d=2026011500:PRMSL:mean sea level:anl:
9:3325868:d=2026011500:REFC:entire atmosphere:anl:
14:6377780:d=2026011500:GUST:surface:anl:
580:407331265:d=2026011500:TMP:2 m above ground:anl:
582:409395882:d=2026011500:DPT:2 m above ground:anl:
585:411277095:d=2026011500:UGRD:10 m above ground:anl:
586:412239265:d=2026011500:VGRD:10 m above ground:anl:
"#;

    #[test]
    fn test_parse_entry() {
        let entry =
            IndexEntry::parse("580:407331265:d=2026011500:TMP:2 m above ground:anl:").unwrap();

        assert_eq!(entry.message_number, 580);
        assert_eq!(entry.byte_offset, 407331265);
        assert_eq!(entry.date, "d=2026011500");
        assert_eq!(entry.parameter, "TMP");
        assert_eq!(entry.level, "2 m above ground");
        assert_eq!(entry.forecast_type, "anl");
    }

    #[test]
    fn test_parse_entry_invalid() {
        assert!(IndexEntry::parse("invalid").is_err());
        assert!(IndexEntry::parse("1:2:3").is_err());
        assert!(IndexEntry::parse("not_a_number:0:d=2026:TMP:surface:anl:").is_err());
    }

    #[test]
    fn test_parse_index() {
        let index = GribIndex::parse(SAMPLE_INDEX, Some(500_000_000)).unwrap();

        assert_eq!(index.len(), 7);
        assert!(!index.is_empty());
    }

    #[test]
    fn test_find_matching_entries() {
        let index = GribIndex::parse(SAMPLE_INDEX, Some(500_000_000)).unwrap();

        let filters = vec![
            ParamFilter::new("TMP", "2 m above ground"),
            ParamFilter::new("UGRD", "10 m above ground"),
        ];

        let matches = index.find_matching_entries(&filters);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].parameter, "TMP");
        assert_eq!(matches[1].parameter, "UGRD");
    }

    #[test]
    fn test_get_byte_ranges() {
        let index = GribIndex::parse(SAMPLE_INDEX, Some(500_000_000)).unwrap();

        let filters = vec![ParamFilter::new("TMP", "2 m above ground")];

        let ranges = index.get_byte_ranges(&filters);
        assert_eq!(ranges.len(), 1);

        // TMP starts at 407331265, DPT (next) starts at 409395882
        assert_eq!(ranges[0].start, 407331265);
        assert_eq!(ranges[0].end, 409395881); // One before next message
    }

    #[test]
    fn test_byte_range_size() {
        let range = ByteRange::new(100, 199);
        assert_eq!(range.size(), 100);
    }

    #[test]
    fn test_merge_adjacent_ranges() {
        let ranges = vec![
            ByteRange::new(0, 99),
            ByteRange::new(100, 199), // Adjacent to previous
            ByteRange::new(500, 599), // Gap
        ];

        let merged = GribIndex::merge_ranges(ranges, 0);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 199);
        assert_eq!(merged[1].start, 500);
        assert_eq!(merged[1].end, 599);
    }

    #[test]
    fn test_merge_with_gap_threshold() {
        let ranges = vec![
            ByteRange::new(0, 99),
            ByteRange::new(150, 199), // 50 byte gap
        ];

        // Without threshold - not merged
        let merged = GribIndex::merge_ranges(ranges.clone(), 0);
        assert_eq!(merged.len(), 2);

        // With threshold - merged
        let merged = GribIndex::merge_ranges(ranges, 100);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 199);
    }

    #[test]
    fn test_http_range_format() {
        let range = ByteRange::new(407331265, 409395881);
        assert_eq!(range.to_http_range(), "bytes=407331265-409395881");
    }

    #[test]
    fn test_level_to_idx_string() {
        assert_eq!(level_to_idx_string(1, None), Some("surface".to_string()));
        assert_eq!(
            level_to_idx_string(100, Some(85000)),
            Some("850 mb".to_string())
        );
        assert_eq!(
            level_to_idx_string(100, Some(50000)),
            Some("500 mb".to_string())
        );
        assert_eq!(
            level_to_idx_string(101, None),
            Some("mean sea level".to_string())
        );
        assert_eq!(
            level_to_idx_string(103, Some(2)),
            Some("2 m above ground".to_string())
        );
        assert_eq!(
            level_to_idx_string(103, Some(10)),
            Some("10 m above ground".to_string())
        );
        assert_eq!(
            level_to_idx_string(200, None),
            Some("entire atmosphere".to_string())
        );
    }

    // -----------------------------------------------------------------------------------
    // One line per dataset: product kind and time window (WX-108, WX-110, WX-112)
    // -----------------------------------------------------------------------------------

    /// Lines of the real `blend.t00z.core.f006.co.grib2.idx` of 2026-12-26 (message number,
    /// byte offset and text unchanged; other lines left out).
    const NBM_CONUS_F006: &str = "\
15:14096063:d=2026122600:CEIL:cloud ceiling:6 hour fcst:
18:17321276:d=2026122600:CEIL:cloud ceiling:6 hour fcst:prob <152.4:prob fcst 2/7:probability forecast
21:20263208:d=2026122600:CEIL:cloud base:6 hour fcst:
40:40588311:d=2026122600:FICEAC:surface:5-6 hour acc fcst:
41:41064685:d=2026122600:FICEAC:surface:0-6 hour acc fcst:
58:48812326:d=2026122600:FICEAC:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255
66:53232735:d=2026122600:WIND:surface - 610 m above ground:6 hour fcst:
73:63201195:d=2026122600:APCP:surface:5-6 hour acc fcst:prob >0.254:prob fcst 255/255
74:63971641:d=2026122600:APCP:surface:0-6 hour acc fcst:prob >0.254:prob fcst 255/255
76:65394752:d=2026122600:PTYPE:surface:6 hour fcst:prob >=3 <4:prob fcst 1/1
77:65884873:d=2026122600:PTYPE:surface:6 hour fcst:prob >=1 <2:prob fcst 1/1
78:67180645:d=2026122600:PTYPE:surface:6 hour fcst:prob >=8 <9:prob fcst 1/1
79:67655366:d=2026122600:PTYPE:surface:6 hour fcst:prob >=5 <7:prob fcst 1/1
80:68799122:d=2026122600:TSTM:surface:5-6 hour acc fcst:probability forecast
81:69284330:d=2026122600:TSTM:surface:3-6 hour acc fcst:probability forecast
82:69809981:d=2026122600:TSTM:surface:0-6 hour acc fcst:probability forecast
93:77871992:d=2026122600:APCP:surface:5-6 hour acc fcst:
94:78712444:d=2026122600:APCP:surface:0-6 hour acc fcst:
96:81318917:d=2026122600:TCDC:surface:6 hour fcst:
97:82755809:d=2026122600:TCDC:surface:6 hour fcst:ens std dev
129:113154771:d=2026122600:ASNOW:surface:5-6 hour acc fcst:
145:121135785:d=2026122600:ASNOW:surface:0-6 hour acc@(fcst,dt=6 hour),missing=0:50% level
153:126202138:d=2026122600:ASNOW:surface:0-6 hour acc fcst:
155:127480581:d=2026122600:ASNOW:surface:0-6 hour acc fcst:prob >0.0254:prob fcst 255/255
168:139430227:d=2026122600:SNOWLVL:surface:6 hour fcst:10% level
173:144795323:d=2026122600:SNOWLVL:surface:6 hour fcst:50% level
181:153592531:d=2026122600:SNOWLVL:0 m above mean sea level:6 hour fcst:
185:154629962:d=2026122600:TMP:surface:6 hour fcst:
186:155051758:d=2026122600:TMP:2 m above ground:6 hour fcst:
187:157089815:d=2026122600:TMP:2 m above ground:6 hour fcst:ens std dev
192:165878450:d=2026122600:VIS:surface:6 hour fcst:
193:166649506:d=2026122600:VIS:surface:6 hour fcst:prob <1609.34:prob fcst 2/6:probability forecast
206:186037789:d=2026122600:WIND:10 m above ground:6 hour fcst:
207:188147290:d=2026122600:WIND:10 m above ground:6 hour fcst:ens std dev
";

    /// Lines of the real `gfs.t00z.pgrb2.0p25.f009.idx` of 2026-12-26.
    const GFS_F009: &str = "\
9:3275623:d=2026122600:REFC:entire atmosphere:9 hour fcst:
581:415163016:d=2026122600:TMP:2 m above ground:9 hour fcst:
588:421180959:d=2026122600:UGRD:10 m above ground:9 hour fcst:
596:426218406:d=2026122600:APCP:surface:6-9 hour acc fcst:
597:426515329:d=2026122600:APCP:surface:0-9 hour acc fcst:
626:436005076:d=2026122600:PWAT:entire atmosphere (considered as a single layer):9 hour fcst:
636:443870519:d=2026122600:TCDC:entire atmosphere:9 hour fcst:
637:444680874:d=2026122600:TCDC:entire atmosphere:6-9 hour ave fcst:
";

    /// Lines of the real `hrrr.t00z.wrfsfcf06.grib2.idx` of 2026-12-26.
    const HRRR_F06: &str = "\
1:0:d=2026122600:REFC:entire atmosphere:6 hour fcst:
84:65029214:d=2026122600:APCP:surface:0-6 hour acc fcst:
90:65951145:d=2026122600:APCP:surface:5-6 hour acc fcst:
110:80795351:d=2026122600:PWAT:entire atmosphere (considered as a single layer):6 hour fcst:
119:87772524:d=2026122600:TCDC:entire atmosphere:6 hour fcst:
";

    /// The filters of every level of parameter `name` in the real `config/models/<model>.yaml`,
    /// built from the keys the ingester reads. (`config.rs` builds the production filters; this
    /// derives the level string the same way: `idx_level`, else the code/value, else `display`.)
    fn config_filters(model: &str, name: &str) -> Vec<ParamFilter> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/models")
            .join(format!("{model}.yaml"));
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut filters = Vec::new();
        for param in yaml["parameters"].as_sequence().unwrap() {
            if param["name"].as_str() != Some(name) {
                continue;
            }
            for level in param["levels"].as_sequence().unwrap() {
                let code = level["level_code"].as_u64().unwrap() as u8;
                let value = level["value"].as_u64().map(|v| v as u32);
                let level_text = level["idx_level"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| level_to_idx_string(code, value))
                    .or_else(|| level["display"].as_str().map(str::to_string))
                    .unwrap();
                filters.push(
                    ParamFilter::for_parameter(
                        name,
                        param["idx_name"].as_str(),
                        level_text,
                        param.get("time_range"),
                        param.get("product_kind"),
                    )
                    .unwrap(),
                );
            }
        }
        assert!(!filters.is_empty(), "{model} has no parameter {name}");
        filters
    }

    fn selected(idx: &str, filters: &[ParamFilter]) -> Vec<u32> {
        GribIndex::parse(idx, None)
            .unwrap()
            .find_matching_entries(filters)
            .iter()
            .map(|e| e.message_number)
            .collect()
    }

    #[test]
    fn idx_time_and_product_words_are_parsed() {
        use IdxStat::*;
        let range = |stat, s, e| IdxTime::Range {
            stat,
            start_minutes: s,
            end_minutes: e,
        };
        assert_eq!(IdxTime::parse("anl"), IdxTime::Instant { lead_minutes: 0 });
        assert_eq!(
            IdxTime::parse("6 hour fcst"),
            IdxTime::Instant { lead_minutes: 360 }
        );
        assert_eq!(
            IdxTime::parse("75 min fcst"),
            IdxTime::Instant { lead_minutes: 75 }
        );
        assert_eq!(
            IdxTime::parse("2 day fcst"),
            IdxTime::Instant { lead_minutes: 2880 }
        );
        assert_eq!(
            IdxTime::parse("0-6 hour acc fcst"),
            range(Accumulation, 0, 360)
        );
        assert_eq!(
            IdxTime::parse("6-9 hour ave fcst"),
            range(Average, 360, 540)
        );
        assert_eq!(
            IdxTime::parse("5-6 hour max fcst"),
            range(Maximum, 300, 360)
        );
        assert_eq!(IdxTime::parse("0-1 day min fcst"), range(Minimum, 0, 1440));
        assert_eq!(
            IdxTime::parse("45-60 min acc fcst"),
            range(Accumulation, 45, 60)
        );
        assert_eq!(
            IdxTime::parse("0-6 hour acc@(fcst,dt=6 hour),missing=0"),
            range(Accumulation, 0, 360)
        );
        assert_eq!(
            IdxTime::parse("6-7 hour missing fcst"),
            range(Other, 360, 420)
        );
        assert_eq!(IdxTime::parse("1 month fcst"), IdxTime::Unknown);
        assert_eq!(IdxTime::parse(""), IdxTime::Unknown);

        assert_eq!(IdxProduct::parse(""), IdxProduct::Deterministic);
        assert_eq!(
            IdxProduct::parse("probability forecast"),
            IdxProduct::Deterministic,
            "Section 1 'type of data', printed for NBM TSTM on a plain forecast template"
        );
        assert_eq!(
            IdxProduct::parse("prob >0.254:prob fcst 255/255"),
            IdxProduct::Probability {
                above: Some(0.254),
                below: None
            }
        );
        assert_eq!(
            IdxProduct::parse("prob <1609.34:prob fcst 2/6:probability forecast"),
            IdxProduct::Probability {
                above: None,
                below: Some(1609.34)
            }
        );
        assert_eq!(
            IdxProduct::parse("prob >=1 <2:prob fcst 1/1"),
            IdxProduct::Probability {
                above: Some(1.0),
                below: Some(2.0)
            }
        );
        assert_eq!(IdxProduct::parse("10% level"), IdxProduct::Percentile(10));
        assert_eq!(IdxProduct::parse("ens std dev"), IdxProduct::EnsembleSpread);
        assert_eq!(IdxProduct::parse("ens mean"), IdxProduct::EnsembleMean);
        assert_eq!(IdxProduct::parse("ENS=+3"), IdxProduct::EnsembleMember);
        assert_eq!(IdxProduct::parse("unknown derived fcst"), IdxProduct::Other);

        let e = IndexEntry::parse(
            "73:63201195:d=2026122600:APCP:surface:5-6 hour acc fcst:prob >0.254:prob fcst 255/255",
        )
        .unwrap();
        assert_eq!(e.extra, "prob >0.254:prob fcst 255/255");
        assert_eq!(e.time(), range(Accumulation, 300, 360));
        assert_eq!(
            IndexEntry::parse("1:0:d=2026011500:PRMSL:mean sea level:anl:")
                .unwrap()
                .extra,
            ""
        );
    }

    #[test]
    fn a_plain_filter_still_selects_every_line_of_its_parameter_and_level() {
        // Unchanged behaviour of `ParamFilter::new`: a superset the ingester then chooses from.
        assert_eq!(
            selected(GFS_F009, &[ParamFilter::new("APCP", "surface")]),
            [596, 597]
        );
        assert_eq!(
            selected(
                NBM_CONUS_F006,
                &[ParamFilter::new("TMP", "2 m above ground")]
            ),
            [186, 187]
        );
    }

    #[test]
    fn gfs_and_hrrr_filters_select_the_message_the_ingester_keeps() {
        // The same messages as crates/ingestion/tests/fixtures/real (see its README), which
        // tests/message_selection.rs shows the ingester keeps.
        assert_eq!(
            selected(GFS_F009, &config_filters("gfs", "APCP")),
            [596],
            "the 6-hourly bucket (6-9 h), not the run total (0-9 h)"
        );
        assert_eq!(
            selected(HRRR_F06, &config_filters("hrrr", "APCP")),
            [84],
            "the run total (0-6 h), not the last hour (5-6 h)"
        );
        // plain parameters: one line each
        assert_eq!(selected(GFS_F009, &config_filters("gfs", "TMP")), [581]);
        assert_eq!(selected(GFS_F009, &config_filters("gfs", "UGRD")), [588]);
        assert_eq!(selected(HRRR_F06, &config_filters("hrrr", "REFC")), [1]);
        assert_eq!(selected(HRRR_F06, &config_filters("hrrr", "PWAT")), [110]);
        // WX-112: GFS entire-atmosphere fields. PWAT's idx level is the long wording;
        // TCDC has an instantaneous line and a 6-9 hour average, the instantaneous is kept.
        assert_eq!(selected(GFS_F009, &config_filters("gfs", "REFC")), [9]);
        assert_eq!(selected(GFS_F009, &config_filters("gfs", "PWAT")), [626]);
        assert_eq!(selected(GFS_F009, &config_filters("gfs", "TCDC")), [636]);
    }

    #[test]
    fn nbm_names_select_their_real_idx_lines() {
        let pick = |name: &str| selected(NBM_CONUS_F006, &config_filters("nbm-conus", name));
        // amounts: the window, never the probability twin listed before them
        assert_eq!(pick("APCP01"), [93]);
        assert_eq!(pick("APCP06"), [94]);
        // probability of precipitation = APCP with a probability template
        assert_eq!(pick("POP01"), [73]);
        assert_eq!(pick("POP06"), [74]);
        assert_eq!(
            pick("POP12"),
            [] as [u32; 0],
            "no 12 h window in an f006 file"
        );
        // deterministic field, not its ensemble spread or probabilities
        assert_eq!(pick("TMP"), [186]);
        assert_eq!(pick("WIND"), [206]);
        // WX-120: low-level wind shear = WIND over the layer, not the 10 m wind
        assert_eq!(pick("LLWS"), [66]);
        // WX-110: precipitation-type probabilities, one two-sided range each
        assert_eq!(pick("PTYPE_FZRA"), [76], "prob >=3 <4");
        assert_eq!(pick("PTYPE_RAIN"), [77], "prob >=1 <2");
        assert_eq!(pick("PTYPE_ICEP"), [78], "prob >=8 <9");
        assert_eq!(pick("PTYPE_SNOW"), [79], "prob >=5 <7");
        // a one-sided selector never takes a two-sided line, nor the other way round
        let ptype = |kind: &str| {
            let kind: serde_yaml::Value = serde_yaml::from_str(kind).unwrap();
            let f = ParamFilter::for_parameter("X", Some("PTYPE"), "surface", None, Some(&kind))
                .unwrap();
            selected(NBM_CONUS_F006, &[f])
        };
        assert_eq!(ptype("{ type: probability, above: 5 }"), [] as [u32; 0]);
        assert_eq!(ptype("{ type: probability, below: 7 }"), [] as [u32; 0]);
        assert_eq!(
            ptype("{ type: probability, at_least: 5, below: 6 }"),
            [] as [u32; 0]
        );
        assert_eq!(ptype("{ type: probability, at_least: 5, below: 7 }"), [79]);
        for bad in [
            "{ type: probability, at_least: 5 }",
            "{ type: probability, at_least: 7, below: 5 }",
            "{ type: probability, above: 5, below: 7 }",
            "{ type: probability, above: 1, at_least: 5, below: 7 }",
        ] {
            let kind: serde_yaml::Value = serde_yaml::from_str(bad).unwrap();
            assert!(ProductSelector::from_yaml(&kind).is_err(), "{bad}");
        }
        assert_eq!(pick("VIS"), [192]);
        assert_eq!(pick("TCDC"), [96], "NBM total cloud cover is at 'surface'");
        // ceiling vs lowest cloud base: both are CEIL in the index, at different levels
        assert_eq!(pick("CEIL"), [15]);
        assert_eq!(pick("HCB"), [21]);
        // renamed parameters
        assert_eq!(pick("ASNOW06"), [153]);
        assert_eq!(pick("FZRA06"), [41]);
        assert_eq!(pick("SNOLEV"), [181], "not the percentiles at 'surface'");
        assert_eq!(
            pick("PTSTM12"),
            [] as [u32; 0],
            "f006 has 1, 3 and 6 h windows only"
        );
    }

    #[test]
    fn a_subhourly_file_keeps_one_line_per_valid_time() {
        let idx = "\
1:0:d=2026101118:REFC:entire atmosphere:15 min fcst:
50:58432119:d=2026101118:REFC:entire atmosphere:30 min fcst:
99:117175993:d=2026101118:REFC:entire atmosphere:45 min fcst:
148:175925015:d=2026101118:REFC:entire atmosphere:60 min fcst:
";
        let f = ParamFilter::for_parameter("REFC", None, "entire atmosphere", None, None).unwrap();
        assert_eq!(selected(idx, &[f]), [1, 50, 99, 148]);
    }

    #[test]
    fn without_a_time_range_a_selective_filter_follows_the_ingester_default() {
        // instantaneous before a time average (GFS TCDC), else the longest window, else first
        let f = |name: &str| {
            ParamFilter::for_parameter(name, None, "entire atmosphere", None, None).unwrap()
        };
        assert_eq!(selected(GFS_F009, &[f("TCDC")]), [636]);
        let surface =
            |name: &str| ParamFilter::for_parameter(name, None, "surface", None, None).unwrap();
        assert_eq!(selected(GFS_F009, &[surface("APCP")]), [597]);
        let tie = "\
596:1:d=2026122600:APCP:surface:0-6 hour acc fcst:
597:2:d=2026122600:APCP:surface:0-6 hour acc fcst:
";
        assert_eq!(selected(tie, &[surface("APCP")]), [596]);
        assert_eq!(selected(tie, &config_filters("gfs", "APCP")), [596]);
    }

    #[test]
    fn submessage_lines_are_parsed_and_share_their_message_range() {
        // WX-125: wgrib2 writes the fields of a multi-field message as N.1, N.2 with one
        // byte offset (NAM/RAP style U and V wind)
        let text = "\
1:0:d=2026122600:PRMSL:mean sea level:anl:
2.1:1000:d=2026122600:UGRD:10 m above ground:anl:
2.2:1000:d=2026122600:VGRD:10 m above ground:anl:
3:5000:d=2026122600:TMP:2 m above ground:anl:
";
        let idx = GribIndex::parse(text, Some(9000)).unwrap();
        assert_eq!(idx.len(), 4);
        let subs: Vec<(u32, u32)> = idx
            .find_matching_entries(&[
                ParamFilter::new("UGRD", "10 m above ground"),
                ParamFilter::new("VGRD", "10 m above ground"),
            ])
            .iter()
            .map(|e| (e.message_number, e.submessage))
            .collect();
        assert_eq!(subs, [(2, 1), (2, 2)]);
        // both fields: the one message, once, up to the next message
        let both = idx.get_byte_ranges(&[
            ParamFilter::new("UGRD", "10 m above ground"),
            ParamFilter::new("VGRD", "10 m above ground"),
        ]);
        assert_eq!(both, [ByteRange::new(1000, 4999)]);
        // one field of the pair still needs the whole message
        let v = idx.get_byte_ranges(&[ParamFilter::new("VGRD", "10 m above ground")]);
        assert_eq!(v, [ByteRange::new(1000, 4999)]);
        // neighbours are unaffected, and a submessage pair at the end runs to the file end
        let p = idx.get_byte_ranges(&[ParamFilter::new("PRMSL", "mean sea level")]);
        assert_eq!(p, [ByteRange::new(0, 999)]);
        let tail = GribIndex::parse(
            "1:0:d=2026122600:PRMSL:mean sea level:anl:\n\
             2.1:1000:d=2026122600:UGRD:10 m above ground:anl:\n\
             2.2:1000:d=2026122600:VGRD:10 m above ground:anl:\n",
            Some(9000),
        )
        .unwrap();
        let u = tail.get_byte_ranges(&[ParamFilter::new("UGRD", "10 m above ground")]);
        assert_eq!(u, [ByteRange::new(1000, 8999)]);
        assert!(IndexEntry::parse("2.x:1000:d=2026122600:UGRD:surface:anl:").is_err());
    }

    #[test]
    fn test_parameters() {
        let index = GribIndex::parse(SAMPLE_INDEX, None).unwrap();
        let params = index.parameters();

        assert!(params.contains(&"TMP".to_string()));
        assert!(params.contains(&"UGRD".to_string()));
        assert!(params.contains(&"PRMSL".to_string()));
    }

    #[test]
    fn test_levels_for_parameter() {
        let index = GribIndex::parse(
            "1:0:d=2026:TMP:2 m above ground:anl:\n2:100:d=2026:TMP:850 mb:anl:\n3:200:d=2026:TMP:500 mb:anl:",
            None,
        )
        .unwrap();

        let levels = index.levels_for_parameter("TMP");
        assert_eq!(levels.len(), 3);
        assert!(levels.contains(&"2 m above ground".to_string()));
        assert!(levels.contains(&"850 mb".to_string()));
        assert!(levels.contains(&"500 mb".to_string()));
    }

    #[test]
    fn test_last_message_uses_file_size() {
        let index = GribIndex::parse("1:0:d=2026:TMP:surface:anl:", Some(1000)).unwrap();

        let ranges = index.get_byte_ranges(&[ParamFilter::new("TMP", "surface")]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 999); // file_size - 1
    }

    #[test]
    fn test_param_filter_matches() {
        let filter = ParamFilter::new("TMP", "2 m above ground");
        let entry = IndexEntry::parse("1:0:d=2026:TMP:2 m above ground:anl:").unwrap();

        assert!(filter.matches(&entry));

        let non_match = IndexEntry::parse("1:0:d=2026:TMP:850 mb:anl:").unwrap();
        assert!(!filter.matches(&non_match));
    }

    // =========================================================================
    // Edge Case Tests
    // =========================================================================

    #[test]
    fn test_empty_index_file() {
        // Empty content should fail
        let result = GribIndex::parse("", None);
        assert!(result.is_err());

        // Whitespace only should fail
        let result = GribIndex::parse("   \n\n  ", None);
        assert!(result.is_err());
    }

    #[test]
    fn test_single_entry_index() {
        // Single entry with file size
        let index = GribIndex::parse("1:0:d=2026:TMP:surface:anl:", Some(5000)).unwrap();

        assert_eq!(index.len(), 1);
        assert!(!index.is_empty());

        let ranges = index.get_byte_ranges(&[ParamFilter::new("TMP", "surface")]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 4999); // file_size - 1
    }

    #[test]
    fn test_single_entry_no_file_size() {
        // Single entry without file size - should use fallback estimate
        let index = GribIndex::parse("1:1000:d=2026:TMP:surface:anl:", None).unwrap();

        let ranges = index.get_byte_ranges(&[ParamFilter::new("TMP", "surface")]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 1000);
        // Should use the 10MB fallback estimate
        assert_eq!(ranges[0].end, 1000 + 10_000_000);
    }

    #[test]
    fn test_zero_byte_offset_entry() {
        // Entry with byte_offset = 0 (first message in file)
        let index = GribIndex::parse(
            "1:0:d=2026:TMP:surface:anl:\n2:1000:d=2026:RH:surface:anl:",
            Some(5000),
        )
        .unwrap();

        let ranges = index.get_byte_ranges(&[ParamFilter::new("TMP", "surface")]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 999); // Next message starts at 1000, so end is 999
    }

    #[test]
    fn test_adjacent_messages() {
        // Two adjacent messages (byte offsets are consecutive)
        let index = GribIndex::parse(
            "1:0:d=2026:TMP:surface:anl:\n2:100:d=2026:RH:surface:anl:",
            Some(200),
        )
        .unwrap();

        // Get both
        let filters = vec![
            ParamFilter::new("TMP", "surface"),
            ParamFilter::new("RH", "surface"),
        ];
        let ranges = index.get_byte_ranges(&filters);
        assert_eq!(ranges.len(), 2);

        // First: 0-99
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 99);

        // Second: 100-199
        assert_eq!(ranges[1].start, 100);
        assert_eq!(ranges[1].end, 199);

        // When merged, should become single range
        let merged = GribIndex::merge_ranges(ranges, 0);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 199);
    }

    #[test]
    fn test_no_matching_filters() {
        let index = GribIndex::parse(SAMPLE_INDEX, Some(500_000_000)).unwrap();

        let filters = vec![ParamFilter::new("NONEXISTENT", "surface")];

        let matches = index.find_matching_entries(&filters);
        assert!(matches.is_empty());

        let ranges = index.get_byte_ranges(&filters);
        assert!(ranges.is_empty());
    }

    #[test]
    fn test_malformed_lines_skipped() {
        // Mix of valid and invalid lines - invalid should be skipped
        let content = r#"
1:0:d=2026:TMP:surface:anl:
invalid line here
2:1000:d=2026:RH:surface:anl:
also:bad
3:2000:d=2026:PRES:surface:anl:
"#;
        let index = GribIndex::parse(content, Some(5000)).unwrap();

        // Should have parsed 3 valid entries
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn test_saturating_sub_on_zero() {
        // Verify ByteRange handles edge cases with saturating operations
        let range = ByteRange::new(0, 0);
        assert_eq!(range.size(), 1); // 0-0 inclusive is 1 byte
        assert_eq!(range.to_http_range(), "bytes=0-0");
    }

    #[test]
    fn test_file_size_zero() {
        // Edge case: file_size is 0 (should use saturating_sub)
        let index = GribIndex::parse("1:0:d=2026:TMP:surface:anl:", Some(0)).unwrap();

        let ranges = index.get_byte_ranges(&[ParamFilter::new("TMP", "surface")]);
        assert_eq!(ranges.len(), 1);
        // saturating_sub(1) on 0 should give 0, not underflow
        assert_eq!(ranges[0].end, 0);
    }

    #[test]
    fn test_binary_search_correctness() {
        // Verify binary search finds correct end bytes for various positions
        let content = r#"
1:0:d=2026:A:surface:anl:
2:1000:d=2026:B:surface:anl:
3:2000:d=2026:C:surface:anl:
4:3000:d=2026:D:surface:anl:
5:4000:d=2026:E:surface:anl:
"#;
        let index = GribIndex::parse(content, Some(5000)).unwrap();

        // First entry
        let ranges = index.get_byte_ranges(&[ParamFilter::new("A", "surface")]);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 999);

        // Middle entry
        let ranges = index.get_byte_ranges(&[ParamFilter::new("C", "surface")]);
        assert_eq!(ranges[0].start, 2000);
        assert_eq!(ranges[0].end, 2999);

        // Last entry
        let ranges = index.get_byte_ranges(&[ParamFilter::new("E", "surface")]);
        assert_eq!(ranges[0].start, 4000);
        assert_eq!(ranges[0].end, 4999); // Uses file_size
    }
}
