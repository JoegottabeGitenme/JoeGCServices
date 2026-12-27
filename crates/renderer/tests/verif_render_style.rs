//! Verification audit (area `render`): colour mapping, unit transforms, style JSON.
//!
//! Tests ending in `_finding` are EXPECTED TO FAIL on the audited revision; see
//! `.verification/findings/render.md`. The rest pin verified-correct behaviour.
//!
//! Run: `cargo test -p renderer -j 3 --test verif_render_style -- --test-threads=4`

use renderer::style::{
    apply_style_gradient, apply_style_gradient_indexed, apply_transform, ColorStop, StyleConfig,
    StyleDefinition, Transform, ValueRange,
};

fn styles_dir() -> String {
    format!("{}/../../config/styles", env!("CARGO_MANIFEST_DIR"))
}

fn load(file: &str, name: &str) -> StyleDefinition {
    let cfg = StyleConfig::from_file(&format!("{}/{}", styles_dir(), file))
        .unwrap_or_else(|e| panic!("{file}: {e}"));
    cfg.get_style(name)
        .unwrap_or_else(|| panic!("{file}: no style {name}"))
        .clone()
}

fn stop(value: f32, color: &str) -> ColorStop {
    ColorStop {
        value,
        color: color.to_string(),
        label: None,
    }
}

fn style(
    kind: &str,
    stops: Vec<ColorStop>,
    range: Option<(f32, f32)>,
    oor: Option<&str>,
) -> StyleDefinition {
    StyleDefinition {
        name: "t".into(),
        description: None,
        style_type: kind.into(),
        default: true,
        units: None,
        range: range.map(|(min, max)| ValueRange { min, max }),
        transform: None,
        stops,
        interpolation: None,
        out_of_range: oor.map(str::to_string),
        legend: None,
        wind: None,
        color_by_speed: None,
    }
}

/// RGBA of one value through the straightforward (reference) path.
fn rgba(style: &StyleDefinition, v: f32) -> [u8; 4] {
    let px = apply_style_gradient(&[v], 1, 1, style);
    [px[0], px[1], px[2], px[3]]
}

/// RGBA of one value through the indexed path that `render_weather_data` serves.
fn indexed(style: &StyleDefinition, v: f32) -> [u8; 4] {
    let pal = style.compute_palette().expect("palette");
    let idx = apply_style_gradient_indexed(&[v], 1, 1, &pal, style);
    let (r, g, b, a) = pal.colors[idx[0] as usize];
    [r, g, b, a]
}

// ---------------------------------------------------------------------------
// unit transforms
// ---------------------------------------------------------------------------

#[test]
fn unit_transforms_are_numerically_right() {
    let t = |ty: &str| Transform {
        transform_type: ty.into(),
        scale: None,
        offset: None,
    };
    let close = |a: f32, b: f32, tol: f32| assert!((a - b).abs() <= tol, "{a} vs {b}");
    close(apply_transform(273.15, Some(&t("k_to_c"))), 0.0, 1e-4);
    close(apply_transform(373.15, Some(&t("K_to_C"))), 100.0, 1e-3);
    close(apply_transform(273.15, Some(&t("k_to_f"))), 32.0, 1e-3);
    close(apply_transform(233.15, Some(&t("k_to_f"))), -40.0, 1e-3);
    close(
        apply_transform(101_325.0, Some(&t("Pa_to_hPa"))),
        1013.25,
        1e-3,
    );
    close(
        apply_transform(10.0, Some(&t("mps_to_knots"))),
        19.438_445,
        1e-3,
    );
    close(
        apply_transform(10.0, Some(&t("mps_to_mph"))),
        22.369_363,
        1e-3,
    );
    close(
        apply_transform(1609.344, Some(&t("m_to_km"))),
        1.609_344,
        1e-5,
    );
    let lin = Transform {
        transform_type: "linear".into(),
        scale: Some(0.1),
        offset: Some(2.0),
    };
    close(apply_transform(5400.0, Some(&lin)), 542.0, 1e-3);
    assert!(apply_transform(f32::NAN, Some(&t("k_to_c"))).is_nan());
    close(apply_transform(7.0, None), 7.0, 0.0);
}

/// Every transform named by a shipped style is one the renderer implements; an unknown
/// name is silently the identity, which would colour K as if it were degC.
#[test]
fn every_shipped_style_transform_is_implemented() {
    let known = [
        "pa_to_hpa",
        "k_to_c",
        "kelvin_to_celsius",
        "k_to_f",
        "kelvin_to_fahrenheit",
        "m_to_km",
        "ms_to_mph",
        "mps_to_mph",
        "mps_to_knots",
        "linear",
    ];
    let mut unknown = Vec::new();
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (name, st) in json["styles"].as_object().into_iter().flatten() {
            if let Some(ty) = st["transform"]["type"].as_str() {
                if !known.contains(&ty.to_lowercase().as_str()) {
                    unknown.push(format!("{}:{name}:{ty}", path.display()));
                }
            }
        }
    }
    assert!(unknown.is_empty(), "unimplemented transforms: {unknown:?}");
}

/// The stops of the shipped styles are in the transformed (display) unit: a value
/// transformed from native units lands on the stop it is meant for.
#[test]
fn shipped_styles_map_native_values_onto_their_display_unit_stops() {
    // mslp: Pa -> hPa, stops 960..1050 hPa
    let mslp = load("mslp.json", "gradient");
    assert_eq!(
        rgba(&mslp, 96_000.0),
        rgba(&mslp, 90_000.0),
        "below range clamps"
    );
    assert_ne!(rgba(&mslp, 96_000.0), rgba(&mslp, 101_300.0));
    assert_ne!(rgba(&mslp, 101_300.0), rgba(&mslp, 105_000.0));
    // wind: m/s -> kt, 60 kt = 30.87 m/s is the last stop
    let wind = load("wind.json", "wind_speed_knots");
    assert_eq!(rgba(&wind, 30.87), [0xC0, 0, 0, 255]);
    assert_ne!(
        rgba(&wind, 20.0),
        rgba(&wind, 30.87),
        "20 m/s is 39 kt, not past the end"
    );
    // temperature: stops are in K, no transform
    let tmp = load("temperature.json", "gradient");
    assert_ne!(rgba(&tmp, 250.0), rgba(&tmp, 300.0));
    // smoke: kg/m3 -> ug/m3
    let smoke = load("smoke.json", "gradient");
    assert_eq!(rgba(&smoke, 35.0e-9), [0xFF, 0xFF, 0x00, 255]);
}

// ---------------------------------------------------------------------------
// NaN / out-of-range / boundaries
// ---------------------------------------------------------------------------

#[test]
fn nan_is_transparent_never_a_colour_in_both_paths() {
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        for (name, st) in &cfg.styles {
            if st.stops.is_empty() {
                continue;
            }
            assert_eq!(rgba(st, f32::NAN), [0, 0, 0, 0], "{file}:{name} rgba");
            if st.compute_palette().is_some() {
                assert_eq!(indexed(st, f32::NAN)[3], 0, "{file}:{name} indexed");
            }
        }
    }
}

#[test]
fn out_of_range_transparent_and_clamp_behave_as_documented() {
    let stops = vec![stop(0.0, "#FF0000"), stop(10.0, "#0000FF")];
    let clamp = style("gradient", stops.clone(), None, Some("clamp"));
    assert_eq!(rgba(&clamp, -5.0), [255, 0, 0, 255]);
    assert_eq!(rgba(&clamp, 15.0), [0, 0, 255, 255]);
    assert_eq!(rgba(&clamp, f32::INFINITY), [0, 0, 255, 255]);
    assert_eq!(rgba(&clamp, f32::NEG_INFINITY), [255, 0, 0, 255]);
    assert_eq!(indexed(&clamp, -5.0), [255, 0, 0, 255]);
    assert_eq!(indexed(&clamp, 15.0), [0, 0, 255, 255]);
    let tr = style("gradient", stops, None, Some("transparent"));
    for v in [-0.001f32, 10.001, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(rgba(&tr, v)[3], 0, "rgba {v}");
        assert_eq!(indexed(&tr, v)[3], 0, "indexed {v}");
    }
    // the range ends themselves are inside (inclusive on both sides)
    assert_eq!(rgba(&tr, 0.0), [255, 0, 0, 255]);
    assert_eq!(rgba(&tr, 10.0), [0, 0, 255, 255]);
    assert_eq!(indexed(&tr, 0.0), [255, 0, 0, 255]);
    assert_eq!(indexed(&tr, 10.0), [0, 0, 255, 255]);
}

/// A value exactly on a stop gets exactly that stop's colour (reference path), for
/// every shipped gradient style whose range covers its stops.
#[test]
fn value_on_a_stop_gets_the_stop_colour_rgba_path() {
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        for (name, st) in &cfg.styles {
            if st.stops.is_empty() || st.transform.is_some() {
                continue;
            }
            let (lo, hi) = st
                .range
                .as_ref()
                .map(|r| (r.min, r.max))
                .unwrap_or((f32::MIN, f32::MAX));
            for s in &st.stops {
                if s.value < lo || s.value > hi {
                    continue;
                }
                let want = renderer::style::hex_to_rgba(&s.color).unwrap();
                assert_eq!(
                    rgba(st, s.value),
                    [want.0, want.1, want.2, want.3],
                    "{file}:{name} at stop {}",
                    s.value
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FINDINGS
// ---------------------------------------------------------------------------

/// F-REND-01. The served (indexed) path resamples the colour ramp to 255 colours
/// evenly spaced over the style range. Stops closer together than range/254 vanish:
/// MRMS precipitation rate 0.1-0.39 mm/h is opaque in the style but served fully
/// transparent.
#[test]
fn indexed_path_keeps_light_precipitation_visible_finding() {
    let mut report = Vec::new();
    for (file, name, values) in [
        ("precip_rate.json", "gradient", vec![0.1f32, 0.2, 0.3, 0.39]),
        (
            "precipitation.json",
            "precipitation_rate",
            vec![0.1, 0.2, 0.3, 0.39],
        ),
        (
            "precipitation.json",
            "total_precipitation",
            vec![0.3, 0.5, 0.7],
        ),
    ] {
        let st = load(file, name);
        for v in values {
            let (a, b) = (rgba(&st, v), indexed(&st, v));
            if (a[3] as i32 - b[3] as i32).abs() > 32 {
                report.push(format!(
                    "{file}:{name} v={v}: style says {a:?}, served {b:?}"
                ));
            }
        }
    }
    assert!(report.is_empty(), "\n{}", report.join("\n"));
}

/// F-REND-01 (general form): for every shipped gradient style, the served colour at each
/// stop must be close to the stop's own colour.
#[test]
fn indexed_path_reproduces_every_stop_of_every_shipped_style_finding() {
    let mut report = Vec::new();
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        let mut names: Vec<_> = cfg.styles.keys().cloned().collect();
        names.sort();
        for name in names {
            let st = &cfg.styles[&name];
            if st.stops.is_empty() || st.transform.is_some() || st.compute_palette().is_none() {
                continue;
            }
            for s in &st.stops {
                let (a, b) = (rgba(st, s.value), indexed(st, s.value));
                let d = (0..4)
                    .map(|i| (a[i] as i32 - b[i] as i32).abs())
                    .max()
                    .unwrap();
                if d > 40 {
                    report.push(format!(
                        "{file}:{name} stop {}: style {a:?} served {b:?} (max channel diff {d})",
                        s.value
                    ));
                }
            }
        }
    }
    assert!(
        report.is_empty(),
        "{} stops are not reproduced by the served palette:\n{}",
        report.len(),
        report.join("\n")
    );
}

/// F-REND-06. `config/styles/README.md`: filled_contour = "Discrete color bands between
/// threshold values". Both paths blend linearly instead.
#[test]
fn filled_contour_draws_discrete_bands_finding() {
    let st = style(
        "filled_contour",
        vec![
            stop(0.0, "#FF0000"),
            stop(10.0, "#0000FF"),
            stop(20.0, "#00FF00"),
        ],
        None,
        None,
    );
    let mid = rgba(&st, 5.0);
    assert!(
        mid == [255, 0, 0, 255] || mid == [0, 0, 255, 255],
        "value 5 between thresholds 0 (red) and 10 (blue) is drawn {mid:?}: a blend, not a band"
    );
}

/// F-REND-07. Stops beyond `range.max` can never be reached: the reference path jumps
/// to the last stop above the range, the served path saturates at the colour of range.max.
#[test]
fn shipped_style_ranges_cover_their_stops_finding() {
    let mut report = Vec::new();
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        for (name, st) in &cfg.styles {
            let Some(r) = &st.range else { continue };
            for s in &st.stops {
                if s.value > r.max || s.value < r.min {
                    report.push(format!(
                        "{file}:{name} stop {} outside range {}..{}",
                        s.value, r.min, r.max
                    ));
                }
            }
        }
    }
    report.sort();
    assert!(report.is_empty(), "{report:?}");
}

/// `(layer id, parameter, style file)` of every layer in `config/layers/*.yaml`
/// (a line scan: the renderer crate has no YAML dependency).
fn layer_style_files() -> Vec<(String, String, String)> {
    let dir = format!("{}/../../config/layers", env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    files.sort();
    for path in files {
        let (mut id, mut param) = (String::new(), String::new());
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let value = |key: &str| {
                line.trim_start()
                    .strip_prefix(key)
                    .map(|v| v.trim().trim_matches('"').to_string())
            };
            if let Some(v) = line.strip_prefix("  - id:") {
                id = v.trim().trim_matches('"').to_string();
            } else if let Some(v) = value("parameter:") {
                param = v;
            } else if let Some(v) = value("style_file:") {
                out.push((id.clone(), param.clone(), v));
            }
        }
    }
    assert!(out.len() > 150, "only {} layers found", out.len());
    out
}

/// The default style a layer is served with: the default of its style file.
fn default_style_of_layer(layer_id: &str) -> (String, StyleDefinition) {
    let layers = layer_style_files();
    let (_, _, file) = layers
        .iter()
        .find(|(id, _, _)| id == layer_id)
        .unwrap_or_else(|| panic!("layer {layer_id} not found in config/layers"));
    let cfg = StyleConfig::from_file(&format!("{}/{}", styles_dir(), file))
        .unwrap_or_else(|e| panic!("{layer_id}: {file}: {e}"));
    let (name, st) = cfg.get_default_style().unwrap();
    (format!("{file}:{name}"), st.clone())
}

/// F-REND-08 / WX-013. A layer has no style setting of its own: it is drawn with the
/// default style of its `style_file`. The U/V component layers used `wind.json`, whose
/// default is a speed ramp starting at 0 kt, so every negative component was drawn
/// like 0 (invisible).
///
/// The audit version of this test asserted on the default of `wind.json` itself. That
/// file is also the style file of the wind SPEED and gust layers, for which a ramp
/// from 0 is right, so the fix gives the component layers their own style file
/// (`wind_component.json`) and the test now checks what is actually served: the
/// default style of every UGRD / VGRD layer.
#[test]
fn default_wind_style_distinguishes_negative_components_finding() {
    let layers = layer_style_files();
    let components: Vec<_> = layers
        .iter()
        .filter(|(_, p, _)| p == "UGRD" || p == "VGRD")
        .collect();
    assert!(
        components.len() >= 4,
        "gfs + hrrr UGRD/VGRD: {components:?}"
    );
    for (id, _, _) in components {
        let (name, st) = default_style_of_layer(id);
        let (neg, zero, pos) = (indexed(&st, -15.0), indexed(&st, 0.0), indexed(&st, 15.0));
        assert_ne!(
            neg, zero,
            "{id}: default style '{name}' draws -15 m/s like 0 m/s"
        );
        assert_ne!(
            pos, zero,
            "{id}: default style '{name}' draws +15 m/s like 0 m/s"
        );
        assert_ne!(
            neg, pos,
            "{id}: default style '{name}' draws -15 m/s like +15 m/s"
        );
        assert!(neg[3] > 0 && pos[3] > 0, "{id}: components must be visible");
    }
    // the speed layers keep a ramp from 0
    let (name, st) = default_style_of_layer("gfs_GUST");
    assert_ne!(indexed(&st, 5.0), indexed(&st, 25.0), "{name}");
}

/// WX-013 (F-REND-07 / F-CFG-06 / F-CFG-07): the default style of a layer must resolve
/// the layer's native values. For each listed layer two typical native values, which
/// used to fall on one colour of an unrelated ramp, must be drawn differently, and
/// the style's display unit must be the expected one.
#[test]
fn default_styles_fit_the_layers_they_are_attached_to() {
    // (layer, typical low native value, typical high native value, style units)
    let cases: &[(&str, f32, f32, &str)] = &[
        // kg/kg on a 0-100 % ramp
        ("nldas-forcing_Qair_f_inst", 0.002, 0.015, "g/kg"),
        // 0-1 fractions on 0-100 % / 0-8 index ramps
        ("nldas-noah_SnowFrac", 0.2, 0.8, "%"),
        ("nldas-noah_GVEG", 0.2, 0.8, "%"),
        // kg/m^2/s on a 0-100 mm/hr ramp without transform
        ("nldas-forcing_Rainf_f_tavg", 2.0e-4, 2.0e-3, "mm/hr"),
        // surface pressure of high terrain on a 960-1050 hPa sea-level ramp
        ("nldas-forcing_Psurf_f_inst", 70_000.0, 85_000.0, "hPa"),
        // precipitable water on the relative-humidity ramp
        ("gfs_PWAT", 10.0, 50.0, "mm"),
        // accumulations (mm) on the mm/hr rate ramp
        ("gfs_APCP", 2.0, 40.0, "mm"),
        ("hrrr_APCP", 2.0, 40.0, "mm"),
        ("mrms-qpe_QPE_01H", 2.0, 40.0, "mm"),
        ("mrms-qpe_QPE_24H", 20.0, 150.0, "mm"),
        ("nbm_conus_APCP06", 2.0, 40.0, "mm"),
        ("nbm_alaska_APCP01", 2.0, 40.0, "mm"),
        ("nldas-noah_Rainf", 2.0, 40.0, "mm"),
        // sea-ice temperature (233-271 K) on the 271-305 K sea-surface ramp
        ("gfs_ICETMP", 240.0, 265.0, ""),
    ];
    for &(layer, low, high, units) in cases {
        let (name, st) = default_style_of_layer(layer);
        assert_ne!(
            indexed(&st, low),
            indexed(&st, high),
            "{layer}: default style '{name}' draws {low} and {high} with the same colour"
        );
        assert_ne!(
            rgba(&st, low),
            rgba(&st, high),
            "{layer} ({name}), RGBA path"
        );
        if !units.is_empty() {
            assert_eq!(
                st.units.as_deref(),
                Some(units),
                "{layer}: units of '{name}'"
            );
        }
    }
}

/// Every layer's style file exists, loads and has a default style.
#[test]
fn every_layer_style_file_loads_and_has_a_default() {
    for (id, _, file) in layer_style_files() {
        let path = format!("{}/{}", styles_dir(), file);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{id}: {path}: {e}"));
        let json: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{id}: {file}: {e}"));
        let defaults = json["styles"]
            .as_object()
            .unwrap_or_else(|| panic!("{id}: {file} has no styles"))
            .values()
            .filter(|s| s["default"].as_bool() == Some(true))
            .count();
        assert_eq!(defaults, 1, "{id}: {file} has {defaults} default styles");
    }
}

/// Each shipped style file names exactly one default; with none or several the default
/// would depend on HashMap iteration order (different per process).
#[test]
fn every_style_file_has_exactly_one_default() {
    let mut bad = Vec::new();
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") {
            continue;
        }
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let Some(styles) = json["styles"].as_object() else {
            continue;
        };
        let n = styles
            .values()
            .filter(|s| s["default"].as_bool() == Some(true))
            .count();
        if n != 1 && !styles.contains_key("default") {
            bad.push(format!("{file}: {n} defaults"));
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// Buffer pool: an image rendered after a larger, fully opaque one must not contain
/// any of its pixels, on the same thread, in both paths, also when `data` is shorter
/// than width*height.
#[test]
fn buffer_pool_never_leaks_a_previous_image() {
    let st = style(
        "gradient",
        vec![stop(0.0, "#FF0000"), stop(10.0, "#0000FF")],
        None,
        None,
    );
    let pal = st.compute_palette().unwrap();
    for round in 0..4 {
        let (w, h) = (300 + round * 7, 300);
        let full = vec![5.0f32; w * h];
        let a = apply_style_gradient(&full, w, h, &st);
        assert!(a.chunks(4).all(|p| p[3] == 255));
        let ai = apply_style_gradient_indexed(&full, w, h, &pal, &st);
        assert!(ai.iter().all(|&i| i != 0));

        // all-missing image, same and smaller sizes
        for (w2, h2) in [(w, h), (256, 256), (64, 64), (w, h / 2)] {
            let nan = vec![f32::NAN; w2 * h2];
            let b = apply_style_gradient(&nan, w2, h2, &st);
            assert_eq!(b.len(), w2 * h2 * 4);
            assert!(b.iter().all(|&x| x == 0), "stale RGBA pixels at {w2}x{h2}");
            let bi = apply_style_gradient_indexed(&nan, w2, h2, &pal, &st);
            assert!(bi.iter().all(|&x| x == 0), "stale indices at {w2}x{h2}");

            // data shorter than the image: the uncovered tail must be transparent
            let short = vec![5.0f32; w2 * h2 / 3];
            let c = apply_style_gradient(&short, w2, h2, &st);
            assert!(
                c[short.len() * 4..].iter().all(|&x| x == 0),
                "stale tail RGBA"
            );
            let ci = apply_style_gradient_indexed(&short, w2, h2, &pal, &st);
            assert!(
                ci[short.len()..].iter().all(|&x| x == 0),
                "stale tail indices"
            );
            // refill opaque so the next iteration starts from a dirty pool
            let _ = apply_style_gradient(&vec![5.0f32; w2 * h2], w2, h2, &st);
            let _ = apply_style_gradient_indexed(&vec![5.0f32; w2 * h2], w2, h2, &pal, &st);
        }
    }
}

/// WX-019: `ContourStyle::generate_levels` must terminate (and stay small) whatever
/// the data range is. With `level += interval` in f32 the level stops advancing once
/// it exceeds 2^24 x interval, so a huge maximum never ended the loop.
#[test]
fn generate_levels_is_bounded_for_huge_and_non_finite_ranges() {
    use renderer::style::ContourStyle;
    let style = |interval: f32| -> ContourStyle {
        serde_json::from_value(serde_json::json!({
            "name": "t", "type": "contour",
            "contour": { "interval": interval, "line_width": 1.0, "line_color": "#000000" }
        }))
        .unwrap()
    };
    let cap = renderer::contour::MAX_CONTOUR_LEVELS;
    // 6 dam interval, data max far beyond 2^24 x 6: used to hang
    let l = style(6.0).generate_levels(480.0, 1.0e12);
    assert!(!l.is_empty() && l.len() <= cap, "{} levels", l.len());
    assert_eq!(l[0], 480.0);
    assert!(style(6.0).generate_levels(0.0, f32::INFINITY).is_empty());
    assert!(style(6.0)
        .generate_levels(f32::NEG_INFINITY, 10.0)
        .is_empty());
    assert!(style(6.0).generate_levels(f32::NAN, 10.0).is_empty());
    assert!(style(0.0).generate_levels(0.0, 10.0).is_empty());
    assert!(style(-1.0).generate_levels(0.0, 10.0).is_empty());
    // the ordinary case is unchanged: multiples of the interval inside the range
    assert_eq!(
        style(4.0).generate_levels(1000.0, 1016.0),
        vec![1000.0, 1004.0, 1008.0, 1012.0, 1016.0]
    );
    assert_eq!(
        style(0.25).generate_levels(-0.6, 0.6),
        vec![-0.5, -0.25, 0.0, 0.25, 0.5]
    );
}

/// WX-012: discrete bands in BOTH paths: every value takes the colour of the highest
/// threshold that is not above it, and both paths agree everywhere.
#[test]
fn filled_contour_bands_agree_in_both_paths() {
    let st = style(
        "filled_contour",
        vec![
            stop(0.0, "#FF0000"),
            stop(10.0, "#0000FF"),
            stop(20.0, "#00FF00"),
        ],
        None,
        None,
    );
    let (red, blue, green) = ([255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]);
    for (v, want) in [
        (-5.0f32, red),
        (0.0, red),
        (5.0, red),
        (9.99, red),
        (10.0, blue),
        (10.01, blue),
        (19.9, blue),
        (20.0, green),
        (25.0, green),
    ] {
        assert_eq!(rgba(&st, v), want, "rgba path, value {v}");
        assert_eq!(indexed(&st, v), want, "indexed path, value {v}");
    }
    // a gradient with the same stops still blends
    let mut grad = st.clone();
    grad.style_type = "gradient".into();
    assert_eq!(rgba(&grad, 5.0), [127, 0, 127, 255]);
    // ... unless it asks for step interpolation
    grad.interpolation = Some("step".into());
    assert_eq!(rgba(&grad, 5.0), red);
    assert_eq!(indexed(&grad, 5.0), red);
}

/// WX-012: the shipped filled_contour styles (radar reflectivity etc.) serve only
/// colours that are stops of the style, never a blend.
#[test]
fn shipped_filled_contour_styles_serve_only_stop_colours() {
    let mut checked = 0;
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let Ok(cfg) = StyleConfig::from_file(path.to_str().unwrap()) else {
            continue;
        };
        for (name, st) in &cfg.styles {
            if st.style_type != "filled_contour" || st.stops.len() < 2 {
                continue;
            }
            let mut values: Vec<f32> = st.stops.iter().map(|s| s.value).collect();
            values.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let colours: Vec<[u8; 4]> = st
                .stops
                .iter()
                .map(|s| {
                    let (r, g, b, a) = renderer::style::hex_to_rgba(&s.color).unwrap();
                    [r, g, b, a]
                })
                .collect();
            let mut st = st.clone();
            st.transform = None; // feed display-unit values directly
            for w in values.windows(2) {
                for f in [0.25f32, 0.5, 0.75] {
                    let v = w[0] + (w[1] - w[0]) * f;
                    for got in [rgba(&st, v), indexed(&st, v)] {
                        assert!(
                            got[3] == 0 || colours.contains(&got),
                            "{file}:{name} value {v} is drawn {got:?}, which is not a stop colour"
                        );
                    }
                }
            }
            checked += 1;
        }
    }
    assert!(checked >= 4, "only {checked} filled_contour styles found");
}

/// WX-012: `out_of_range: "wrap"` folds a cyclic quantity into the range, "extend"
/// is "clamp", and values the renderer does not implement are rejected at load time
/// instead of being silently ignored.
#[test]
fn out_of_range_wrap_and_load_time_validation() {
    let st = style(
        "gradient",
        vec![stop(0.0, "#000000"), stop(360.0, "#FFFFFF")],
        Some((0.0, 360.0)),
        Some("wrap"),
    );
    for path in [rgba, indexed] {
        assert_eq!(path(&st, 450.0), path(&st, 90.0));
        assert_eq!(path(&st, -90.0), path(&st, 270.0));
        assert_ne!(path(&st, 450.0), path(&st, 360.0), "wrap must not clamp");
    }
    let mut ext = st.clone();
    ext.out_of_range = Some("extend".into());
    assert_eq!(rgba(&ext, 450.0), [255, 255, 255, 255]);

    let json = |extra: &str| {
        format!(
            r##"{{"version":"1.0","styles":{{"s":{{"name":"s","type":"gradient",
                "stops":[{{"value":0,"color":"#000000"}},{{"value":1,"color":"#FFFFFF"}}]{extra}}}}}}}"##
        )
    };
    assert!(StyleConfig::from_json(&json("")).is_ok());
    assert!(StyleConfig::from_json(&json(r#","out_of_range":"extend""#)).is_ok());
    assert!(StyleConfig::from_json(&json(r#","interpolation":"step""#)).is_ok());
    let e = StyleConfig::from_json(&json(r#","out_of_range":"mirror""#)).unwrap_err();
    assert!(e.to_string().contains("out_of_range"), "{e}");
    let e = StyleConfig::from_json(&json(r#","interpolation":"cubic""#)).unwrap_err();
    assert!(e.to_string().contains("interpolation"), "{e}");
    let e = StyleConfig::from_json(&json(r#","wind":{"direction_from":false}"#)).unwrap_err();
    assert!(e.to_string().contains("direction_from"), "{e}");
}

/// WX-012: every shipped style file still loads under the load-time validation.
#[test]
fn every_shipped_style_file_passes_validation() {
    let mut n = 0;
    for entry in std::fs::read_dir(styles_dir()).unwrap() {
        let path = entry.unwrap().path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !file.ends_with(".json") || file.starts_with("schema") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        // contour-only files are loaded through ContourStyle, not StyleConfig
        if let Ok(cfg) = serde_json::from_str::<StyleConfig>(&text) {
            cfg.validate().unwrap_or_else(|e| panic!("{file}: {e}"));
            n += 1;
        }
    }
    assert!(n > 20, "{n} style files validated");
}
