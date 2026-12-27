//! WX-063 / WX-064 (F-EDR-15, F-MET-12, F-EDR-16): the coordinates the EDR handlers print for a
//! cell of a regular lat/lon grid are the coordinates of the grid point the value belongs to.
//!
//! A synthetic, deliberately ASYMMETRIC grid (41 x 13 points, 0.25 degree in longitude, 0.5
//! degree in latitude) whose every value encodes its own (col, row) is written as Zarr and read
//! with the real `ZarrGridProcessor::read_region`. The region is then labelled with the
//! handlers' own code (`handlers::RegionGeometry`, used by /area, /radius and /cube) and each
//! label is compared with where the value really is.
//!
//! Run: `cx test -p edr-api --test verif_edr_region_axes`

use std::sync::Arc;

use edr_api::handlers::cube::{crop_to_box, cube_axis_ends};
use edr_api::handlers::radius::mask_to_circles;
use edr_api::handlers::{CellRegistration, RegionGeometry};
use edr_protocol::queries::{DistanceUnit, RadiusQuery};
use grid_processor::{
    BoundingBox, GridProcessor, GridProcessorConfig, GridRegion, RowOrigin, ZarrGridProcessor,
};
use zarrs::array::{ArrayBuilder, DataType, FillValue};
use zarrs::array_subset::ArraySubset;
use zarrs_filesystem::FilesystemStore;

/// Points at lon -110, -109.75, .. -100 (41) and lat 50, 49.5, .. 44 (13); row 0 = north.
const WEST: f64 = -110.0;
const EAST: f64 = -100.0;
const SOUTH: f64 = 44.0;
const NORTH: f64 = 50.0;
const RES_X: f64 = 0.25;
const RES_Y: f64 = 0.5;
const W: usize = 41;
const H: usize = 13;

fn true_lon(col: usize) -> f64 {
    WEST + col as f64 * RES_X
}
fn true_lat(row: usize) -> f64 {
    NORTH - row as f64 * RES_Y
}
/// value = col * 1000 + row
fn decode(value: f32) -> (usize, usize) {
    let v = value.round() as usize;
    (v / 1000, v % 1000)
}

fn open_grid() -> (tempfile::TempDir, ZarrGridProcessor<FilesystemStore>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grid.zarr");
    std::fs::create_dir_all(&path).unwrap();
    let store = Arc::new(FilesystemStore::new(&path).unwrap());
    let array = ArrayBuilder::new(
        vec![H as u64, W as u64],
        DataType::Float32,
        vec![8u64, 16u64].try_into().unwrap(),
        FillValue::from(f32::NAN),
    )
    .attributes({
        let mut attrs = serde_json::Map::new();
        attrs.insert("model".into(), serde_json::json!("test"));
        attrs.insert("parameter".into(), serde_json::json!("TEST_VAR"));
        attrs.insert("level".into(), serde_json::json!("surface"));
        attrs.insert("units".into(), serde_json::json!("units"));
        attrs.insert(
            "reference_time".into(),
            serde_json::json!("2026-12-01T00:00:00Z"),
        );
        attrs.insert("forecast_hour".into(), serde_json::json!(0));
        // first grid point to last grid point
        attrs.insert("bbox".into(), serde_json::json!([WEST, SOUTH, EAST, NORTH]));
        attrs
    })
    .build(store.clone(), "/")
    .unwrap();
    array.store_metadata().unwrap();
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            data.push((col * 1000 + row) as f32);
        }
    }
    let subset = ArraySubset::new_with_start_shape(vec![0, 0], vec![H as u64, W as u64]).unwrap();
    array.store_array_subset_elements(&subset, &data).unwrap();

    let store = FilesystemStore::new(&path).unwrap();
    let processor = ZarrGridProcessor::open(store, "/", GridProcessorConfig::default()).unwrap();
    (dir, processor)
}

/// A 2 x 2 degree box with its corners on grid points: 9 columns x 5 rows of points.
fn request() -> BoundingBox {
    BoundingBox::new(-106.0, 46.0, -104.0, 48.0)
}

async fn read() -> (tempfile::TempDir, GridRegion, RegionGeometry) {
    let (dir, processor) = open_grid();
    let (res_x, res_y) = processor.metadata().resolution();
    assert!((res_x - RES_X).abs() < 1e-12 && (res_y - RES_Y).abs() < 1e-12);
    let region = processor.read_region(&request()).await.unwrap();
    // how /area and /radius describe a region read from a lat/lon grid
    let geometry = RegionGeometry::grid_points(processor.metadata().row_origin);
    assert_eq!(geometry.row_origin, RowOrigin::North);
    (dir, region, geometry)
}

fn worst_label_error(region: &GridRegion, x: &[f64], y: &[f64]) -> (f64, f64) {
    assert_eq!((x.len(), y.len()), (region.width, region.height));
    let mut worst = (0.0f64, 0.0f64);
    for j in 0..region.height {
        for i in 0..region.width {
            let (col, row) = decode(region.data[j * region.width + i]);
            worst.0 = worst.0.max((x[i] - true_lon(col)).abs());
            worst.1 = worst.1.max((y[j] - true_lat(row)).abs());
        }
    }
    worst
}

/// /area and /radius: the x / y axes are the grid points' own coordinates.
#[tokio::test]
async fn f_edr_15_area_and_radius_axes_put_each_value_at_its_own_grid_point() {
    let (_dir, region, geometry) = read().await;
    assert!(region.width > 9 && region.height > 5, "request plus buffer");
    let (x, y) = geometry.axes(&region);
    let worst = worst_label_error(&region, &x, &y);
    assert!(
        worst.0 < 1e-9 && worst.1 < 1e-9,
        "axis labels are off by {} deg lon ({} cells) and {} deg lat ({} cells)",
        worst.0,
        worst.0 / RES_X,
        worst.1,
        worst.1 / RES_Y
    );

    // the old arithmetic, kept here as the thing that must NOT come back: half a cell off
    let old = RegionGeometry {
        registration: CellRegistration::CellEdge,
        row_origin: RowOrigin::North,
    };
    let (ox, oy) = old.axes(&region);
    let was = worst_label_error(&region, &ox, &oy);
    assert!((was.0 - RES_X / 2.0).abs() < 1e-9 && (was.1 - RES_Y / 2.0).abs() < 1e-9);
}

/// The image of a lat/lon region covers the outer edge of its cells: half a cell out from the
/// first and last grid points (X-EDR-BBox), so pixel centres are grid points.
#[tokio::test]
async fn f_edr_15_png_extent_is_centred_on_the_grid_points() {
    let (_dir, region, geometry) = read().await;
    let [west, south, east, north] = geometry.outer_edges(&region);
    let (c0, r0) = decode(region.data[0]);
    let (c1, r1) = decode(region.data[region.data.len() - 1]);
    assert!((west - (true_lon(c0) - RES_X / 2.0)).abs() < 1e-9);
    assert!((east - (true_lon(c1) + RES_X / 2.0)).abs() < 1e-9);
    assert!((north - (true_lat(r0) + RES_Y / 2.0)).abs() < 1e-9);
    assert!((south - (true_lat(r1) - RES_Y / 2.0)).abs() < 1e-9);
    // pixel (i, j) of a width x height image over that extent is centred on its grid point
    let px = (east - west) / region.width as f64;
    let py = (north - south) / region.height as f64;
    assert!((west + 0.5 * px - true_lon(c0)).abs() < 1e-9);
    assert!((north - 0.5 * py - true_lat(r0)).abs() < 1e-9);
}

/// /radius: a circle smaller than a cell, centred on a grid point, keeps exactly that point's
/// value (it used to keep nothing, or with a larger radius the wrong neighbours).
#[tokio::test]
async fn f_edr_15_a_small_circle_on_a_grid_point_keeps_that_point() {
    let (_dir, region, geometry) = read().await;
    // grid point (col 20, row 6) = (-105.0, 47.0)
    let circle = RadiusQuery::new(-105.0, 47.0, 5.0, DistanceUnit::Kilometers);
    let kept: Vec<f32> = mask_to_circles(&region, geometry, &[circle])
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(decode(kept[0]), (20, 6));
}

/// Rows stored south to north: row 0 is the southern row, on its grid point.
#[test]
fn a_south_origin_region_is_labelled_from_its_southern_row() {
    // as `assemble_region` builds it: bbox.min_lat = first (southern) row, height * res tall
    let region = GridRegion::new(
        vec![0.0; 6],
        3,
        2,
        BoundingBox::new(10.0, 40.0, 10.75, 41.0),
        (0.25, 0.5),
    );
    let (x, y) = RegionGeometry::grid_points(RowOrigin::South).axes(&region);
    assert_eq!(x, vec![10.0, 10.25, 10.5]);
    assert_eq!(y, vec![40.0, 40.5]);
    // a resampled region keeps the cell-centre reading
    let (x, y) = RegionGeometry::resampled().axes(&region);
    assert_eq!(x, vec![10.125, 10.375, 10.625]);
    assert_eq!(y, vec![40.75, 40.25]);
}

/// /cube: the region that was read is the request plus the reader's buffer. The handler cuts it
/// back to the grid points inside the request box and takes the axes from those points
/// (first point, last point, count), so `start/stop/num` reproduce every point's coordinates.
#[tokio::test]
async fn f_edr_16_cube_axes_put_each_value_at_its_own_grid_point() {
    let (_dir, region, geometry) = read().await;
    let bbox = request();
    let cut = crop_to_box(&region, geometry, &bbox);
    assert_eq!((cut.width, cut.height), (9, 5), "points inside the box");

    // what the handler writes: Regular axes start/stop/num, expanded as CoverageJSON 9.6.1.1
    let ((x_start, x_stop), (y_start, y_stop)) = cube_axis_ends(&cut, geometry, 9, 5);
    let linspace = |start: f64, stop: f64, num: usize| -> Vec<f64> {
        if num <= 1 {
            return vec![start];
        }
        let step = (stop - start) / (num - 1) as f64;
        (0..num).map(|i| start + step * i as f64).collect()
    };
    let x_axis = linspace(x_start, x_stop, 9);
    let y_axis = linspace(y_start, y_stop, 5);
    let worst = worst_label_error(&cut, &x_axis, &y_axis);
    assert!(worst.0 < 1e-9 && worst.1 < 1e-9, "{worst:?}");
    assert_eq!((x_axis[0], x_axis[8]), (-106.0, -104.0));
    assert_eq!((y_axis[0], y_axis[4]), (48.0, 46.0));
    // every value kept is a point inside the request
    for v in &cut.data {
        let (col, row) = decode(*v);
        assert!((-106.0..=-104.0).contains(&true_lon(col)));
        assert!((46.0..=48.0).contains(&true_lat(row)));
    }

    // a box that misses the region: empty, not a panic
    let none = crop_to_box(&region, geometry, &BoundingBox::new(10.0, 10.0, 11.0, 11.0));
    assert_eq!((none.width, none.height, none.data.len()), (0, 0, 0));
}

/// A region of a 0-360 grid (GFS) answers a -180..180 box: matched by whole turns, and the
/// result is in the box's convention. A resampled (cell-edge) region is cut by cell centres.
#[test]
fn f_edr_16_crop_matches_a_0_360_region_to_a_west_longitude_box() {
    // points at 259.5, 259.75, .. 261.5 (9) x 41.5, 41.25, .. 39.5 (9): -100.5 .. -98.5
    let (w, h) = (9usize, 9usize);
    let data: Vec<f32> = (0..h)
        .flat_map(|row| (0..w).map(move |col| (col * 1000 + row) as f32))
        .collect();
    let region = GridRegion::new(
        data,
        w,
        h,
        BoundingBox::new(259.5, 41.5 - 9.0 * 0.25, 259.5 + 9.0 * 0.25, 41.5),
        (0.25, 0.25),
    );
    let geometry = RegionGeometry::grid_points(RowOrigin::North);
    let cut = crop_to_box(
        &region,
        geometry,
        &BoundingBox::new(-100.0, 40.0, -99.0, 41.0),
    );
    assert_eq!((cut.width, cut.height), (5, 5));
    assert_eq!(decode(cut.data[0]), (2, 2));
    let ((x0, x1), (y0, y1)) = cube_axis_ends(&cut, geometry, 5, 5);
    assert!(
        (x0 + 100.0).abs() < 1e-9 && (x1 + 99.0).abs() < 1e-9,
        "{x0} {x1}"
    );
    assert!(
        (y0 - 41.0).abs() < 1e-9 && (y1 - 40.0).abs() < 1e-9,
        "{y0} {y1}"
    );

    // cell-edge region over 0..4 x 0..2 with 1 degree cells: centres 0.5, 1.5, 2.5, 3.5
    let resampled = GridRegion::new(
        (0..8).map(|v| v as f32).collect(),
        4,
        2,
        BoundingBox::new(0.0, 0.0, 4.0, 2.0),
        (1.0, 1.0),
    );
    let edge = RegionGeometry::resampled();
    let cut = crop_to_box(&resampled, edge, &BoundingBox::new(1.0, 0.0, 3.0, 1.0));
    assert_eq!((cut.width, cut.height), (2, 1));
    assert_eq!(cut.data, vec![5.0, 6.0]); // southern row, columns 1 and 2
    assert_eq!(edge.axes(&cut), (vec![1.5, 2.5], vec![0.5]));
    // one output sample: a degenerate axis, not start != stop with num = 1
    assert_eq!(cube_axis_ends(&cut, edge, 1, 1), ((1.5, 1.5), (0.5, 0.5)));
}

/// WX-073 (wave 2). A /cube box across the antimeridian arrives in extended notation
/// (170..190). Over a -180..180 grid the columns it wants are at both ends of the region; one
/// whole turn for the whole region kept one side only.
#[test]
fn a_box_across_the_antimeridian_takes_both_sides_of_a_minus180_180_grid() {
    // a global 1-degree grid, points at -179.5 .. 179.5 (360) x 2 rows; the value is the column
    let (w, h) = (360usize, 2usize);
    let data: Vec<f32> = (0..h).flat_map(|_| (0..w).map(|col| col as f32)).collect();
    let region = GridRegion::new(
        data,
        w,
        h,
        BoundingBox::new(-180.0, 50.0, 180.0, 52.0),
        (1.0, 1.0),
    );
    let geometry = RegionGeometry::resampled(); // cell centres at -179.5, -178.5, ...
    let cut = crop_to_box(
        &region,
        geometry,
        &BoundingBox::new(177.0, 50.0, 183.0, 52.0),
    );

    // 177.5, 178.5, 179.5 (columns 357..359) then 180.5, 181.5, 182.5 (columns 0..2)
    assert_eq!((cut.width, cut.height), (6, 2));
    assert_eq!(&cut.data[..6], &[357.0, 358.0, 359.0, 0.0, 1.0, 2.0]);
    assert_eq!(&cut.data[6..], &[357.0, 358.0, 359.0, 0.0, 1.0, 2.0]);
    // in the box's convention, east side first
    assert!((cut.bbox.min_lon - 177.0).abs() < 1e-9, "{:?}", cut.bbox);
    assert!((cut.bbox.max_lon - 183.0).abs() < 1e-9, "{:?}", cut.bbox);
    let ((x0, x1), _) = cube_axis_ends(&cut, geometry, 6, 2);
    assert!(
        (x0 - 177.5).abs() < 1e-9 && (x1 - 182.5).abs() < 1e-9,
        "{x0} {x1}"
    );

    // a regional grid does not go round: the two sides are not stitched, the longer one is kept
    let regional = GridRegion::new(
        (0..20).map(|c| c as f32).collect(),
        20,
        1,
        BoundingBox::new(-180.0, 50.0, -160.0, 51.0),
        (1.0, 1.0),
    );
    let cut = crop_to_box(
        &regional,
        geometry,
        &BoundingBox::new(170.0, 50.0, 185.0, 51.0),
    );
    assert_eq!(cut.width, 5);
    assert_eq!(cut.data, vec![0.0, 1.0, 2.0, 3.0, 4.0]);
    assert!((cut.bbox.min_lon - 180.0).abs() < 1e-9, "{:?}", cut.bbox);
}
