//! Audit (area edr-met): the spatial geometry behind EDR radius / area queries, through the
//! `edr-protocol` types the handlers use.
//!
//! ```text
//! cargo test -p edr-api -j 3 --test verif_met_geometry -- --test-threads=4
//! ```
//!
//! Tests named `bug_*` FAIL today; each documents a finding in
//! `.verification/findings/edr-met.md`. The others pass. Reference distances are from
//! `pyproj.Geod(ellps="WGS84")` (`.verification/scratch/edr-met/geometry_refs.py`).

use edr_protocol::queries::{AreaQuery, DistanceUnit, RadiusQuery};

fn area(wkt: &str) -> AreaQuery {
    AreaQuery {
        polygon: AreaQuery::parse_polygon(wkt).expect("polygon"),
        z: None,
        datetime: None,
        parameter_names: None,
        crs: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Correct today
// ---------------------------------------------------------------------------------------------

/// The radius mask uses great-circle (haversine) distance in metres, not planar degrees.
/// pyproj WGS84 geodesics: see geometry_refs.py for the reference values; a sphere is within
/// 0.6 % of the ellipsoid at these latitudes.
#[test]
fn radius_distance_is_great_circle_metres() {
    // (lon1, lat1, lon2, lat2, WGS84 geodesic metres from pyproj)
    let cases = [
        (-104.9903, 39.7392, -105.2705, 40.0150, 38_888.5),
        (0.0, 0.0, 1.0, 0.0, 111_319.5),
        (0.0, 60.0, 1.0, 60.0, 55_800.0),
        (179.9, 0.0, -179.9, 0.0, 22_263.9),
        (10.0, 89.0, -170.0, 89.0, 223_387.0),
    ];
    for (lon1, lat1, lon2, lat2, want) in cases {
        let got = RadiusQuery::haversine_distance(lon1, lat1, lon2, lat2);
        assert!(
            ((got - want) / want).abs() < 0.006,
            "({lon1},{lat1})-({lon2},{lat2}): {got:.0} m vs geodesic {want:.0} m"
        );
    }
}

/// A grid cell given in the 0..360 convention (GFS) is tested against a circle centred at a
/// negative longitude without any normalisation: haversine does not care.
#[test]
fn a_circle_at_a_west_longitude_contains_gfs_0_360_cells() {
    let rq = RadiusQuery::new(-97.5, 35.5, 50.0, DistanceUnit::Kilometers);
    assert!(rq.contains_point(262.5, 35.5)); // the same meridian, GFS spelling
    assert!(rq.contains_point(262.75, 35.5)); // 22.6 km east
    assert!(!rq.contains_point(263.25, 35.5)); // 67.9 km east
}

/// 1 degree of longitude at 60N is half of what it is at the equator: the mask is not a circle
/// in degrees.
#[test]
fn the_radius_is_in_metres_not_degrees() {
    let rq = RadiusQuery::new(10.0, 60.0, 100.0, DistanceUnit::Kilometers);
    assert!(rq.contains_point(11.7, 60.0)); // 94.9 km
    assert!(!rq.contains_point(10.0, 60.95)); // 105.8 km north, although fewer degrees away
    assert_eq!(DistanceUnit::NauticalMiles.to_meters(1.0), 1852.0);
    assert_eq!(DistanceUnit::Miles.to_meters(1.0), 1609.344);
}

/// Point in polygon: concave shapes and both sides of an edge.
#[test]
fn point_in_polygon_handles_a_concave_ring() {
    // an L: the notch (x > 1, y > 1) is outside
    let l = area("POLYGON((0 0,2 0,2 1,1 1,1 2,0 2,0 0))");
    assert!(l.contains_point(0.5, 1.5));
    assert!(l.contains_point(1.5, 0.5));
    assert!(!l.contains_point(1.5, 1.5));
    assert!(!l.contains_point(-0.1, 0.5));
}

/// A polygon written across the antimeridian by jumping from +170 to -170 is ambiguous and is
/// detected, so the handler can refuse it rather than fill the 340-degree-wide complement.
#[test]
fn a_polygon_jumping_across_the_antimeridian_is_detected() {
    let crossing = area("POLYGON((170 -10,-170 -10,-170 10,170 10,170 -10))");
    assert!(crossing.uses_crossing_notation().is_some());
    let extended = area("POLYGON((170 -10,190 -10,190 10,170 10,170 -10))");
    assert!(extended.uses_crossing_notation().is_none());
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// F-MET-13. The box a radius query reads its grid for is clamped at +-180 instead of wrapping
/// (`RadiusQuery::bounding_box`), so a circle near the antimeridian loses everything on the far
/// side: the cells are never read, although `contains_point` says they are inside.
#[test]
fn bug_a_circle_at_the_antimeridian_loses_its_far_side() {
    let rq = RadiusQuery::new(179.9, -17.0, 100.0, DistanceUnit::Kilometers); // off Fiji
    let bbox = rq.bounding_box();
    let (lon, lat) = (-179.9, -17.0); // 21 km east of the centre
    assert!(
        rq.contains_point(lon, lat),
        "21 km from the centre of a 100 km circle"
    );
    let in_box = |lon: f64| lon >= bbox.west && lon <= bbox.east;
    assert!(
        in_box(lon) || in_box(lon + 360.0),
        "({lon}, {lat}) is inside the circle but outside the box the grid is read for: \
         west {} east {}",
        bbox.west,
        bbox.east
    );
}

/// F-MET-14. The polygon mask of the area handler normalises each cell's longitude to -180..180
/// before testing it (`handlers/area.rs:1135`), but the documented way to ask for a polygon across
/// the antimeridian is "extended notation" with vertices beyond 180
/// (`AreaQuery::uses_crossing_notation` docs). Every cell east of the line is then tested at
/// lon - 360 against a polygon that lives at 170..190, and masked out.
#[test]
fn bug_an_extended_notation_polygon_masks_out_everything_east_of_180() {
    // a triangle across the antimeridian (not a rectangle, so the mask is applied)
    let aq = area("POLYGON((170 -10,190 -10,180 10,170 -10))");
    let (cell_lon, cell_lat) = (185.0, -5.0); // a GFS cell inside the triangle
    assert!(
        aq.contains_point(cell_lon, cell_lat),
        "the cell is inside the polygon as written"
    );

    // handlers/area.rs:1135
    let lon_normalized = if cell_lon > 180.0 {
        cell_lon - 360.0
    } else {
        cell_lon
    };
    assert!(
        aq.contains_point(lon_normalized, cell_lat),
        "the handler tests the cell at lon {lon_normalized}, which is outside the polygon: \
         the eastern part of the area comes back null"
    );
}
