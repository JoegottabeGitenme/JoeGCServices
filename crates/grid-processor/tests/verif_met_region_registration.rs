//! Audit (area edr-met): where the cells of a lat/lon region read are, against where the EDR
//! area / radius / cube handlers say they are.
//!
//! ```text
//! cargo test -p grid-processor -j 3 --test verif_met_region_registration -- --test-threads=4
//! ```
//!
//! A lat/lon dataset's bbox runs from its FIRST grid point to its LAST (GFS 0..359.75 x -90..90
//! over 1440 x 721; see `GridMetadata::resolution`), and `read_point` places points accordingly.
//! `read_region` returns a `GridRegion` whose `bbox.min_lon` / `bbox.max_lat` are the coordinates
//! of its first column / row of POINTS. The EDR handlers then compute every cell's position as
//!
//! ```text
//! lon = region.bbox.min_lon + (col + 0.5) * region.resolution.0     // area.rs:1050, radius.rs:667
//! lat = region.bbox.max_lat - (row + 0.5) * region.resolution.1     // area.rs:1053, radius.rs:670
//! ```
//!
//! i.e. as if the bbox were the outer EDGE of the cells: half a cell east and half a cell south
//! of where the value belongs (0.125 degrees = 14 km on GFS). The same formula builds the x / y
//! axes of the CoverageJSON and positions the polygon and radius masks.
//!
//! `bug_*` FAILS today (finding F-MET-12 in `.verification/findings/edr-met.md`).

use std::sync::Arc;

use grid_processor::{BoundingBox, GridProcessor, GridProcessorConfig, ZarrGridProcessor};
use zarrs::array::{ArrayBuilder, DataType, FillValue};
use zarrs::array_subset::ArraySubset;
use zarrs_filesystem::FilesystemStore;

/// A plain Zarr V3 array with the attributes the reader needs (as `tests/zarr_roundtrip.rs`).
fn write_zarr_with_data(
    path: &std::path::Path,
    data: &[f32],
    width: usize,
    height: usize,
    chunk_size: usize,
    bbox: &BoundingBox,
) -> Result<(), Box<dyn std::error::Error>> {
    write_zarr_parameter(path, "TEST_VAR", data, width, height, chunk_size, bbox)
}

/// As [`write_zarr_with_data`], naming the parameter the array holds.
fn write_zarr_parameter(
    path: &std::path::Path,
    parameter: &str,
    data: &[f32],
    width: usize,
    height: usize,
    chunk_size: usize,
    bbox: &BoundingBox,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(path)?;
    let store = Arc::new(FilesystemStore::new(path)?);
    let array = ArrayBuilder::new(
        vec![height as u64, width as u64],
        DataType::Float32,
        vec![chunk_size as u64, chunk_size as u64].try_into()?,
        FillValue::from(f32::NAN),
    )
    .attributes({
        let mut attrs = serde_json::Map::new();
        attrs.insert("model".to_string(), serde_json::json!("test"));
        attrs.insert("parameter".to_string(), serde_json::json!(parameter));
        attrs.insert("level".to_string(), serde_json::json!("surface"));
        attrs.insert("units".to_string(), serde_json::json!("units"));
        attrs.insert(
            "reference_time".to_string(),
            serde_json::json!("2026-12-26T00:00:00Z"),
        );
        attrs.insert("forecast_hour".to_string(), serde_json::json!(0));
        attrs.insert(
            "bbox".to_string(),
            serde_json::json!([bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat]),
        );
        attrs
    })
    .build(store.clone(), "/")?;
    array.store_metadata()?;
    let subset = ArraySubset::new_with_start_shape(vec![0, 0], vec![height as u64, width as u64])?;
    array.store_array_subset_elements(&subset, data)?;
    Ok(())
}

/// A 9 x 7 grid of points at whole degrees: lon 10..18, lat 46 (row 0, north) .. 40. Each point
/// holds `lon * 100 + lat`, so a value says where it belongs.
fn field(lon: f64, lat: f64) -> f32 {
    (lon * 100.0 + lat) as f32
}

fn fixture(name: &str) -> ZarrGridProcessor<Arc<FilesystemStore>> {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    let (w, h) = (9usize, 7usize);
    let bbox = BoundingBox::new(10.0, 40.0, 18.0, 46.0); // first point .. last point
    let mut data = Vec::with_capacity(w * h);
    for row in 0..h {
        for col in 0..w {
            data.push(field(10.0 + col as f64, 46.0 - row as f64));
        }
    }
    write_zarr_with_data(&dir, &data, w, h, 4, &bbox).expect("write zarr");
    let store = Arc::new(FilesystemStore::new(&dir).expect("store"));
    ZarrGridProcessor::open(store, "/", GridProcessorConfig::default()).expect("open")
}

/// Point reads put a value on its own grid point (this is what the wgrib2 comparison in
/// `services/edr-api/tests/latlon_point_reads.rs` pins end to end).
#[tokio::test]
async fn a_point_read_at_a_grid_point_returns_that_points_value() {
    let grid = fixture("verif_met_registration_point");
    for (lon, lat) in [(10.0, 46.0), (13.0, 43.0), (18.0, 40.0), (14.0, 45.0)] {
        let got = grid.read_point(lon, lat).await.unwrap();
        assert_eq!(got, Some(field(lon, lat)), "({lon}, {lat})");
    }
    // halfway between four points: their mean
    let got = grid.read_point(13.5, 43.5).await.unwrap().unwrap();
    assert!((got - field(13.5, 43.5)).abs() < 1e-3, "{got}");
    // outside the grid: null, not the edge value
    assert_eq!(grid.read_point(9.0, 43.0).await.unwrap(), None);
    assert_eq!(grid.read_point(13.0, 47.5).await.unwrap(), None);
}

/// F-MET-12. The position the EDR handlers assign to a cell of a region read is half a cell away
/// from the point the value belongs to.
#[tokio::test]
async fn bug_region_cells_are_reported_half_a_cell_south_east_of_their_grid_point() {
    let grid = fixture("verif_met_registration_region");
    let region = grid
        .read_region(&BoundingBox::new(12.0, 42.0, 15.0, 44.0))
        .await
        .unwrap();
    assert!(region.width > 0 && region.height > 0);
    eprintln!(
        "region {}x{} bbox {:?} resolution {:?}",
        region.width, region.height, region.bbox, region.resolution
    );

    let mut worst: Option<(f64, f64, f32, f32)> = None;
    for row in 0..region.height {
        for col in 0..region.width {
            // WX-063: the handlers' formula for a region read from a lat/lon grid is now
            // `RegionGeometry::grid_points` (services/edr-api/src/handlers/mod.rs): the cell is ON
            // its grid point. It was `(col + 0.5)` / `(row + 0.5)`. Repeated here because this
            // crate cannot call edr-api; the handlers' code itself is tested against the real
            // reader in services/edr-api/tests/verif_edr_region_axes.rs.
            let lon = region.bbox.min_lon + col as f64 * region.resolution.0;
            let lat = region.bbox.max_lat - row as f64 * region.resolution.1;
            let value = region.data[row * region.width + col];
            let truth = field(lon, lat);
            if (value - truth).abs() > 1e-3 && worst.is_none() {
                worst = Some((lon, lat, value, truth));
            }
        }
    }
    if let Some((lon, lat, value, truth)) = worst {
        // decode where the value really belongs
        let true_lon = (value / 100.0).floor() as f64;
        let true_lat = value as f64 - true_lon * 100.0;
        panic!(
            "the cell the handlers place at ({lon}, {lat}) holds {value}, the value of the grid \
             point ({true_lon}, {true_lat}); the field at ({lon}, {lat}) is {truth}. \
             Offset: {} deg lon, {} deg lat = half a cell",
            lon - true_lon,
            lat - true_lat
        );
    }
}

/// F-MET-16. A direction in degrees is read like any quantity: `point_from_entry`
/// (`service.rs:829-833`) sends everything that is not in `is_categorical_parameter` through the
/// bilinear `read_point`, and `WDIR` / `WVDIR` / `DIRPW` are not in that list. Between a cell
/// holding 350 degrees and a cell holding 010 degrees the wind is northerly; the read says
/// southerly. (`DownsampleMethod::for_parameter` likewise averages them into the overview levels.)
#[tokio::test]
async fn bug_a_wind_direction_read_between_350_and_010_degrees_is_180() {
    assert!(
        !grid_processor::downsample::is_categorical_parameter("WDIR"),
        "WDIR is not read from the nearest cell"
    );
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("verif_met_wdir");
    let _ = std::fs::remove_dir_all(&dir);
    // 4 x 3 points at lon 10..13, lat 42..40: columns alternate 350 and 10 degrees
    let (w, h) = (4usize, 3usize);
    let data: Vec<f32> = (0..h)
        .flat_map(|_| (0..w).map(|col| if col % 2 == 0 { 350.0 } else { 10.0 }))
        .collect();
    // The grid is a wind direction and says so: the reader picks the interpolation from the
    // dataset's parameter (the audit's grid was named TEST_VAR, which no reader could know to
    // be a direction).
    write_zarr_parameter(
        &dir,
        "WDIR",
        &data,
        w,
        h,
        4,
        &BoundingBox::new(10.0, 40.0, 13.0, 42.0),
    )
    .unwrap();
    let store = Arc::new(FilesystemStore::new(&dir).unwrap());
    let grid = ZarrGridProcessor::open(store, "/", GridProcessorConfig::default()).unwrap();

    assert_eq!(grid.read_point(10.0, 41.0).await.unwrap(), Some(350.0));
    assert_eq!(grid.read_point(11.0, 41.0).await.unwrap(), Some(10.0));
    let between = grid.read_point(10.5, 41.0).await.unwrap().unwrap();
    let off_north = between.min(360.0 - between);
    assert!(
        off_north <= 10.0,
        "between a 350 deg cell and a 010 deg cell the direction read is {between} deg"
    );
}
