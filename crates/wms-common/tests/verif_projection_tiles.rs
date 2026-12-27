//! VERIFICATION AUDIT (area: projection): tile <-> bbox math, WMTS scale denominators and the
//! pixel-buffer bbox, against pyproj (EPSG:3857 -> EPSG:4326) and the OGC WMTS 1.0.0 definitions.
//! Vectors: `.verification/scratch/projection/tile_vectors.py`.
//!
//! Run: `cargo test -p wms-common -j 3 --test verif_projection_tiles -- --test-threads=4 --nocapture`
//!
//! All three were expected to FAIL on the audited revision (see
//! `.verification/findings/projection.md`) and pass since their fixes:
//!   * `world_crs84_quad_scale_denominators_describe_the_tiles_that_are_served`   (F-PROJ-03, WX-045)
//!   * `world_crs84_quad_matrix_tile_bbox_is_in_degrees`                            (F-PROJ-03, WX-045)
//!   * `buffered_mercator_render_keeps_the_tile_in_the_cropped_rows`                (F-PROJ-05, WX-048)

use wms_common::tile::{
    tile_bbox, tile_to_latlon_bounds, web_mercator_tile_matrix_set, wgs84_tile_matrix_set,
    wgs84_tile_to_latlon_bounds, TileBufferConfig, TileCoord,
};

/// z, x, y, min_lon, min_lat, max_lon, max_lat: pyproj EPSG:3857 -> EPSG:4326 of the tile corners
const TILES: &[(u32, u32, u32, f64, f64, f64, f64)] = &[
    (0, 0, 0, -180.0, -85.0511287798066, 180.0, 85.0511287798066),
    (1, 0, 0, -180.0, 0.0, 0.0, 85.0511287798066),
    (1, 1, 1, 0.0, -85.0511287798066, 180.0, 0.0),
    (3, 2, 2, -90.0, 40.97989806962013, -45.0, 66.51326044311186),
    (
        5,
        7,
        11,
        -101.25,
        40.97989806962013,
        -90.0,
        48.92249926375824,
    ),
    (
        8,
        58,
        94,
        -98.43750000000001,
        42.03297433244139,
        -97.03125000000001,
        43.06888777416961,
    ),
    (
        10,
        234,
        378,
        -97.73437500000001,
        42.29356419217008,
        -97.3828125,
        42.553080288955805,
    ),
    (
        12,
        656,
        1582,
        -122.34374999999999,
        37.78808138412047,
        -122.25585937500001,
        37.857507156252034,
    ),
    (
        15,
        5241,
        12661,
        -122.42065429687501,
        37.80544394934272,
        -122.40966796875001,
        37.81412370160446,
    ),
    (
        18,
        41929,
        101297,
        -122.41928100585939,
        37.80327385185866,
        -122.41790771484378,
        37.804358908571395,
    ),
    (
        18,
        262143,
        262143,
        179.99862670898438,
        -85.0511287798066,
        180.0,
        -85.05101030905541,
    ),
    (
        22,
        4194303,
        0,
        179.99991416931152,
        85.05112137546753,
        180.0,
        85.0511287798066,
    ),
];

const R: f64 = 6378137.0;
const E: f64 = 20037508.342789244;

fn merc_y(lat: f64) -> f64 {
    R * (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
        .tan()
        .ln()
}

#[test]
fn web_mercator_tile_bounds_match_pyproj() {
    for &(z, x, y, w, s, e, n) in TILES {
        for (name, b) in [
            (
                "tile_to_latlon_bounds",
                tile_to_latlon_bounds(&TileCoord::new(z, x, y)),
            ),
            ("tile_bbox", tile_bbox(&TileCoord::new(z, x, y))),
        ] {
            let err = (b.min_x - w)
                .abs()
                .max((b.min_y - s).abs())
                .max((b.max_x - e).abs())
                .max((b.max_y - n).abs());
            // 1e-9 deg = 0.1 mm
            assert!(
                err < 1e-9,
                "{name} {z}/{x}/{y}: {b:?} vs pyproj [{w},{s},{e},{n}] ({err:e})"
            );
        }
    }
}

#[test]
fn web_mercator_matrix_set_is_google_maps_compatible() {
    let tms = web_mercator_tile_matrix_set();
    for (z, m) in tms.tile_matrices.iter().enumerate() {
        let n = 2f64.powi(z as i32);
        // WMTS 1.0.0 (07-057r7) Annex E.4: pixel size = scale denominator * 0.28 mm
        let res = 2.0 * E / (256.0 * n);
        assert!(
            (m.resolution() - res).abs() / res < 1e-12,
            "z{z}: {} vs {res}",
            m.resolution()
        );
        assert!((m.scale_denominator - res / 0.00028).abs() / m.scale_denominator < 1e-12);
        assert_eq!((m.matrix_width as f64, m.matrix_height as f64), (n, n));
        assert_eq!(m.top_left_corner, (-E, E));
    }
    // metres bbox of a tile agrees with the lat/lon bounds of the same tile
    for &(z, x, y, w, s, e, n) in TILES {
        let b = tms.tile_bbox(&TileCoord::new(z, x, y)).unwrap();
        let px = 2.0 * E / (256.0 * 2f64.powi(z as i32));
        assert!(
            (b.min_x - w / 180.0 * E).abs() < 1e-6 * px.max(1.0),
            "{z}/{x}/{y} min_x"
        );
        assert!(
            (b.max_x - e / 180.0 * E).abs() < 1e-6 * px.max(1.0),
            "{z}/{x}/{y} max_x"
        );
        assert!(
            (b.min_y - merc_y(s)).abs() < 1e-6 * px.max(1.0),
            "{z}/{x}/{y} min_y {} vs {}",
            b.min_y,
            merc_y(s)
        );
        assert!(
            (b.max_y - merc_y(n)).abs() < 1e-6 * px.max(1.0),
            "{z}/{x}/{y} max_y"
        );
        // and the reverse lookup finds the tile from its centre
        let got = tms.tile_matrices[z as usize]
            .coord_to_tile((b.min_x + b.max_x) / 2.0, (b.min_y + b.max_y) / 2.0);
        assert_eq!(got, Some((x, y)));
    }
}

#[test]
fn world_crs84_quad_tile_bounds_are_linear_and_cover_the_world() {
    // what GetTile actually serves for TileMatrixSet=WorldCRS84Quad
    let b = wgs84_tile_to_latlon_bounds(&TileCoord::new(0, 0, 0));
    assert_eq!(
        (b.min_x, b.min_y, b.max_x, b.max_y),
        (-180.0, -90.0, 0.0, 90.0)
    );
    let b = wgs84_tile_to_latlon_bounds(&TileCoord::new(0, 1, 0));
    assert_eq!(
        (b.min_x, b.min_y, b.max_x, b.max_y),
        (0.0, -90.0, 180.0, 90.0)
    );
    let b = wgs84_tile_to_latlon_bounds(&TileCoord::new(3, 15, 7));
    assert_eq!(
        (b.min_x, b.min_y, b.max_x, b.max_y),
        (157.5, -90.0, 180.0, -67.5)
    );
}

/// WMTS 1.0.0 section 6.1 / Annex E: a TileMatrix's pixel size in CRS units is
/// `ScaleDenominator * 0.28e-3 / metersPerUnit(crs)`; for degrees metersPerUnit = 6378137*pi/180.
/// Level 0 of the served set is 2 x 1 tiles of 256 px over 360 x 180 deg, i.e. 0.703125 deg/px,
/// i.e. ScaleDenominator 279 541 132.0143589 (as OGC 17-083r2 lists for WorldCRS84Quad level 0).
/// EXPECTED TO FAIL (F-PROJ-03): the set (and the live capabilities builder
/// `services/wms-api/src/handlers/wmts.rs::build_wgs84_tile_matrices`, same constant) says
/// 559 082 264.0287178, twice that, so a client deriving tile extents from the capabilities
/// computes tiles 2x too large.
#[test]
fn world_crs84_quad_scale_denominators_describe_the_tiles_that_are_served() {
    let tms = wgs84_tile_matrix_set();
    let meters_per_degree = R * std::f64::consts::PI / 180.0;
    for (z, m) in tms.tile_matrices.iter().enumerate().take(6) {
        let served = wgs84_tile_to_latlon_bounds(&TileCoord::new(z as u32, 0, 0));
        let served_deg_per_px = (served.max_x - served.min_x) / m.tile_width as f64;
        let advertised_deg_per_px = m.scale_denominator * 0.00028 / meters_per_degree;
        assert!(
            (advertised_deg_per_px / served_deg_per_px - 1.0).abs() < 1e-9,
            "z{z}: ScaleDenominator {} means {advertised_deg_per_px} deg/px, tiles are served at {served_deg_per_px} deg/px",
            m.scale_denominator
        );
    }
}

/// EXPECTED TO FAIL (F-PROJ-03): `TileMatrix::resolution()` returns metres per pixel, which
/// `tile_bbox` then adds to a top-left corner in degrees.
#[test]
fn world_crs84_quad_matrix_tile_bbox_is_in_degrees() {
    let tms = wgs84_tile_matrix_set();
    let got = tms.tile_bbox(&TileCoord::new(2, 3, 1)).unwrap();
    let want = wgs84_tile_to_latlon_bounds(&TileCoord::new(2, 3, 1));
    assert!(
        (got.min_x - want.min_x).abs() < 1e-9
            && (got.max_y - want.max_y).abs() < 1e-9
            && (got.max_x - want.max_x).abs() < 1e-9
            && (got.min_y - want.min_y).abs() < 1e-9,
        "TileMatrixSet::tile_bbox(2/3/1) = {got:?}, the tile is {want:?}"
    );
}

/// The speed/direction and U/V wind-barb tile paths render a Web Mercator tile with a pixel
/// margin in Mercator row spacing and `crop_to_tile` keeps rows `[buffer, buffer + 256)`.
/// Those rows are the tile only if the margin is `buffer_pixels` *Mercator* pixels.
///
/// F-PROJ-05 / WX-048: this used `TileBufferConfig::expanded_bbox`, which adds the margin
/// linearly in degrees of latitude (right for a CRS84 tile, wrong here: +96.6 px at z3) and can
/// pass the pole (hence the `.min(89.9)` the audit version needed). The barb paths now use
/// `expanded_bbox_mercator` for Mercator tiles, so that is what this test checks.
#[test]
fn buffered_mercator_render_keeps_the_tile_in_the_cropped_rows() {
    let cfg = TileBufferConfig::new(120, 256);
    let mut report = Vec::new();
    for &(z, x, y) in &[
        (0u32, 0u32, 0u32),
        (1, 0, 0),
        (2, 1, 0),
        (3, 1, 2),
        (4, 3, 5),
        (5, 7, 11),
        (6, 14, 23),
        (8, 58, 94),
        (10, 234, 378),
    ] {
        let tile = tile_bbox(&TileCoord::new(z, x, y));
        let big = cfg.expanded_bbox_mercator(&tile);
        assert!(
            big.max_y < 90.0 && big.min_y > -90.0,
            "z{z}/{x}/{y}: expanded bbox reaches a pole: {big:?}"
        );
        // columns: the margin is 120 px of longitude
        let px_lon = (tile.max_x - tile.min_x) / 256.0;
        assert!((tile.min_x - big.min_x - 120.0 * px_lon).abs() < 1e-9 * px_lon.max(1.0));
        assert!((big.max_x - tile.max_x - 120.0 * px_lon).abs() < 1e-9 * px_lon.max(1.0));
        let (top, bottom) = (merc_y(big.max_y), merc_y(big.min_y));
        let rows = cfg.render_height() as f64;
        // Mercator y of the first and one-past-last cropped row edges
        let crop_top = top - 120.0 / rows * (top - bottom);
        let crop_bottom = top - 376.0 / rows * (top - bottom);
        let px = (merc_y(tile.max_y) - merc_y(tile.min_y)) / 256.0;
        let (e_top, e_bottom) = (
            (crop_top - merc_y(tile.max_y)) / px,
            (crop_bottom - merc_y(tile.min_y)) / px,
        );
        println!(
            "z{z}/{x}/{y}: cropped rows are off by {e_top:+.1} px (top) {e_bottom:+.1} px (bottom)"
        );
        if e_top.abs() > 0.5 || e_bottom.abs() > 0.5 {
            report.push(format!(
                "z{z}/{x}/{y}: top {e_top:+.1} px, bottom {e_bottom:+.1} px"
            ));
        }
    }
    assert!(
        report.is_empty(),
        "cropped tile is displaced from the true tile:\n{}",
        report.join("\n")
    );
}
