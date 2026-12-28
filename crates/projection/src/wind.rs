//! Rotation of grid-relative wind vectors to earth-relative (true east / true north).
//!
//! Models on a projected grid (HRRR, NAM, RAP, NBM on Lambert conformal or polar
//! stereographic grids) usually store the wind components relative to the *grid*:
//! U blows along +i (increasing x) and V along +j (increasing y). GRIB2 flags this in the
//! "resolution and component flags" octet of the grid definition section (Flag Table 3.3):
//! bit 5 (mask [`GRIB2_UV_GRID_RELATIVE`] = `0x08`) set means "u and v resolved relative to
//! the defined grid"; clear means "resolved relative to easterly and northerly directions".
//! `wgrib2 -vector_dir` prints `winds(grid)` / `winds(N/S)` from the same bit.
//!
//! Grid north and true north differ by the *meridian convergence* γ, which for the conic
//! family depends on longitude only:
//!
//! ```text
//! γ = n · (lon − lon_0)            (lon difference wrapped to ±180°)
//! ```
//!
//! with `n` the cone constant: `sin(latin)` for a tangent Lambert cone (negative for a
//! southern-hemisphere cone), `+1` for north polar stereographic and `−1` for south polar
//! stereographic. γ is positive when true north points to the *left* (towards −i) of grid
//! north, i.e. east of the central meridian in the northern hemisphere. Then
//!
//! ```text
//! u_earth =  u_grid · cos γ + v_grid · sin γ
//! v_earth = −u_grid · sin γ + v_grid · cos γ
//! ```
//!
//! which is what `wgrib2 -new_grid_winds earth` applies. The rotation preserves speed;
//! only the direction changes (by up to 22.8° at the corners of the HRRR domain).
//!
//! The formulas assume the usual +i / +j scanning (data row 0 is the southern-most row of a
//! northern-hemisphere grid, "WE:SN"). The projection structs in this crate use that
//! convention for their `(i, j)` indices.

/// Mask of the "u and v components resolved relative to the defined grid" bit in the GRIB2
/// resolution-and-component-flags octet (Flag Table 3.3, bit 5 counting from the MSB = `0x08`).
///
/// The octet is section-3 octet 55 for templates 3.0 (lat/lon, where the bit is normally
/// clear), 3.20 (polar stereographic) and 3.30 (Lambert conformal), and octet 47 for
/// template 3.10 (Mercator, where grid north is true north and no rotation is needed).
pub const GRIB2_UV_GRID_RELATIVE: u8 = 0x08;

/// True when the GRIB2 resolution-and-component-flags octet says the vector components are
/// relative to the grid (+i / +j) rather than to true east / north.
#[inline]
pub fn grib2_uv_is_grid_relative(resolution_and_component_flags: u8) -> bool {
    resolution_and_component_flags & GRIB2_UV_GRID_RELATIVE != 0
}

/// Wrap a longitude difference in degrees to [-180, 180].
#[inline]
pub(crate) fn wrap_dlon_deg(dlon: f64) -> f64 {
    let d = dlon % 360.0;
    if d > 180.0 {
        d - 360.0
    } else if d < -180.0 {
        d + 360.0
    } else {
        d
    }
}

/// Rotate a grid-relative vector to earth-relative, given the meridian convergence in degrees
/// (see the module docs for the sign convention). Returns `(u_east, v_north)`.
#[inline]
pub fn rotate_grid_to_earth(u_grid: f64, v_grid: f64, convergence_deg: f64) -> (f64, f64) {
    let (s, c) = convergence_deg.to_radians().sin_cos();
    (u_grid * c + v_grid * s, -u_grid * s + v_grid * c)
}

/// Inverse of [`rotate_grid_to_earth`]: earth-relative `(u_east, v_north)` to grid-relative.
#[inline]
pub fn rotate_earth_to_grid(u_earth: f64, v_earth: f64, convergence_deg: f64) -> (f64, f64) {
    let (s, c) = convergence_deg.to_radians().sin_cos();
    (u_earth * c - v_earth * s, u_earth * s + v_earth * c)
}

/// A projected grid on which grid north differs from true north.
pub trait GridWindRotation {
    /// Meridian convergence γ in degrees at longitude `lon_deg` (either the −180..180 or the
    /// 0..360 convention). Sign convention in the module docs.
    fn convergence_deg(&self, lon_deg: f64) -> f64;

    /// Longitude in degrees of grid cell `(i, j)` (i = column, j = row, +j towards grid north).
    fn cell_lon_deg(&self, i: f64, j: f64) -> f64;

    /// Grid dimensions `(nx, ny)`.
    fn grid_dimensions(&self) -> (usize, usize);

    /// Rotate one grid-relative `(u, v)` at longitude `lon_deg` to `(u_east, v_north)`.
    #[inline]
    fn grid_wind_to_earth(&self, u_grid: f64, v_grid: f64, lon_deg: f64) -> (f64, f64) {
        rotate_grid_to_earth(u_grid, v_grid, self.convergence_deg(lon_deg))
    }

    /// Rotate one earth-relative `(u_east, v_north)` at longitude `lon_deg` to grid-relative.
    #[inline]
    fn earth_wind_to_grid(&self, u_earth: f64, v_earth: f64, lon_deg: f64) -> (f64, f64) {
        rotate_earth_to_grid(u_earth, v_earth, self.convergence_deg(lon_deg))
    }

    /// Rotate whole grid-relative U and V fields to earth-relative, in place.
    ///
    /// `u` and `v` are row-major with `index = j * nx + i` and **row 0 = j 0** (the native
    /// +j scan order of the grid, i.e. the southern-most row first for the northern-hemisphere
    /// grids in this crate). Rotate *before* any north-up row flip. A cell where either
    /// component is NaN ends up NaN in both.
    ///
    /// Returns an error (and leaves the data untouched) if the slice lengths do not match the
    /// grid dimensions.
    fn rotate_uv_fields_to_earth(&self, u: &mut [f32], v: &mut [f32]) -> Result<(), String> {
        let (nx, ny) = self.grid_dimensions();
        if u.len() != nx * ny || v.len() != nx * ny {
            return Err(format!(
                "U/V field sizes ({}, {}) do not match the {}x{} grid",
                u.len(),
                v.len(),
                nx,
                ny
            ));
        }
        for j in 0..ny {
            for i in 0..nx {
                let k = j * nx + i;
                let lon = self.cell_lon_deg(i as f64, j as f64);
                let (ue, ve) = self.grid_wind_to_earth(u[k] as f64, v[k] as f64, lon);
                u[k] = ue as f32;
                v[k] = ve as f32;
            }
        }
        Ok(())
    }
}

impl GridWindRotation for crate::LambertConformal {
    fn convergence_deg(&self, lon_deg: f64) -> f64 {
        crate::LambertConformal::convergence_deg(self, lon_deg)
    }

    fn cell_lon_deg(&self, i: f64, j: f64) -> f64 {
        self.grid_to_geo(i, j).1
    }

    fn grid_dimensions(&self) -> (usize, usize) {
        (self.nx, self.ny)
    }
}

impl GridWindRotation for crate::PolarStereographic {
    fn convergence_deg(&self, lon_deg: f64) -> f64 {
        crate::PolarStereographic::convergence_deg(self, lon_deg)
    }

    fn cell_lon_deg(&self, i: f64, j: f64) -> f64 {
        self.grid_to_geo(i, j).1
    }

    fn grid_dimensions(&self) -> (usize, usize) {
        (self.nx, self.ny)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LambertConformal, PolarStereographic};

    #[test]
    fn grib2_flag_bit() {
        // HRRR: `wgrib2 -grid` prints "res 8" and "winds(grid)"
        assert!(grib2_uv_is_grid_relative(8));
        assert!(grib2_uv_is_grid_relative(0x38));
        // GFS 0.25 deg: "res 48", winds(N/S)
        assert!(!grib2_uv_is_grid_relative(48));
        assert!(!grib2_uv_is_grid_relative(0));
    }

    #[test]
    fn rotation_preserves_speed_and_inverts() {
        for &(u, v, g) in &[
            (10.0, 0.0, 16.5),
            (-3.0, 7.0, -22.78),
            (0.0, -5.0, 90.0),
            (4.0, 4.0, 179.0),
        ] {
            let (ue, ve) = rotate_grid_to_earth(u, v, g);
            assert!((ue.hypot(ve) - f64::hypot(u, v)).abs() < 1e-12);
            let (u2, v2) = rotate_earth_to_grid(ue, ve, g);
            assert!((u - u2).abs() < 1e-12 && (v - v2).abs() < 1e-12);
        }
        // zero convergence is the identity
        assert_eq!(rotate_grid_to_earth(3.0, -4.0, 0.0), (3.0, -4.0));
    }

    /// Direction (degrees clockwise from grid north) in which true north points at a
    /// geographic point, measured from the projection itself by finite differences.
    /// With the module's sign convention that is exactly −γ.
    fn true_north_bearing_on_grid(
        geo_to_grid: &dyn Fn(f64, f64) -> (f64, f64),
        lat: f64,
        lon: f64,
    ) -> f64 {
        let eps = 1e-4;
        let (i0, j0) = geo_to_grid(lat - eps, lon);
        let (i1, j1) = geo_to_grid(lat + eps, lon);
        (i1 - i0).atan2(j1 - j0).to_degrees()
    }

    fn assert_convergence_matches_projection<P: GridWindRotation>(
        name: &str,
        p: &P,
        geo_to_grid: &dyn Fn(f64, f64) -> (f64, f64),
        grid_to_geo: &dyn Fn(f64, f64) -> (f64, f64),
    ) {
        let (nx, ny) = p.grid_dimensions();
        let mut worst = 0.0f64;
        for sj in 0..=8 {
            for si in 0..=8 {
                let i = si as f64 / 8.0 * (nx as f64 - 1.0);
                let j = sj as f64 / 8.0 * (ny as f64 - 1.0);
                let (lat, lon) = grid_to_geo(i, j);
                let bearing = true_north_bearing_on_grid(geo_to_grid, lat, lon);
                let gamma = p.convergence_deg(lon);
                let e = wrap_dlon_deg(gamma + bearing).abs();
                worst = worst.max(e);
                assert!(
                    e < 1e-5,
                    "{name}: cell ({i}, {j}) lat {lat} lon {lon}: convergence {gamma}, \
                     true north bears {bearing} from grid north"
                );
                // A wind blowing towards true north (u_e = 0, v_e = 1) must come out of the
                // rotation as exactly that when given in grid components.
                let (ug, vg) = (bearing.to_radians().sin(), bearing.to_radians().cos());
                let (ue, ve) = p.grid_wind_to_earth(ug, vg, lon);
                assert!(
                    ue.abs() < 1e-6 && (ve - 1.0).abs() < 1e-6,
                    "{name}: a northward wind rotates to ({ue}, {ve})"
                );
            }
        }
        println!("{name}: max |convergence - finite difference| = {worst:e} deg");
    }

    #[test]
    fn convergence_matches_the_projection_geometry() {
        let p = LambertConformal::hrrr();
        assert_convergence_matches_projection(
            "hrrr",
            &p,
            &|lat, lon| p.geo_to_grid(lat, lon),
            &|i, j| p.grid_to_geo(i, j),
        );
        let p = LambertConformal::nbm_conus();
        assert_convergence_matches_projection(
            "nbm-conus",
            &p,
            &|lat, lon| p.geo_to_grid(lat, lon),
            &|i, j| p.grid_to_geo(i, j),
        );
        let p = PolarStereographic::nbm_alaska();
        assert_convergence_matches_projection(
            "nbm-alaska",
            &p,
            &|lat, lon| p.geo_to_grid(lat, lon),
            &|i, j| p.grid_to_geo(i, j),
        );
        // A south polar grid (Antarctic-style, orientation 0 deg, true at 71 S).
        let p = PolarStereographic::from_grib2(
            -60.0, -135.0, -71.0, 0.0, 25000.0, 25000.0, 240, 240, false,
        );
        assert_convergence_matches_projection(
            "south-polar",
            &p,
            &|lat, lon| p.geo_to_grid(lat, lon),
            &|i, j| p.grid_to_geo(i, j),
        );
    }

    #[test]
    fn hemisphere_signs() {
        // North polar: gamma = lon - lon_v; south polar: gamma = -(lon - lon_v).
        let n = PolarStereographic::nbm_alaska(); // lon_v = 210 E = -150
        assert!((n.convergence_deg(-120.0) - 30.0).abs() < 1e-12);
        assert!((n.convergence_deg(240.0) - 30.0).abs() < 1e-12);
        assert!((n.convergence_deg(170.0) + 40.0).abs() < 1e-12); // across the antimeridian
        let s = PolarStereographic::from_grib2(
            -60.0, -135.0, -71.0, 0.0, 25000.0, 25000.0, 240, 240, false,
        );
        assert!((s.convergence_deg(30.0) + 30.0).abs() < 1e-12);
        assert!((s.convergence_deg(-45.0) - 45.0).abs() < 1e-12);
        // Lambert: cone constant sin(38.5 deg), 0 on the central meridian
        let h = LambertConformal::hrrr();
        assert!((h.cone_constant() - 38.5f64.to_radians().sin()).abs() < 1e-12);
        assert_eq!(h.convergence_deg(-97.5), 0.0);
        assert!((h.convergence_deg(262.5)).abs() < 1e-9);
    }

    #[test]
    fn rotates_whole_fields_in_place() {
        let p = LambertConformal::hrrr();
        let (nx, ny) = (p.nx, p.ny);
        // a uniform 10 m/s grid-westerly
        let mut u = vec![10.0f32; nx * ny];
        let mut v = vec![0.0f32; nx * ny];
        u[5] = f32::NAN;
        p.rotate_uv_fields_to_earth(&mut u, &mut v).unwrap();
        assert!(u[5].is_nan() && v[5].is_nan());
        // NW corner (row ny-1, column 0): gamma = -22.78 deg -> v_e = +10 sin(22.78)
        let k = (ny - 1) * nx;
        assert!((u[k] - 9.2199).abs() < 1e-3, "u = {}", u[k]);
        assert!((v[k] - 3.8721).abs() < 1e-3, "v = {}", v[k]);
        // NE corner: gamma = +22.77 deg -> v_e negative
        let k = ny * nx - 1;
        assert!((v[k] + 3.8708).abs() < 1e-3, "v = {}", v[k]);
        // speed is preserved everywhere
        for k in (0..nx * ny).step_by(9973) {
            if k != 5 {
                assert!((u[k].hypot(v[k]) - 10.0).abs() < 1e-4);
            }
        }
        // wrong sizes are rejected without touching the data
        let mut short = vec![1.0f32; 10];
        assert!(p.rotate_uv_fields_to_earth(&mut short, &mut v).is_err());
        assert_eq!(short, vec![1.0f32; 10]);
    }
}
