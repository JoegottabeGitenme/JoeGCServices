//! Tests for wind barb rendering module.

use renderer::barbs::{uv_to_speed_direction, BarbConfig};
use std::f64::consts::PI;

// ============================================================================
// uv_to_speed_direction tests
//
// Note: The direction output uses mathematical angle convention where
// angles are measured counterclockwise from the positive X axis.
// However, the U/V components follow meteorological convention where:
// - U > 0 means wind blowing eastward (from west)
// - V > 0 means wind blowing northward (from south)
// ============================================================================

#[test]
fn test_uv_calm_wind() {
    let (speed, _direction) = uv_to_speed_direction(0.0, 0.0);
    assert!(speed < 0.001);
}

#[test]
fn test_uv_speed_calculation_3_4_5() {
    // Test Pythagorean calculation with 3-4-5 triangle
    let (speed, _) = uv_to_speed_direction(3.0, 4.0);
    assert!((speed - 5.0).abs() < 0.01);

    let (speed, _) = uv_to_speed_direction(3.0, -4.0);
    assert!((speed - 5.0).abs() < 0.01);

    let (speed, _) = uv_to_speed_direction(-3.0, 4.0);
    assert!((speed - 5.0).abs() < 0.01);

    let (speed, _) = uv_to_speed_direction(-3.0, -4.0);
    assert!((speed - 5.0).abs() < 0.01);
}

#[test]
fn test_uv_speed_pure_u() {
    let (speed, _) = uv_to_speed_direction(10.0, 0.0);
    assert!((speed - 10.0).abs() < 0.01);

    let (speed, _) = uv_to_speed_direction(-10.0, 0.0);
    assert!((speed - 10.0).abs() < 0.01);
}

#[test]
fn test_uv_speed_pure_v() {
    let (speed, _) = uv_to_speed_direction(0.0, 10.0);
    assert!((speed - 10.0).abs() < 0.01);

    let (speed, _) = uv_to_speed_direction(0.0, -10.0);
    assert!((speed - 10.0).abs() < 0.01);
}

#[test]
fn test_uv_direction_normalized() {
    // Direction should always be in [0, 2π)
    let test_cases = [
        (10.0, 0.0),
        (-10.0, 0.0),
        (0.0, 10.0),
        (0.0, -10.0),
        (5.0, 5.0),
        (-5.0, 5.0),
        (5.0, -5.0),
        (-5.0, -5.0),
    ];

    for (u, v) in test_cases {
        let (_, direction) = uv_to_speed_direction(u, v);
        assert!(
            direction >= 0.0 && direction < 2.0 * PI,
            "Direction {} out of range for u={}, v={}",
            direction,
            u,
            v
        );
    }
}

#[test]
fn test_uv_direction_consistency() {
    // Same wind components should always give same direction
    for _ in 0..10 {
        let (_, d1) = uv_to_speed_direction(5.0, 5.0);
        let (_, d2) = uv_to_speed_direction(5.0, 5.0);
        assert!((d1 - d2).abs() < 0.0001);
    }
}

#[test]
fn test_uv_direction_opposite_winds() {
    // Opposite wind vectors should give directions ~π apart
    let (_, d1) = uv_to_speed_direction(10.0, 0.0);
    let (_, d2) = uv_to_speed_direction(-10.0, 0.0);

    // The difference should be π (180 degrees)
    let diff = (d1 - d2).abs();
    assert!(
        (diff - PI).abs() < 0.01 || (diff - 3.0 * PI).abs() < 0.01,
        "Expected π difference, got {} (d1={}, d2={})",
        diff,
        d1,
        d2
    );
}

#[test]
fn test_uv_direction_perpendicular_winds() {
    // Perpendicular wind vectors should give directions ~π/2 apart
    let (_, d_u_positive) = uv_to_speed_direction(10.0, 0.0);
    let (_, d_v_positive) = uv_to_speed_direction(0.0, 10.0);

    let diff = (d_u_positive - d_v_positive).abs();
    // Should be π/2 or 3π/2
    assert!(
        (diff - PI / 2.0).abs() < 0.01 || (diff - 3.0 * PI / 2.0).abs() < 0.01,
        "Expected π/2 difference, got {}",
        diff
    );
}

#[test]
fn test_uv_large_values() {
    // Test with hurricane-force winds
    let (speed, direction) = uv_to_speed_direction(50.0, 50.0);

    let expected_speed = (5000.0_f64).sqrt();
    assert!((speed - expected_speed).abs() < 0.1);
    assert!(direction >= 0.0 && direction < 2.0 * PI);
}

#[test]
fn test_uv_small_values() {
    // Test with very light winds
    let (speed, direction) = uv_to_speed_direction(0.1, 0.1);

    let expected_speed = (0.02_f64).sqrt();
    assert!((speed - expected_speed).abs() < 0.001);
    assert!(direction >= 0.0 && direction < 2.0 * PI);
}

#[test]
fn test_uv_asymmetric_components() {
    // Very asymmetric wind components
    let (speed, _) = uv_to_speed_direction(100.0, 1.0);
    // Speed should be dominated by U
    let expected = ((100.0_f64).powi(2) + 1.0).sqrt();
    assert!((speed - expected).abs() < 0.01);
}

// ============================================================================
// BarbConfig tests
// ============================================================================

#[test]
fn test_barb_config_default() {
    let config = BarbConfig::default();
    assert_eq!(config.size, 108);
    assert_eq!(config.spacing, 30);
    assert_eq!(config.color, "#000000");
}

#[test]
fn test_barb_config_custom() {
    let config = BarbConfig {
        size: 64,
        spacing: 50,
        color: "#FF0000".to_string(),
        ..Default::default()
    };

    assert_eq!(config.size, 64);
    assert_eq!(config.spacing, 50);
    assert_eq!(config.color, "#FF0000");
}

#[test]
fn test_barb_config_clone() {
    let config = BarbConfig::default();
    let cloned = config.clone();

    assert_eq!(config.size, cloned.size);
    assert_eq!(config.spacing, cloned.spacing);
    assert_eq!(config.color, cloned.color);
}

// ============================================================================
// Wind speed classification tests (speed only)
// ============================================================================

#[test]
fn test_wind_speed_calm() {
    // Calm winds: 0-1 m/s
    let (speed, _) = uv_to_speed_direction(0.5, 0.5);
    assert!(speed < 1.0);
}

#[test]
fn test_wind_speed_light() {
    // Light winds: ~5 m/s
    let (speed, _) = uv_to_speed_direction(3.0, 4.0);
    assert!((speed - 5.0).abs() < 0.1);
}

#[test]
fn test_wind_speed_moderate() {
    // Moderate winds: ~15 m/s
    let (speed, _) = uv_to_speed_direction(9.0, 12.0);
    assert!((speed - 15.0).abs() < 0.1);
}

#[test]
fn test_wind_speed_strong() {
    // Strong winds: ~25 m/s
    let (speed, _) = uv_to_speed_direction(15.0, 20.0);
    assert!((speed - 25.0).abs() < 0.1);
}

// ============================================================================
// Edge cases
// ============================================================================

#[test]
fn test_uv_negative_zero() {
    // Test -0.0 doesn't cause issues
    let (speed, _direction) = uv_to_speed_direction(-0.0, -0.0);
    assert!(speed < 0.001);
}

#[test]
fn test_uv_symmetry_speed() {
    // Speed should be same regardless of sign combinations
    let combinations = [(5.0, 5.0), (5.0, -5.0), (-5.0, 5.0), (-5.0, -5.0)];

    let expected_speed = (50.0_f64).sqrt();
    for (u, v) in combinations {
        let (speed, _) = uv_to_speed_direction(u, v);
        assert!(
            (speed - expected_speed).abs() < 0.01,
            "Speed mismatch for u={}, v={}: got {}",
            u,
            v,
            speed
        );
    }
}

#[test]
fn test_uv_quadrant_coverage() {
    // Ensure we get different directions in different quadrants
    let q1 = uv_to_speed_direction(5.0, 5.0).1; // u+, v+
    let q2 = uv_to_speed_direction(-5.0, 5.0).1; // u-, v+
    let q3 = uv_to_speed_direction(-5.0, -5.0).1; // u-, v-
    let q4 = uv_to_speed_direction(5.0, -5.0).1; // u+, v-

    // All four should be different
    let dirs = [q1, q2, q3, q4];
    for i in 0..4 {
        for j in (i + 1)..4 {
            assert!(
                (dirs[i] - dirs[j]).abs() > 0.1,
                "Directions in quadrants {} and {} are too similar: {} vs {}",
                i + 1,
                j + 1,
                dirs[i],
                dirs[j]
            );
        }
    }
}

#[test]
fn test_uv_continuous_direction_change() {
    // Direction should change smoothly as we rotate the wind vector
    let mut prev_dir = 0.0;
    let mut first = true;

    for i in 0..360 {
        let angle = (i as f64) * PI / 180.0;
        let u = 10.0 * angle.cos();
        let v = 10.0 * angle.sin();

        let (_, dir) = uv_to_speed_direction(u as f32, v as f32);

        if !first {
            // Direction change should be smooth (< 90 degrees usually)
            let change = (dir - prev_dir).abs();
            // Allow for wrapping at 2π
            let change = if change > PI {
                2.0 * PI - change
            } else {
                change
            };
            assert!(
                change < 0.1,
                "Large direction jump at angle {}: {} to {}",
                i,
                prev_dir,
                dir
            );
        }

        prev_dir = dir;
        first = false;
    }
}

// ============================================================================
// Drawn orientation (WX-007)
//
// Verified convention: the staff starts at the station and points INTO the wind
// (towards the meteorological FROM bearing); the feathers sit at the upwind end
// of the staff, on the clockwise side of it (Northern-Hemisphere convention:
// left-hand side when looking downwind).
// ============================================================================

/// Ink of a single barb as (along, across, alpha) relative to the station, where
/// `along` is measured towards compass bearing `from_deg` and `across` towards
/// `from_deg + 90`.
fn barb_ink(px: &[u8], n: usize, from_deg: f64) -> Vec<(f64, f64, f64)> {
    let th = from_deg.to_radians();
    // screen axes: x east, y SOUTH. bearing b -> (sin b, -cos b)
    let (ex, ey) = (th.sin(), -th.cos());
    let (rx, ry) = (th.cos(), th.sin());
    let c = n as f64 / 2.0;
    let mut out = Vec::new();
    for y in 0..n {
        for x in 0..n {
            let a = px[(y * n + x) * 4 + 3] as f64;
            if a > 0.0 {
                let (dx, dy) = (x as f64 + 0.5 - c, y as f64 + 0.5 - c);
                out.push((dx * ex + dy * ey, dx * rx + dy * ry, a));
            }
        }
    }
    out
}

fn assert_barb_points_into_wind(px: &[u8], n: usize, from_deg: f64, what: &str) {
    let ink = barb_ink(px, n, from_deg);
    assert!(ink.len() > 20, "{what} from {from_deg}: nothing drawn");
    let max_along = ink.iter().map(|p| p.0).fold(f64::MIN, f64::max);
    let min_along = ink.iter().map(|p| p.0).fold(f64::MAX, f64::min);
    let max_across = ink.iter().map(|p| p.1.abs()).fold(0.0, f64::max);
    // the staff is ~21 px long at size 108 and goes upwind only
    assert!(
        max_along > 15.0 && min_along > -4.0,
        "{what} from {from_deg}: ink spans {min_along:.1}..{max_along:.1} px along the upwind \
         axis; the staff must run from the station towards the wind's origin"
    );
    assert!(
        max_across < 12.0,
        "{what} from {from_deg}: ink up to {max_across:.1} px off the staff axis"
    );
    // asymmetric part: the feathers are at the upwind half, on the clockwise side
    let (mut s, mut w) = (0.0, 0.0);
    for (along, across, a) in &ink {
        if *along > 0.5 * max_along {
            s += a * across;
            w += a;
        }
    }
    assert!(w > 0.0);
    assert!(
        s / w > 0.5,
        "{what} from {from_deg}: feathers are {:.2} px to the clockwise side of the staff \
         (expected > 0.5: mirrored or at the wrong end)",
        s / w
    );
    // and the downwind half carries no feathers (it is just the staff)
    let near_across = ink
        .iter()
        .filter(|p| p.0 > 8.0 && p.0 < 0.4 * max_along)
        .map(|p| p.1.abs())
        .fold(0.0, f64::max);
    assert!(
        near_across < 3.5,
        "{what} from {from_deg}: ink {near_across:.1} px off-axis near the station end"
    );
}

#[test]
fn test_barb_orientation_all_eight_compass_directions() {
    use renderer::barbs::{render_wind_barbs, render_wind_barbs_from_speed_direction};
    let n = 200usize;
    let cfg = BarbConfig {
        size: 108,
        spacing: n as u32,
        color: "#000000".to_string(),
        ..Default::default()
    };
    let speed = 13.0f32; // 25 kt: two full feathers and a half one
    for from_deg in [0.0f64, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0] {
        // u eastward, v northward: u = -S sin(from), v = -S cos(from)
        let u = -speed * (from_deg.to_radians().sin() as f32);
        let v = -speed * (from_deg.to_radians().cos() as f32);
        let uv = render_wind_barbs(&vec![u; n * n], &vec![v; n * n], n, n, &cfg);
        assert_barb_points_into_wind(&uv, n, from_deg, "u/v");

        let sd = render_wind_barbs_from_speed_direction(
            &vec![speed; n * n],
            &vec![from_deg as f32; n * n],
            n,
            n,
            &cfg,
        );
        assert_barb_points_into_wind(&sd, n, from_deg, "speed/direction");
    }
}

/// The case spelled out in the ticket: a westerly (u > 0, v = 0) has its staff
/// pointing west and the feathers at the western end.
#[test]
fn test_westerly_barb_staff_points_west() {
    use renderer::barbs::render_wind_barbs;
    let n = 200usize;
    let cfg = BarbConfig {
        size: 108,
        spacing: n as u32,
        color: "#000000".to_string(),
        ..Default::default()
    };
    let px = render_wind_barbs(&vec![13.0; n * n], &vec![0.0; n * n], n, n, &cfg);
    let (mut min_x, mut max_x) = (n, 0usize);
    let (mut feather_dy, mut feather_w) = (0.0f64, 0.0f64);
    for y in 0..n {
        for x in 0..n {
            let a = px[(y * n + x) * 4 + 3] as f64;
            if a > 0.0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                if x < n / 2 - 10 {
                    feather_dy += a * (y as f64 + 0.5 - n as f64 / 2.0);
                    feather_w += a;
                }
            }
        }
    }
    assert!(min_x < n / 2 - 15, "staff must reach west of the station");
    assert!(max_x < n / 2 + 5, "nothing is drawn east of the station");
    // looking downwind (east) the left-hand side is north: feathers above the staff
    assert!(
        feather_dy / feather_w < -0.5,
        "feathers must be on the north side of a westerly's staff"
    );
}
