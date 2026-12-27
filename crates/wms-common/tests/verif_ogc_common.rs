//! Verification audit (Dec 2026), area `wms-wmts`.
//!
//! Public-API tests for `wms-common` (tile matrix sets, CRS axis order, cache policy).
//! Tests named `bug_*` assert what OGC WMTS 1.0.0 (07-057r7) requires and are EXPECTED TO
//! FAIL until the finding they name is fixed (see `.verification/findings/wms-wmts.md`).
//! Tests named `ok_*` document properties that were checked and hold.
//!
//! Run: `cargo test -p wms-common -j 3 --test verif_ogc_common -- --test-threads=4`

use wms_common::cache_control::{TimeSelection, LATEST_MAX_AGE_SECS};
use wms_common::crs::AxisOrder;
use wms_common::tile::{
    tile_to_latlon_bounds, web_mercator_tile_matrix_set, wgs84_tile_matrix_set,
    wgs84_tile_to_latlon_bounds,
};
use wms_common::{CrsCode, TileCoord};

/// WMTS 1.0.0 6.1: standardized rendering pixel size.
const PIXEL_M: f64 = 0.00028;
/// WMTS 1.0.0 Annex E / Table 2: metres per degree used for scale denominators of CRS84.
const M_PER_DEG: f64 = 6378137.0 * std::f64::consts::PI / 180.0; // 111319.49079327358

/// WMTS 1.0.0 Annex E.4 GoogleMapsCompatible: scale denominators and the TopLeftCorner.
#[test]
fn ok_web_mercator_quad_matches_google_maps_compatible() {
    let tms = web_mercator_tile_matrix_set();
    assert_eq!(tms.crs, CrsCode::Epsg3857);
    for (z, m) in tms.tile_matrices.iter().enumerate() {
        let expected = 559082264.0287178 / 2f64.powi(z as i32);
        assert!(
            (m.scale_denominator - expected).abs() / expected < 1e-12,
            "z{z}"
        );
        assert_eq!(m.identifier, z.to_string());
        assert_eq!((m.tile_width, m.tile_height), (256, 256));
        assert_eq!((m.matrix_width, m.matrix_height), (1 << z, 1 << z));
        assert!((m.top_left_corner.0 - -20037508.3427892).abs() < 1e-6);
        assert!((m.top_left_corner.1 - 20037508.3427892).abs() < 1e-6);
        // pixel size implied by the scale denominator == pixel size of the tiles served
        let px = m.scale_denominator * PIXEL_M;
        let expected_px = 2.0 * 20037508.342789244 / (256.0 * 2f64.powi(z as i32));
        assert!((px - expected_px).abs() / expected_px < 1e-9, "z{z} {px}");
    }
}

/// The lat/lon bounds used to render a WebMercatorQuad tile agree with the tile matrix
/// (row 0 at the top, col 0 at the antimeridian).
#[test]
fn ok_web_mercator_tile_bounds_agree_with_matrix_definition() {
    let tms = web_mercator_tile_matrix_set();
    let r = 6378137.0f64;
    for (z, x, y) in [
        (0u32, 0u32, 0u32),
        (3, 1, 2),
        (7, 37, 48),
        (12, 1205, 1539),
        (18, 0, 262143),
    ] {
        let c = TileCoord::new(z, x, y);
        let merc = tms.tile_bbox(&c).unwrap();
        let ll = tile_to_latlon_bounds(&c);
        let lat =
            |my: f64| (2.0 * (my / r).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
        assert!((ll.min_x - (merc.min_x / r).to_degrees()).abs() < 1e-7);
        assert!((ll.max_x - (merc.max_x / r).to_degrees()).abs() < 1e-7);
        assert!((ll.min_y - lat(merc.min_y)).abs() < 1e-7);
        assert!((ll.max_y - lat(merc.max_y)).abs() < 1e-7);
        assert!(ll.max_y > ll.min_y && ll.max_x > ll.min_x);
    }
}

/// The tiles the server renders for WorldCRS84Quad: 2x1 at zoom 0, row 0 at the north.
#[test]
fn ok_world_crs84_quad_served_tile_geometry() {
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
    let b = wgs84_tile_to_latlon_bounds(&TileCoord::new(2, 7, 3));
    assert_eq!(
        (b.min_x, b.min_y, b.max_x, b.max_y),
        (135.0, -90.0, 180.0, -45.0)
    );
}

/// F-OGC-02. ScaleDenominator of WorldCRS84Quad is twice what the served tiles are.
///
/// `wgs84_tile_matrix_set()` here and `build_wgs84_tile_matrices()` in
/// services/wms-api/src/handlers/wmts.rs:1648-1672 (the text that goes into GetCapabilities)
/// both use `559082264.0287178 / 2^z` for a matrix that is 2^(z+1) x 2^z tiles of 256 px over
/// 360 x 180 degrees. A client derives the pixel size from ScaleDenominator
/// (WMTS 1.0.0 6.1: pixelSpan = scaleDenominator * 0.28e-3 / metersPerUnit(crs)), so it places
/// every tile at twice its real size.
#[test]
fn bug_f_ogc_02_world_crs84_quad_scale_denominator_matches_served_tiles() {
    let tms = wgs84_tile_matrix_set();
    let mut report = String::new();
    let mut bad = 0;
    for z in 0..=18u32 {
        let m = &tms.tile_matrices[z as usize];
        let served = wgs84_tile_to_latlon_bounds(&TileCoord::new(z, 0, 0));
        let served_deg_per_px = (served.max_x - served.min_x) / m.tile_width as f64;
        let advertised_deg_per_px = m.scale_denominator * PIXEL_M / M_PER_DEG;
        let ratio = advertised_deg_per_px / served_deg_per_px;
        if (ratio - 1.0).abs() > 1e-9 {
            bad += 1;
            if z < 3 {
                report.push_str(&format!(
                    "\n  z{z}: ScaleDenominator {} -> {advertised_deg_per_px:.9} deg/px, tiles served at {served_deg_per_px:.9} deg/px (ratio {ratio:.3}); a client spans {} deg with MatrixWidth {}",
                    m.scale_denominator,
                    advertised_deg_per_px * 256.0 * m.matrix_width as f64,
                    m.matrix_width
                ));
            }
        }
    }
    println!("{report}");
    assert_eq!(
        bad, 0,
        "WorldCRS84Quad ScaleDenominator disagrees with the served tile size at {bad}/19 zoom levels:{report}"
    );
}

/// Same defect seen through the crate's own API: the tile bbox derived from the advertised
/// matrix is not the bbox the tile is rendered for.
#[test]
fn bug_f_ogc_02_world_crs84_quad_tile_bbox_from_matrix_matches_served_bbox() {
    let tms = wgs84_tile_matrix_set();
    let c = TileCoord::new(1, 3, 1);
    let from_matrix = tms.tile_bbox(&c).unwrap();
    let served = wgs84_tile_to_latlon_bounds(&c);
    assert!(
        (from_matrix.min_x - served.min_x).abs() < 1e-6
            && (from_matrix.max_y - served.max_y).abs() < 1e-6
            && (from_matrix.max_x - served.max_x).abs() < 1e-6,
        "TileMatrixSet::tile_bbox gives {from_matrix:?}, the server renders {served:?}"
    );
}

/// WMS 1.3.0 6.7.2/6.7.3 and Annex B: EPSG:4326 is lat,lon; CRS:84 and projected CRSs are x,y.
/// WMS 1.1.1 is always x,y.
#[test]
fn ok_axis_order_table() {
    assert_eq!(CrsCode::Epsg4326.axis_order_wms_1_3(), AxisOrder::LatLon);
    assert_eq!(CrsCode::Epsg3857.axis_order_wms_1_3(), AxisOrder::XY);
    assert_eq!(CrsCode::Epsg4326.axis_order_wms_1_1(), AxisOrder::XY);
}

/// F-OGC-18 (hardening, library only: the handlers do not call this). `CRS:84` is folded into
/// `Epsg4326`, whose 1.3.0 axis order is lat,lon, so a caller that trusts `CrsCode` swaps a
/// CRS:84 bbox.
#[test]
fn bug_f_ogc_18_crs84_keeps_lon_lat_axis_order_through_crs_code() {
    let crs = CrsCode::from_wms_string("CRS:84").unwrap();
    assert_eq!(
        crs.axis_order_wms_1_3(),
        AxisOrder::XY,
        "CRS:84 is longitude,latitude (WMS 1.3.0 Annex B.3) but parses to {crs} with lat,lon order"
    );
}

/// A tile whose time the server picked is never cacheable for longer than 60 s.
#[test]
fn ok_latest_cache_control_is_capped() {
    for explicit in [5u32, 60, 300, 3600, 86400] {
        let got = TimeSelection::Latest.max_age_secs(explicit);
        assert!(got <= LATEST_MAX_AGE_SECS && got <= explicit);
        assert_eq!(TimeSelection::Explicit.max_age_secs(explicit), explicit);
    }
    assert_eq!(TimeSelection::Latest.cache_control(3600), "max-age=60");
}
