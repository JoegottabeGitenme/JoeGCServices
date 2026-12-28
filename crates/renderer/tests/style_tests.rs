//! Tests for style-based rendering functionality.
//!
//! Tests the style definition parsing, palette computation, and gradient rendering.

use renderer::style::{
    apply_style_gradient, apply_style_gradient_indexed, apply_transform, StyleConfig,
    StyleDefinition,
};

// ============================================================================
// Color parsing tests
// ============================================================================

#[test]
fn test_hex_to_rgb() {
    // Test with hash prefix
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "stops": [
                    {"value": 0, "color": "#FF0000"},
                    {"value": 100, "color": "#00FF00"}
                ]
            }
        }
    }"##;
    let config = StyleConfig::from_json(json).unwrap();

    let style = config.get_style("test").unwrap();
    assert!(!style.stops.is_empty());
}

// ============================================================================
// Transform tests
// ============================================================================

#[test]
fn test_linear_transform() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "gradient": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {
                    "type": "linear",
                    "scale": 0.0167,
                    "offset": 0
                },
                "stops": [
                    {"value": 0, "color": "#000000"},
                    {"value": 100, "color": "#FFFFFF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("gradient").unwrap();

    // Verify transform is parsed
    assert!(style.transform.is_some());
    let t = style.transform.as_ref().unwrap();
    assert_eq!(t.transform_type, "linear");
    assert_eq!(t.scale, Some(0.0167));
    assert_eq!(t.offset, Some(0.0));

    // Test transform application
    let raw_value: f32 = 35500.0;
    let transformed = apply_transform(raw_value, style.transform.as_ref());
    let expected = 35500.0 * 0.0167;
    assert!(
        (transformed - expected).abs() < 0.01,
        "Expected {}, got {}",
        expected,
        transformed
    );
}

/// GFS stores geopotential height in geopotential metres (gpm); the shipped style shows decameters
/// (dkm), so its linear transform must be x 0.1. It once was 0.0167, calibrated to 10 mb data that
/// the ingester had stored (mislabelled) as "1000 mb"; once real levels landed, 500 mb (5500 gpm)
/// came out as ~92 and the whole layer rendered in the first stop's colour.
#[test]
fn test_geopotential_style_is_calibrated_for_gpm() {
    let path = format!(
        "{}/../../config/styles/geopotential.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let config = StyleConfig::from_file(&path).expect("config/styles/geopotential.json loads");

    for name in ["gradient", "isolines"] {
        let style = config.get_style(name).unwrap();
        let t = style
            .transform
            .as_ref()
            .expect("geopotential styles transform gpm to dkm");
        assert_eq!(t.transform_type, "linear", "{name}");
        assert_eq!(t.scale, Some(0.1), "{name}: gpm -> dkm is x 0.1");
        assert_eq!(t.offset.unwrap_or(0.0), 0.0, "{name}");
        assert!(
            (apply_transform(5500.0, Some(t)) - 550.0).abs() < 0.01,
            "{name}: a 5500 gpm 500 mb surface is 550 dkm"
        );
    }

    // The gradient is tuned for 500 mb: heights there land on the intended stops, not on a clamp.
    let style = config.get_style("gradient").unwrap();
    let first = style.stops.first().unwrap().color.clone();
    let last = style.stops.last().unwrap().color.clone();
    let rgba = |gpm: f32| -> [u8; 4] {
        let px = apply_style_gradient(&[gpm], 1, 1, style);
        [px[0], px[1], px[2], px[3]]
    };
    let hex = |c: &str| -> [u8; 4] {
        let v = u32::from_str_radix(c.trim_start_matches('#'), 16).unwrap();
        [(v >> 16) as u8, (v >> 8) as u8, v as u8, 255]
    };
    assert_eq!(rgba(5500.0), hex("#E0F3F8"), "550 dkm is the 550 stop");
    assert_eq!(rgba(5400.0), hex("#ABD9E9"), "540 dkm is the 540 stop");
    assert_eq!(rgba(5800.0), hex("#FDAE61"), "580 dkm is the 580 stop");
    assert_ne!(
        rgba(5200.0),
        hex(&first),
        "a low 500 mb height is not clamped"
    );
    assert_ne!(
        rgba(5900.0),
        hex(&last),
        "a high 500 mb height is not clamped"
    );
}

#[test]
fn test_linear_transform_with_offset() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {
                    "type": "linear",
                    "scale": 1.0,
                    "offset": -273.15
                },
                "stops": [
                    {"value": -50, "color": "#0000FF"},
                    {"value": 50, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Test Kelvin to Celsius conversion
    let kelvin: f32 = 300.0;
    let celsius = apply_transform(kelvin, style.transform.as_ref());
    assert!(
        (celsius - 26.85).abs() < 0.01,
        "Expected ~26.85C, got {}",
        celsius
    );
}

// ============================================================================
// Palette computation tests
// ============================================================================

#[test]
fn test_precomputed_palette_matches_rgba() {
    // Create a simple gradient style
    let json = r##"{
        "version": "1.0",
        "styles": {
            "gradient": {
                "default": true,
                "name": "Test Gradient",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#0000FF"},
                    {"value": 50, "color": "#00FF00"},
                    {"value": 100, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("gradient").unwrap();
    let palette = style.compute_palette().expect("Should compute palette");

    // Test with specific values
    let test_values = vec![0.0f32, 25.0, 50.0, 75.0, 100.0];

    for &val in &test_values {
        // Get RGBA color
        let rgba = apply_style_gradient(&[val], 1, 1, style);
        let rgba_color = (rgba[0], rgba[1], rgba[2], rgba[3]);

        // Get indexed color - compute manually
        let t = (val - palette.min_value) / (palette.max_value - palette.min_value);
        let lut_idx = (t * 4095.0) as usize;
        let palette_idx = palette.value_to_index[lut_idx.min(4095)];
        let indexed_color = palette.colors[palette_idx as usize];

        // Colors should be similar (may not be exact due to quantization)
        let r_diff = (rgba_color.0 as i32 - indexed_color.0 as i32).abs();
        let g_diff = (rgba_color.1 as i32 - indexed_color.1 as i32).abs();
        let b_diff = (rgba_color.2 as i32 - indexed_color.2 as i32).abs();

        assert!(
            r_diff <= 5,
            "Red mismatch at {}: {} vs {}",
            val,
            rgba_color.0,
            indexed_color.0
        );
        assert!(
            g_diff <= 5,
            "Green mismatch at {}: {} vs {}",
            val,
            rgba_color.1,
            indexed_color.1
        );
        assert!(
            b_diff <= 5,
            "Blue mismatch at {}: {} vs {}",
            val,
            rgba_color.2,
            indexed_color.2
        );
    }
}

#[test]
fn test_palette_range_extraction() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "temp": {
                "default": true,
                "name": "Temperature",
                "type": "gradient",
                "range": {"min": -40.0, "max": 50.0},
                "stops": [
                    {"value": -40, "color": "#0000FF"},
                    {"value": 50, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("temp").unwrap();
    let palette = style.compute_palette().unwrap();

    assert!(
        (palette.min_value - (-40.0)).abs() < 0.001,
        "Min value should be -40, got {}",
        palette.min_value
    );
    assert!(
        (palette.max_value - 50.0).abs() < 0.001,
        "Max value should be 50, got {}",
        palette.max_value
    );
}

// ============================================================================
// Style configuration parsing tests
// ============================================================================

#[test]
fn test_parse_style_config() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "temperature": {
                "default": true,
                "name": "Temperature",
                "type": "gradient",
                "range": {"min": 220, "max": 320},
                "stops": [
                    {"value": 220, "color": "#9400D3"},
                    {"value": 270, "color": "#0000FF"},
                    {"value": 290, "color": "#00FF00"},
                    {"value": 310, "color": "#FF0000"},
                    {"value": 320, "color": "#8B0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("temperature").unwrap();

    assert_eq!(style.name, "Temperature");
    assert_eq!(style.style_type, "gradient");
    assert_eq!(style.stops.len(), 5);
}

#[test]
fn test_parse_multiple_styles() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "style1": {
                "default": true,
                "name": "Style One",
                "type": "gradient",
                "stops": [{"value": 0, "color": "#000000"}, {"value": 100, "color": "#FFFFFF"}]
            },
            "style2": {
                "name": "Style Two",
                "type": "gradient",
                "stops": [{"value": 0, "color": "#FF0000"}, {"value": 100, "color": "#0000FF"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();

    assert!(config.get_style("style1").is_some());
    assert!(config.get_style("style2").is_some());
    assert!(config.get_style("nonexistent").is_none());
}

#[test]
fn test_default_style() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "style1": {
                "name": "Style One",
                "type": "gradient",
                "stops": [{"value": 0, "color": "#000000"}, {"value": 100, "color": "#FFFFFF"}]
            },
            "style2": {
                "default": true,
                "name": "Style Two",
                "type": "gradient",
                "stops": [{"value": 0, "color": "#FF0000"}, {"value": 100, "color": "#0000FF"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let (_, default) = config.get_default_style().unwrap();

    assert_eq!(default.name, "Style Two");
}

// ============================================================================
// Gradient rendering tests
// ============================================================================

#[test]
fn test_apply_style_gradient_basic() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#000000"},
                    {"value": 100, "color": "#FFFFFF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Test single value at 50%
    let data = [50.0f32];
    let rgba = apply_style_gradient(&data, 1, 1, style);

    // At 50%, should be approximately gray (128, 128, 128)
    assert!(
        rgba[0] >= 120 && rgba[0] <= 135,
        "Red should be ~128, got {}",
        rgba[0]
    );
    assert!(
        rgba[1] >= 120 && rgba[1] <= 135,
        "Green should be ~128, got {}",
        rgba[1]
    );
    assert!(
        rgba[2] >= 120 && rgba[2] <= 135,
        "Blue should be ~128, got {}",
        rgba[2]
    );
    assert_eq!(rgba[3], 255, "Alpha should be 255");
}

#[test]
fn test_apply_style_gradient_nan_handling() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "stops": [
                    {"value": 0, "color": "#FF0000"},
                    {"value": 100, "color": "#0000FF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Test with NaN values
    let data = [f32::NAN, 50.0, f32::NAN];
    let rgba = apply_style_gradient(&data, 3, 1, style);

    // NaN values should be transparent (alpha = 0)
    assert_eq!(rgba[3], 0, "NaN should produce transparent pixel");
    assert_eq!(rgba[7], 255, "Valid value should produce opaque pixel");
    assert_eq!(rgba[11], 0, "NaN should produce transparent pixel");
}

#[test]
fn test_apply_style_gradient_multi_row() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#0000FF"},
                    {"value": 100, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Create 2x2 grid
    let data = [0.0f32, 100.0, 50.0, 50.0];
    let rgba = apply_style_gradient(&data, 2, 2, style);

    // Should have 4 pixels * 4 bytes = 16 bytes
    assert_eq!(rgba.len(), 16);

    // First pixel (0) should be blue-ish
    assert!(
        rgba[2] > rgba[0],
        "First pixel should be more blue than red"
    );

    // Second pixel (100) should be red-ish
    assert!(
        rgba[4] > rgba[6],
        "Second pixel should be more red than blue"
    );
}

// ============================================================================
// Transform application tests
// ============================================================================

#[test]
fn test_apply_transform_none() {
    let value = 42.0f32;
    let result = apply_transform(value, None);
    assert_eq!(result, value);
}

#[test]
fn test_apply_transform_scale_only() {
    use renderer::style::Transform;

    let transform = Transform {
        transform_type: "linear".to_string(),
        scale: Some(2.0),
        offset: None,
    };

    let result = apply_transform(10.0, Some(&transform));
    assert!((result - 20.0).abs() < 0.001);
}

#[test]
fn test_apply_transform_offset_only() {
    use renderer::style::Transform;

    let transform = Transform {
        transform_type: "linear".to_string(),
        scale: None,
        offset: Some(-273.15),
    };

    // With no scale, should default to scale=1.0
    let result = apply_transform(300.0, Some(&transform));
    assert!((result - 26.85).abs() < 0.01);
}

#[test]
fn test_apply_transform_kelvin_to_celsius() {
    use renderer::style::Transform;

    // Standard K to C: subtract 273.15
    let transform = Transform {
        transform_type: "linear".to_string(),
        scale: Some(1.0),
        offset: Some(-273.15),
    };

    // Freezing point: 273.15 K = 0 C
    assert!((apply_transform(273.15, Some(&transform)) - 0.0).abs() < 0.01);

    // Boiling point: 373.15 K = 100 C
    assert!((apply_transform(373.15, Some(&transform)) - 100.0).abs() < 0.01);
}

#[test]
fn test_apply_transform_pascals_to_hectopascals() {
    use renderer::style::Transform;

    // Pa to hPa: divide by 100 (scale = 0.01)
    let transform = Transform {
        transform_type: "linear".to_string(),
        scale: Some(0.01),
        offset: None,
    };

    let result = apply_transform(101325.0, Some(&transform));
    assert!((result - 1013.25).abs() < 0.01);
}

// ============================================================================
// Palette size and efficiency tests
// ============================================================================

#[test]
fn test_palette_size_reasonable() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#0000FF"},
                    {"value": 25, "color": "#00FFFF"},
                    {"value": 50, "color": "#00FF00"},
                    {"value": 75, "color": "#FFFF00"},
                    {"value": 100, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();
    let palette = style.compute_palette().unwrap();

    // Palette should fit in 8-bit PNG (256 colors max)
    assert!(
        palette.colors.len() <= 256,
        "Palette too large for indexed PNG: {} colors",
        palette.colors.len()
    );

    // LUT should be 4096 entries
    assert_eq!(palette.value_to_index.len(), 4096);
}

#[test]
fn test_palette_has_transparent() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#FF0000"},
                    {"value": 100, "color": "#0000FF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();
    let palette = style.compute_palette().unwrap();

    // First color should be transparent (for NaN values)
    assert_eq!(
        palette.colors[0],
        (0, 0, 0, 0),
        "Index 0 should be transparent for NaN values"
    );
}

// ============================================================================
// Edge cases for gradient rendering
// ============================================================================

#[test]
fn test_gradient_values_at_stops() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#FF0000"},
                    {"value": 100, "color": "#0000FF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Value at first stop should be close to first stop color (red)
    let rgba = apply_style_gradient(&[0.0], 1, 1, style);
    assert!(rgba[0] > 200, "Red channel should be high at stop 0");
    assert!(rgba[2] < 50, "Blue channel should be low at stop 0");

    // Value at last stop should be close to last stop color (blue)
    let rgba = apply_style_gradient(&[100.0], 1, 1, style);
    assert!(rgba[0] < 50, "Red channel should be low at stop 100");
    assert!(rgba[2] > 200, "Blue channel should be high at stop 100");
}

#[test]
fn test_gradient_values_out_of_range() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#000000"},
                    {"value": 100, "color": "#FFFFFF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Values below range should clamp
    let rgba = apply_style_gradient(&[-50.0], 1, 1, style);
    // Should be clamped to first stop (black-ish)
    assert!(rgba[0] < 30, "Below-range should clamp to min color");

    // Values above range should clamp
    let rgba = apply_style_gradient(&[150.0], 1, 1, style);
    // Should be clamped to last stop (white-ish)
    assert!(rgba[0] > 220, "Above-range should clamp to max color");
}

#[test]
fn test_gradient_nan_handling() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "range": {"min": 0.0, "max": 100.0},
                "stops": [
                    {"value": 0, "color": "#FF0000"},
                    {"value": 100, "color": "#0000FF"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // NaN values should be rendered as transparent
    // Note: Sentinel values (like -9999) are now converted to NaN during ingestion,
    // so the renderer only needs to handle NaN for transparency
    let rgba = apply_style_gradient(&[f32::NAN], 1, 1, style);
    assert_eq!(rgba[3], 0, "NaN should be transparent");
}

// ============================================================================
// Style definition parsing edge cases
// ============================================================================

#[test]
fn test_style_without_range() {
    // Range should be inferred from stops
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "stops": [
                    {"value": -10, "color": "#0000FF"},
                    {"value": 30, "color": "#FF0000"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();
    let palette = style.compute_palette().unwrap();

    // Range should be inferred from stops
    assert!((palette.min_value - (-10.0)).abs() < 0.01);
    assert!((palette.max_value - 30.0).abs() < 0.01);
}

#[test]
fn test_style_with_labels() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "stops": [
                    {"value": 0, "color": "#0000FF", "label": "Cold"},
                    {"value": 50, "color": "#00FF00", "label": "Mild"},
                    {"value": 100, "color": "#FF0000", "label": "Hot"}
                ]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Labels should be parsed
    assert_eq!(style.stops[0].label.as_deref(), Some("Cold"));
    assert_eq!(style.stops[1].label.as_deref(), Some("Mild"));
    assert_eq!(style.stops[2].label.as_deref(), Some("Hot"));
}

#[test]
fn test_style_version_parsing() {
    let json = r##"{
        "version": "2.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "stops": [{"value": 0, "color": "#000"}, {"value": 1, "color": "#FFF"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    assert_eq!(config.version, "2.0");
}

// ============================================================================
// hex_to_rgba tests
// ============================================================================

use renderer::style::hex_to_rgba;

#[test]
fn test_hex_to_rgba_6_char() {
    let rgba = hex_to_rgba("#FF0000").unwrap();
    assert_eq!(rgba, (255, 0, 0, 255)); // Red, fully opaque
}

#[test]
fn test_hex_to_rgba_8_char() {
    let rgba = hex_to_rgba("#FF000080").unwrap();
    assert_eq!(rgba, (255, 0, 0, 128)); // Red, 50% transparent
}

#[test]
fn test_hex_to_rgba_without_hash() {
    let rgba = hex_to_rgba("00FF00").unwrap();
    assert_eq!(rgba, (0, 255, 0, 255)); // Green, fully opaque
}

#[test]
fn test_hex_to_rgba_lowercase() {
    let rgba = hex_to_rgba("#aabbcc").unwrap();
    assert_eq!(rgba, (0xaa, 0xbb, 0xcc, 255));
}

#[test]
fn test_hex_to_rgba_mixed_case() {
    let rgba = hex_to_rgba("#AaBbCc").unwrap();
    assert_eq!(rgba, (0xaa, 0xbb, 0xcc, 255));
}

#[test]
fn test_hex_to_rgba_invalid_length() {
    // 3-char hex not supported
    assert!(hex_to_rgba("#FFF").is_none());
    // 5-char hex not supported
    assert!(hex_to_rgba("#FFFFF").is_none());
    // 7-char hex not supported
    assert!(hex_to_rgba("#FFFFFFF").is_none());
}

#[test]
fn test_hex_to_rgba_invalid_chars() {
    assert!(hex_to_rgba("#GGGGGG").is_none());
    assert!(hex_to_rgba("#ZZZZZZ").is_none());
}

#[test]
fn test_hex_to_rgba_empty() {
    assert!(hex_to_rgba("").is_none());
    assert!(hex_to_rgba("#").is_none());
}

#[test]
fn test_hex_to_rgba_black_and_white() {
    assert_eq!(hex_to_rgba("#000000").unwrap(), (0, 0, 0, 255));
    assert_eq!(hex_to_rgba("#FFFFFF").unwrap(), (255, 255, 255, 255));
}

#[test]
fn test_hex_to_rgba_fully_transparent() {
    let rgba = hex_to_rgba("#FF000000").unwrap();
    assert_eq!(rgba, (255, 0, 0, 0)); // Red, fully transparent
}

// ============================================================================
// Transform type tests
// ============================================================================

#[test]
fn test_transform_pa_to_hpa() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "pa_to_hpa"},
                "stops": [{"value": 900, "color": "#000"}, {"value": 1100, "color": "#FFF"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 101325 Pa = 1013.25 hPa
    let result = apply_transform(101325.0, style.transform.as_ref());
    assert!(
        (result - 1013.25).abs() < 0.01,
        "Expected 1013.25 hPa, got {}",
        result
    );
}

#[test]
fn test_transform_k_to_c() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "k_to_c"},
                "stops": [{"value": -50, "color": "#00F"}, {"value": 50, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 273.15 K = 0 C
    let result = apply_transform(273.15, style.transform.as_ref());
    assert!(result.abs() < 0.01, "Expected 0 C, got {}", result);

    // 300 K = 26.85 C
    let result2 = apply_transform(300.0, style.transform.as_ref());
    assert!(
        (result2 - 26.85).abs() < 0.01,
        "Expected 26.85 C, got {}",
        result2
    );
}

#[test]
fn test_transform_kelvin_to_celsius() {
    // Test alternate name
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "kelvin_to_celsius"},
                "stops": [{"value": -50, "color": "#00F"}, {"value": 50, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    let result = apply_transform(373.15, style.transform.as_ref());
    assert!(
        (result - 100.0).abs() < 0.01,
        "Expected 100 C (boiling point), got {}",
        result
    );
}

#[test]
fn test_transform_k_to_f() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "k_to_f"},
                "stops": [{"value": -50, "color": "#00F"}, {"value": 150, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 273.15 K = 32 F (freezing point)
    let result = apply_transform(273.15, style.transform.as_ref());
    assert!(
        (result - 32.0).abs() < 0.01,
        "Expected 32 F, got {}",
        result
    );

    // 373.15 K = 212 F (boiling point)
    let result2 = apply_transform(373.15, style.transform.as_ref());
    assert!(
        (result2 - 212.0).abs() < 0.1,
        "Expected 212 F, got {}",
        result2
    );
}

#[test]
fn test_transform_m_to_km() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "m_to_km"},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 20, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 5000 m = 5 km
    let result = apply_transform(5000.0, style.transform.as_ref());
    assert!((result - 5.0).abs() < 0.01, "Expected 5 km, got {}", result);
}

#[test]
fn test_transform_ms_to_mph() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "ms_to_mph"},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 100, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 10 m/s ≈ 22.37 mph
    let result = apply_transform(10.0, style.transform.as_ref());
    assert!(
        (result - 22.3694).abs() < 0.01,
        "Expected 22.37 mph, got {}",
        result
    );
}

#[test]
fn test_transform_mps_to_mph() {
    // Test alternate name
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "mps_to_mph"},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 100, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    let result = apply_transform(10.0, style.transform.as_ref());
    assert!(
        (result - 22.3694).abs() < 0.01,
        "mps_to_mph should work same as ms_to_mph"
    );
}

#[test]
fn test_transform_mps_to_knots() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "mps_to_knots"},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 100, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // 10 m/s ≈ 19.44 knots
    let result = apply_transform(10.0, style.transform.as_ref());
    assert!(
        (result - 19.4384).abs() < 0.01,
        "Expected 19.44 knots, got {}",
        result
    );
}

#[test]
fn test_transform_none() {
    // No transform should return value unchanged
    let result = apply_transform(42.0, None);
    assert_eq!(result, 42.0);
}

#[test]
fn test_transform_unknown_type() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "unknown_transform"},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 100, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Unknown transform should return value unchanged
    let result = apply_transform(42.0, style.transform.as_ref());
    assert_eq!(result, 42.0, "Unknown transform should pass through");
}

#[test]
fn test_transform_linear_scale_only() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "linear", "scale": 2.0},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 200, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    let result = apply_transform(50.0, style.transform.as_ref());
    assert!(
        (result - 100.0).abs() < 0.01,
        "50 * 2 = 100, got {}",
        result
    );
}

#[test]
fn test_transform_linear_offset_only() {
    let json = r##"{
        "version": "1.0",
        "styles": {
            "test": {
                "default": true,
                "name": "Test",
                "type": "gradient",
                "transform": {"type": "linear", "offset": 10.0},
                "stops": [{"value": 0, "color": "#00F"}, {"value": 100, "color": "#F00"}]
            }
        }
    }"##;

    let config = StyleConfig::from_json(json).unwrap();
    let style = config.get_style("test").unwrap();

    // Default scale is 1.0, so: 50 * 1 + 10 = 60
    let result = apply_transform(50.0, style.transform.as_ref());
    assert!((result - 60.0).abs() < 0.01, "50 + 10 = 60, got {}", result);
}

// ============================================================================
// Indexed path vs RGBA reference path (WX-008)
// ============================================================================

fn shipped_gradient_styles() -> Vec<(String, StyleDefinition)> {
    let dir = format!("{}/../../config/styles", env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let file = path.file_name().unwrap().to_str().unwrap().to_string();
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        for (name, st) in cfg.styles {
            if !st.stops.is_empty() && st.transform.is_none() && st.style_type == "gradient" {
                out.push((format!("{file}:{name}"), st));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn max_channel_diff(a: &[u8], b: (u8, u8, u8, u8)) -> i32 {
    let b = [b.0, b.1, b.2, b.3];
    (0..4)
        .map(|i| (a[i] as i32 - b[i] as i32).abs())
        .max()
        .unwrap()
}

/// The served (indexed) path must colour every value like the RGBA reference
/// path, for every shipped gradient style: exactly on the stops, and within the
/// palette's quantisation step everywhere else. In particular light
/// precipitation (0.1-0.4 mm/h) must not be transparent.
#[test]
fn test_indexed_path_matches_rgba_path_for_all_shipped_styles() {
    let styles = shipped_gradient_styles();
    assert!(styles.len() > 20, "found only {} styles", styles.len());
    let mut worst = (0, String::new());
    for (id, st) in &styles {
        let palette = st.compute_palette().expect("palette");
        assert!(palette.colors.len() <= 256, "{id}: palette too large");
        assert_eq!(palette.colors[0], (0, 0, 0, 0), "{id}: index 0 transparent");

        let (lo, hi) = (palette.min_value, palette.max_value);
        let mut values: Vec<f32> = (0..=4000)
            .map(|i| lo + (hi - lo) * i as f32 / 4000.0)
            .collect();
        for s in &st.stops {
            let eps = (hi - lo) * 1e-5;
            values.extend([s.value, s.value - eps, s.value + eps]);
        }
        values.extend([lo - 1.0, hi + 1.0]);

        let rgba = apply_style_gradient(&values, values.len(), 1, st);
        let idx = apply_style_gradient_indexed(&values, values.len(), 1, &palette, st);
        for (i, &v) in values.iter().enumerate() {
            let d = max_channel_diff(&rgba[i * 4..i * 4 + 4], palette.colors[idx[i] as usize]);
            if d > worst.0 {
                worst = (d, format!("{id} at {v}"));
            }
        }
        // exact on the stops
        for s in &st.stops {
            if s.value < lo || s.value > hi {
                continue;
            }
            let r = apply_style_gradient(&[s.value], 1, 1, st);
            let i = apply_style_gradient_indexed(&[s.value], 1, 1, &palette, st);
            assert_eq!(
                max_channel_diff(&r, palette.colors[i[0] as usize]),
                0,
                "{id}: stop {} is not reproduced exactly",
                s.value
            );
        }
    }
    assert!(
        worst.0 <= 16,
        "indexed path differs from the RGBA path by {} levels: {}",
        worst.0,
        worst.1
    );
}

#[test]
fn test_indexed_path_light_precipitation_is_visible() {
    let dir = format!("{}/../../config/styles", env!("CARGO_MANIFEST_DIR"));
    let cfg = StyleConfig::from_file(&format!("{dir}/precip_rate.json")).unwrap();
    let st = cfg.get_style("gradient").unwrap();
    let palette = st.compute_palette().unwrap();
    for v in [0.1f32, 0.15, 0.2, 0.3, 0.39, 0.5] {
        let idx = apply_style_gradient_indexed(&[v], 1, 1, &palette, st);
        let c = palette.colors[idx[0] as usize];
        assert_eq!(c.3, 255, "{v} mm/h must be opaque, got {c:?}");
    }
    // and no rain stays transparent
    let idx = apply_style_gradient_indexed(&[0.0], 1, 1, &palette, st);
    assert_eq!(palette.colors[idx[0] as usize].3, 0);
}
