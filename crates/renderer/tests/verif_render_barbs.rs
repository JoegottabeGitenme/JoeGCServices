//! Verification audit (area `render`): wind barb conventions.
//!
//! Black-box tests through the public `renderer::barbs` API. Tests whose name
//! ends in `_finding` are EXPECTED TO FAIL on the audited revision and document a
//! finding in `.verification/findings/render.md`; the others pin behaviour that
//! was verified correct.
//!
//! Run: `cargo test -p renderer -j 3 --test verif_render_barbs -- --test-threads=4`

use renderer::barbs::{
    calculate_barb_positions_geographic, met_degrees_to_radians, render_wind_barbs,
    render_wind_barbs_aligned, render_wind_barbs_from_speed_direction, uv_to_speed_direction,
    BarbConfig,
};

const KT_PER_MS: f64 = 1.943_844_5;

/// One barb in the middle of a `n` x `n` canvas (spacing == n puts it at n/2).
fn single_barb_uv(u: f32, v: f32, n: usize) -> Vec<u8> {
    let cfg = BarbConfig {
        size: 108,
        spacing: n as u32,
        color: "#000000".to_string(),
        ..Default::default()
    };
    render_wind_barbs(&vec![u; n * n], &vec![v; n * n], n, n, &cfg)
}

/// Alpha-weighted centroid of everything drawn, relative to the canvas centre
/// (x to the right / east, y DOWN / south), plus the number of drawn pixels.
fn centroid(px: &[u8], n: usize) -> (f64, f64, usize) {
    let (mut sx, mut sy, mut sw, mut count) = (0.0, 0.0, 0.0, 0usize);
    for y in 0..n {
        for x in 0..n {
            let a = px[(y * n + x) * 4 + 3] as f64;
            if a > 0.0 {
                sx += a * (x as f64 + 0.5);
                sy += a * (y as f64 + 0.5);
                sw += a;
                count += 1;
            }
        }
    }
    let c = n as f64 / 2.0;
    (sx / sw - c, sy / sw - c, count)
}

// ---------------------------------------------------------------------------
// speed / direction arithmetic
// ---------------------------------------------------------------------------

/// speed = hypot(u, v); the returned angle is the math angle (0 = east, CCW) of the
/// direction the wind comes FROM, i.e. meteorological FROM = 90deg - angle.
#[test]
fn uv_to_speed_and_from_direction_match_meteorological_definition() {
    for i in 0..720 {
        let from_deg = i as f64 * 0.5; // meteorological direction FROM, 0 = N, 90 = E
        let speed = 3.0 + (i % 17) as f64;
        // u = -S sin(dir), v = -S cos(dir)
        let u = -speed * from_deg.to_radians().sin();
        let v = -speed * from_deg.to_radians().cos();
        let (s, math_rad) = uv_to_speed_direction(u as f32, v as f32);
        assert!((s - speed).abs() < 1e-4, "speed {s} vs {speed}");
        let got_from = (90.0 - math_rad.to_degrees()).rem_euclid(360.0);
        // reference: atan2(-u, -v)
        let want = (-u).atan2(-v).to_degrees().rem_euclid(360.0);
        let d = ((got_from - want + 540.0).rem_euclid(360.0) - 180.0).abs();
        assert!(d < 1e-3, "from {from_deg}: got {got_from}, want {want}");
        // and the speed/direction entry point agrees with the u/v one
        let via_deg = met_degrees_to_radians(from_deg as f32);
        let d2 = ((via_deg - math_rad).to_degrees() + 540.0).rem_euclid(360.0) - 180.0;
        assert!(
            d2.abs() < 1e-2,
            "met_degrees_to_radians({from_deg}) off by {d2}"
        );
    }
}

// ---------------------------------------------------------------------------
// drawn orientation
// ---------------------------------------------------------------------------

/// The staff must point TOWARDS the direction the wind comes from.
#[test]
fn staff_points_towards_where_the_wind_comes_from_cardinals_finding() {
    let n = 200;
    // (u, v, name, expected sign of centroid dx, dy)  (dy is DOWN-positive)
    let cases = [
        (0.0f32, -10.0f32, "from N", 0.0, -1.0),
        (0.0, 10.0, "from S", 0.0, 1.0),
        (-10.0, 0.0, "from E", 1.0, 0.0),
        (10.0, 0.0, "from W", -1.0, 0.0),
    ];
    for (u, v, name, ex, ey) in cases {
        let (dx, dy, count) = centroid(&single_barb_uv(u, v, n), n);
        assert!(count > 20, "{name}: nothing drawn");
        let along = dx * ex + dy * ey;
        let across = dx * ey.abs() + dy * ex.abs();
        assert!(
            along > 3.0 && across.abs() < along,
            "{name}: barb centroid is at ({dx:.1}, {dy:.1}) px from the station (x east, y south); \
             expected it displaced towards the wind's origin"
        );
    }
}

/// Same for intercardinal winds: the centroid direction must be within 25 degrees of
/// the FROM direction.
#[test]
fn staff_points_towards_where_the_wind_comes_from_all_octants_finding() {
    let n = 200;
    for from_deg in [0.0f64, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0] {
        let u = (-12.0 * from_deg.to_radians().sin()) as f32;
        let v = (-12.0 * from_deg.to_radians().cos()) as f32;
        let (dx, dy, _) = centroid(&single_barb_uv(u, v, n), n);
        // compass bearing of the centroid as seen from the station
        let bearing = dx.atan2(-dy).to_degrees().rem_euclid(360.0);
        let err = ((bearing - from_deg + 540.0).rem_euclid(360.0) - 180.0).abs();
        assert!(
            err < 25.0,
            "wind FROM {from_deg}: barb drawn towards bearing {bearing:.0} (error {err:.0} deg)"
        );
    }
}

/// u/v and speed/direction entry points must draw the same barb for the same wind.
#[test]
fn speed_direction_path_draws_the_same_barb_as_uv_path() {
    let n = 200;
    let cfg = BarbConfig {
        size: 108,
        spacing: n as u32,
        color: "#000000".to_string(),
        ..Default::default()
    };
    for from_deg in [0.0f32, 60.0, 90.0, 200.0, 270.0, 330.0] {
        let speed = 13.0f32;
        let u = -speed * from_deg.to_radians().sin();
        let v = -speed * from_deg.to_radians().cos();
        let a = single_barb_uv(u, v, n);
        let b = render_wind_barbs_from_speed_direction(
            &vec![speed; n * n],
            &vec![from_deg; n * n],
            n,
            n,
            &cfg,
        );
        let (ax, ay, _) = centroid(&a, n);
        let (bx, by, _) = centroid(&b, n);
        assert!(
            (ax - bx).abs() < 1.0 && (ay - by).abs() < 1.0,
            "from {from_deg}: uv centroid ({ax:.1},{ay:.1}) vs speed/dir ({bx:.1},{by:.1})"
        );
    }
}

/// Northern-hemisphere convention: feathers on the LEFT looking downwind, i.e. for a
/// wind from the north (staff up) the feathers are on the east (right) side.
#[test]
fn feathers_are_on_the_left_looking_downwind_northern_hemisphere() {
    let n = 200;
    let px = single_barb_uv(0.0, -13.0, n); // 25 kt from the north
    let c = n as f64 / 2.0;
    // only the outer part of the staff (where the feathers are)
    let (mut sx, mut sw) = (0.0, 0.0);
    for y in 0..n {
        for x in 0..n {
            let a = px[(y * n + x) * 4 + 3] as f64;
            if a > 0.0 && (y as f64) < c - 8.0 {
                sx += a * (x as f64 + 0.5 - c);
                sw += a;
            }
        }
    }
    assert!(sw > 0.0);
    assert!(
        sx / sw > 0.3,
        "feather side offset {:.2} px (expected east of the staff)",
        sx / sw
    );
}

/// WMO convention: in the Southern Hemisphere the feathers are drawn on the other side
/// of the staff. The aligned renderer knows the bbox, so it could do this.
#[test]
fn southern_hemisphere_barbs_are_mirrored_finding() {
    let n = 256usize;
    let cfg = BarbConfig {
        size: 108,
        spacing: 64, // 2.5 degrees on these boxes
        color: "#000000".to_string(),
        ..Default::default()
    };
    let u = vec![0.0f32; n * n];
    let v = vec![-13.0f32; n * n]; // 25 kt from the north everywhere
                                   // Two 10-degree boxes mirrored about the equator. The station lattice (multiples of
                                   // 2.5 degrees) falls on the same pixels in both, so without a hemisphere rule the
                                   // two pictures are byte-identical.
    let north = render_wind_barbs_aligned(&u, &v, n, n, [0.0, 0.0, 10.0, 10.0], &cfg);
    let south = render_wind_barbs_aligned(&u, &v, n, n, [0.0, -10.0, 10.0, 0.0], &cfg);
    assert!(north.iter().any(|&b| b != 0), "NH barbs drawn");
    assert!(south.iter().any(|&b| b != 0), "SH barbs drawn");
    assert!(
        north != south,
        "the same wind is drawn with identical barbs at 0..10N and 10S..0: feathers are not \
         moved to the other side of the staff in the Southern Hemisphere"
    );
}

// ---------------------------------------------------------------------------
// speed -> barb selection
// ---------------------------------------------------------------------------

/// Barbs represent speed rounded to the NEAREST 5 kt (pennant 50, full 10, half 5).
/// Two winds that round to different 5-kt values must not draw the same barb, and a
/// wind must draw the same barb as the exact 5-kt value it rounds to.
#[test]
fn speed_is_rounded_to_nearest_five_knots_finding() {
    let n = 200;
    let img = |kt: f64| single_barb_uv(0.0, -(kt / KT_PER_MS) as f32, n);
    let mut wrong = Vec::new();
    for kt in [
        4.0f64, 7.0, 8.0, 9.0, 13.0, 14.0, 18.0, 19.0, 23.0, 24.0, 33.0, 34.0, 48.0, 49.0, 63.0,
        64.0, 97.0, 98.0, 116.0, 117.0,
    ] {
        let nearest = (kt / 5.0).round() * 5.0;
        if img(kt) != img(nearest) {
            wrong.push((kt, nearest));
        }
    }
    assert!(
        wrong.is_empty(),
        "(wind kt, barb it should equal) pairs drawn with a different barb: {wrong:?}"
    );
}

/// Calm (rounds to 0 kt) draws the calm symbol: something symmetric about the station.
#[test]
fn calm_wind_draws_a_centred_symbol() {
    let n = 200;
    let (dx, dy, count) = centroid(&single_barb_uv(0.3, -0.2, n), n);
    assert!(count > 10, "calm symbol missing");
    assert!(
        dx.abs() < 1.0 && dy.abs() < 1.0,
        "calm symbol off-centre: {dx:.2},{dy:.2}"
    );
}

/// NaN in either component -> nothing drawn.
#[test]
fn nan_wind_draws_nothing() {
    let n = 200;
    assert!(single_barb_uv(f32::NAN, 5.0, n).iter().all(|&b| b == 0));
    assert!(single_barb_uv(5.0, f32::NAN, n).iter().all(|&b| b == 0));
}

// ---------------------------------------------------------------------------
// placement
// ---------------------------------------------------------------------------

/// A barb whose station is closer to the left/top edge than half the icon must be
/// CLIPPED, not moved: the drawing has to be the same picture as a large canvas,
/// cropped.
#[test]
fn barb_near_left_top_edge_is_clipped_not_shifted_finding() {
    let big_n = 216usize; // station at (108,108), icon fits entirely
    let small_n = 60usize; // station at (30,30), icon (108 px) overhangs left and top
    let big = single_barb_uv(-8.0, -9.0, big_n);
    let small = single_barb_uv(-8.0, -9.0, small_n);
    let (mut mismatched, mut drawn_expected) = (0, 0);
    for y in 0..small_n {
        for x in 0..small_n {
            let bx = x + (big_n / 2 - small_n / 2);
            let by = y + (big_n / 2 - small_n / 2);
            let want = big[(by * big_n + bx) * 4 + 3];
            let got = small[(y * small_n + x) * 4 + 3];
            if want > 0 {
                drawn_expected += 1;
            }
            if (want as i32 - got as i32).abs() > 8 {
                mismatched += 1;
            }
        }
    }
    assert!(
        drawn_expected > 20,
        "test setup: reference has ink in the window"
    );
    assert_eq!(
        mismatched, 0,
        "{mismatched} px differ from the cropped reference ({drawn_expected} px of ink expected): \
         the barb was drawn at the wrong place"
    );
}

/// Barb positions come from a global lon/lat lattice, so adjacent tiles must agree on
/// which stations exist: every station of the 2-tile-wide box is in exactly one tile.
#[test]
fn geographic_lattice_is_shared_by_adjacent_tiles() {
    let spacing_px = 20.0f32;
    for z in [3u32, 5, 7, 9] {
        let tile_deg = 360.0 / 2f32.powi(z as i32);
        let deg_per_px = tile_deg / 256.0;
        let spacing_deg = deg_per_px * spacing_px;
        for tx in [0i32, 3, 5] {
            let west = -180.0 + tx as f32 * tile_deg;
            let a = calculate_barb_positions_geographic(
                256,
                256,
                [west, 10.0, west + tile_deg, 10.0 + tile_deg],
                spacing_deg,
            );
            let b = calculate_barb_positions_geographic(
                256,
                256,
                [
                    west + tile_deg,
                    10.0,
                    west + 2.0 * tile_deg,
                    10.0 + tile_deg,
                ],
                spacing_deg,
            );
            let both = calculate_barb_positions_geographic(
                512,
                256,
                [west, 10.0, west + 2.0 * tile_deg, 10.0 + tile_deg],
                spacing_deg,
            );
            assert_eq!(
                a.len() + b.len(),
                both.len(),
                "z{z} x{tx}: {} + {} stations in the two tiles, {} in the merged box",
                a.len(),
                b.len(),
                both.len()
            );
        }
    }
}

/// WX-010 (related): a station exactly on a box edge is drawn by exactly one of the two
/// boxes sharing that edge, also in the north-south direction (it used to pass the
/// `lat >= min_lat` test of the upper box, land on row `height` and be dropped, while
/// the lower box excluded it with `lat < max_lat`).
#[test]
fn station_on_a_shared_horizontal_edge_belongs_to_exactly_one_box() {
    use renderer::barbs::calculate_barb_positions_mercator;
    let upper = calculate_barb_positions_geographic(256, 256, [0.0, 10.0, 10.0, 20.0], 5.0);
    let lower = calculate_barb_positions_geographic(256, 256, [0.0, 0.0, 10.0, 10.0], 5.0);
    let both = calculate_barb_positions_geographic(256, 512, [0.0, 0.0, 10.0, 20.0], 5.0);
    // 2 longitudes (0, 5) x 4 latitudes (5, 10, 15, 20)
    assert_eq!(both.len(), 8, "merged box: {both:?}");
    assert_eq!(upper.len() + lower.len(), both.len());
    assert!(
        lower.iter().any(|&(_, y)| y == 0),
        "the lat-10 station is row 0 of the lower box: {lower:?}"
    );

    let upper = calculate_barb_positions_mercator(256, 256, [0.0, 10.0, 10.0, 20.0], 5.0);
    let lower = calculate_barb_positions_mercator(256, 256, [0.0, 0.0, 10.0, 10.0], 5.0);
    assert_eq!(upper.len(), 4, "{upper:?}");
    assert_eq!(lower.len(), 4, "{lower:?}");
    assert!(lower.iter().any(|&(_, y)| y == 0));
}

/// WX-016: south of the equator the feathers sit on the other side of the staff, the
/// staff itself still points into the wind; north of it nothing changes.
#[test]
fn southern_hemisphere_feathers_are_on_the_right_looking_downwind() {
    let n = 256usize;
    let cfg = BarbConfig {
        size: 108,
        spacing: 256, // 10 degrees: one station per box
        color: "#000000".to_string(),
        ..Default::default()
    };
    let u = vec![0.0f32; n * n];
    let v = vec![-13.0f32; n * n]; // 25 kt from the north
                                   // feather-side offset (x east) of the ink above the station at (sx, sy)
    let side = |px: &[u8], sx: f64, sy: f64| {
        let (mut m, mut w) = (0.0, 0.0);
        for y in 0..n {
            for x in 0..n {
                let a = px[(y * n + x) * 4 + 3] as f64;
                if a > 0.0 && (y as f64) < sy - 8.0 {
                    m += a * (x as f64 + 0.5 - sx);
                    w += a;
                }
            }
        }
        assert!(w > 0.0, "nothing drawn above the station");
        m / w
    };
    // stations at (lon 10, lat 20) and (lon 10, lat -20): pixel (128, 128) of each box
    let north = render_wind_barbs_aligned(&u, &v, n, n, [5.0, 15.0, 15.0, 25.0], &cfg);
    let south = render_wind_barbs_aligned(&u, &v, n, n, [5.0, -25.0, 15.0, -15.0], &cfg);
    let (ns, ss) = (side(&north, 128.0, 128.0), side(&south, 128.0, 128.0));
    assert!(
        ns > 0.3,
        "NH feathers east of a north-pointing staff, got {ns:.2}"
    );
    assert!(
        ss < -0.3,
        "SH feathers west of a north-pointing staff, got {ss:.2}"
    );
    assert!(
        (ns + ss).abs() < 0.6,
        "mirror image expected: {ns:.2} vs {ss:.2}"
    );
}

/// WX-012: `wind.color` is the colour the barbs are drawn in (it was ignored: the glyph
/// was always the asset's own dark slate), anti-aliased edges keep that colour (the
/// premultiplied glyph used to be composited as straight alpha), and `color_by_speed`
/// from the shipped `wind_barbs.json:colored` style colours barbs by speed.
#[test]
fn barbs_are_drawn_in_the_style_colour_and_by_speed() {
    let n = 200usize;
    let draw = |cfg: &BarbConfig, speed_ms: f32| {
        render_wind_barbs(&vec![0.0; n * n], &vec![-speed_ms; n * n], n, n, cfg)
    };
    let colours = |px: &[u8]| -> std::collections::BTreeSet<[u8; 3]> {
        px.chunks(4)
            .filter(|p| p[3] > 0)
            .map(|p| [p[0], p[1], p[2]])
            .collect()
    };
    let cfg = BarbConfig {
        size: 108,
        spacing: n as u32,
        color: "#FF8000".to_string(),
        ..Default::default()
    };
    let px = draw(&cfg, 13.0);
    assert!(
        px.chunks(4).any(|p| p[3] > 0 && p[3] < 255),
        "has soft edges"
    );
    assert_eq!(
        colours(&px).into_iter().collect::<Vec<_>>(),
        vec![[255, 128, 0]],
        "every drawn pixel, soft edges included, has the style colour"
    );

    let path = format!(
        "{}/../../config/styles/wind_barbs.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let styles = renderer::style::StyleConfig::from_file(&path).unwrap();
    let mut colored = styles.get_style("colored").unwrap().get_barb_config();
    colored.size = 108;
    colored.spacing = n as u32;
    assert!(!colored.speed_colors.is_empty());
    let kt = |k: f32| k / 1.943_844_5;
    // stops: 10 kt #00C000, 50 kt #FF4040, 100 kt #C00000
    assert_eq!(
        colours(&draw(&colored, kt(10.0)))
            .into_iter()
            .collect::<Vec<_>>(),
        vec![[0, 192, 0]]
    );
    assert_eq!(
        colours(&draw(&colored, kt(50.0)))
            .into_iter()
            .collect::<Vec<_>>(),
        vec![[255, 64, 64]]
    );
    assert_eq!(
        colours(&draw(&colored, kt(150.0)))
            .into_iter()
            .collect::<Vec<_>>(),
        vec![[192, 0, 0]]
    );
    // the standard style has one colour and the configured calm threshold
    let standard = styles.get_style("standard").unwrap().get_barb_config();
    assert!(standard.speed_colors.is_empty());
    assert_eq!(standard.calm_threshold_kt, 2.5);
    assert_eq!(standard.color_for_speed(30.0), [0, 0, 0, 255]);
}
