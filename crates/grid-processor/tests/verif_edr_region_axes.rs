//! Verification audit (area `edr-spec`): where does the EDR service say a grid cell is?
//!
//! `ZarrGridProcessor::read_region` on a regular lat/lon grid returns
//!   * the requested box grown by a 2-cell interpolation buffer (zarr.rs `read_region`), and
//!   * a `GridRegion.bbox` that runs from the region's FIRST grid point (zarr.rs
//!     `assemble_region`: `grid_bbox.min_lon + min_col * res_x`), i.e. region column `i` is the
//!     grid point at `region.bbox.min_lon + i * res` -- the convention documented in
//!     docs/latlon-point-reads.md ("the stored bbox runs from the first grid point to the last").
//!
//! The EDR handlers turn a region into CoverageJSON axes with two other formulas:
//!   * /area   (services/edr-api/src/handlers/area.rs:1050-1055) and
//!     /radius (services/edr-api/src/handlers/radius.rs:681-686, and the mask at :735-740):
//!       x_i = region.bbox.min_lon + (i + 0.5) * res,  y_j = region.bbox.max_lat - (j + 0.5) * res
//!   * /cube   (services/edr-api/src/handlers/cube.rs:537-547):
//!       x: start = request.west, stop = request.east, num = region.width
//!       y: start = request.north, stop = request.south, num = region.height
//!
//! These tests read a synthetic grid whose every value encodes its own (col, row), so the true
//! longitude/latitude of each returned value is known, and compare.
//!
//! `ok_*` = verified property; `f_edr_NN_*` = evidence for finding F-EDR-NN (fails on purpose).
//!
//! Run: `cargo test -p grid-processor -j 3 --test verif_edr_region_axes -- --test-threads=4`

use std::sync::Arc;

use grid_processor::{
    BoundingBox, GridProcessor, GridProcessorConfig, GridRegion, ZarrGridProcessor,
};
use zarrs::array::{ArrayBuilder, DataType, FillValue};
use zarrs::array_subset::ArraySubset;
use zarrs_filesystem::FilesystemStore;

/// A 0.25 degree grid like a GFS subset: points at -110, -109.75, .. -90 and 50, 49.75, .. 30
/// (row 0 = north, the default row origin).
const WEST: f64 = -110.0;
const EAST: f64 = -90.0;
const SOUTH: f64 = 30.0;
const NORTH: f64 = 50.0;
const RES: f64 = 0.25;
const W: usize = 81;
const H: usize = 81;

fn true_lon(col: usize) -> f64 {
    WEST + col as f64 * RES
}
fn true_lat(row: usize) -> f64 {
    NORTH - row as f64 * RES
}

/// value = col * 1000 + row
fn decode(value: f32) -> (usize, usize) {
    let v = value.round() as usize;
    (v / 1000, v % 1000)
}

async fn open_grid() -> (tempfile::TempDir, ZarrGridProcessor<FilesystemStore>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grid.zarr");
    std::fs::create_dir_all(&path).unwrap();
    let store = Arc::new(FilesystemStore::new(&path).unwrap());
    let array = ArrayBuilder::new(
        vec![H as u64, W as u64],
        DataType::Float32,
        vec![32u64, 32u64].try_into().unwrap(),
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

/// The request: a 1 x 1 degree box, corners on grid points.
fn request() -> BoundingBox {
    BoundingBox::new(-100.0, 40.0, -99.0, 41.0)
}

async fn read() -> (
    tempfile::TempDir,
    ZarrGridProcessor<FilesystemStore>,
    GridRegion,
) {
    let (dir, processor) = open_grid().await;
    let region = processor.read_region(&request()).await.unwrap();
    (dir, processor, region)
}

#[tokio::test]
async fn ok_the_grid_is_where_the_test_says_it_is() {
    let (_dir, processor, region) = read().await;
    let (res_x, res_y) = processor.metadata().resolution();
    assert!((res_x - RES).abs() < 1e-12 && (res_y - RES).abs() < 1e-12);
    // a point read at a grid point returns that point's value
    let v = processor.read_point(-100.0, 40.0).await.unwrap().unwrap();
    assert_eq!(decode(v), (40, 40));
    assert_eq!((true_lon(40), true_lat(40)), (-100.0, 40.0));

    // the region: rows north to south, columns west to east, value (i, j) at index j*w+i
    assert_eq!(region.data.len(), region.width * region.height);
    let (c0, r0) = decode(region.data[0]);
    for j in 0..region.height {
        for i in 0..region.width {
            assert_eq!(decode(region.data[j * region.width + i]), (c0 + i, r0 + j));
        }
    }
    // and region column i IS the grid point at region.bbox.min_lon + i * res
    for i in 0..region.width {
        let (col, _) = decode(region.data[i]);
        assert!(
            (region.bbox.min_lon + i as f64 * region.resolution.0 - true_lon(col)).abs() < 1e-9
        );
    }
    for j in 0..region.height {
        let (_, row) = decode(region.data[j * region.width]);
        assert!(
            (region.bbox.max_lat - j as f64 * region.resolution.1 - true_lat(row)).abs() < 1e-9
        );
    }
}

/// /area and /radius CoverageJSON axes on a regular lat/lon grid (GFS, MRMS, ...).
#[tokio::test]
async fn f_edr_15_area_and_radius_axes_put_each_value_at_its_own_grid_point() {
    let (_dir, processor, region) = read().await;

    // WX-063: the handlers now label a region read from a lat/lon grid with
    // `edr_api::handlers::RegionGeometry::grid_points(..)`: column i at `bbox.min_lon + i * res`,
    // row j at `bbox.max_lat - j * res` (they used `(i + 0.5)`, the convention of a RESAMPLED
    // region). This crate cannot call edr-api, so the formula is repeated here; the handlers' own
    // code is run against the real reader in `services/edr-api/tests/verif_edr_region_axes.rs`.
    let x_values: Vec<f64> = (0..region.width)
        .map(|i| region.bbox.min_lon + i as f64 * region.resolution.0)
        .collect();
    let y_values: Vec<f64> = (0..region.height)
        .map(|j| region.bbox.max_lat - j as f64 * region.resolution.1)
        .collect();

    let mut worst = (0.0f64, 0.0f64);
    for j in 0..region.height {
        for i in 0..region.width {
            let (col, row) = decode(region.data[j * region.width + i]);
            worst.0 = worst.0.max((x_values[i] - true_lon(col)).abs());
            worst.1 = worst.1.max((y_values[j] - true_lat(row)).abs());
        }
    }

    // what the service itself answers at the coordinates it printed for cell (0, 0)
    let at_label = processor
        .read_point(x_values[0], y_values[0])
        .await
        .unwrap()
        .unwrap();
    let cell = region.data[0];

    assert!(
        worst.0 < 1e-6 && worst.1 < 1e-6,
        "/area axis labels are off by {} deg in longitude and {} deg in latitude ({} and {} \
         cells; ~{:.1} km north-south). Cell (0,0) holds {cell} (grid col,row {:?}, true position \
         {}, {}) but is labelled x={}, y={}; /position at that label answers {at_label}",
        worst.0,
        worst.1,
        worst.0 / RES,
        worst.1 / RES,
        worst.1 * 111.2,
        decode(cell),
        true_lon(decode(cell).0),
        true_lat(decode(cell).1),
        x_values[0],
        y_values[0],
    );
}

/// /cube CoverageJSON axes: the request's box stretched over however many cells were read.
#[tokio::test]
async fn f_edr_16_cube_axes_put_each_value_at_its_own_grid_point() {
    let (_dir, _processor, region) = read().await;
    let bbox = request();

    // WX-064: the handler no longer stretches the request box over whatever was read. It cuts
    // the region to the grid points inside the box (`edr_api::handlers::cube::crop_to_box`) and
    // writes Regular axes from the first kept point to the last (`cube_axis_ends`). This crate
    // cannot call edr-api, so the same selection is repeated here; the handler's own functions
    // are run against the real reader in services/edr-api/tests/verif_edr_region_axes.rs.
    let eps = 1e-9;
    let cols: Vec<usize> = (0..region.width)
        .filter(|&i| {
            let lon = region.bbox.min_lon + i as f64 * region.resolution.0;
            lon >= bbox.min_lon - eps && lon <= bbox.max_lon + eps
        })
        .collect();
    let rows: Vec<usize> = (0..region.height)
        .filter(|&j| {
            let lat = region.bbox.max_lat - j as f64 * region.resolution.1;
            lat >= bbox.min_lat - eps && lat <= bbox.max_lat + eps
        })
        .collect();
    let region = GridRegion::new(
        rows.iter()
            .flat_map(|&j| cols.iter().map(move |&i| (i, j)))
            .map(|(i, j)| region.data[j * region.width + i])
            .collect(),
        cols.len(),
        rows.len(),
        BoundingBox::new(
            region.bbox.min_lon + cols[0] as f64 * region.resolution.0,
            0.0,
            0.0,
            region.bbox.max_lat - rows[0] as f64 * region.resolution.1,
        ),
        region.resolution,
    );
    assert_eq!((region.width, region.height), (5, 5));
    let x_stop = region.bbox.min_lon + (region.width - 1) as f64 * region.resolution.0;
    let y_stop = region.bbox.max_lat - (region.height - 1) as f64 * region.resolution.1;

    // Regular axes start/stop/num, expanded as CoverageJSON 9.6.1.1 says
    // (and as edr-protocol's geojson.rs get_axis_float_values does)
    let linspace = |start: f64, stop: f64, num: usize| -> Vec<f64> {
        if num <= 1 {
            return vec![start];
        }
        let step = (stop - start) / (num - 1) as f64;
        (0..num).map(|i| start + step * i as f64).collect()
    };
    let x_values = linspace(region.bbox.min_lon, x_stop, region.width);
    let y_values = linspace(region.bbox.max_lat, y_stop, region.height);

    let mut worst = (0.0f64, 0.0f64);
    for j in 0..region.height {
        for i in 0..region.width {
            let (col, row) = decode(region.data[j * region.width + i]);
            worst.0 = worst.0.max((x_values[i] - true_lon(col)).abs());
            worst.1 = worst.1.max((y_values[j] - true_lat(row)).abs());
        }
    }
    let (c0, r0) = decode(region.data[0]);
    let (c1, r1) = decode(region.data[region.data.len() - 1]);
    assert!(
        worst.0 < 1e-6 && worst.1 < 1e-6,
        "/cube?bbox=-100,40,-99,41 returns a {}x{} grid that really spans lon {}..{} and lat \
         {}..{} (the request plus the reader's 2-cell buffer) but labels it x: start=-100 \
         stop=-99, y: start=41 stop=40: a spacing of {:.4} deg instead of {RES}; values are up to \
         {} deg lon / {} deg lat (~{:.0} km) from where the document says they are",
        region.width,
        region.height,
        true_lon(c0),
        true_lon(c1),
        true_lat(r0),
        true_lat(r1),
        x_values[1] - x_values[0],
        worst.0,
        worst.1,
        worst.1 * 111.2,
    );
}

/// The /area handler skips masking for a rectangular polygon with the comment "read_region
/// already returned data clipped to the bbox" (area.rs:1111-1118). It is not clipped: it is the
/// box plus the interpolation buffer. Harmless by itself (more cells than asked for, each with
/// coordinates) but it is why the cube axes above cannot be the request's box.
#[tokio::test]
async fn ok_region_is_the_request_plus_a_two_cell_buffer() {
    let (_dir, _processor, region) = read().await;
    // 1 degree at 0.25 = 5 points, + 2 on each side
    assert_eq!((region.width, region.height), (9, 9));
    assert!((region.bbox.min_lon - (-100.5)).abs() < 1e-9);
    assert!((region.bbox.max_lat - 41.5).abs() < 1e-9);
}
