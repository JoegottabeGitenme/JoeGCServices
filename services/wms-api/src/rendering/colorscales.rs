//! Color scale rendering for weather data.
//!
//! This module provides color mapping functions that load styles from JSON configuration
//! files in `config/styles/`. The JSON files are the **single source of truth** for all
//! color scales.
//!
//! Style files are determined by the layer configuration in `config/layers/*.yaml`.
//! Each layer defines its `style_file` which maps to a file in `config/styles/`.
//!
//! ## Performance
//!
//! For optimal performance, use `render_with_style_file_indexed()` which:
//! - Pre-computes palettes from style definitions (cached)
//! - Renders directly to palette indices (1 byte/pixel instead of 4)
//! - Produces indexed PNGs that are ~40% smaller
//! - Achieves 3-4x faster full pipeline performance
//!
//! ## Error Handling
//!
//! If a style file cannot be loaded or doesn't contain the requested style, an error
//! is returned. **There is no fallback** - all layers must have properly configured
//! styles. This ensures consistent colors across all tiles.

use once_cell::sync::Lazy;
use renderer::style::{
    apply_style_gradient, apply_style_gradient_indexed, PrecomputedPalette, StyleConfig,
};
use std::collections::HashMap;
use std::sync::RwLock;

// ============================================================================
// Pre-computed palette cache
// ============================================================================

/// Cache for pre-computed palettes, keyed by (style_file_path, style_name) and
/// holding the style file revision the palette was computed from. A palette of
/// another revision (the file was edited) is recomputed, so a colour-ramp edit
/// takes effect without a restart.
static PALETTE_CACHE: Lazy<RwLock<HashMap<(String, String), (String, PrecomputedPalette)>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Get or compute a palette for the given style.
fn get_or_compute_palette(
    style_file_path: &str,
    style_name: &str,
    config: &StyleConfig,
) -> Result<PrecomputedPalette, String> {
    get_or_compute_palette_at(
        style_file_path,
        style_name,
        config,
        &crate::tile_version::style_revision(style_file_path),
    )
}

/// [`get_or_compute_palette`] for a known revision of the style file.
fn get_or_compute_palette_at(
    style_file_path: &str,
    style_name: &str,
    config: &StyleConfig,
    revision: &str,
) -> Result<PrecomputedPalette, String> {
    let cache_key = (style_file_path.to_string(), style_name.to_string());

    // Try to get from cache first (read lock)
    {
        let cache = PALETTE_CACHE.read().unwrap();
        if let Some((cached_revision, palette)) = cache.get(&cache_key) {
            if cached_revision == revision {
                return Ok(palette.clone());
            }
        }
    }

    // Not in cache, compute it (write lock)
    let mut cache = PALETTE_CACHE.write().unwrap();

    // Double-check after acquiring write lock
    if let Some((cached_revision, palette)) = cache.get(&cache_key) {
        if cached_revision == revision {
            return Ok(palette.clone());
        }
    }

    // Get the style definition
    let style = if style_name == "default" || style_name.is_empty() {
        config.get_default_style().map(|(_, s)| s)
    } else {
        config.get_style(style_name)
    }
    .ok_or_else(|| format!("Style '{}' not found in '{}'", style_name, style_file_path))?;

    // Compute palette
    let palette = style.compute_palette().ok_or_else(|| {
        format!(
            "Failed to compute palette for style '{}' in '{}'",
            style_name, style_file_path
        )
    })?;

    // Cache it (replacing a palette of an older revision of the file)
    cache.insert(cache_key, (revision.to_string(), palette.clone()));

    Ok(palette)
}

// ============================================================================
// Color conversion utilities (test-only)
// ============================================================================

/// Convert HSV to RGB (simplified version)
///
/// # Arguments
/// * `h` - Hue in degrees (0-360)
/// * `s` - Saturation (0-1)
/// * `v` - Value/brightness (0-1)
///
/// # Returns
/// RGB tuple as (u8, u8, u8)
#[cfg(test)]
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h % 360.0;
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;

    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    (
        ((r + m) * 255.0) as u8,
        ((g + m) * 255.0) as u8,
        ((b + m) * 255.0) as u8,
    )
}

// ============================================================================
// Style-based rendering
// ============================================================================

/// Indexed rendering result containing palette indices and pre-computed palette.
pub struct IndexedRenderResult {
    /// Palette indices (1 byte per pixel)
    pub indices: Vec<u8>,
    /// Pre-computed palette for PNG encoding
    pub palette: PrecomputedPalette,
}

/// Render data to palette indices using a pre-computed palette.
///
/// This is the **fastest rendering path** for weather tiles:
/// - Palettes are computed once per style and cached
/// - Outputs 1 byte per pixel instead of 4 (RGBA)
/// - Combined with `create_png_from_precomputed()` for optimal performance
///
/// # Arguments
/// * `data` - Grid data values to render
/// * `style_file_path` - Full path to the style JSON file
/// * `style_name` - Optional specific style name; if None, uses the default style
/// * `width` - Output image width in pixels
/// * `height` - Output image height in pixels
///
/// # Returns
/// `IndexedRenderResult` containing palette indices and the pre-computed palette,
/// or an error if the style cannot be loaded.
///
/// # Example
/// ```text
/// let result = render_with_style_file_indexed(&data, "config/styles/temperature.json", None, 256, 256)?;
/// let png = renderer::png::create_png_from_precomputed(&result.indices, 256, 256, &result.palette)?;
/// ```
pub fn render_with_style_file_indexed(
    data: &[f32],
    style_file_path: &str,
    style_name: Option<&str>,
    width: usize,
    height: usize,
) -> Result<IndexedRenderResult, String> {
    let config = StyleConfig::from_file(style_file_path)
        .map_err(|e| format!("Failed to load style file '{}': {}", style_file_path, e))?;

    let effective_style_name = style_name.unwrap_or("default");

    // Get or compute the palette (cached)
    let palette = get_or_compute_palette(style_file_path, effective_style_name, &config)?;

    // Get the style definition for rendering
    let style = if effective_style_name == "default" {
        config.get_default_style().map(|(_, s)| s)
    } else {
        config.get_style(effective_style_name)
    }
    .ok_or_else(|| format!("Style '{}' not found", effective_style_name))?;

    // Check style type
    if style.style_type != "gradient" && style.style_type != "filled_contour" {
        return Err(format!(
            "Style type '{}' is not suitable for indexed rendering. Expected 'gradient' or 'filled_contour'.",
            style.style_type
        ));
    }

    // Render to indices
    let indices = apply_style_gradient_indexed(data, width, height, &palette, style);

    Ok(IndexedRenderResult { indices, palette })
}

/// Render data using a style loaded from the given style file path.
///
/// This returns RGBA pixel data. For better performance, consider using
/// `render_with_style_file_indexed()` which outputs palette indices directly.
///
/// # Arguments
/// * `data` - Grid data values to render
/// * `style_file_path` - Full path to the style JSON file
/// * `style_name` - Optional specific style name; if None, uses the default style
/// * `width` - Output image width in pixels
/// * `height` - Output image height in pixels
///
/// # Returns
/// RGBA pixel data as `Vec<u8>` (length = width * height * 4), or an error if the style
/// cannot be loaded or is invalid.
///
/// # Errors
/// Returns an error if:
/// - The style file cannot be loaded
/// - The requested style name is not found in the file
/// - The style type is not suitable for gradient rendering
#[cfg_attr(not(test), allow(dead_code))] // Used in tests
pub fn render_with_style_file(
    data: &[f32],
    style_file_path: &str,
    style_name: Option<&str>,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, String> {
    let config = StyleConfig::from_file(style_file_path)
        .map_err(|e| format!("Failed to load style file '{}': {}", style_file_path, e))?;

    // Get requested style or default style
    // When style_name is "default" or None, use the default style from the config
    let style = if let Some(name) = style_name.filter(|n| *n != "default") {
        config.get_style(name).ok_or_else(|| {
            format!(
                "Style '{}' not found in style file '{}'. Available styles: {:?}",
                name,
                style_file_path,
                config.styles.keys().collect::<Vec<_>>()
            )
        })?
    } else {
        config.get_default_style().map(|(_, s)| s).ok_or_else(|| {
            format!(
                "No default style defined in style file '{}'. Available styles: {:?}",
                style_file_path,
                config.styles.keys().collect::<Vec<_>>()
            )
        })?
    };

    // Check if the style type is "gradient" or similar that we can render
    if style.style_type == "gradient" || style.style_type == "filled_contour" {
        Ok(apply_style_gradient(data, width, height, style))
    } else {
        Err(format!(
            "Style type '{}' in '{}' is not suitable for gradient rendering. Expected 'gradient' or 'filled_contour'.",
            style.style_type,
            style_file_path
        ))
    }
}

// Note: There is intentionally no fallback rendering function.
// All layers MUST have a valid style file configured. If style loading fails,
// the rendering will return an error rather than silently using incorrect colors.
// This ensures consistent rendering across all tiles.

#[cfg(test)]
mod palette_cache_tests {
    use super::*;

    /// WX-057: the palette cache had no invalidation, so an edited colour ramp
    /// was ignored until the process restarted. A palette is now tied to the
    /// revision of the style file it was computed from.
    #[test]
    fn an_edited_style_file_gets_a_new_palette() {
        let styles = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/styles");
        let before = StyleConfig::from_file(&format!("{styles}/temperature.json")).unwrap();
        // stands in for the same file after an edit: other stops, other colours
        let after = StyleConfig::from_file(&format!("{styles}/cape.json")).unwrap();
        let path = "wx057/edited-style.json";

        let first = get_or_compute_palette_at(path, "default", &before, "s00000001").unwrap();
        // same revision: served from the cache, whatever config is passed
        let cached = get_or_compute_palette_at(path, "default", &after, "s00000001").unwrap();
        assert_eq!(first.colors, cached.colors);

        // the file changed: recomputed from the new contents
        let second = get_or_compute_palette_at(path, "default", &after, "s00000002").unwrap();
        let expected = after
            .get_default_style()
            .and_then(|(_, style)| style.compute_palette())
            .unwrap();
        assert_eq!(second.colors, expected.colors);
        assert_ne!(first.colors, second.colors);
        // and the new one is what stays cached
        let again = get_or_compute_palette_at(path, "default", &before, "s00000002").unwrap();
        assert_eq!(again.colors, second.colors);
    }
}
