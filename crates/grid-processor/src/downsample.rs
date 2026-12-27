//! Downsampling functions for generating pyramid levels.
//!
//! This module provides functions to reduce grid resolution by a factor of 2,
//! supporting different methods appropriate for various weather data types.

use serde::{Deserialize, Serialize};

/// Method used to downsample grid data.
///
/// The choice of method affects data quality and should be matched to the
/// parameter type:
/// - **Mean**: Best for continuous data (temperature, humidity, pressure)
/// - **Max**: Best for peak/threshold data (reflectivity, precipitation rate)
/// - **Nearest**: Fast, preserves exact values, good for categorical data
///
/// NOTE: These defaults may need parameter-specific tuning in the future.
/// For example, precipitation accumulation might benefit from Sum rather than Mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DownsampleMethod {
    /// Average of 2x2 block - good for continuous data (temperature, humidity)
    #[default]
    Mean,
    /// Maximum of 2x2 block - preserves peaks (reflectivity, precipitation)
    Max,
    /// Minimum of 2x2 block - preserves troughs: visibility, ceiling, minimum temperature /
    /// humidity, lifted index (a fog patch or a low ceiling must not be averaged away with its
    /// clear neighbours)
    Min,
    /// Top-left value of 2x2 block - fast, preserves exact values
    Nearest,
    /// Circular mean of the 2x2 block, for directions in degrees (wind / wave direction): the
    /// block's unit vectors are summed and the direction of the sum is kept, in `[0, 360)`.
    /// The arithmetic mean of 350 and 10 is 180, the opposite of both.
    Circular,
}

/// Parameters whose values are compass directions in degrees (`[0, 360)`, wrapping at north):
/// wind direction, wave directions. A direction is not a quantity on a line: it must be
/// interpolated and averaged on the circle (as unit vectors), never arithmetically, or two
/// northerlies either side of north (350 and 10) become a southerly (180).
///
/// The names are the ones the configured models use (NBM / NDFD `WDIR`, GFS-Wave `WDIR`, `WVDIR`,
/// `SWDIR`, `DIRPW`, plus the GRIB abbreviations `DIRSW`, `DIRC`) and any `*_DIRECTION` name;
/// the same list as `wms-api`'s `rendering::resampling::is_direction_parameter`.
pub fn is_direction_parameter(parameter: &str) -> bool {
    let upper = parameter.to_ascii_uppercase();
    ["WDIR", "WVDIR", "SWDIR", "DIRPW", "DIRSW", "DIRC"].contains(&upper.as_str())
        || upper.ends_with("_DIRECTION")
}

/// Whether the overview (pyramid) levels of a dataset may be used to answer a request.
/// `method` is the method the levels were built with, as the multiscale metadata records it
/// (`MultiscaleMetadata::downsample_method`: "mean", "max", "nearest", "circular", ...).
///
/// - a categorical parameter: never (see [`is_categorical_parameter`]);
/// - a direction: only levels built on the circle or by picking a cell. Grids ingested before
///   directions had their own method hold arithmetic means in their levels (180 where the wind is
///   northerly) and stay in storage until they expire;
/// - anything else: yes.
pub fn overviews_usable(parameter: &str, method: &str) -> bool {
    if is_categorical_parameter(parameter) {
        return false;
    }
    if is_direction_parameter(parameter) {
        return method.eq_ignore_ascii_case("circular") || method.eq_ignore_ascii_case("nearest");
    }
    true
}

/// Parameters whose values are category CODES or on/off flags, not quantities: they must be read
/// from the nearest cell and downsampled by picking a real cell, never blended, and an overview
/// level of one is never used to answer a request.
///
/// MRMS `PRECIP_FLAG` is a code table (0 none, 7 hail, ...). HRRR's `CRAIN` / `CSNOW` / `CFRZR` /
/// `CICEP` are 0/1 flags per precipitation type. They were once left out of this list and
/// averaged, so the overview levels of grids ingested before they were added hold fractions (a 0.25
/// "snow" that is not one cell's value) and every level above 0 of those grids is unusable. New
/// ingests downsample them by nearest; readers must still skip the levels of any parameter named
/// here, because the old grids stay in storage until they expire.
pub fn is_categorical_parameter(parameter: &str) -> bool {
    ["PRECIP_FLAG", "CRAIN", "CSNOW", "CFRZR", "CICEP"]
        .iter()
        .any(|categorical| parameter.eq_ignore_ascii_case(categorical))
}

impl DownsampleMethod {
    /// Get the appropriate downsample method for a parameter.
    ///
    /// This provides sensible defaults based on parameter characteristics.
    /// TODO: Make this configurable via ingestion config in the future.
    pub fn for_parameter(parameter: &str) -> Self {
        let param_upper = parameter.to_uppercase();

        // Categorical codes and flags (MRMS precipitation type: 0 none, 7 hail, ...; HRRR's 0/1
        // precipitation-type masks). Averaging or taking the max of codes invents categories;
        // keep a real one.
        if is_categorical_parameter(parameter) {
            return DownsampleMethod::Nearest;
        }

        // Reflectivity, precipitation rate and hail size - use max to preserve storm signatures.
        // REFC (HRRR composite reflectivity) and MESH (hail size) are matched exactly: neither
        // name contains "REFL", and a loose substring test would catch unrelated names.
        if param_upper.contains("REFL")
            || param_upper.contains("PRECIP_RATE")
            || param_upper.contains("DBZ")
            || param_upper == "REFC"
            || param_upper == "MESH"
        {
            return DownsampleMethod::Max;
        }

        // Directions in degrees are averaged on the circle
        if is_direction_parameter(parameter) {
            return DownsampleMethod::Circular;
        }

        // Most weather data benefits from averaging
        // Temperature, humidity, pressure, wind components, etc.
        DownsampleMethod::Mean
    }

    /// The method a dataset's overview levels are really built with, given the method the
    /// caller asked for (a model config's `downsample:` value, or [`Self::for_parameter`]).
    ///
    /// A direction parameter asked to be reduced arithmetically (`mean`, `max`, `min`: the model
    /// configs say `mean` for `WDIR` / `WVDIR` / `DIRPW`) is reduced on the circle instead;
    /// `nearest` and `circular` are kept, and so is every method of every other parameter.
    /// [`crate::writer::ZarrWriter::write_multiscale`] applies this, so no ingestion path can
    /// store arithmetic means of directions.
    pub fn for_dataset(parameter: &str, requested: DownsampleMethod) -> Self {
        if is_direction_parameter(parameter)
            && !matches!(
                requested,
                DownsampleMethod::Nearest | DownsampleMethod::Circular
            )
        {
            return DownsampleMethod::Circular;
        }
        requested
    }
}

/// Downsample a 2D grid by a factor of 2.
///
/// Takes a grid of size (width, height) and produces a grid of size
/// (width/2, height/2), rounded down for odd dimensions.
///
/// # Arguments
/// * `data` - Input grid data in row-major order
/// * `width` - Width of input grid
/// * `height` - Height of input grid
/// * `method` - Downsampling method to use
///
/// # Returns
/// Tuple of (downsampled_data, new_width, new_height)
pub fn downsample_2x(
    data: &[f32],
    width: usize,
    height: usize,
    method: DownsampleMethod,
) -> (Vec<f32>, usize, usize) {
    let new_width = width / 2;
    let new_height = height / 2;

    if new_width == 0 || new_height == 0 {
        return (vec![], 0, 0);
    }

    let mut output = vec![f32::NAN; new_width * new_height];

    for out_y in 0..new_height {
        for out_x in 0..new_width {
            let in_x = out_x * 2;
            let in_y = out_y * 2;

            // Get 2x2 block values
            let v00 = data.get(in_y * width + in_x).copied().unwrap_or(f32::NAN);
            let v10 = data
                .get(in_y * width + in_x + 1)
                .copied()
                .unwrap_or(f32::NAN);
            let v01 = data
                .get((in_y + 1) * width + in_x)
                .copied()
                .unwrap_or(f32::NAN);
            let v11 = data
                .get((in_y + 1) * width + in_x + 1)
                .copied()
                .unwrap_or(f32::NAN);

            let result = match method {
                DownsampleMethod::Mean => mean_of_block(v00, v10, v01, v11),
                DownsampleMethod::Max => max_of_block(v00, v10, v01, v11),
                DownsampleMethod::Min => min_of_block(v00, v10, v01, v11),
                DownsampleMethod::Nearest => v00, // Top-left value
                DownsampleMethod::Circular => circular_mean(&[v00, v10, v01, v11]),
            };

            output[out_y * new_width + out_x] = result;
        }
    }

    (output, new_width, new_height)
}

/// Calculate mean of a 2x2 block, handling NaN values.
///
/// If all values are NaN, returns NaN.
/// Otherwise, returns the mean of valid (non-NaN) values.
#[inline]
fn mean_of_block(v00: f32, v10: f32, v01: f32, v11: f32) -> f32 {
    let values = [v00, v10, v01, v11];
    let mut sum = 0.0f32;
    let mut count = 0;

    for &v in &values {
        if !v.is_nan() {
            sum += v;
            count += 1;
        }
    }

    if count == 0 {
        f32::NAN
    } else {
        sum / count as f32
    }
}

/// Calculate maximum of a 2x2 block, handling NaN values.
///
/// If all values are NaN, returns NaN.
/// Otherwise, returns the maximum of valid (non-NaN) values.
#[inline]
fn max_of_block(v00: f32, v10: f32, v01: f32, v11: f32) -> f32 {
    let values = [v00, v10, v01, v11];
    let mut max = f32::NEG_INFINITY;
    let mut has_valid = false;

    for &v in &values {
        if !v.is_nan() {
            has_valid = true;
            if v > max {
                max = v;
            }
        }
    }

    if has_valid {
        max
    } else {
        f32::NAN
    }
}

/// Calculate minimum of a 2x2 block, handling NaN values.
///
/// If all values are NaN, returns NaN.
/// Otherwise, returns the minimum of valid (non-NaN) values.
#[inline]
fn min_of_block(v00: f32, v10: f32, v01: f32, v11: f32) -> f32 {
    // f32::min returns the other operand when one is NaN, so NaN survives only if all four are
    v00.min(v10).min(v01).min(v11)
}

/// Circular mean of directions in degrees, ignoring NaN: the direction of the sum of their unit
/// vectors, in `[0, 360)`. NaN if none is valid. Where the vectors cancel (180 and 0: there is
/// no mean direction) the first valid value is returned, so the answer is always a direction
/// that occurs in the input rather than an arbitrary one.
pub fn circular_mean(values: &[f32]) -> f32 {
    circular_weighted_mean(values.iter().map(|v| (*v, 1.0)))
}

/// Weighted circular mean of directions in degrees: each `(direction, weight)` contributes a
/// vector of length `weight`. NaN directions and non-positive weights are skipped. This is the
/// interpolation of a direction between grid cells (weights = the bilinear weights) as well as
/// the mean of a block (equal weights). See [`circular_mean`] for the degenerate cases.
pub fn circular_weighted_mean(values: impl IntoIterator<Item = (f32, f64)>) -> f32 {
    let (mut sin_sum, mut cos_sum) = (0.0f64, 0.0f64);
    let mut first_valid = f32::NAN;
    for (v, weight) in values {
        // negated comparison: a NaN weight is skipped too
        if v.is_nan() || !(weight > 0.0) {
            continue;
        }
        if first_valid.is_nan() {
            first_valid = v;
        }
        let radians = (v as f64).to_radians();
        sin_sum += weight * radians.sin();
        cos_sum += weight * radians.cos();
    }
    if first_valid.is_nan() {
        return f32::NAN;
    }
    if sin_sum.hypot(cos_sum) < 1e-9 {
        return first_valid;
    }
    let degrees = sin_sum.atan2(cos_sum).to_degrees().rem_euclid(360.0) as f32;
    // -1e-7 degrees folds to 359.9999999, which is 360.0 as an f32
    if degrees >= 360.0 {
        0.0
    } else {
        degrees
    }
}

/// Result of pyramid generation for a single level.
#[derive(Debug, Clone)]
pub struct PyramidLevelData {
    /// The downsampled data
    pub data: Vec<f32>,
    /// Width at this level
    pub width: usize,
    /// Height at this level
    pub height: usize,
    /// Level index (0 = native, 1 = 2x downsampled, etc.)
    pub level: u32,
    /// Scale factor relative to native (1, 2, 4, 8, ...)
    pub scale: u32,
}

/// Generate all pyramid levels for a grid.
///
/// Repeatedly downsamples by factor of 2 until the smaller dimension
/// is less than `min_dimension`.
///
/// # Arguments
/// * `data` - Input grid data at native resolution
/// * `width` - Width of input grid
/// * `height` - Height of input grid
/// * `min_dimension` - Stop when min(width, height) < this value
/// * `method` - Downsampling method to use
///
/// # Returns
/// Vector of pyramid levels, starting with level 0 (native resolution).
pub fn generate_pyramid(
    data: &[f32],
    width: usize,
    height: usize,
    min_dimension: usize,
    method: DownsampleMethod,
) -> Vec<PyramidLevelData> {
    let mut levels = Vec::new();

    // Level 0 is the native resolution (we don't copy the data, caller handles it)
    levels.push(PyramidLevelData {
        data: Vec::new(), // Empty - caller already has native data
        width,
        height,
        level: 0,
        scale: 1,
    });

    // Generate downsampled levels. Each level is made from the one before it, borrowed where it
    // already lives: level 1 from the caller's native grid, level n+1 from level n in `levels`.
    // Nothing is copied, so the extra memory is the levels themselves (under 1/3 of the native
    // grid); a `data.to_vec()` here and a clone per level once made it 1.5 x native (2.9 GB for a
    // full-disk GOES band-2 grid).
    let mut current_width = width;
    let mut current_height = height;
    let mut current_level = 0u32;
    let mut current_scale = 1u32;

    loop {
        // Calculate what the next level dimensions would be
        let next_width = current_width / 2;
        let next_height = current_height / 2;

        // Stop if the next level would be below min_dimension or zero
        if next_width == 0 || next_height == 0 {
            break;
        }
        let next_min_dim = next_width.min(next_height);
        if next_min_dim < min_dimension {
            break;
        }

        // Downsample
        let source: &[f32] = match levels.last() {
            Some(previous) if previous.level > 0 => &previous.data,
            _ => data,
        };
        let (new_data, new_width, new_height) =
            downsample_2x(source, current_width, current_height, method);

        current_level += 1;
        current_scale *= 2;

        levels.push(PyramidLevelData {
            data: new_data,
            width: new_width,
            height: new_height,
            level: current_level,
            scale: current_scale,
        });

        current_width = new_width;
        current_height = new_height;
    }

    levels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_downsample_2x_mean() {
        // 4x4 grid with values 1-16
        let data: Vec<f32> = (1..=16).map(|x| x as f32).collect();
        let (result, w, h) = downsample_2x(&data, 4, 4, DownsampleMethod::Mean);

        assert_eq!(w, 2);
        assert_eq!(h, 2);
        assert_eq!(result.len(), 4);

        // Top-left 2x2 block: 1,2,5,6 -> mean = 3.5
        assert!((result[0] - 3.5).abs() < 0.001);
        // Top-right 2x2 block: 3,4,7,8 -> mean = 5.5
        assert!((result[1] - 5.5).abs() < 0.001);
    }

    #[test]
    fn test_downsample_2x_max() {
        let data: Vec<f32> = (1..=16).map(|x| x as f32).collect();
        let (result, w, h) = downsample_2x(&data, 4, 4, DownsampleMethod::Max);

        assert_eq!(w, 2);
        assert_eq!(h, 2);

        // Top-left 2x2 block: 1,2,5,6 -> max = 6
        assert!((result[0] - 6.0).abs() < 0.001);
        // Top-right 2x2 block: 3,4,7,8 -> max = 8
        assert!((result[1] - 8.0).abs() < 0.001);
    }

    #[test]
    fn test_downsample_2x_nearest() {
        let data: Vec<f32> = (1..=16).map(|x| x as f32).collect();
        let (result, _, _) = downsample_2x(&data, 4, 4, DownsampleMethod::Nearest);

        // Top-left of each 2x2 block
        assert!((result[0] - 1.0).abs() < 0.001);
        assert!((result[1] - 3.0).abs() < 0.001);
    }

    #[test]
    fn test_downsample_handles_nan() {
        let data = vec![1.0, f32::NAN, 3.0, 4.0];
        let (result, w, h) = downsample_2x(&data, 2, 2, DownsampleMethod::Mean);

        assert_eq!(w, 1);
        assert_eq!(h, 1);
        // Mean of 1, 3, 4 (ignoring NaN) = 8/3 ≈ 2.667
        assert!((result[0] - 2.667).abs() < 0.01);
    }

    #[test]
    fn test_generate_pyramid() {
        // 16x16 grid
        let data: Vec<f32> = (0..256).map(|x| x as f32).collect();
        let levels = generate_pyramid(&data, 16, 16, 4, DownsampleMethod::Mean);

        // Should have: 16x16, 8x8, 4x4 = 3 levels
        // Level 4 (2x2) would be below min_dimension=4, so not included
        assert_eq!(levels.len(), 3);

        assert_eq!(levels[0].width, 16);
        assert_eq!(levels[0].height, 16);
        assert_eq!(levels[0].level, 0);
        assert_eq!(levels[0].scale, 1);

        assert_eq!(levels[1].width, 8);
        assert_eq!(levels[1].height, 8);
        assert_eq!(levels[1].level, 1);
        assert_eq!(levels[1].scale, 2);

        assert_eq!(levels[2].width, 4);
        assert_eq!(levels[2].height, 4);
        assert_eq!(levels[2].level, 2);
        assert_eq!(levels[2].scale, 4);
    }

    #[test]
    fn test_downsample_method_for_parameter() {
        assert_eq!(
            DownsampleMethod::for_parameter("TMP"),
            DownsampleMethod::Mean
        );
        assert_eq!(
            DownsampleMethod::for_parameter("RH"),
            DownsampleMethod::Mean
        );
        assert_eq!(
            DownsampleMethod::for_parameter("REFL"),
            DownsampleMethod::Max
        );
        assert_eq!(
            DownsampleMethod::for_parameter("PRECIP_RATE"),
            DownsampleMethod::Max
        );
    }
    #[test]
    fn composite_reflectivity_and_hail_size_keep_their_peaks() {
        // Neither name contains "REFL"; with the default they would have been averaged.
        assert_eq!(
            DownsampleMethod::for_parameter("REFC"),
            DownsampleMethod::Max
        );
        assert_eq!(
            DownsampleMethod::for_parameter("refc"),
            DownsampleMethod::Max
        );
        assert_eq!(
            DownsampleMethod::for_parameter("MESH"),
            DownsampleMethod::Max
        );
    }

    #[test]
    fn precipitation_type_codes_are_never_averaged_or_maxed() {
        assert_eq!(
            DownsampleMethod::for_parameter("PRECIP_FLAG"),
            DownsampleMethod::Nearest
        );
        // a 2x2 block of snow(3), hail(7), none(0), rain(1): max would say hail, mean 2.75
        // (a code that means nothing); nearest keeps one of the real values.
        let (out, w, h) = downsample_2x(&[3.0, 7.0, 0.0, 1.0], 2, 2, DownsampleMethod::Nearest);
        assert_eq!((w, h), (1, 1));
        assert!([3.0, 7.0, 0.0, 1.0].contains(&out[0]), "{out:?}");
    }

    /// The four HRRR precipitation-type flags were Mean-downsampled (and read bilinearly), so
    /// their stored overview levels hold fractions. They are categorical now: future ingests pick a
    /// real cell and readers skip the levels.
    #[test]
    fn hrrr_precipitation_type_flags_are_categorical() {
        for flag in ["CRAIN", "CSNOW", "CFRZR", "CICEP", "csnow", "PRECIP_FLAG"] {
            assert!(is_categorical_parameter(flag), "{flag}");
            assert_eq!(
                DownsampleMethod::for_parameter(flag),
                DownsampleMethod::Nearest,
                "{flag}"
            );
        }
        // Precipitation RATE is a quantity: it stays averaged / maxed.
        for quantity in ["PRATE", "PRECIP_RATE", "REFC", "TMP", "CRAINS", "SNOD"] {
            assert!(!is_categorical_parameter(quantity), "{quantity}");
        }
        assert_eq!(
            DownsampleMethod::for_parameter("PRATE"),
            DownsampleMethod::Mean
        );
    }

    #[test]
    fn min_keeps_the_lowest_valid_cell_and_has_the_configs_name() {
        let n = f32::NAN;
        let block = |v: [f32; 4]| downsample_2x(&v, 2, 2, DownsampleMethod::Min).0[0];
        assert_eq!(block([10_000.0, 200.0, 8_000.0, 9_000.0]), 200.0); // a fog patch survives
        assert_eq!(block([n, 3.0, n, 5.0]), 3.0);
        assert_eq!(block([-2.0, n, n, n]), -2.0);
        assert!(block([n; 4]).is_nan());
        // the word the model configs use (`downsample: min`) names it
        assert_eq!(
            serde_json::from_value::<DownsampleMethod>(serde_json::json!("min")).unwrap(),
            DownsampleMethod::Min
        );
        assert_eq!(format!("{:?}", DownsampleMethod::Min).to_lowercase(), "min");
    }

    #[test]
    fn directions_are_averaged_on_the_circle() {
        for name in ["WDIR", "wdir", "WVDIR", "SWDIR", "DIRPW", "wind_direction"] {
            assert!(is_direction_parameter(name), "{name}");
            assert_eq!(
                DownsampleMethod::for_parameter(name),
                DownsampleMethod::Circular
            );
            // a config that says mean / max cannot make it arithmetic; nearest is kept
            assert_eq!(
                DownsampleMethod::for_dataset(name, DownsampleMethod::Mean),
                DownsampleMethod::Circular
            );
            assert_eq!(
                DownsampleMethod::for_dataset(name, DownsampleMethod::Nearest),
                DownsampleMethod::Nearest
            );
        }
        for name in ["WIND", "GUST", "UGRD", "TMP", "DIRECT_RADIATION", "WDIR2"] {
            assert!(!is_direction_parameter(name), "{name}");
            assert_eq!(
                DownsampleMethod::for_dataset(name, DownsampleMethod::Mean),
                DownsampleMethod::Mean
            );
        }

        let block = |v: [f32; 4]| downsample_2x(&v, 2, 2, DownsampleMethod::Circular).0[0];
        let near = |got: f32, want: f32| {
            let d = (got - want).abs();
            assert!(d.min(360.0 - d) < 1e-3, "{got} vs {want}");
            assert!((0.0..360.0).contains(&got), "{got} is not in [0, 360)");
        };
        near(block([350.0, 10.0, 350.0, 10.0]), 0.0);
        near(block([355.0, 5.0, 15.0, 5.0]), 5.0);
        near(block([90.0, 90.0, 90.0, 90.0]), 90.0);
        near(block([170.0, 190.0, 170.0, 190.0]), 180.0);
        // missing cells are left out; an all-missing block is missing
        near(block([f32::NAN, 10.0, 350.0, f32::NAN]), 0.0);
        assert!(block([f32::NAN; 4]).is_nan());
        // opposite directions have no mean: one of them is kept
        let opposed = block([0.0, 180.0, 0.0, 180.0]);
        assert!(opposed == 0.0 || opposed == 180.0, "{opposed}");
    }

    #[test]
    fn old_arithmetic_overviews_of_directions_are_not_usable() {
        assert!(!overviews_usable("WDIR", "mean"));
        assert!(overviews_usable("WDIR", "circular"));
        assert!(overviews_usable("WDIR", "nearest"));
        assert!(overviews_usable("TMP", "mean"));
        assert!(!overviews_usable("PRECIP_FLAG", "nearest"));
    }

    #[test]
    fn exact_names_do_not_catch_lookalikes() {
        for other in ["REFC2", "MESHX", "PRECIP_FLAGS", "QPE_01H", "TCDC", "MSLMA"] {
            assert_eq!(
                DownsampleMethod::for_parameter(other),
                DownsampleMethod::Mean,
                "{other}"
            );
        }
    }
}
