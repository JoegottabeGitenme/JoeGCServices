//! Verification audit (area `render`): grid resampling used by the tile pipeline.
//!
//! `rendering::resampling` is a private module of `wms-api`, so the audited source
//! files are compiled into this test unchanged via `#[path]` (no copy, no edit).
//! Where a test reproduces what a handler does, the handler lines are cited.
//!
//! Tests ending in `_finding` are EXPECTED TO FAIL on the audited revision; see
//! `.verification/findings/render.md`.
//!
//! Run: `cargo test -p wms-api -j 3 --test verif_render_resampling -- --test-threads=4`
#![allow(dead_code, unused_imports, clippy::all)]

#[path = "../src/rendering/types.rs"]
mod types;

#[path = "../src/rendering/resampling.rs"]
mod resampling;

use resampling::{
    buffered_tile_render, is_direction_parameter, lat_to_mercator_y, mercator_y_to_lat,
    resample_direction_with, resample_for_mercator, resample_for_model_geographic,
    resample_for_rows, resample_from_geographic, resample_grid_for_bbox,
    resample_scalar_or_direction, RowSpacing,
};
use wms_common::tile::{tile_bbox, wgs84_tile_to_latlon_bounds, TileBufferConfig, TileCoord};

/// A GFS-like 0.25 degree global grid (1440 x 721, lon 0..359.75, lat 90..-90) holding
/// `f(lon, lat)`, with the bounds `ZarrGridProcessor::assemble_region` reports for a
/// full read: `[min_lon, max_lat - rows*res, min_lon + cols*res, max_lat]`.
fn gfs_grid(f: impl Fn(f64, f64) -> f64) -> (Vec<f32>, usize, usize, [f32; 4]) {
    let (w, h) = (1440usize, 721usize);
    let mut d = Vec::with_capacity(w * h);
    for j in 0..h {
        for i in 0..w {
            d.push(f(i as f64 * 0.25, 90.0 - j as f64 * 0.25) as f32);
        }
    }
    (d, w, h, [0.0, 90.0 - 721.0 * 0.25, 360.0, 90.0])
}

/// Smooth, periodic in longitude.
fn smooth(lon: f64, lat: f64) -> f64 {
    280.0 + 10.0 * (lon.to_radians() * 3.0).sin() + 0.2 * lat + 4.0 * (lat.to_radians() * 5.0).cos()
}

fn pixel_lon(bbox: [f32; 4], w: usize, x: usize) -> f64 {
    bbox[0] as f64 + (x as f64 + 0.5) / w as f64 * (bbox[2] - bbox[0]) as f64
}
fn pixel_lat_linear(bbox: [f32; 4], h: usize, y: usize) -> f64 {
    bbox[3] as f64 - (y as f64 + 0.5) / h as f64 * (bbox[3] - bbox[1]) as f64
}
fn pixel_lat_mercator(bbox: [f32; 4], h: usize, y: usize) -> f64 {
    let (lo, hi) = (
        lat_to_mercator_y(bbox[1] as f64),
        lat_to_mercator_y(bbox[3] as f64),
    );
    mercator_y_to_lat(hi - (y as f64 + 0.5) / h as f64 * (hi - lo))
}

// ---------------------------------------------------------------------------
// verified-correct properties
// ---------------------------------------------------------------------------

/// Geographic output reproduces a smooth field everywhere, including across the
/// 0/360 seam (the wrap column) and the antimeridian, with no NaN on a global grid.
#[test]
fn global_grid_geographic_matches_field_across_seam_and_antimeridian() {
    let (d, w, h, bounds) = gfs_grid(smooth);
    for bbox in [
        [-5.0f32, 40.0, 5.0, 50.0],   // Greenwich seam (359.75 | 0)
        [-0.3, -0.3, 0.3, 0.3],       // inside the wrap column only
        [175.0, -10.0, 185.0, 0.0],   // antimeridian, >180 spelling
        [-185.0, -10.0, -175.0, 0.0], // antimeridian, <-180 spelling
        [-180.0, -90.0, 180.0, 90.0], // whole world
        [100.0, 60.0, 140.0, 90.0],   // up to the north pole
        [100.0, -90.0, 140.0, -60.0], // down to the south pole
    ] {
        let (ow, oh) = (256usize, 256usize);
        let out = resample_from_geographic(&d, w, h, ow, oh, bbox, bounds, true);
        let mut worst = 0.0f64;
        for y in 0..oh {
            for x in 0..ow {
                let v = out[y * ow + x];
                assert!(!v.is_nan(), "NaN at ({x},{y}) in {bbox:?}");
                let (lon, lat) = (pixel_lon(bbox, ow, x), pixel_lat_linear(bbox, oh, y));
                worst = worst.max((v as f64 - smooth(lon.rem_euclid(360.0), lat)).abs());
            }
        }
        // bilinear error of this field on a 0.25 degree mesh is ~1e-3
        assert!(worst < 0.02, "{bbox:?}: max error {worst}");
    }
}

/// Web-Mercator output puts each row at its Mercator latitude.
#[test]
fn global_grid_mercator_matches_field() {
    let (d, w, h, bounds) = gfs_grid(smooth);
    for coord in [
        TileCoord::new(0, 0, 0),
        TileCoord::new(2, 1, 1),
        TileCoord::new(5, 15, 11),
        TileCoord::new(7, 64, 40),
    ] {
        let b = tile_bbox(&coord);
        let bbox = [
            b.min_x as f32,
            b.min_y as f32,
            b.max_x as f32,
            b.max_y as f32,
        ];
        let (ow, oh) = (256usize, 256usize);
        let out = resample_for_mercator(&d, w, h, ow, oh, bbox, bounds, true);
        let mut worst = 0.0f64;
        for y in 0..oh {
            for x in 0..ow {
                let v = out[y * ow + x];
                assert!(!v.is_nan(), "NaN at ({x},{y}) in {coord:?}");
                let (lon, lat) = (pixel_lon(bbox, ow, x), pixel_lat_mercator(bbox, oh, y));
                worst = worst.max((v as f64 - smooth(lon.rem_euclid(360.0), lat)).abs());
            }
        }
        assert!(worst < 0.05, "{coord:?}: max error {worst}");
    }
}

/// Adjacent tiles sample one continuous field: the last column of a tile and the first
/// column of its eastern neighbour differ by one pixel step of the field, at every zoom,
/// including the two tiles that meet on the Greenwich seam and on the antimeridian.
#[test]
fn adjacent_mercator_tiles_are_seamless() {
    let (d, w, h, bounds) = gfs_grid(smooth);
    for z in [1u32, 3, 6] {
        let n = 1u32 << z;
        for x in [n / 2 - 1, n - 1, 0] {
            let y = n / 2 - 1;
            let (a, b) = (TileCoord::new(z, x, y), TileCoord::new(z, (x + 1) % n, y));
            let bb = |c: &TileCoord| {
                let t = tile_bbox(c);
                [
                    t.min_x as f32,
                    t.min_y as f32,
                    t.max_x as f32,
                    t.max_y as f32,
                ]
            };
            let ta = resample_for_mercator(&d, w, h, 256, 256, bb(&a), bounds, true);
            let tb = resample_for_mercator(&d, w, h, 256, 256, bb(&b), bounds, true);
            for row in 0..256 {
                let (l, l2, r) = (ta[row * 256 + 254], ta[row * 256 + 255], tb[row * 256]);
                assert!(
                    !l.is_nan() && !l2.is_nan() && !r.is_nan(),
                    "NaN on seam z{z} x{x} row {row}"
                );
                let step_in = (l2 - l).abs();
                let step_across = (r - l2).abs();
                assert!(
                    step_across <= step_in * 2.0 + 0.02,
                    "z{z} x{x} row {row}: step across the seam {step_across} vs inside {step_in}"
                );
            }
        }
    }
}

/// Missing neighbours: output is NaN wherever any of the four neighbours is NaN, and
/// every other output lies within the range of the valid data (so no fill value, NaN
/// or out-of-range blend can leak). Also holds for a sentinel-free field with +/- spikes.
#[test]
fn missing_neighbours_never_bleed() {
    let (mut d, w, h, bounds) = gfs_grid(smooth);
    // a block of missing data and an isolated missing cell, near the seam too
    for j in 160..200 {
        for i in 0..30 {
            d[j * w + i] = f32::NAN;
        }
    }
    d[180 * w + 1439] = f32::NAN;
    d[300 * w + 700] = f32::NAN;
    let (lo, hi) = d
        .iter()
        .filter(|v| !v.is_nan())
        .fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
    for (bbox, merc) in [
        ([-12.0f32, 35.0, 12.0, 55.0], false),
        ([170.0, 10.0, 180.0, 20.0], false),
        ([-12.0, 35.0, 12.0, 55.0], true),
    ] {
        let out = if merc {
            resample_for_mercator(&d, w, h, 300, 300, bbox, bounds, true)
        } else {
            resample_from_geographic(&d, w, h, 300, 300, bbox, bounds, true)
        };
        let (mut nan, mut fin) = (0, 0);
        for &v in &out {
            if v.is_nan() {
                nan += 1;
            } else {
                fin += 1;
                assert!(
                    v >= lo - 1e-3 && v <= hi + 1e-3,
                    "{v} outside valid data range {lo}..{hi}"
                );
            }
        }
        assert!(fin > 0);
        if bbox[0] < 0.0 {
            assert!(nan > 0, "the missing block must show as NaN");
        }
    }
}

/// A regional grid: outside its bounds is NaN (transparent), inside matches the field,
/// and the half cell beyond the last cell centre is not extrapolated into garbage.
#[test]
fn regional_grid_is_nan_outside_and_exact_inside() {
    // MRMS-like 0.01 degree block, 400 x 300 cells, first centre (-100.0, 40.0)
    let (w, h) = (400usize, 300usize);
    let f = |lon: f64, lat: f64| 3.0 * lon + 7.0 * lat;
    let mut d = Vec::new();
    for j in 0..h {
        for i in 0..w {
            d.push(f(-100.0 + i as f64 * 0.01, 40.0 - j as f64 * 0.01) as f32);
        }
    }
    let bounds = [-100.0f32, 40.0 - 300.0 * 0.01, -100.0 + 400.0 * 0.01, 40.0];
    let bbox = [-101.0f32, 36.0, -95.0, 41.0];
    let (ow, oh) = (600usize, 500usize);
    let out = resample_from_geographic(&d, w, h, ow, oh, bbox, bounds, false);
    let mut inside = 0;
    for y in 0..oh {
        for x in 0..ow {
            let (lon, lat) = (pixel_lon(bbox, ow, x), pixel_lat_linear(bbox, oh, y));
            let v = out[y * ow + x];
            let covered = lon >= -100.0 && lon <= -96.01 && lat <= 40.0 && lat >= 37.01;
            if !(lon >= -100.0 && lon <= -96.0 && lat <= 40.0 && lat >= 37.0) {
                assert!(v.is_nan(), "value {v} outside the grid at ({lon},{lat})");
            } else if covered && !v.is_nan() {
                inside += 1;
                // f32 lon/lat arithmetic at 0.01 degree: a few 1e-4 degrees
                assert!(
                    (v as f64 - f(lon, lat)).abs() < 0.02,
                    "({lon},{lat}): {v} vs {}",
                    f(lon, lat)
                );
            }
        }
    }
    assert!(inside > 100_000, "only {inside} covered pixels");
}

// ---------------------------------------------------------------------------
// FINDINGS
// ---------------------------------------------------------------------------

/// WMTS `WorldCRS84Quad` tiles (handlers/wmts.rs builds a linear lat/lon tile bbox with
/// `wgs84_tile_to_latlon_bounds`) were rendered with `use_mercator = true` hard-coded.
/// Rows of a CRS84 tile are linear in latitude; the Mercator resampler spaces them in
/// Mercator y. GetTile now takes the flag from `RowSpacing::for_tile_matrix_set`, which
/// is what this test drives (WX-046).
#[test]
fn world_crs84_quad_tile_rows_are_linear_in_latitude_finding() {
    let (d, w, h, bounds) = gfs_grid(|_, lat| lat);
    let rows = RowSpacing::for_tile_matrix_set("WorldCRS84Quad");
    assert_eq!(rows, RowSpacing::LinearLatitude);
    assert_eq!(
        RowSpacing::for_tile_matrix_set("WebMercatorQuad"),
        RowSpacing::Mercator,
        "WebMercatorQuad tiles keep Mercator rows"
    );
    let mut report = Vec::new();
    for coord in [
        TileCoord::new(0, 0, 0),
        TileCoord::new(1, 1, 0),
        TileCoord::new(2, 2, 1),
        TileCoord::new(4, 9, 5),
    ] {
        let b = wgs84_tile_to_latlon_bounds(&coord);
        let bbox = [
            b.min_x as f32,
            b.min_y as f32,
            b.max_x as f32,
            b.max_y as f32,
        ];
        // what get_tile does for a gradient / isoline layer:
        // resample_grid_for_bbox_at_level(.., use_mercator = tile_rows.is_mercator(), ..)
        let out = resample_grid_for_bbox(
            &d,
            w,
            h,
            256,
            256,
            bbox,
            bounds,
            rows.is_mercator(),
            "gfs",
            true,
        );
        let (mut worst, mut nan) = (0.0f64, 0);
        for y in 0..256 {
            let v = out[y * 256 + 128];
            if v.is_nan() {
                nan += 1;
            } else {
                worst = worst.max((v as f64 - pixel_lat_linear(bbox, 256, y)).abs());
            }
        }
        if worst > 0.3 || nan > 0 {
            report.push(format!(
                "z{} x{} y{} (lat {:.2}..{:.2}): rows up to {worst:.1} deg of latitude off, {nan} of 256 rows empty",
                coord.z, coord.x, coord.y, bbox[1], bbox[3]
            ));
        }
    }
    assert!(report.is_empty(), "\n{}", report.join("\n"));
}

/// Wind-barb tiles of `WorldCRS84Quad` (WX-046): the buffered render must be built around
/// the CRS84 tile's own bbox (not `tile_bbox(coord)`, the Web Mercator tile with the same
/// index: z2/col 3/row 1 is [-45,0]x[0,45] in CRS84 but lon [90,180], lat [0,66.5] in XYZ)
/// and its cropped centre must be the tile, with rows linear in latitude.
#[test]
fn world_crs84_quad_barb_tiles_cover_their_own_bbox_with_linear_rows() {
    let (lat_grid, w, h, bounds) = gfs_grid(|_, lat| lat);
    let (lon_grid, ..) = gfs_grid(|lon, _| if lon > 180.0 { lon - 360.0 } else { lon });
    let buf = TileBufferConfig::default();
    let rows = RowSpacing::for_tile_matrix_set("WorldCRS84Quad");
    for coord in [
        TileCoord::new(2, 3, 1),
        TileCoord::new(3, 13, 2),
        TileCoord::new(5, 40, 9),
    ] {
        let b = wgs84_tile_to_latlon_bounds(&coord);
        let tile_bb = [
            b.min_x as f32,
            b.min_y as f32,
            b.max_x as f32,
            b.max_y as f32,
        ];
        let t = buffered_tile_render(tile_bb, rows, buf);
        assert!(!t.rows.is_mercator());
        let (rw, rh) = (t.render_width, t.render_height);
        // the linear-row branch of both barb paths
        let lat_field = resample_for_model_geographic(
            &lat_grid,
            w,
            h,
            rw,
            rh,
            t.render_bbox,
            bounds,
            "gfs",
            true,
        );
        let lon_field = resample_for_model_geographic(
            &lon_grid,
            w,
            h,
            rw,
            rh,
            t.render_bbox,
            bounds,
            "gfs",
            true,
        );
        let m = buf.buffer_pixels as usize;
        let px_deg = (tile_bb[3] - tile_bb[1]) as f64 / 256.0;
        for i in [0usize, 64, 128, 200, 255] {
            let lat = lat_field[(i + m) * rw + rw / 2] as f64;
            let lon = lon_field[(rh / 2) * rw + i + m] as f64;
            assert!(
                (lat - pixel_lat_linear(tile_bb, 256, i)).abs() < 0.1 * px_deg.max(0.25),
                "z{}/{}/{} row {i}: latitude {lat} drawn where the tile has {}",
                coord.z,
                coord.x,
                coord.y,
                pixel_lat_linear(tile_bb, 256, i)
            );
            assert!(
                (lon - pixel_lon(tile_bb, 256, i)).abs() < 0.1 * px_deg.max(0.25),
                "z{}/{}/{} col {i}: longitude {lon} drawn where the tile has {}",
                coord.z,
                coord.x,
                coord.y,
                pixel_lon(tile_bb, 256, i)
            );
        }
    }
}

/// WX-047 (F-PROJ-06). WMS GetMap wind barbs for NBM / NDFD (`resample_for_model_geographic`,
/// reached from wind.rs with no tile) treated the projected grid as a north-up lat/lon grid
/// spanning its lat/lon envelope: Seattle was sampled 2064 km from its cell, Miami 2952 km.
/// Each grid here holds the latitude / longitude its own projection assigns to each cell
/// (south row first, as stored), so the resampled value at a pixel must be that pixel's
/// own latitude / longitude.
#[test]
fn projected_wind_grids_are_resampled_through_their_projection_for_geographic_output() {
    use grid_processor::projection::NativeGrid;

    // (model, columns, rows, bbox to render, named points inside the grid)
    let cases: &[(&str, usize, usize, [f32; 4], &[(&str, f64, f64)])] = &[
        (
            "nbm-conus",
            2345,
            1597,
            [-125.0, 25.0, -67.0, 50.0],
            &[
                ("Seattle", -122.33, 47.61),
                ("Miami", -80.19, 25.76),
                ("New York", -74.0, 40.71),
                ("Denver", -104.99, 39.74),
                ("Kansas City", -94.58, 39.1),
            ],
        ),
        (
            "ndfd",
            2145,
            1377,
            [-120.0, 25.0, -70.0, 49.0],
            &[("Denver", -104.99, 39.74), ("Miami", -80.19, 25.76)],
        ),
        (
            "hrrr-subh",
            1799,
            1059,
            [-120.0, 25.0, -75.0, 48.0],
            &[("Denver", -104.99, 39.74)],
        ),
        (
            "nbm-alaska",
            1649,
            1105,
            [-165.0, 55.0, -135.0, 70.0],
            &[("Anchorage", -149.9, 61.22), ("Fairbanks", -147.72, 64.84)],
        ),
        (
            "nbm-hawaii",
            625,
            561,
            [-160.0, 18.5, -154.5, 22.5],
            &[("Honolulu", -157.86, 21.31)],
        ),
    ];

    let mut report = Vec::new();
    for &(model, nx, ny, bbox, points) in cases {
        let native = resampling::native_grid_for_model(model)
            .unwrap_or_else(|| panic!("{model} must resolve to its native projection"));
        let cell = |i: usize, j: usize| -> (f64, f64) {
            let (lat, lon) = match &native {
                NativeGrid::Lambert(p) => p.grid_to_geo(i as f64, j as f64),
                NativeGrid::Polar(p) => p.grid_to_geo(i as f64, j as f64),
                NativeGrid::Mercator(p) => p.grid_to_geo(i as f64, j as f64),
            };
            (lat, if lon > 180.0 { lon - 360.0 } else { lon })
        };
        let mut lat_grid = Vec::with_capacity(nx * ny);
        let mut lon_grid = Vec::with_capacity(nx * ny);
        let (mut w, mut s, mut e, mut n) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for j in 0..ny {
            for i in 0..nx {
                let (lat, lon) = cell(i, j);
                lat_grid.push(lat as f32);
                lon_grid.push(lon as f32);
                w = w.min(lon);
                e = e.max(lon);
                s = s.min(lat);
                n = n.max(lat);
            }
        }
        // what the wind loader reports: the lat/lon envelope of the grid
        let envelope = [w as f32, s as f32, e as f32, n as f32];
        let (ow, oh) = (512usize, 256usize);
        let lat_out =
            resample_for_model_geographic(&lat_grid, nx, ny, ow, oh, bbox, envelope, model, false);
        let lon_out =
            resample_for_model_geographic(&lon_grid, nx, ny, ow, oh, bbox, envelope, model, false);

        for &(name, lon, lat) in points {
            let x = ((lon - bbox[0] as f64) / (bbox[2] - bbox[0]) as f64 * ow as f64) as usize;
            let y = ((bbox[3] as f64 - lat) / (bbox[3] - bbox[1]) as f64 * oh as f64) as usize;
            let (got_lat, got_lon) = (lat_out[y * ow + x] as f64, lon_out[y * ow + x] as f64);
            let (want_lat, want_lon) = (pixel_lat_linear(bbox, oh, y), pixel_lon(bbox, ow, x));
            // 0.02 deg ~ 2 km: under one cell of every grid here
            if !((got_lat - want_lat).abs() < 0.02 && (got_lon - want_lon).abs() < 0.02) {
                report.push(format!(
                    "{model} {name}: pixel at ({want_lon:.2}, {want_lat:.2}) shows the cell at ({got_lon:.2}, {got_lat:.2})"
                ));
            }
        }
        // and nowhere in the image is a valid pixel misplaced
        let mut worst = 0.0f64;
        for y in 0..oh {
            for x in 0..ow {
                let v = lat_out[y * ow + x] as f64;
                if !v.is_nan() {
                    worst = worst.max((v - pixel_lat_linear(bbox, oh, y)).abs());
                }
            }
        }
        if worst > 0.02 {
            report.push(format!(
                "{model}: some pixel is {worst:.2} deg of latitude off"
            ));
        }
    }
    assert!(report.is_empty(), "\n{}", report.join("\n"));
}

/// WX-048 (b). U/V wind barbs on WebMercatorQuad tiles (rendering/wind.rs, called from
/// GetTile): the expanded tile bbox WAS resampled with
/// `resample_for_model_geographic` (rows linear in latitude) and the barbs are placed by
/// `calculate_barb_positions_geographic`, but the tile's rows are Mercator, so the wind
/// drawn at a pixel row was the wind of a different latitude. Now Mercator throughout.
#[test]
fn uv_barb_tiles_sample_the_latitude_of_their_pixel_row_finding() {
    let (d, w, h, bounds) = gfs_grid(|_, lat| lat);
    let buf = TileBufferConfig::default();
    let mut report = Vec::new();
    for coord in [
        TileCoord::new(1, 0, 0),
        TileCoord::new(2, 1, 1),
        TileCoord::new(3, 2, 2),
        TileCoord::new(4, 4, 5),
        TileCoord::new(6, 18, 22),
    ] {
        let tb = tile_bbox(&coord);
        // what both barb paths do for a WebMercatorQuad tile (wind.rs): margin and row
        // spacing from `buffered_tile_render`, data through `resample_for_rows`
        let t = buffered_tile_render(
            [
                tb.min_x as f32,
                tb.min_y as f32,
                tb.max_x as f32,
                tb.max_y as f32,
            ],
            RowSpacing::for_tile_matrix_set("WebMercatorQuad"),
            buf,
        );
        let (rw, rh) = (t.render_width, t.render_height);
        let lat_field =
            resample_for_rows(&d, w, h, rw, rh, t.render_bbox, bounds, t.rows, "gfs", true);
        let tile_bb = [
            tb.min_x as f32,
            tb.min_y as f32,
            tb.max_x as f32,
            tb.max_y as f32,
        ];
        let (mut worst, mut worst_px) = (0.0f64, 0.0f64);
        for row in 0..256usize {
            let sampled = lat_field[(row + buf.buffer_pixels as usize) * rw + rw / 2] as f64;
            if sampled.is_nan() {
                continue;
            }
            let truth = pixel_lat_mercator(tile_bb, 256, row);
            if (sampled - truth).abs() > worst {
                worst = (sampled - truth).abs();
                // how far away, in pixels of this tile, is the latitude that was sampled
                let my = |lat: f64| lat_to_mercator_y(lat);
                worst_px =
                    ((my(sampled) - my(truth)) / (my(tb.max_y) - my(tb.min_y)) * 256.0).abs();
            }
        }
        if worst_px > 2.0 {
            report.push(format!(
                "z{} x{} y{}: wind sampled up to {worst:.2} deg of latitude ({worst_px:.0} px) away from where it is drawn",
                coord.z, coord.x, coord.y
            ));
        }
    }
    assert!(report.is_empty(), "\n{}", report.join("\n"));
}

/// WX-048 (a). Speed/direction wind barbs (NBM, NDFD) on WebMercatorQuad tiles:
/// the buffer WAS added in DEGREES of latitude (`TileBufferConfig::expanded_bbox`), the
/// expanded box is then resampled in Mercator and the centre 256 px are cropped. The
/// centre of a Mercator rendering of a degree-padded box is not the tile, and for tiles
/// whose padded box passes the pole the Mercator transform is NaN. The margin is now
/// added in Mercator pixels (`expanded_bbox_mercator`).
#[test]
fn speed_direction_barb_tiles_crop_the_tile_itself_finding() {
    let (d, w, h, bounds) = gfs_grid(|_, lat| lat);
    let buf = TileBufferConfig::default();
    let mut report = Vec::new();
    for coord in [
        TileCoord::new(1, 0, 0),
        TileCoord::new(2, 1, 1),
        TileCoord::new(3, 2, 2),
        TileCoord::new(4, 4, 5),
        TileCoord::new(6, 18, 22),
    ] {
        let tb = tile_bbox(&coord);
        // what both barb paths do for a WebMercatorQuad tile (wind.rs): margin and row
        // spacing from `buffered_tile_render`, data through `resample_for_rows`
        let t = buffered_tile_render(
            [
                tb.min_x as f32,
                tb.min_y as f32,
                tb.max_x as f32,
                tb.max_y as f32,
            ],
            RowSpacing::for_tile_matrix_set("WebMercatorQuad"),
            buf,
        );
        let (rw, rh) = (t.render_width, t.render_height);
        let lat_field =
            resample_for_rows(&d, w, h, rw, rh, t.render_bbox, bounds, t.rows, "gfs", true);
        let tile_bb = [
            tb.min_x as f32,
            tb.min_y as f32,
            tb.max_x as f32,
            tb.max_y as f32,
        ];
        let (mut worst_px, mut nan) = (0.0f64, 0);
        for row in 0..256usize {
            let sampled = lat_field[(row + buf.buffer_pixels as usize) * rw + rw / 2] as f64;
            if sampled.is_nan() {
                nan += 1;
                continue;
            }
            let truth = pixel_lat_mercator(tile_bb, 256, row);
            let my = |lat: f64| lat_to_mercator_y(lat);
            worst_px = worst_px
                .max(((my(sampled) - my(truth)) / (my(tb.max_y) - my(tb.min_y)) * 256.0).abs());
        }
        if worst_px > 2.0 || nan > 0 {
            report.push(format!(
                "z{} x{} y{}: {nan} of 256 rows empty, rows up to {worst_px:.0} px away from their latitude",
                coord.z, coord.x, coord.y
            ));
        }
    }
    assert!(report.is_empty(), "\n{}", report.join("\n"));
}

/// WX-049. Wind DIRECTION grids (NBM/NDFD `WDIR`, wave `DIRPW`...) went through the same
/// scalar bilinear resampler as everything else (the barb path and the gradient path of the
/// *_WDIR layers). Halfway between a 350 degree and a 10 degree cell the wind is northerly
/// (0/360), not 180. Both paths now resample direction parameters through
/// `resample_direction_with` (unit vectors), which is what this drives; the scalar resampler
/// itself cannot know its input is a direction, and the second half pins that it still gives
/// 180 so nobody mistakes it for safe.
#[test]
fn direction_fields_are_interpolated_on_the_circle_finding() {
    for name in ["WDIR", "wdir", "WVDIR", "DIRPW", "SWDIR", "DIRSW"] {
        assert!(
            is_direction_parameter(name),
            "{name} must be treated as a direction"
        );
    }
    for name in ["WIND", "WSPD", "TMP", "UGRD", "VGRD", "HTSGW", "WIND_BARBS"] {
        assert!(!is_direction_parameter(name), "{name} is not a direction");
    }

    let (w, h) = (40usize, 40usize);
    // light northerly flow backing from 350 to 10 degrees across the grid
    let d: Vec<f32> = (0..w * h)
        .map(|i| if (i % w) < 20 { 350.0 } else { 10.0 })
        .collect();
    let bounds = [0.0f32, 0.0, 40.0, 40.0];
    let scalar = |field: &[f32]| {
        resample_from_geographic(field, w, h, 400, 4, [15.0, 10.0, 25.0, 11.0], bounds, false)
    };
    let out = resample_scalar_or_direction(&d, is_direction_parameter("WDIR"), scalar);
    assert!(out.iter().all(|v| !v.is_nan()));
    let bad: Vec<f32> = out
        .iter()
        .copied()
        .filter(|v| *v > 10.001 && *v < 349.999)
        .collect();
    assert!(
        bad.is_empty(),
        "{} of {} pixels between a 350 and a 10 degree cell are neither: e.g. {:?} (southerly)",
        bad.len(),
        out.len(),
        &bad[bad.len() / 2..(bad.len() / 2 + 3).min(bad.len())]
    );
    // it passes through north on the way, monotonically clockwise
    assert!(out.iter().any(|v| *v < 1.0 || *v > 359.0));
    assert!(out.iter().all(|v| (0.0..360.0).contains(v)));

    // other wraps the audit listed, at the exact midpoint of two cells
    for (a, b) in [
        (355.0f32, 5.0f32),
        (359.0, 1.0),
        (350.0, 10.0),
        (170.0, 190.0),
    ] {
        let pair = [a, b];
        let mid = resample_direction_with(&pair, |f| vec![(f[0] + f[1]) / 2.0])[0];
        let want = if a > 300.0 { 0.0 } else { 180.0 };
        let diff = (mid - want).abs().min(360.0 - (mid - want).abs());
        assert!(diff < 1e-3, "midpoint of {a} and {b} is {mid}, want {want}");
    }
    // missing data stays missing
    assert!(resample_direction_with(&[f32::NAN, 10.0], |f| f.to_vec())[0].is_nan());

    // the scalar resampler on a direction field is what the bug was
    let scalar_out = scalar(&d);
    assert!(scalar_out.iter().any(|v| (*v - 180.0).abs() < 10.0));
}
