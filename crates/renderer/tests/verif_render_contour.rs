//! Verification audit (area `render`): marching squares, contour assembly and drawing.
//!
//! Tests ending in `_finding` are EXPECTED TO FAIL on the audited revision; see
//! `.verification/findings/render.md`.
//!
//! Run: `cargo test -p renderer -j 3 --test verif_render_contour -- --test-threads=4`

use renderer::contour::{
    connect_segments, generate_all_contours, march_squares, render_contours,
    render_contours_to_canvas, smooth_contour, Contour, ContourConfig, Point, SpecialLevelConfig,
};

fn field(w: usize, h: usize, f: impl Fn(f32, f32) -> f32) -> Vec<f32> {
    let mut v = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            v.push(f(x as f32, y as f32));
        }
    }
    v
}

fn bilinear(data: &[f32], w: usize, x: f32, y: f32) -> f32 {
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(data.len() / w - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let top = data[y0 * w + x0] * (1.0 - fx) + data[y0 * w + x1] * fx;
    let bot = data[y1 * w + x0] * (1.0 - fx) + data[y1 * w + x1] * fx;
    top * (1.0 - fy) + bot * fy
}

/// Every segment end lies on a cell edge and the (bilinear) field there equals the level.
#[test]
fn segment_endpoints_lie_on_the_level_set() {
    let (w, h) = (40usize, 33usize);
    let data = field(w, h, |x, y| {
        (x * 0.37).sin() * 8.0 + (y * 0.21).cos() * 6.0 + x * 0.3
    });
    for level in [-9.5f32, -3.0, 0.25, 4.0, 11.75] {
        let segs = march_squares(&data, w, h, level);
        assert!(!segs.is_empty(), "level {level}");
        for s in &segs {
            for p in [s.start, s.end] {
                let on_edge = (p.x - p.x.round()).abs() < 1e-4 || (p.y - p.y.round()).abs() < 1e-4;
                assert!(on_edge, "({}, {}) is inside a cell", p.x, p.y);
                assert!(p.x >= 0.0 && p.x <= (w - 1) as f32 && p.y >= 0.0 && p.y <= (h - 1) as f32);
                let v = bilinear(&data, w, p.x, p.y);
                assert!(
                    (v - level).abs() < 1e-3,
                    "field {v} at ({}, {}) for level {level}",
                    p.x,
                    p.y
                );
            }
        }
    }
}

/// Topology: with no missing data every contour is closed or ends on the grid border;
/// each interior crossing point is shared by exactly two segments (saddles included).
#[test]
fn contours_are_closed_or_end_on_the_border_including_saddles() {
    let (w, h) = (31usize, 29usize);
    // a chequer-ish field full of saddle cells
    let data = field(w, h, |x, y| {
        ((x * 1.3).sin() * (y * 1.1).sin()) * 10.0 + 0.137
    });
    let level = 0.4f32;
    let segs = march_squares(&data, w, h, level);
    let saddles = (0..h - 1)
        .flat_map(|y| (0..w - 1).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let a = data[y * w + x] >= level;
            let b = data[y * w + x + 1] >= level;
            let c = data[(y + 1) * w + x + 1] >= level;
            let d = data[(y + 1) * w + x] >= level;
            a == c && b == d && a != b
        })
        .count();
    assert!(
        saddles > 5,
        "test field should contain saddle cells, has {saddles}"
    );
    let key = |p: Point| ((p.x * 1000.0).round() as i64, (p.y * 1000.0).round() as i64);
    let mut degree = std::collections::HashMap::new();
    for s in &segs {
        *degree.entry(key(s.start)).or_insert(0) += 1;
        *degree.entry(key(s.end)).or_insert(0) += 1;
    }
    for (&(kx, ky), &d) in &degree {
        let (x, y) = (kx as f32 / 1000.0, ky as f32 / 1000.0);
        let border = x == 0.0 || y == 0.0 || x == (w - 1) as f32 || y == (h - 1) as f32;
        if border {
            assert_eq!(d, 1, "border point ({x},{y}) has degree {d}");
        } else {
            assert_eq!(d, 2, "interior point ({x},{y}) has degree {d}");
        }
    }
}

/// Cells touching a NaN produce no segments and no NaN coordinates.
#[test]
fn nan_cells_are_skipped() {
    let (w, h) = (20usize, 20usize);
    let mut data = field(w, h, |x, _| x);
    for y in 8..12 {
        for x in 8..12 {
            data[y * w + x] = f32::NAN;
        }
    }
    let segs = march_squares(&data, w, h, 9.5);
    assert!(!segs.is_empty());
    for s in &segs {
        for p in [s.start, s.end] {
            assert!(p.x.is_finite() && p.y.is_finite());
            assert!(
                !(p.y > 7.0 && p.y < 12.0),
                "segment inside the NaN block at y={}",
                p.y
            );
        }
    }
    assert!(march_squares(&vec![f32::NAN; w * h], w, h, 1.0).is_empty());
}

/// A level exactly equal to grid values: finite output, and the contour sits on the
/// nodes that carry that value.
#[test]
fn level_equal_to_grid_values_is_handled() {
    let (w, h) = (12usize, 9usize);
    let data = field(w, h, |x, _| x.floor()); // integer columns 0..11
    let segs = march_squares(&data, w, h, 5.0);
    assert!(!segs.is_empty());
    for s in &segs {
        for p in [s.start, s.end] {
            assert!(p.x.is_finite() && p.y.is_finite());
            assert!(
                (p.x - 5.0).abs() < 1e-5,
                "x={} (the 5.0 isoline is the column x=5)",
                p.x
            );
        }
    }
    // flat field equal to the level: no contour, no panic
    assert!(march_squares(&vec![5.0; w * h], w, h, 5.0).is_empty());
}

/// Two renders that share a column of samples (adjacent tiles sampled on a common
/// lattice) produce the same crossing points on the shared edge.
#[test]
fn shared_edge_crossings_agree_between_adjacent_windows() {
    let (w, h) = (64usize, 48usize);
    let f = |x: f32, y: f32| (x * 0.11).sin() * 20.0 + (y * 0.17).cos() * 15.0 + 0.05 * x;
    let left = field(w, h, f);
    let right = field(w, h, |x, y| f(x + (w - 1) as f32, y)); // starts on left's last column
    for level in [5.0f32, 12.0, 20.0, 27.0] {
        let mut a: Vec<i64> = march_squares(&left, w, h, level)
            .iter()
            .flat_map(|s| [s.start, s.end])
            .filter(|p| p.x == (w - 1) as f32)
            .map(|p| (p.y * 1e4).round() as i64)
            .collect();
        let mut b: Vec<i64> = march_squares(&right, w, h, level)
            .iter()
            .flat_map(|s| [s.start, s.end])
            .filter(|p| p.x == 0.0)
            .map(|p| (p.y * 1e4).round() as i64)
            .collect();
        a.sort();
        a.dedup();
        b.sort();
        b.dedup();
        assert_eq!(a, b, "level {level}");
        assert!(!a.is_empty(), "level {level} should cross the shared edge");
    }
}

// ---------------------------------------------------------------------------
// FINDINGS
// ---------------------------------------------------------------------------

/// tiny-skia pixmaps are premultiplied; `render_contours_to_canvas` returns the raw
/// pixmap bytes and callers encode them as straight-alpha PNG. A half-transparent red
/// line must come back as (255, 0, 0, ~128), not (128, 0, 0, 128).
#[test]
fn contour_canvas_is_straight_alpha_finding() {
    let (w, h) = (64usize, 64usize);
    let cfg = ContourConfig {
        levels: vec![31.5],
        line_width: 6.0,
        line_color: [255, 0, 0, 128],
        smoothing_passes: 0,
        ..ContourConfig::default()
    };
    let px = render_contours(&field(w, h, |_, y| y), w, h, &cfg);
    let p = &px[(31 * w + 32) * 4..(31 * w + 32) * 4 + 4]; // middle of the line
    assert!(p[3] > 100 && p[3] < 160, "alpha {}", p[3]);
    assert!(
        p[0] > 240,
        "pixel on a rgba(255,0,0,128) line is {p:?}: colour was multiplied by alpha \
         (premultiplied bytes served as straight alpha)"
    );
}

/// Same defect seen on anti-aliased edges of an opaque coloured line: edge pixels
/// must keep the line colour and only lose alpha.
#[test]
fn antialiased_edge_keeps_line_colour_finding() {
    let (w, h) = (64usize, 64usize);
    let cfg = ContourConfig {
        levels: vec![31.3],
        line_width: 1.5,
        line_color: [0, 102, 255, 255], // the 1013 hPa / 0 degC special-level blue
        smoothing_passes: 0,
        ..ContourConfig::default()
    };
    let px = render_contours(&field(w, h, |_, y| y), w, h, &cfg);
    let mut bad = Vec::new();
    for y in 28..36 {
        let p = &px[(y * w + 20) * 4..(y * w + 20) * 4 + 4];
        if p[3] > 20 && p[3] < 235 && p[2] < 235 {
            bad.push((y, [p[0], p[1], p[2], p[3]]));
        }
    }
    assert!(bad.is_empty(), "darkened edge pixels (row, rgba): {bad:?}");
}

/// The sample lattice handed to the contourer by the tile pipeline is pixel CENTRES
/// (sample i is at i + 0.5). The line is drawn at sample-index coordinates, i.e. half a
/// pixel up/left, and nothing can be drawn in the last half pixel before the right /
/// bottom edge.
#[test]
fn contour_is_drawn_where_the_level_is_finding() {
    let (w, h) = (64usize, 64usize);
    // value at pixel centre x+0.5 is x+0.5  =>  the 32.0 isoline is the boundary
    // between pixel columns 31 and 32
    let data = field(w, h, |x, _| x + 0.5);
    let cfg = ContourConfig {
        levels: vec![32.0],
        line_width: 1.0,
        line_color: [0, 0, 0, 255],
        smoothing_passes: 0,
        ..ContourConfig::default()
    };
    let px = render_contours(&data, w, h, &cfg);
    let a = |x: usize| px[(20 * w + x) * 4 + 3] as i32;
    assert!(
        (a(31) - a(32)).abs() < 40,
        "a 1 px line on the 31|32 pixel boundary should cover both columns equally; \
         alpha col 30..33 = {:?}",
        [a(30), a(31), a(32), a(33)]
    );
}

/// An open contour whose first-scanned segment is in its middle must still come out as
/// ONE polyline (otherwise smoothing pins a corner at the split and labels are placed
/// per fragment).
#[test]
fn open_contour_is_assembled_as_one_polyline_finding() {
    let (w, h) = (41usize, 30usize);
    // an arch: the level set is a parabola whose apex (top) is scanned first
    let data = field(w, h, |x, y| y - 0.05 * (x - 20.0) * (x - 20.0));
    let contours = connect_segments(march_squares(&data, w, h, 5.3));
    assert_eq!(
        contours.len(),
        1,
        "one arch-shaped isoline came back as {} polylines with {:?} points",
        contours.len(),
        contours.iter().map(|c| c.points.len()).collect::<Vec<_>>()
    );
}

/// Labels: glyphs exist only for digits, '-' and '.'. Special-level labels from the
/// shipped styles ("1013 hPa", "26\u{b0}C (Tropical cyclone threshold)") get a white box
/// sized for the whole string with only the digits drawn.
#[test]
fn special_level_label_text_is_fully_drawn_finding() {
    let (w, h) = (512usize, 256usize);
    let mk = |label: &str| {
        let cfg = ContourConfig {
            levels: vec![100.5],
            line_width: 1.0,
            line_color: [0, 0, 0, 255],
            smoothing_passes: 0,
            labels_enabled: true,
            label_font_size: 10.0,
            label_spacing: 200.0,
            label_unit_offset: 0.0,
            special_levels: vec![SpecialLevelConfig {
                level: 100.5,
                line_color: None,
                line_width: None,
                label: Some(label.to_string()),
            }],
        };
        render_contours(&field(w, h, |_, y| y), w, h, &cfg)
    };
    let dark = |px: &[u8]| {
        px.chunks(4)
            .enumerate()
            .filter(|(i, p)| {
                let y = i / w;
                // ink away from the contour line itself (rows 100/101)
                p[3] > 200 && p[0] < 80 && !(99..=102).contains(&y)
            })
            .count()
    };
    let digits_only = dark(&mk("26"));
    let full = dark(&mk("26\u{b0}C (Tropical cyclone threshold)"));
    assert!(digits_only > 0, "numeric label draws glyph ink");
    assert!(
        full > digits_only * 3,
        "label '26\u{b0}C (Tropical cyclone threshold)' draws {full} px of glyph ink, the bare \
         '26' draws {digits_only}: the words are missing"
    );
}

/// `Pixmap::new(0, h)` is None and is `expect`ed: a zero-sized request panics.
#[test]
fn zero_sized_canvas_does_not_panic_finding() {
    let r = std::panic::catch_unwind(|| {
        render_contours_to_canvas(&[] as &[Contour], 0, 16, &ContourConfig::default())
    });
    assert!(r.is_ok(), "render_contours_to_canvas(width = 0) panicked");
}

// ---------------------------------------------------------------------------
// misc verified behaviour
// ---------------------------------------------------------------------------

#[test]
fn smoothing_keeps_open_contour_endpoints_and_stays_near_the_line() {
    let c = Contour {
        level: 1.0,
        points: (0..20)
            .map(|i| Point::new(i as f32, ((i % 2) as f32) * 0.5 + 3.0))
            .collect(),
        closed: false,
    };
    let s = smooth_contour(&c, 2);
    assert_eq!(s.points.first().unwrap(), c.points.first().unwrap());
    assert_eq!(s.points.last().unwrap(), c.points.last().unwrap());
    assert!(s
        .points
        .iter()
        .all(|p| p.y >= 3.0 - 1e-4 && p.y <= 3.5 + 1e-4));
}

#[test]
fn level_labels_show_the_display_value() {
    let cfg = ContourConfig {
        label_unit_offset: -273.15,
        ..ContourConfig::default()
    };
    assert_eq!(cfg.get_level_label(273.15), "0");
    assert_eq!(cfg.get_level_label(263.15), "-10");
    let plain = ContourConfig::default();
    assert_eq!(plain.get_level_label(1012.0), "1012");
    assert_eq!(plain.get_level_label(2.5), "2.5");
    assert_eq!(plain.get_level_label(-2.5), "-2.5");
}

#[test]
fn all_levels_are_generated_and_tagged() {
    let (w, h) = (30usize, 30usize);
    let cfg = ContourConfig {
        levels: vec![5.5, 10.5, 15.5, 99.0],
        smoothing_passes: 1,
        ..ContourConfig::default()
    };
    let cs = generate_all_contours(&field(w, h, |_, y| y), w, h, &cfg);
    let mut levels: Vec<f32> = cs.iter().map(|c| c.level).collect();
    levels.dedup();
    assert_eq!(levels, vec![5.5, 10.5, 15.5]);
}

/// WX-015: a label is sized from the glyphs that are drawn (characters, not UTF-8
/// bytes) and is never cut by the image edge. In a 256 px tile the full
/// "26\u{b0}C (Tropical cyclone threshold)" (242 px) would span the whole tile, so its
/// short form "26\u{b0}C" is drawn, completely inside the tile.
#[test]
fn long_special_label_falls_back_to_its_short_form_inside_the_tile() {
    let (w, h) = (256usize, 256usize);
    let cfg = ContourConfig {
        levels: vec![100.5],
        line_width: 1.0,
        line_color: [0, 0, 0, 255],
        smoothing_passes: 0,
        labels_enabled: true,
        label_font_size: 10.0,
        label_spacing: 200.0,
        label_unit_offset: 0.0,
        special_levels: vec![SpecialLevelConfig {
            level: 100.5,
            line_color: None,
            line_width: None,
            label: Some("26\u{b0}C (Tropical cyclone threshold)".to_string()),
        }],
    };
    let px = render_contours(&field(w, h, |_, y| y), w, h, &cfg);
    if let Ok(dir) = std::env::var("WX_DUMP_DIR") {
        let png = renderer::png::create_png(&px, w, h).unwrap();
        std::fs::write(format!("{dir}/label_short.png"), png).unwrap();
        let wide = render_contours(&field(512, h, |_, y| y), 512, h, &cfg);
        let png = renderer::png::create_png(&wide, 512, h).unwrap();
        std::fs::write(format!("{dir}/label_full.png"), png).unwrap();
    }
    // columns holding label-box (white) pixels, away from the black line itself
    let mut cols = Vec::new();
    for x in 0..w {
        let boxed = (85..118).filter(|y| !(99..=102).contains(y)).any(|y| {
            let p = &px[(y * w + x) * 4..(y * w + x) * 4 + 4];
            p[3] > 150 && p[0] > 200 && p[1] > 200 && p[2] > 200
        });
        if boxed {
            cols.push(x);
        }
    }
    assert!(!cols.is_empty(), "a label is drawn");
    let (lo, hi) = (cols[0], *cols.last().unwrap());
    let box_w = hi - lo + 1;
    // 4 glyphs x 7.2 px + padding = 33 px (it was 34 bytes x 7 px = 241 px)
    assert!(
        (28..=40).contains(&box_w),
        "label box is {box_w} px wide (columns {lo}..={hi}); the short form is about 33 px"
    );
    assert!(
        lo > 2 && hi < w - 3,
        "label box {lo}..={hi} touches the tile edge"
    );
    let centre = (lo + hi) as f32 / 2.0;
    assert!(
        (centre - 128.0).abs() < 2.0,
        "label centred on the line middle, got {centre}"
    );
}
