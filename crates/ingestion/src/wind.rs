//! Grid-relative to earth-relative rotation of vector components at ingest (WX-002).
//!
//! HRRR (and every other NCEP product on a Lambert conformal or polar stereographic grid)
//! encodes U along the grid's +i direction and V along +j: bit 5 (0x08) of the
//! resolution-and-component flags of Section 3 is set, wgrib2 prints `winds(grid)`. Every
//! consumer of the stored grids (wind barbs, the scalar U/V layers, GetFeatureInfo, EDR)
//! reads U as eastward and V as northward, so the pair is rotated HERE, once, before it is
//! masked and written:
//!
//! ```text
//! u_earth =  u_grid cos(g) + v_grid sin(g)
//! v_earth = -u_grid sin(g) + v_grid cos(g)        g = meridian convergence at the cell
//! ```
//!
//! which is what `wgrib2 -new_grid_winds earth` does. The rotation needs BOTH components of
//! the same level, lead time and product, so messages are paired in the planning pass
//! ([`WindPairing`]) and the first of a pair is held until its partner arrives
//! ([`WindStage`]). A component whose partner is not in the file cannot be rotated and is
//! NOT stored (an unrotated field would be indistinguishable from a rotated one).
//!
//! The projection is built from the message's own grid definition, not from a model preset,
//! so sub-grids and models added later are handled without a code change.

use std::collections::{HashMap, HashSet};

use grib2_parser::sections::GridDefinition;
use grib2_parser::{Grib2Message, GridProjection};
use projection::wind::grib2_uv_is_grid_relative;
use projection::{GridWindRotation, LambertConformal, PolarStereographic};

/// Value of the `wind_components` key in a stored vector component's zarr metadata.
pub const EARTH_RELATIVE: &str = "earth_relative";

/// Which half of a vector pair a field is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorComponent {
    U,
    V,
}

/// The vector pair a GRIB2 parameter belongs to (an opaque id shared by both halves) and
/// which half it is; `None` for a scalar.
///
/// The list is wgrib2's (`wgrib2 -config`: UGRD/VGRD VUCSH/VVCSH UFLX/VFLX UGUST/VGUST
/// USTM/VSTM MAXUW/MAXVW UOGRD/VOGRD UICE/VICE U-GWD/V-GWD), by code.
pub fn vector_component(
    discipline: u8,
    category: u8,
    number: u8,
) -> Option<(u32, VectorComponent)> {
    // (discipline, category, U number, V number)
    const PAIRS: [(u8, u8, u8, u8); 11] = [
        (0, 2, 2, 3),     // UGRD / VGRD
        (0, 2, 15, 16),   // VUCSH / VVCSH
        (0, 2, 17, 18),   // UFLX / VFLX
        (0, 2, 23, 24),   // UGUST / VGUST
        (0, 2, 27, 28),   // USTM / VSTM
        (0, 2, 194, 195), // USTM / VSTM (NCEP local)
        (0, 2, 222, 223), // MAXUW / MAXVW (NCEP local)
        (0, 3, 16, 17),   // U-GWD / V-GWD
        (0, 3, 194, 195), // U-GWD / V-GWD (NCEP local)
        (10, 1, 2, 3),    // UOGRD / VOGRD
        (10, 2, 4, 5),    // UICE / VICE
    ];
    PAIRS.iter().find_map(|&(d, c, u, v)| {
        if d != discipline || c != category {
            return None;
        }
        let id = (d as u32) << 16 | (c as u32) << 8 | u as u32;
        if number == u {
            Some((id, VectorComponent::U))
        } else if number == v {
            Some((id, VectorComponent::V))
        } else {
            None
        }
    })
}

/// How the vector components of a grid become earth-relative.
#[derive(Debug, Clone)]
pub enum Rotation {
    /// They already are: the flag says so, or the grid's axes are east and north everywhere
    /// (latitude/longitude, Gaussian, Mercator).
    NotNeeded,
    Lambert(LambertConformal),
    Polar(PolarStereographic),
}

fn lon_180(lon_deg: f64) -> f64 {
    if lon_deg > 180.0 {
        lon_deg - 360.0
    } else {
        lon_deg
    }
}

/// The rotation the vector components of a message on this grid need.
///
/// `Err` when the components are grid-relative and this code cannot rotate them (a grid
/// template without a rotation here, or a projected grid that does not scan +i, +j, whose
/// first grid point is not the south-west corner the projection is anchored at).
pub fn rotation_for_grid(grid: &GridDefinition) -> Result<Rotation, String> {
    if !grib2_uv_is_grid_relative(grid.resolution_and_component_flags) {
        return Ok(Rotation::NotNeeded);
    }
    let nx = grid.num_points_longitude as usize;
    let ny = grid.num_points_latitude as usize;
    let scans_plus_i_plus_j = grid.scanning_mode & 0x80 == 0 && grid.scanning_mode & 0x40 != 0;
    match (grid.grid_template, grid.projection) {
        (0 | 10 | 40, _) => Ok(Rotation::NotNeeded),
        (20 | 30, Some(_)) if !scans_plus_i_plus_j => Err(format!(
            "grid-relative winds on a projected grid with scanning mode {:#04x} (not +i, +j)",
            grid.scanning_mode
        )),
        (
            30,
            Some(GridProjection::LambertConformal {
                lat1_deg,
                lon1_deg,
                lov_deg,
                dx_m,
                dy_m,
                latin1_deg,
                latin2_deg,
                ..
            }),
        ) => Ok(Rotation::Lambert(LambertConformal::from_grib2(
            lat1_deg,
            lon_180(lon1_deg),
            lon_180(lov_deg),
            latin1_deg,
            latin2_deg,
            dx_m,
            dy_m,
            nx,
            ny,
        ))),
        (
            20,
            Some(GridProjection::PolarStereographic {
                lat1_deg,
                lon1_deg,
                lad_deg,
                lov_deg,
                dx_m,
                dy_m,
                projection_centre_flag,
            }),
        ) => Ok(Rotation::Polar(PolarStereographic::from_grib2(
            lat1_deg,
            lon1_deg,
            lad_deg,
            lov_deg,
            dx_m,
            dy_m,
            nx,
            ny,
            projection_centre_flag & 0x80 == 0,
        ))),
        (template, _) => Err(format!(
            "grid-relative winds on grid template 3.{template}, which has no rotation here"
        )),
    }
}

/// Rotate a U and a V field of this grid to earth-relative, in place. Both are in the order
/// `Grib2Message::unpack_data` returns (row 0 = j 0, west to east). `Ok(true)` when the
/// fields were rotated, `Ok(false)` when they needed no rotation; on `Err` they are untouched.
pub fn rotate_pair_to_earth(
    grid: &GridDefinition,
    u: &mut [f32],
    v: &mut [f32],
) -> Result<bool, String> {
    match rotation_for_grid(grid)? {
        Rotation::NotNeeded => Ok(false),
        Rotation::Lambert(p) => p.rotate_uv_fields_to_earth(u, v).map(|_| true),
        Rotation::Polar(p) => p.rotate_uv_fields_to_earth(u, v).map(|_| true),
    }
}

/// Which messages of a file are rotated together.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindPairs {
    /// Ordinal of a grid-relative vector component -> ordinal of its other half (both
    /// directions). A partner that is not itself ingested (not configured) is still listed:
    /// it is decoded for the rotation only.
    pub partner: HashMap<usize, usize>,
    /// Chosen grid-relative components whose other half is not in the file.
    pub unpaired: HashSet<usize>,
}

/// Collects the grid-relative vector components of a file while it is read (planning pass).
#[derive(Debug, Default)]
pub struct WindPairing {
    /// pair key -> (ordinals of the U messages, ordinals of the V messages), in file order
    seen: HashMap<String, (Vec<usize>, Vec<usize>)>,
}

impl WindPairing {
    /// Note message number `ordinal` of the file.
    pub fn observe(&mut self, ordinal: usize, message: &Grib2Message) {
        let pd = &message.product_definition;
        let Some((pair, component)) = vector_component(
            message.indicator.discipline,
            pd.parameter_category,
            pd.parameter_number,
        ) else {
            return;
        };
        let grid = &message.grid_definition;
        if matches!(rotation_for_grid(grid), Ok(Rotation::NotNeeded)) {
            return;
        }
        // Two fields are the halves of one vector when everything but U-versus-V agrees
        let key = format!(
            "{pair}|{}|{}|{}|{:?}|{}|{:?}|{:?}|{}x{}",
            pd.level_type,
            pd.level_value,
            pd.level_scale_factor,
            pd.second_level,
            pd.lead_minutes,
            pd.product,
            pd.time_range,
            grid.num_points_longitude,
            grid.num_points_latitude,
        );
        let entry = self.seen.entry(key).or_default();
        match component {
            VectorComponent::U => entry.0.push(ordinal),
            VectorComponent::V => entry.1.push(ordinal),
        }
    }

    /// Pair the observed components. Only pairs with at least one `chosen` (ingested) half
    /// are kept; a chosen component without a partner is reported in `unpaired`.
    pub fn finish(self, chosen: impl Fn(usize) -> bool) -> WindPairs {
        let mut pairs = WindPairs::default();
        for (us, vs) in self.seen.into_values() {
            let n = us.len().min(vs.len());
            for (&u, &v) in us.iter().zip(vs.iter()) {
                if chosen(u) || chosen(v) {
                    pairs.partner.insert(u, v);
                    pairs.partner.insert(v, u);
                }
            }
            for &left_over in us[n..].iter().chain(vs[n..].iter()) {
                if chosen(left_over) {
                    pairs.unpaired.insert(left_over);
                }
            }
        }
        pairs
    }
}

/// What [`WindStage::accept`] did with a message.
pub enum Staged {
    /// Not a grid-relative vector component: the message is handed back untouched.
    NotWind(Box<Grib2Message>),
    /// First half of a pair: kept until its partner arrives.
    Held,
    /// Both halves, rotated to earth-relative, in file order: (ordinal, message, values).
    Ready(Vec<(usize, Grib2Message, Vec<f32>)>),
    /// Cannot be rotated, must not be stored; the reason.
    Skipped(String),
}

/// The ingesting pass's side of the rotation: holds the first half of each pair until the
/// second arrives, then rotates both.
pub struct WindStage {
    pairs: WindPairs,
    held: HashMap<usize, (Grib2Message, Vec<f32>)>,
    failed: HashSet<usize>,
}

impl WindStage {
    pub fn new(pairs: WindPairs) -> Self {
        Self {
            pairs,
            held: HashMap::new(),
            failed: HashSet::new(),
        }
    }

    /// Hand in message number `ordinal` of the file (every message, in file order).
    pub fn accept(&mut self, ordinal: usize, message: Grib2Message) -> Staged {
        if self.pairs.unpaired.contains(&ordinal) {
            return Staged::Skipped(
                "grid-relative vector component without its partner in the file".to_string(),
            );
        }
        let Some(&partner) = self.pairs.partner.get(&ordinal) else {
            return Staged::NotWind(Box::new(message));
        };
        if self.failed.contains(&partner) {
            return Staged::Skipped("its partner component could not be decoded".to_string());
        }
        let data = match message.unpack_data() {
            Ok(data) => data,
            Err(e) => {
                self.failed.insert(ordinal);
                let partner_lost = self.held.remove(&partner).is_some();
                return Staged::Skipped(format!(
                    "could not be decoded ({e}){}",
                    if partner_lost {
                        "; its partner, already decoded, is dropped with it"
                    } else {
                        ""
                    }
                ));
            }
        };
        let Some((other_message, other_data)) = self.held.remove(&partner) else {
            self.held.insert(ordinal, (message, data));
            return Staged::Held;
        };
        // `other` came first in the file; which of the two is U?
        let this_is_u = matches!(
            vector_component(
                message.indicator.discipline,
                message.product_definition.parameter_category,
                message.product_definition.parameter_number,
            ),
            Some((_, VectorComponent::U))
        );
        let (mut u, mut v) = if this_is_u {
            (data, other_data)
        } else {
            (other_data, data)
        };
        if let Err(e) = rotate_pair_to_earth(&message.grid_definition, &mut u, &mut v) {
            return Staged::Skipped(format!("pair could not be rotated: {e}"));
        }
        let (this_data, other_data) = if this_is_u { (u, v) } else { (v, u) };
        Staged::Ready(vec![
            (partner, other_message, other_data),
            (ordinal, message, this_data),
        ])
    }

    /// Ordinals still held when the file ended (their partner never came: it was unreadable).
    pub fn left_over(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.held.keys().copied().collect();
        v.sort_unstable();
        v
    }
}

/// Record in a stored vector component's zarr metadata that it is earth-relative (U eastward,
/// V northward) and whether this ingest rotated it. Objects written before WX-002 have no
/// such key: for HRRR those are grid-relative.
pub fn annotate_earth_relative(zarr_metadata: &mut serde_json::Value, rotated: bool) {
    if let serde_json::Value::Object(map) = zarr_metadata {
        map.insert(
            "wind_components".to_string(),
            serde_json::Value::from(EARTH_RELATIVE),
        );
        map.insert(
            "wind_rotated_at_ingest".to_string(),
            serde_json::Value::from(rotated),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_pairs_are_recognised_by_code() {
        let (ugrd, cu) = vector_component(0, 2, 2).unwrap();
        let (vgrd, cv) = vector_component(0, 2, 3).unwrap();
        assert_eq!(ugrd, vgrd);
        assert_eq!((cu, cv), (VectorComponent::U, VectorComponent::V));
        let (ustm, _) = vector_component(0, 2, 27).unwrap();
        assert_ne!(ugrd, ustm, "USTM is not UGRD's partner");
        assert_eq!(vector_component(0, 2, 28).unwrap().0, ustm);
        // scalars: wind speed, gust, direction, temperature
        for code in [(0, 2, 1), (0, 2, 22), (0, 2, 0), (0, 0, 0), (0, 1, 8)] {
            assert_eq!(vector_component(code.0, code.1, code.2), None, "{code:?}");
        }
        // an ocean current is not a wind of the same numbers
        assert_ne!(vector_component(10, 1, 2).unwrap().0, ugrd);
    }

    fn grid(template: u16, flags: u8, scan: u8) -> GridDefinition {
        GridDefinition {
            grid_shape: 6,
            num_points_latitude: 3,
            num_points_longitude: 4,
            first_latitude_millidegrees: 0,
            first_longitude_millidegrees: 0,
            last_latitude_millidegrees: 0,
            last_longitude_millidegrees: 0,
            latitude_increment_millidegrees: 0,
            longitude_increment_millidegrees: 0,
            scanning_mode: scan,
            grid_template: template,
            resolution_and_component_flags: flags,
            projection: match template {
                30 => Some(GridProjection::LambertConformal {
                    lat1_deg: 21.138123,
                    lon1_deg: 237.280472,
                    lad_deg: 38.5,
                    lov_deg: 262.5,
                    dx_m: 3000.0,
                    dy_m: 3000.0,
                    projection_centre_flag: 0,
                    latin1_deg: 38.5,
                    latin2_deg: 38.5,
                }),
                _ => None,
            },
        }
    }

    #[test]
    fn only_grid_relative_projected_grids_are_rotated() {
        // earth-relative already (GFS: flags 0x30)
        assert!(matches!(
            rotation_for_grid(&grid(0, 0x30, 0)),
            Ok(Rotation::NotNeeded)
        ));
        // Lambert with the flag clear
        assert!(matches!(
            rotation_for_grid(&grid(30, 0x00, 0x40)),
            Ok(Rotation::NotNeeded)
        ));
        // Mercator: x is east and y is north whatever the flag says
        assert!(matches!(
            rotation_for_grid(&grid(10, 0x08, 0x40)),
            Ok(Rotation::NotNeeded)
        ));
        // HRRR
        assert!(matches!(
            rotation_for_grid(&grid(30, 0x08, 0x40)),
            Ok(Rotation::Lambert(_))
        ));
        // not rotatable: never stored as if it were
        assert!(
            rotation_for_grid(&grid(30, 0x08, 0x00)).is_err(),
            "north-first rows"
        );
        assert!(
            rotation_for_grid(&grid(1, 0x08, 0x40)).is_err(),
            "rotated lat/lon"
        );
    }

    #[test]
    fn rotation_leaves_fields_alone_when_it_cannot_be_done() {
        let g = grid(30, 0x08, 0x40);
        let (mut u, mut v) = (vec![1.0f32; 5], vec![2.0f32; 5]); // wrong size for 4 x 3
        assert!(rotate_pair_to_earth(&g, &mut u, &mut v).is_err());
        assert_eq!((u, v), (vec![1.0f32; 5], vec![2.0f32; 5]));
        // right size: rotated, speed preserved, west of LoV the grid x axis points south of east
        let (mut u, mut v) = (vec![10.0f32; 12], vec![0.0f32; 12]);
        assert_eq!(rotate_pair_to_earth(&g, &mut u, &mut v), Ok(true));
        for k in 0..12 {
            assert!((u[k].hypot(v[k]) - 10.0).abs() < 1e-4);
            assert!(
                v[k] > 1.0,
                "SW corner of HRRR: grid-east has a northward part, v={}",
                v[k]
            );
        }
    }

    #[test]
    fn metadata_says_earth_relative() {
        let mut m = serde_json::json!({"shape": [1, 2]});
        annotate_earth_relative(&mut m, true);
        assert_eq!(m["wind_components"], "earth_relative");
        assert_eq!(m["wind_rotated_at_ingest"], true);
        let mut not_object = serde_json::json!(3);
        annotate_earth_relative(&mut not_object, true);
        assert_eq!(not_object, serde_json::json!(3));
    }
}
