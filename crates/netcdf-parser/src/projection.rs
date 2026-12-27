//! GOES ABI geostationary projection.
//!
//! This module provides coordinate conversion between geostationary satellite
//! scan angles (radians) and geographic coordinates (lat/lon degrees).
//!
//! # GOES-R ABI Coordinate System
//!
//! GOES-R ABI files use the geostationary projection with coordinates in radians.
//! The scan angles (x, y) represent angular displacement from the satellite nadir:
//! - x: East-West scan angle (positive = east of nadir)
//! - y: North-South elevation angle (positive = north of equator)
//!
//! # Reference
//!
//! GOES-R Product Definition and Users' Guide (PUG) Volume 4, Section 4.2.8

/// GOES ABI projection parameters.
///
/// These parameters define the geostationary projection from the satellite's
/// viewpoint. The formulas are based on the GOES-R PUG specification.
#[derive(Debug, Clone)]
pub struct GoesProjection {
    /// Satellite height above Earth center (meters)
    pub perspective_point_height: f64,
    /// Semi-major axis of Earth ellipsoid (meters)
    pub semi_major_axis: f64,
    /// Semi-minor axis of Earth ellipsoid (meters)
    pub semi_minor_axis: f64,
    /// Longitude of satellite nadir point (degrees)
    pub longitude_origin: f64,
    /// Latitude of projection origin (always 0 for geostationary)
    pub latitude_origin: f64,
    /// Sweep angle axis ("x" for GOES-R)
    pub sweep_angle_axis: String,
}

impl Default for GoesProjection {
    fn default() -> Self {
        // Default values for GOES-19 (GOES-East)
        Self {
            perspective_point_height: 35786023.0,
            semi_major_axis: 6378137.0,
            semi_minor_axis: 6356752.31414,
            longitude_origin: -75.0, // GOES-19/East
            latitude_origin: 0.0,
            sweep_angle_axis: "x".to_string(),
        }
    }
}

impl GoesProjection {
    /// Create projection for GOES-19 (GOES-East at 75.0°W).
    pub fn goes19() -> Self {
        Self {
            longitude_origin: -75.0,
            ..Default::default()
        }
    }

    /// Create projection for GOES-18 (GOES-West at 137.0°W).
    pub fn goes18() -> Self {
        Self {
            longitude_origin: -137.0,
            ..Default::default()
        }
    }

    /// Convert geostationary coordinates (radians) to geographic (lat/lon degrees).
    ///
    /// Based on GOES-R Product Definition and Users' Guide (PUG) formulas.
    /// The x,y coordinates are scan angles in radians from the satellite nadir.
    ///
    /// Returns `None` if the scan angle points to space (off Earth).
    ///
    /// # Arguments
    ///
    /// * `x_rad` - East-West scan angle in radians
    /// * `y_rad` - North-South elevation angle in radians
    ///
    /// # Returns
    ///
    /// `Some((longitude, latitude))` in degrees, or `None` if off-Earth.
    pub fn to_geographic(&self, x_rad: f64, y_rad: f64) -> Option<(f64, f64)> {
        let h = self.perspective_point_height;
        let req = self.semi_major_axis;
        let rpol = self.semi_minor_axis;
        let lambda_0 = self.longitude_origin.to_radians();
        let h_total = h + req;

        let sin_x = x_rad.sin();
        let cos_x = x_rad.cos();
        let sin_y = y_rad.sin();
        let cos_y = y_rad.cos();

        // Quadratic coefficients for finding distance to Earth surface
        let a =
            sin_x.powi(2) + cos_x.powi(2) * (cos_y.powi(2) + (req / rpol).powi(2) * sin_y.powi(2));
        let b = -2.0 * h_total * cos_x * cos_y;
        let c = h_total.powi(2) - req.powi(2);

        let discriminant = b * b - 4.0 * a * c;
        if discriminant < 0.0 {
            return None; // Scan angle points to space
        }

        let rs = (-b - discriminant.sqrt()) / (2.0 * a);

        // 3D coordinates (satellite-centered, Earth-fixed)
        let sx = rs * cos_x * cos_y;
        let sy = -rs * sin_x;
        let sz = rs * cos_x * sin_y;

        // Convert to geodetic coordinates
        let lat = ((req / rpol).powi(2) * sz / (h_total - sx).hypot(sy)).atan();
        let lon = lambda_0 - sy.atan2(h_total - sx);

        Some((lon.to_degrees(), lat.to_degrees()))
    }

    /// Convert geographic coordinates (lat/lon degrees) to geostationary (radians).
    ///
    /// Returns `None` if the point is not visible from the satellite (behind Earth).
    ///
    /// # Arguments
    ///
    /// * `lon` - Longitude in degrees (negative for west)
    /// * `lat` - Latitude in degrees
    ///
    /// # Returns
    ///
    /// `Some((x_rad, y_rad))` scan angles in radians, or `None` if not visible.
    pub fn from_geographic(&self, lon: f64, lat: f64) -> Option<(f64, f64)> {
        let h = self.perspective_point_height;
        let req = self.semi_major_axis;
        let rpol = self.semi_minor_axis;
        let lambda_0 = self.longitude_origin.to_radians();
        let h_total = h + req;

        let lat_rad = lat.to_radians();
        let lon_rad = lon.to_radians();

        // Geocentric latitude (accounting for Earth's oblateness)
        let phi_c = ((rpol / req).powi(2) * lat_rad.tan()).atan();

        // Radius from Earth center to surface point
        let e2 = 1.0 - (rpol / req).powi(2); // eccentricity squared
        let rc = rpol / (1.0 - e2 * phi_c.cos().powi(2)).sqrt();

        // 3D coordinates (Earth-centered, satellite frame)
        let sx = h_total - rc * phi_c.cos() * (lon_rad - lambda_0).cos();
        let sy = -rc * phi_c.cos() * (lon_rad - lambda_0).sin();
        let sz = rc * phi_c.sin();

        // Check visibility (point must be on satellite-facing side of Earth)
        if sx <= 0.0 {
            return None; // Behind Earth from satellite's perspective
        }

        // Scan angles for the GOES-R fixed grid (sweep_angle_axis = "x"),
        // PUG vol. 4 section 4.2.8.2; exact inverse of `to_geographic`.
        // (atan2(sz, hypot(sx, sy)) / atan2(-sy, sx) would be the sweep = y convention.)
        let y_rad = (sz / sx).atan();
        let x_rad = (-sy / (sx * sx + sy * sy + sz * sz).sqrt()).asin();

        Some((x_rad, y_rad))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_goes_projection_roundtrip() {
        let proj = GoesProjection::goes19();

        // Forward and inverse are exact inverses of each other (both sweep = x), so the
        // round trip must hold to float precision everywhere, not just near the nadir.
        for (lon, lat) in [
            (-95.0, 35.0),
            (-122.3, 47.6),
            (-110.0, 50.0),
            (-80.2, 25.8),
            (-60.0, -30.0),
        ] {
            let (x, y) = proj.from_geographic(lon, lat).expect("visible");
            let (lon2, lat2) = proj.to_geographic(x, y).expect("on disk");
            assert!(
                (lon - lon2).abs() < 1e-9 && (lat - lat2).abs() < 1e-9,
                "round trip moved ({lon}, {lat}) to ({lon2}, {lat2})"
            );
        }
    }

    /// GOES-R PUG vol. 4 section 4.2.8.2 (sweep_angle_axis = "x"), reference values from
    /// pyproj `+proj=geos +sweep=x +h=35786023 +a=6378137 +b=6356752.31414 +lon_0=-75`
    /// divided by h. The sweep = y formula is off by up to ~600 urad at these points.
    #[test]
    fn test_from_geographic_matches_pyproj_sweep_x() {
        let proj = GoesProjection {
            longitude_origin: -75.0,
            ..Default::default()
        };
        for (lon, lat, x_ref, y_ref) in [
            (-122.3, 47.6, -0.07995096478657643, 0.11887467463513617),
            (-95.0, 35.0, -0.04776177905461212, 0.09735430125314425),
            (-120.0, 50.0, -0.07329458444852015, 0.12323518926584691),
            (-45.0, -40.0, 0.06404436875043644, -0.10711060050743582),
            (-75.0, 45.0, 0.0, 0.11863699622590472),
            (-55.0, 0.0, 0.06023698557638898, 0.0),
        ] {
            let (x, y) = proj.from_geographic(lon, lat).expect("visible");
            assert!(
                (x - x_ref).abs() < 1e-9 && (y - y_ref).abs() < 1e-9,
                "({lon}, {lat}): got ({x}, {y}), pyproj sweep=x ({x_ref}, {y_ref})"
            );
        }
    }

    #[test]
    fn test_goes_projection_off_earth() {
        let proj = GoesProjection::goes19();

        // A point that should be off Earth (large scan angle)
        let result = proj.to_geographic(0.5, 0.5); // ~28 degrees
                                                   // This might or might not be visible depending on exact geometry
                                                   // The important thing is it doesn't panic
        println!("Off-earth test result: {:?}", result);
    }

    #[test]
    fn test_goes19_vs_goes18_longitude() {
        let goes19 = GoesProjection::goes19();
        let goes18 = GoesProjection::goes18();

        assert!(
            (goes19.longitude_origin - (-75.0)).abs() < 0.1,
            "GOES-19 should be at ~-75°W"
        );
        assert!(
            (goes18.longitude_origin - (-137.0)).abs() < 0.1,
            "GOES-18 should be at ~-137°W"
        );
    }

    #[test]
    fn test_default_projection() {
        let proj = GoesProjection::default();
        // Default is GOES-19 (GOES-East)
        assert!((proj.longitude_origin - (-75.0)).abs() < 0.1);
        assert!((proj.latitude_origin - 0.0).abs() < 0.001);
        assert_eq!(proj.sweep_angle_axis, "x");
    }

    #[test]
    fn test_projection_distant_point() {
        let proj = GoesProjection::goes19();

        // Test a point far from the satellite's view
        // The function should handle this without panicking
        // (whether it returns Some or None depends on the exact geometry)
        let _ = proj.from_geographic(110.0, 35.0);
        let _ = proj.from_geographic(150.0, 0.0);
        let _ = proj.from_geographic(-170.0, -30.0);
    }

    #[test]
    fn test_projection_at_nadir() {
        let proj = GoesProjection::goes19();

        // Nadir point (directly below satellite)
        let (lon, lat) = (-75.0, 0.0); // Satellite longitude, equator

        if let Some((x, y)) = proj.from_geographic(lon, lat) {
            // At nadir, scan angles should be close to zero
            assert!(x.abs() < 0.01, "X at nadir should be ~0, got {}", x);
            assert!(y.abs() < 0.01, "Y at nadir should be ~0, got {}", y);
        } else {
            panic!("Nadir should be visible");
        }
    }

    #[test]
    fn test_projection_equator_points() {
        let proj = GoesProjection::goes19();

        // Test various points along the equator
        for lon_offset in [-30.0, -15.0, 0.0, 15.0, 30.0] {
            let test_lon = proj.longitude_origin + lon_offset;
            let test_lat = 0.0;

            if let Some((x, y)) = proj.from_geographic(test_lon, test_lat) {
                if let Some((lon2, lat2)) = proj.to_geographic(x, y) {
                    assert!(
                        (lat2 - test_lat).abs() < 0.1,
                        "Equator latitude should stay 0"
                    );
                    assert!(
                        (lon2 - test_lon).abs() < 0.5,
                        "Longitude roundtrip failed at {}",
                        test_lon
                    );
                }
            }
        }
    }

    #[test]
    fn test_projection_clone_debug() {
        let proj = GoesProjection::goes19();
        let proj2 = proj.clone();
        assert!((proj.longitude_origin - proj2.longitude_origin).abs() < 0.001);

        // Test Debug trait
        let debug_str = format!("{:?}", proj);
        assert!(debug_str.contains("GoesProjection"));
    }
}
