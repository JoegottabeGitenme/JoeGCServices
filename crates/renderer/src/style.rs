//! Style configuration for weather data rendering.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Pre-computed palette for fast indexed PNG rendering.
///
/// Instead of extracting the palette at PNG encoding time (expensive),
/// we pre-compute all possible colors from the style definition at load time.
/// This gives us both fast encoding AND small file sizes.
#[derive(Debug, Clone)]
pub struct PrecomputedPalette {
    /// All unique colors in the palette.
    /// Index 0 is always transparent (0, 0, 0, 0) for NaN/missing values.
    pub colors: Vec<(u8, u8, u8, u8)>,

    /// Coarse lookup table: palette index of 4096 values evenly spaced over the
    /// range (entry `i` is the index for `min + i/4095 * (max - min)`).
    ///
    /// Kept for compatibility. It cannot resolve stops that are closer together
    /// than `range/4095`; rendering uses [`PrecomputedPalette::index_for_value`],
    /// which is exact at every stop.
    pub value_to_index: Vec<u8>,

    /// The value range this palette covers
    pub min_value: f32,
    pub max_value: f32,

    /// Strictly increasing break values: `min_value`, every stop strictly inside
    /// the range, `max_value`.
    breaks: Vec<f32>,
    /// Palette index of each break. The entries between `break_index[k]` and
    /// `break_index[k + 1]` subdivide segment `k` evenly.
    break_index: Vec<u8>,
    /// For 4096 evenly spaced values: the segment containing that value.
    segment_lut: Vec<u8>,
    /// Discrete colour bands (`filled_contour`): every value of a segment takes the
    /// colour of the segment's lower break, nothing is blended.
    discrete: bool,
}

impl PrecomputedPalette {
    /// Palette index for a value in display units (after the style transform).
    ///
    /// NaN maps to index 0 (transparent); values outside the range take the
    /// colour of the nearer range end. A value exactly on a stop gets exactly
    /// that stop's colour.
    #[inline]
    pub fn index_for_value(&self, value: f32) -> u8 {
        if value.is_nan() {
            return 0;
        }
        let n_seg = self.breaks.len() - 1;
        if value <= self.min_value {
            return self.break_index[0];
        }
        if value >= self.max_value {
            return self.break_index[n_seg];
        }

        let t = (value - self.min_value) / (self.max_value - self.min_value);
        let lut_idx = ((t * (PALETTE_LUT_SIZE - 1) as f32) as usize).min(PALETTE_LUT_SIZE - 1);
        let mut k = (self.segment_lut[lut_idx] as usize).min(n_seg - 1);
        while k + 1 < n_seg && value >= self.breaks[k + 1] {
            k += 1;
        }
        while k > 0 && value < self.breaks[k] {
            k -= 1;
        }

        if self.discrete {
            return self.break_index[k];
        }

        let base = self.break_index[k] as u32;
        let steps = self.break_index[k + 1] as u32 - base;
        let (lo, hi) = (self.breaks[k], self.breaks[k + 1]);
        let f = (value - lo) / (hi - lo);
        let j = ((f * steps as f32 + 0.5) as u32).min(steps);
        (base + j) as u8
    }
}

/// Largest number of opaque/semi-transparent palette entries (index 0 is reserved).
const MAX_PALETTE_COLORS: usize = 255;

/// Largest per-channel difference between two colours.
fn color_distance(a: (u8, u8, u8, u8), b: (u8, u8, u8, u8)) -> usize {
    let d = |x: u8, y: u8| (x as i32 - y as i32).unsigned_abs() as usize;
    d(a.0, b.0)
        .max(d(a.1, b.1))
        .max(d(a.2, b.2))
        .max(d(a.3, b.3))
}

/// Style configuration loaded from JSON
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StyleConfig {
    pub version: String,
    pub styles: HashMap<String, StyleDefinition>,
}

/// Value range for the style
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ValueRange {
    pub min: f32,
    pub max: f32,
}

/// A single style definition
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StyleDefinition {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub style_type: String,
    /// Marks this style as the default for the file
    #[serde(default)]
    pub default: bool,
    pub units: Option<String>,
    pub range: Option<ValueRange>,
    pub transform: Option<Transform>,
    #[serde(default)]
    pub stops: Vec<ColorStop>,
    pub interpolation: Option<String>,
    pub out_of_range: Option<String>,
    pub legend: Option<Legend>,
    /// Wind barb rendering configuration (for type: "wind_barbs")
    pub wind: Option<WindBarbStyle>,
    /// Colour wind barbs by speed instead of with `wind.color` (type: "wind_barbs")
    #[serde(default)]
    pub color_by_speed: Option<ColorBySpeed>,
}

/// Speed-dependent barb colour: stops in display units (knots), interpolated
/// linearly and clamped at both ends.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ColorBySpeed {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub stops: Vec<ColorStop>,
}

fn default_true() -> bool {
    true
}

/// `out_of_range` values the renderer implements. "extend" (extend the end colours
/// beyond the range) is the same thing as "clamp".
const OUT_OF_RANGE_MODES: &[&str] = &["clamp", "extend", "transparent", "wrap"];
/// `interpolation` values the renderer implements.
const LINEAR_INTERPOLATIONS: &[&str] = &["linear"];
const STEP_INTERPOLATIONS: &[&str] = &["step", "discrete", "nearest", "none"];

/// Color transformation
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Transform {
    #[serde(rename = "type")]
    pub transform_type: String,
    /// Scale factor for linear transform (value * scale)
    #[serde(default)]
    pub scale: Option<f32>,
    /// Offset for linear transform (value * scale + offset)
    #[serde(default)]
    pub offset: Option<f32>,
}

/// Color stop for gradient
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ColorStop {
    pub value: f32,
    pub color: String,
    pub label: Option<String>,
}

/// Legend configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Legend {
    pub title: Option<String>,
    pub orientation: Option<String>,
    pub ticks: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Wind barb rendering configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WindBarbStyle {
    /// Grid spacing between barbs in pixels (default: 50)
    #[serde(default = "default_wind_spacing")]
    pub spacing: u32,
    /// Size of the barb icon in pixels (default: 25)
    #[serde(default = "default_wind_size")]
    pub size: f32,
    /// Line width for barb strokes. NOT USED: the barbs are pre-drawn glyphs whose
    /// stroke weight scales with `size`. Kept so that existing style files load.
    #[serde(default = "default_wind_line_width")]
    pub line_width: f32,
    /// Color of the barb (hex format, e.g., "#000000")
    #[serde(default = "default_wind_color")]
    pub color: String,
    /// Direction indicates where wind comes FROM (meteorological convention). Only
    /// `true` is supported; a style that says `false` is rejected at load time.
    #[serde(default = "default_direction_from")]
    pub direction_from: bool,
    /// Wind speed below which to show calm indicator (in display units, knots)
    #[serde(default = "default_calm_threshold")]
    pub calm_threshold: f32,
}

fn default_wind_spacing() -> u32 {
    50
}

fn default_wind_size() -> f32 {
    25.0
}

fn default_wind_line_width() -> f32 {
    1.5
}

fn default_wind_color() -> String {
    "#000000".to_string()
}

fn default_direction_from() -> bool {
    true
}

fn default_calm_threshold() -> f32 {
    2.5
}

impl Default for WindBarbStyle {
    fn default() -> Self {
        Self {
            spacing: default_wind_spacing(),
            size: default_wind_size(),
            line_width: default_wind_line_width(),
            color: default_wind_color(),
            direction_from: default_direction_from(),
            calm_threshold: default_calm_threshold(),
        }
    }
}

impl WindBarbStyle {
    /// Convert to BarbConfig for the renderer
    pub fn to_barb_config(&self) -> crate::barbs::BarbConfig {
        crate::barbs::BarbConfig {
            size: self.size as u32,
            spacing: self.spacing,
            color: self.color.clone(),
            speed_colors: Vec::new(),
            // `calm_threshold` is in display units, which are knots for every
            // wind_barbs style (`units: "kt"`).
            calm_threshold_kt: self.calm_threshold as f64,
        }
    }
}

impl StyleConfig {
    /// Load style configuration from JSON string
    ///
    /// Keys whose value the renderer cannot honour are rejected here instead of
    /// being silently ignored: an unknown `interpolation` or `out_of_range`, and
    /// `wind.direction_from: false`.
    pub fn from_json(json_str: &str) -> Result<Self, serde_json::Error> {
        let config: Self = serde_json::from_str(json_str)?;
        config.validate().map_err(serde::de::Error::custom)?;
        Ok(config)
    }

    /// Check every style for option values that are not implemented.
    pub fn validate(&self) -> Result<(), String> {
        let mut names: Vec<&String> = self.styles.keys().collect();
        names.sort();
        for name in names {
            let style = &self.styles[name];
            if let Some(mode) = style.out_of_range.as_deref() {
                if !OUT_OF_RANGE_MODES.contains(&mode) {
                    return Err(format!(
                        "style '{}': out_of_range '{}' is not supported (expected one of {:?})",
                        name, mode, OUT_OF_RANGE_MODES
                    ));
                }
            }
            if let Some(interp) = style.interpolation.as_deref() {
                if !LINEAR_INTERPOLATIONS.contains(&interp)
                    && !STEP_INTERPOLATIONS.contains(&interp)
                {
                    return Err(format!(
                        "style '{}': interpolation '{}' is not supported (expected 'linear' or 'step')",
                        name, interp
                    ));
                }
            }
            if let Some(wind) = &style.wind {
                if !wind.direction_from {
                    return Err(format!(
                        "style '{}': wind.direction_from = false is not supported",
                        name
                    ));
                }
            }
            if let Some(cbs) = &style.color_by_speed {
                if let Some(bad) = cbs.stops.iter().find(|s| hex_to_rgba(&s.color).is_none()) {
                    return Err(format!(
                        "style '{}': color_by_speed colour '{}' is not a hex colour",
                        name, bad.color
                    ));
                }
            }
        }
        Ok(())
    }

    /// Load style configuration from file
    pub fn from_file(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        Ok(Self::from_json(&content)?)
    }

    /// Get a specific style definition
    pub fn get_style(&self, name: &str) -> Option<&StyleDefinition> {
        self.styles.get(name)
    }

    /// Get the default style (the one with `default: true`)
    /// Falls back to looking for a style named "default" for backwards compatibility
    pub fn get_default_style(&self) -> Option<(&String, &StyleDefinition)> {
        // First, look for a style with default: true
        for (name, style) in &self.styles {
            if style.default {
                return Some((name, style));
            }
        }
        // Fallback: look for style named "default" (backwards compat)
        self.styles
            .get_key_value("default")
            .or_else(|| self.styles.iter().next())
    }

    /// Get the default style name
    pub fn default_style_name(&self) -> Option<&str> {
        self.get_default_style().map(|(name, _)| name.as_str())
    }
}

/// Number of entries in the value-to-index lookup table.
/// 4096 (12 bits) provides good precision while keeping memory small (4KB).
const PALETTE_LUT_SIZE: usize = 4096;

impl StyleDefinition {
    /// True when the style draws discrete colour bands instead of a blended ramp:
    /// `type: "filled_contour"` (config/styles/README.md: "Discrete color bands
    /// between threshold values"), or any type with `interpolation: "step"`.
    /// A value takes the colour of the highest stop that is not above it.
    pub fn is_discrete(&self) -> bool {
        self.style_type == "filled_contour"
            || self
                .interpolation
                .as_deref()
                .is_some_and(|i| STEP_INTERPOLATIONS.contains(&i))
    }

    /// True for `out_of_range: "wrap"`: values are taken modulo the range (cyclic
    /// quantities such as a direction in degrees).
    pub fn wraps_out_of_range(&self) -> bool {
        self.out_of_range.as_deref() == Some("wrap")
    }

    /// Pre-compute the palette from style color stops.
    ///
    /// This pre-interpolates all colors at load time so rendering can
    /// output palette indices directly without color interpolation.
    ///
    /// Returns None if the style has no stops or invalid configuration.
    pub fn compute_palette(&self) -> Option<PrecomputedPalette> {
        if self.stops.is_empty() {
            return None;
        }

        // Sort stops by value
        let mut stops = self.stops.clone();
        stops.sort_by(|a, b| {
            a.value
                .partial_cmp(&b.value)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Parse colors
        let parsed_colors: Vec<(f32, (u8, u8, u8, u8))> = stops
            .iter()
            .filter_map(|s| hex_to_rgba(&s.color).map(|c| (s.value, c)))
            .collect();

        if parsed_colors.is_empty() {
            return None;
        }

        // Determine value range
        let min_value = self
            .range
            .as_ref()
            .map(|r| r.min)
            .unwrap_or(parsed_colors[0].0);
        let max_value = self
            .range
            .as_ref()
            .map(|r| r.max)
            .unwrap_or(parsed_colors[parsed_colors.len() - 1].0);
        let range = max_value - min_value;

        if !range.is_finite() || range <= 0.0 {
            return None;
        }

        // The palette is laid out along the colour ramp, not along the value axis.
        //
        // Break values: range.min, every stop strictly inside the range, range.max.
        // Each break gets its own palette entry, so a value sitting exactly on a
        // stop is served with exactly the stop's colour however close the stops
        // are to each other (precipitation: 0 / 0.1 / 0.5 mm/h on a 0..100 ramp).
        // The remaining entries are handed to the segments between breaks in
        // proportion to how much the colour changes across them.
        let mut breaks: Vec<f32> = Vec::with_capacity(parsed_colors.len() + 2);
        breaks.push(min_value);
        for &(v, _) in &parsed_colors {
            if v > min_value && v < max_value && v > breaks[breaks.len() - 1] {
                breaks.push(v);
            }
        }
        breaks.push(max_value);

        if breaks.len() > MAX_PALETTE_COLORS {
            // More stops than palette entries: fall back to an even subdivision.
            breaks = (0..MAX_PALETTE_COLORS)
                .map(|i| min_value + range * i as f32 / (MAX_PALETTE_COLORS - 1) as f32)
                .collect();
            breaks[MAX_PALETTE_COLORS - 1] = max_value;
        }

        let discrete = self.is_discrete();
        let n_seg = breaks.len() - 1;
        let break_colors: Vec<(u8, u8, u8, u8)> = breaks
            .iter()
            .map(|&b| {
                if discrete {
                    band_color_at_value(b, &parsed_colors)
                } else {
                    interpolate_color_at_value(b, &parsed_colors)
                }
            })
            .collect();

        // Number of in-between entries each segment would like: one per colour level
        // (none for discrete bands: a band is a single colour).
        let wanted: Vec<usize> = (0..n_seg)
            .map(|k| {
                if discrete {
                    0
                } else {
                    color_distance(break_colors[k], break_colors[k + 1]).saturating_sub(1)
                }
            })
            .collect();
        let total_wanted: usize = wanted.iter().sum();
        let budget = MAX_PALETTE_COLORS - breaks.len();

        // Index 0 is always transparent (for NaN/missing)
        let mut colors: Vec<(u8, u8, u8, u8)> = Vec::with_capacity(256);
        colors.push((0, 0, 0, 0));
        let mut break_index: Vec<u8> = Vec::with_capacity(breaks.len());

        for k in 0..n_seg {
            break_index.push(colors.len() as u8);
            colors.push(break_colors[k]);
            let inner = if total_wanted <= budget {
                wanted[k]
            } else {
                wanted[k] * budget / total_wanted
            };
            let (lo, hi) = (breaks[k], breaks[k + 1]);
            for j in 1..=inner {
                let value = lo + (hi - lo) * (j as f32 / (inner + 1) as f32);
                colors.push(interpolate_color_at_value(value, &parsed_colors));
            }
        }
        break_index.push(colors.len() as u8);
        colors.push(break_colors[n_seg]);
        debug_assert!(colors.len() <= 256);

        // LUT bin -> segment that contains the bin's lower edge (a starting point
        // for the per-pixel segment search).
        let lut_max = (PALETTE_LUT_SIZE - 1) as f32;
        let segment_lut: Vec<u8> = (0..PALETTE_LUT_SIZE)
            .map(|i| {
                let value = min_value + range * (i as f32 / lut_max);
                let k = breaks[1..n_seg].partition_point(|&b| b <= value);
                k as u8
            })
            .collect();

        let mut palette = PrecomputedPalette {
            colors,
            value_to_index: Vec::new(),
            min_value,
            max_value,
            breaks,
            break_index,
            segment_lut,
            discrete,
        };

        // Coarse uniform LUT (kept for API compatibility; `index_for_value` is exact).
        palette.value_to_index = (0..PALETTE_LUT_SIZE)
            .map(|i| palette.index_for_value(min_value + range * (i as f32 / lut_max)))
            .collect();

        Some(palette)
    }

    /// Get wind barb configuration from this style.
    ///
    /// Returns the configured wind barb settings, or defaults if not specified.
    /// This is only meaningful for styles with `type: "wind_barbs"`.
    ///
    /// With `color_by_speed` (enabled, at least one stop) the barbs are coloured by
    /// speed; otherwise every barb has `wind.color`.
    pub fn get_barb_config(&self) -> crate::barbs::BarbConfig {
        let mut config = self
            .wind
            .as_ref()
            .map(|w| w.to_barb_config())
            .unwrap_or_default();
        if let Some(cbs) = self.color_by_speed.as_ref().filter(|c| c.enabled) {
            let mut stops: Vec<(f32, [u8; 4])> = cbs
                .stops
                .iter()
                .filter_map(|s| hex_to_rgba(&s.color).map(|(r, g, b, a)| (s.value, [r, g, b, a])))
                .collect();
            stops.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            config.speed_colors = stops;
        }
        config
    }

    /// Get the full wind barb style configuration.
    ///
    /// Returns the WindBarbStyle if configured, or default values.
    pub fn get_wind_style(&self) -> WindBarbStyle {
        self.wind.clone().unwrap_or_default()
    }
}

/// Pack RGBA into u32 for hashing
#[inline]
#[allow(dead_code)]
fn pack_color_u32(r: u8, g: u8, b: u8, a: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16) | ((a as u32) << 24)
}

/// Colour of the band containing `value`: the highest stop that is not above the
/// value (the first stop for anything below it). `stops` are sorted by value.
fn band_color_at_value(value: f32, stops: &[(f32, (u8, u8, u8, u8))]) -> (u8, u8, u8, u8) {
    let mut color = match stops.first() {
        Some(s) => s.1,
        None => return (0, 0, 0, 0),
    };
    for &(stop_value, stop_color) in stops {
        if stop_value <= value {
            color = stop_color;
        } else {
            break;
        }
    }
    color
}

/// Interpolate color at a specific value given sorted color stops
fn interpolate_color_at_value(value: f32, stops: &[(f32, (u8, u8, u8, u8))]) -> (u8, u8, u8, u8) {
    if stops.is_empty() {
        return (0, 0, 0, 0);
    }

    // Below first stop
    if value <= stops[0].0 {
        return stops[0].1;
    }

    // Above last stop
    if value >= stops[stops.len() - 1].0 {
        return stops[stops.len() - 1].1;
    }

    // Find surrounding stops
    for i in 0..stops.len() - 1 {
        let (low_val, low_color) = stops[i];
        let (high_val, high_color) = stops[i + 1];

        if value >= low_val && value <= high_val {
            let range = high_val - low_val;
            if range.abs() < 0.0001 {
                return low_color;
            }

            let t = (value - low_val) / range;
            return (
                (low_color.0 as f32 * (1.0 - t) + high_color.0 as f32 * t) as u8,
                (low_color.1 as f32 * (1.0 - t) + high_color.1 as f32 * t) as u8,
                (low_color.2 as f32 * (1.0 - t) + high_color.2 as f32 * t) as u8,
                (low_color.3 as f32 * (1.0 - t) + high_color.3 as f32 * t) as u8,
            );
        }
    }

    stops[stops.len() - 1].1
}

/// Find the closest color in the palette (fallback when palette is full)
#[allow(dead_code)]
fn find_closest_color_index(palette: &[(u8, u8, u8, u8)], target: (u8, u8, u8, u8)) -> u8 {
    let mut best_idx = 0u8;
    let mut best_dist = u32::MAX;

    for (i, &(r, g, b, a)) in palette.iter().enumerate().skip(1) {
        // Simple color distance (could use LAB for better results)
        let dr = (r as i32 - target.0 as i32).abs() as u32;
        let dg = (g as i32 - target.1 as i32).abs() as u32;
        let db = (b as i32 - target.2 as i32).abs() as u32;
        let da = (a as i32 - target.3 as i32).abs() as u32;
        let dist = dr * dr + dg * dg + db * db + da * da;

        if dist < best_dist {
            best_dist = dist;
            best_idx = i as u8;
        }
    }

    best_idx
}

/// Parse hex color string to RGBA
/// Supports both 6-char RGB (#RRGGBB) and 8-char RGBA (#RRGGBBAA) formats
pub fn hex_to_rgba(hex: &str) -> Option<(u8, u8, u8, u8)> {
    let hex = hex.trim_start_matches('#');

    match hex.len() {
        6 => {
            // RGB format - fully opaque
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b, 255))
        }
        8 => {
            // RGBA format
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some((r, g, b, a))
        }
        _ => None,
    }
}

/// Legacy function for backwards compatibility
pub fn hex_to_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    hex_to_rgba(hex).map(|(r, g, b, _)| (r, g, b))
}

/// Contour style configuration (nested format from JSON files)
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContourStyleFile {
    pub version: Option<String>,
    pub metadata: Option<ContourMetadata>,
    pub styles: std::collections::HashMap<String, ContourStyleDefinition>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContourMetadata {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// A single contour style definition within the file
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContourStyleDefinition {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub style_type: String,
    /// Marks this style as the default for the file
    #[serde(default)]
    pub default: bool,
    pub units: Option<String>,
    pub transform: Option<Transform>,
    pub contour: ContourOptions,
    pub legend: Option<Legend>,
}

/// Contour style configuration (flattened for rendering use)
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContourStyle {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub style_type: String,
    pub units: Option<String>,
    pub transform: Option<Transform>,
    pub contour: ContourOptions,
}

/// Contour rendering options
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContourOptions {
    pub levels: Option<Vec<f32>>,
    pub interval: Option<f32>,
    pub unit_conversion: Option<f32>,
    pub min_value: Option<f32>,
    pub max_value: Option<f32>,
    pub line_width: f32,
    #[serde(deserialize_with = "deserialize_color")]
    pub line_color: [u8; 4],
    pub smoothing_passes: Option<u32>,
    pub base: Option<f32>,
    pub major_interval: Option<u32>,
    pub major_line_width: Option<f32>,
    pub labels: Option<bool>,
    pub label_font_size: Option<f32>,
    /// Minimum spacing between labels along a contour (in pixels)
    pub label_spacing: Option<f32>,
    /// Special levels with custom styling (e.g., freezing level)
    pub special_levels: Option<Vec<SpecialLevel>>,
}

/// Special level with custom styling
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpecialLevel {
    /// The value in display units (e.g., 0 for 0°C)
    pub value: f32,
    /// Custom line color for this level
    #[serde(default, deserialize_with = "deserialize_color_option")]
    pub line_color: Option<[u8; 4]>,
    /// Custom line width for this level
    pub line_width: Option<f32>,
    /// Custom label for this level (e.g., "Freezing")
    pub label: Option<String>,
}

/// Custom deserializer for optional color
fn deserialize_color_option<'de, D>(deserializer: D) -> Result<Option<[u8; 4]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};

    struct ColorOptionVisitor;

    impl<'de> Visitor<'de> for ColorOptionVisitor {
        type Value = Option<[u8; 4]>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str(
                "a hex color string like '#FF0000', an RGBA array [255, 0, 0, 255], or null",
            )
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let hex = value.trim_start_matches('#');
            if hex.len() == 6 {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(de::Error::custom)?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(de::Error::custom)?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(de::Error::custom)?;
                Ok(Some([r, g, b, 255]))
            } else if hex.len() == 8 {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(de::Error::custom)?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(de::Error::custom)?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(de::Error::custom)?;
                let a = u8::from_str_radix(&hex[6..8], 16).map_err(de::Error::custom)?;
                Ok(Some([r, g, b, a]))
            } else {
                Err(de::Error::custom(format!("invalid hex color: {}", value)))
            }
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let r = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(0, &self))?;
            let g = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(1, &self))?;
            let b = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(2, &self))?;
            let a = seq.next_element()?.unwrap_or(255u8);
            Ok(Some([r, g, b, a]))
        }
    }

    deserializer.deserialize_any(ColorOptionVisitor)
}

/// Custom deserializer for color that handles both hex strings and arrays
fn deserialize_color<'de, D>(deserializer: D) -> Result<[u8; 4], D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};

    struct ColorVisitor;

    impl<'de> Visitor<'de> for ColorVisitor {
        type Value = [u8; 4];

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter
                .write_str("a hex color string like '#FF0000' or an RGBA array [255, 0, 0, 255]")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let hex = value.trim_start_matches('#');
            if hex.len() == 6 {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(de::Error::custom)?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(de::Error::custom)?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(de::Error::custom)?;
                Ok([r, g, b, 255])
            } else if hex.len() == 8 {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(de::Error::custom)?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(de::Error::custom)?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(de::Error::custom)?;
                let a = u8::from_str_radix(&hex[6..8], 16).map_err(de::Error::custom)?;
                Ok([r, g, b, a])
            } else {
                Err(de::Error::custom(format!("invalid hex color: {}", value)))
            }
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let r = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(0, &self))?;
            let g = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(1, &self))?;
            let b = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(2, &self))?;
            let a = seq.next_element()?.unwrap_or(255u8);
            Ok([r, g, b, a])
        }
    }

    deserializer.deserialize_any(ColorVisitor)
}

impl ContourStyle {
    /// Load the default contour style from JSON file
    /// Looks for a style with `default: true`, falls back to "default" name
    pub fn from_file(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let json: serde_json::Value = serde_json::from_str(&content)?;

        // Find the default style name
        if let Some(styles) = json.get("styles").and_then(|s| s.as_object()) {
            // First look for a style with default: true
            for (name, style) in styles {
                if style
                    .get("default")
                    .and_then(|d| d.as_bool())
                    .unwrap_or(false)
                {
                    return Self::from_file_with_style(path, name);
                }
            }
            // Fallback to "default" name for backwards compat
            if styles.contains_key("default") {
                return Self::from_file_with_style(path, "default");
            }
            // Last resort: use first style
            if let Some(name) = styles.keys().next() {
                return Self::from_file_with_style(path, name);
            }
        }

        // Fall back to flat format (direct ContourStyle)
        Ok(serde_json::from_str(&content)?)
    }

    /// Load a specific style variant from JSON file
    /// Supports mixed-type style files (gradient + contour + numbers in same file)
    pub fn from_file_with_style(
        path: &str,
        style_name: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;

        // Parse as generic JSON first to handle mixed-type style files
        let json: serde_json::Value = serde_json::from_str(&content)?;

        // Try to get the specific style from styles map
        if let Some(styles) = json.get("styles").and_then(|s| s.as_object()) {
            if let Some(style_value) = styles.get(style_name) {
                // Parse just this one style as ContourStyleDefinition
                let style_def: ContourStyleDefinition = serde_json::from_value(style_value.clone())
                    .map_err(|e| format!("Failed to parse style '{}': {}", style_name, e))?;

                return Ok(ContourStyle {
                    name: style_def.name.clone(),
                    title: Some(style_def.name.clone()),
                    description: style_def.description.clone(),
                    style_type: style_def.style_type.clone(),
                    units: style_def.units.clone(),
                    transform: style_def.transform.clone(),
                    contour: style_def.contour.clone(),
                });
            } else {
                return Err(format!("Style '{}' not found in {}", style_name, path).into());
            }
        }

        // Fall back to flat format (direct ContourStyle)
        Ok(serde_json::from_str(&content)?)
    }

    /// Generate contour levels from the configuration
    pub fn generate_levels(&self, data_min: f32, data_max: f32) -> Vec<f32> {
        // If levels are explicitly specified, use them
        if let Some(ref levels) = self.contour.levels {
            return levels.clone();
        }

        // Otherwise generate from interval
        if let Some(interval) = self.contour.interval {
            let min = self.contour.min_value.unwrap_or(data_min);
            let max = self.contour.max_value.unwrap_or(data_max);
            let base = self.contour.base.unwrap_or(0.0);

            // Generate levels in display units (e.g., Celsius) on the lattice
            // base + k * interval, so that levels align with nice values like 0°C.
            // Bounded and index-based: see `contour::levels_on_lattice` (a huge or
            // non-finite data range, or interval <= 0, used to loop forever here).
            let mut levels = crate::contour::levels_on_lattice(min, max, base, interval);

            // Add special levels that aren't already in the list
            // (e.g., 32°F freezing level when using 10°F intervals)
            if let Some(ref special_levels) = self.contour.special_levels {
                for special in special_levels {
                    let special_val = special.value;
                    // Only add if within range and not already present
                    if special_val >= min && special_val <= max {
                        let already_present =
                            levels.iter().any(|&l| (l - special_val).abs() < 0.01);
                        if !already_present {
                            levels.push(special_val);
                        }
                    }
                }
            }

            // Sort levels
            levels.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

            // Convert to data units if unit_conversion is specified
            if let Some(conversion) = self.contour.unit_conversion {
                levels.iter().map(|&l| l + conversion).collect()
            } else {
                levels
            }
        } else {
            vec![]
        }
    }
}

// Note: Sentinel value handling is now done during ingestion (see ingestion crate).
// The renderer only needs to handle NaN values for transparency.

/// Apply a unit transform to a single value
pub fn apply_transform(value: f32, transform: Option<&Transform>) -> f32 {
    match transform {
        Some(t) => {
            let transform_type = t.transform_type.to_lowercase();
            if transform_type == "pa_to_hpa" {
                value / 100.0
            } else if transform_type == "k_to_c" || transform_type == "kelvin_to_celsius" {
                value - 273.15
            } else if transform_type == "k_to_f" || transform_type == "kelvin_to_fahrenheit" {
                (value - 273.15) * 9.0 / 5.0 + 32.0
            } else if transform_type == "m_to_km" {
                value / 1000.0
            } else if transform_type == "ms_to_mph" || transform_type == "mps_to_mph" {
                value * 2.23694
            } else if transform_type == "mps_to_knots" {
                value * 1.94384
            } else if transform_type == "linear" {
                // Linear transform: value * scale + offset
                let scale = t.scale.unwrap_or(1.0);
                let offset = t.offset.unwrap_or(0.0);
                value * scale + offset
            } else {
                value
            }
        }
        None => value,
    }
}

/// Apply style-based color mapping to data
///
/// # Performance
/// Uses rayon for parallel row processing. Each row is processed independently
/// across multiple CPU cores. Buffer pooling reduces allocation overhead under load.
pub fn apply_style_gradient(
    data: &[f32],
    width: usize,
    height: usize,
    style: &StyleDefinition,
) -> Vec<u8> {
    // Use buffer pool for the pixel buffer
    crate::buffer_pool::take_pixel_buffer(width, height, |pixels| {
        apply_style_gradient_into(data, width, height, style, pixels);
    })
}

/// Apply style-based color mapping into a pre-allocated buffer.
///
/// This is the internal implementation that writes to a provided buffer.
/// Note: `height` is only used for debug validation.
fn apply_style_gradient_into(
    data: &[f32],
    width: usize,
    height: usize,
    style: &StyleDefinition,
    pixels: &mut [u8],
) {
    // Validate buffer size matches expected dimensions
    debug_assert_eq!(
        pixels.len(),
        width * height * 4,
        "pixel buffer size mismatch: expected {}x{}x4={}, got {}",
        width,
        height,
        width * height * 4,
        pixels.len()
    );

    // Extract color stops and sort by value
    let mut stops = style.stops.clone();
    stops.sort_by(|a, b| {
        a.value
            .partial_cmp(&b.value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    if stops.is_empty() {
        return;
    }

    // Convert hex colors to RGBA (supports 6-char RGB and 8-char RGBA)
    let colors: Vec<Option<(u8, u8, u8, u8)>> =
        stops.iter().map(|s| hex_to_rgba(&s.color)).collect();
    let stop_values: Vec<f32> = stops.iter().map(|s| s.value).collect();

    // Get the transform from the style
    let transform = style.transform.clone();

    // Use range from style if specified, otherwise use stop boundaries
    let min_range = style
        .range
        .as_ref()
        .map(|r| r.min)
        .unwrap_or(stop_values[0]);
    let max_range = style
        .range
        .as_ref()
        .map(|r| r.max)
        .unwrap_or(stop_values[stop_values.len() - 1]);

    // out_of_range: "clamp" (default; "extend" is the same), "transparent" or "wrap"
    let out_of_range_transparent = style.out_of_range.as_deref() == Some("transparent");
    let wrap = style.wraps_out_of_range() && max_range > min_range;
    // filled_contour / step interpolation: discrete bands, no blending
    let discrete = style.is_discrete();

    let row_bytes = width * 4;

    // Process rows in parallel
    pixels
        .par_chunks_mut(row_bytes)
        .enumerate()
        .for_each(|(y, row)| {
            let data_row_start = y * width;

            for x in 0..width {
                let data_idx = data_row_start + x;
                let pixel_idx = x * 4;

                if data_idx >= data.len() {
                    break;
                }

                let raw_value = data[data_idx];

                // Handle NaN as transparent (sentinel values are converted to NaN during ingestion)
                if raw_value.is_nan() {
                    row[pixel_idx] = 0;
                    row[pixel_idx + 1] = 0;
                    row[pixel_idx + 2] = 0;
                    row[pixel_idx + 3] = 0;
                    continue;
                }

                // Apply transform to convert to display units
                let mut value = apply_transform(raw_value, transform.as_ref());

                // Cyclic quantity: fold the value into the range
                if wrap && value.is_finite() && (value < min_range || value > max_range) {
                    value = min_range + (value - min_range).rem_euclid(max_range - min_range);
                }

                // Handle out-of-range values: transparent, or the colour of the
                // nearer range end (the same rule as the indexed path).
                if value < min_range || value > max_range {
                    if out_of_range_transparent {
                        row[pixel_idx] = 0;
                        row[pixel_idx + 1] = 0;
                        row[pixel_idx + 2] = 0;
                        row[pixel_idx + 3] = 0;
                        continue;
                    }
                    value = if value < min_range {
                        min_range
                    } else {
                        max_range
                    };
                }

                // Find the two surrounding color stops
                let mut low_idx = 0;
                let mut high_idx = stop_values.len() - 1;

                for (i, &stop_val) in stop_values.iter().enumerate() {
                    if stop_val <= value {
                        low_idx = i;
                    }
                    if stop_val >= value && i > 0 {
                        high_idx = i;
                        break;
                    }
                }

                // Discrete band: the colour of the highest stop not above the
                // value. Otherwise interpolate between the two surrounding stops.
                let (r, g, b, a) = if low_idx == high_idx || discrete {
                    match colors[low_idx] {
                        Some((r, g, b, a)) => (r, g, b, a),
                        None => (200, 200, 200, 255),
                    }
                } else {
                    let low_val = stop_values[low_idx];
                    let high_val = stop_values[high_idx];
                    let t = if (high_val - low_val).abs() < 0.001 {
                        0.0
                    } else {
                        ((value - low_val) / (high_val - low_val)).clamp(0.0, 1.0)
                    };

                    match (colors[low_idx], colors[high_idx]) {
                        (Some((r1, g1, b1, a1)), Some((r2, g2, b2, a2))) => {
                            let r = (r1 as f32 * (1.0 - t) + r2 as f32 * t) as u8;
                            let g = (g1 as f32 * (1.0 - t) + g2 as f32 * t) as u8;
                            let b = (b1 as f32 * (1.0 - t) + b2 as f32 * t) as u8;
                            let a = (a1 as f32 * (1.0 - t) + a2 as f32 * t) as u8;
                            (r, g, b, a)
                        }
                        _ => (200, 200, 200, 255),
                    }
                };

                row[pixel_idx] = r;
                row[pixel_idx + 1] = g;
                row[pixel_idx + 2] = b;
                row[pixel_idx + 3] = a;
            }
        });
}

/// Apply style-based color mapping, outputting palette indices directly.
///
/// This is much faster than `apply_style_gradient()` + palette extraction because:
/// 1. Outputs 1 byte per pixel instead of 4
/// 2. Uses simple LUT lookup instead of color interpolation
/// 3. Palette is pre-computed at style load time
///
/// # Arguments
/// * `data` - Input weather data values
/// * `width` - Image width
/// * `height` - Image height
/// * `palette` - Pre-computed palette from `StyleDefinition::compute_palette()`
/// * `style` - Style definition (for transform)
///
/// # Returns
/// Vec of palette indices (1 byte per pixel), ready for indexed PNG encoding
///
/// # Performance
/// Uses buffer pooling to reduce allocation overhead under high load.
pub fn apply_style_gradient_indexed(
    data: &[f32],
    width: usize,
    height: usize,
    palette: &PrecomputedPalette,
    style: &StyleDefinition,
) -> Vec<u8> {
    // Use buffer pool for the index buffer
    crate::buffer_pool::take_index_buffer(width, height, |indices| {
        apply_style_gradient_indexed_into(data, width, height, palette, style, indices);
    })
}

/// Apply style-based color mapping into a pre-allocated index buffer.
/// Note: `height` is only used for debug validation.
fn apply_style_gradient_indexed_into(
    data: &[f32],
    width: usize,
    height: usize,
    palette: &PrecomputedPalette,
    style: &StyleDefinition,
    indices: &mut [u8],
) {
    // Validate buffer size matches expected dimensions
    debug_assert_eq!(
        indices.len(),
        width * height,
        "index buffer size mismatch: expected {}x{}={}, got {}",
        width,
        height,
        width * height,
        indices.len()
    );

    let transform = style.transform.as_ref();
    let min_value = palette.min_value;
    let max_value = palette.max_value;

    // Get out_of_range behavior
    let out_of_range_transparent = style.out_of_range.as_deref() == Some("transparent");
    let wrap = style.wraps_out_of_range() && max_value > min_value;

    // Index for below-range values (colour of the range minimum, or 0 if transparent)
    let below_range_idx = if out_of_range_transparent {
        0
    } else {
        palette.index_for_value(min_value)
    };
    // Index for above-range values (colour of the range maximum, or 0 if transparent)
    let above_range_idx = if out_of_range_transparent {
        0
    } else {
        palette.index_for_value(max_value)
    };

    // Process rows in parallel
    indices
        .par_chunks_mut(width)
        .enumerate()
        .for_each(|(y, row)| {
            let data_row_start = y * width;

            for x in 0..width {
                let data_idx = data_row_start + x;

                if data_idx >= data.len() {
                    break;
                }

                let raw_value = data[data_idx];

                // Handle NaN -> transparent (index 0)
                // Sentinel values are converted to NaN during ingestion
                if raw_value.is_nan() {
                    row[x] = 0;
                    continue;
                }

                // Apply transform
                let mut value = apply_transform(raw_value, transform);

                // Cyclic quantity: fold the value into the range
                if wrap && value.is_finite() && (value < min_value || value > max_value) {
                    value = min_value + (value - min_value).rem_euclid(max_value - min_value);
                }

                // Handle out-of-range
                if value < min_value {
                    row[x] = below_range_idx;
                    continue;
                }

                if value > max_value {
                    row[x] = above_range_idx;
                    continue;
                }

                // Exact piecewise lookup (see `PrecomputedPalette::index_for_value`)
                row[x] = palette.index_for_value(value);
            }
        });
}

// Tests have been moved to tests/style_tests.rs
