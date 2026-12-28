//! Verification audit (area `grid`): bbox -> window arithmetic, the 0/360 seam, the antimeridian,
//! boxes that miss the grid, and point reads of directional fields.
//!
//! Findings exercised (see `.verification/findings/grid.md`):
//! - F-GRID-03  a box just east or south of a lat/lon grid panics (`max_col - min_col` underflow)
//! - F-GRID-06  point reads interpolate wind/wave DIRECTION linearly (350 and 10 give 180)
//! - F-GRID-13  `GridRegion::bbox` starts on the first point; EDR consumers treat it as an edge
//! - F-GRID-11  a region west of the 0/360 seam does not carry the wrap column
//!
//! Tests named `*_FAILS_*` are expected to fail today; they state the property that should hold.
#![allow(non_snake_case)]

use std::sync::Arc;

use chrono::TimeZone;
use grid_processor::{
    BoundingBox, ChunkCache, GridMetadata, GridProcessor, GridProcessorConfig, RowOrigin,
    ZarrCompression, ZarrGridProcessor, ZarrWriter,
};
use tokio::sync::RwLock;
use zarrs_filesystem::FilesystemStore;

fn cfg(chunk: usize) -> GridProcessorConfig {
    GridProcessorConfig {
        zarr_chunk_size: chunk,
        zarr_compression: ZarrCompression::None,
        ..GridProcessorConfig::default()
    }
}

struct Grid {
    _dir: tempfile::TempDir,
    store: Arc<FilesystemStore>,
    meta: GridMetadata,
    chunk: usize,
}

impl Grid {
    fn write(
        data: &[f32],
        width: usize,
        height: usize,
        chunk: usize,
        bbox: BoundingBox,
        model: &str,
        parameter: &str,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
        let result = ZarrWriter::new(cfg(chunk))
            .write(
                store.clone(),
                "/g.zarr",
                data,
                width,
                height,
                &bbox,
                model,
                parameter,
                "surface",
                "",
                chrono::Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
                0,
            )
            .unwrap();
        Self {
            _dir: dir,
            store,
            meta: GridMetadata::from(&result.metadata),
            chunk,
        }
    }

    fn processor(&self) -> ZarrGridProcessor<Arc<FilesystemStore>> {
        ZarrGridProcessor::with_metadata(
            self.store.clone(),
            "/g.zarr",
            self.meta.clone(),
            Arc::new(RwLock::new(ChunkCache::new(64 << 20))),
            cfg(self.chunk),
        )
        .unwrap()
    }
}

fn field(col: usize, row: usize) -> f32 {
    (col * 1000 + row) as f32
}

fn field_data(w: usize, h: usize) -> Vec<f32> {
    (0..h)
        .flat_map(|r| (0..w).map(move |c| field(c, r)))
        .collect()
}

/// Run a region read on its own task so that a panic is observed instead of aborting the test.
async fn read_region_caught(grid: &Grid, bbox: BoundingBox) -> Result<(usize, usize), String> {
    let p = grid.processor();
    match tokio::spawn(async move { p.read_region(&bbox).await }).await {
        Ok(Ok(region)) => Ok((region.width, region.height)),
        Ok(Err(e)) => Err(format!("error: {e}")),
        Err(join) if join.is_panic() => {
            let payload = join.into_panic();
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            Err(format!("PANIC: {msg}"))
        }
        Err(join) => Err(format!("join error: {join}")),
    }
}

// ---------------------------------------------------------------------------------------------
// F-GRID-03
// ---------------------------------------------------------------------------------------------

/// A 20 x 20 grid of 1 degree cells in 16-cell chunks: the last chunk column / row is partial
/// (4 cells), but chunk indices are computed against its nominal 16. A box starting 4 or more
/// cells past the east edge (and still inside the last chunk's nominal extent) gets
/// `min_col = 21 > max_col = 20`; the chunk range is non-empty, the chunks are read, and
/// `assemble_region` computes `max_col - min_col`.
///
/// MRMS (7000 x 3500, 512 chunks, nominal 7168 x 3584) has this strip from 0.04 to 1.7 degrees
/// east of its east edge (lon -59.97 .. -58.31) and from 0.04 to 0.87 degrees south of its south
/// edge (lat 19.13 .. 19.97: Mexico City, Veracruz, northern Haiti).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_box_just_east_of_the_grid_is_empty_not_a_panic() {
    let grid = Grid::write(
        &field_data(20, 20),
        20,
        20,
        16,
        BoundingBox::new(0.0, 0.0, 19.0, 19.0),
        "mrms",
        "REFL",
    );
    let got = read_region_caught(&grid, BoundingBox::new(23.5, 5.0, 25.0, 10.0)).await;
    assert_eq!(got, Ok((0, 0)), "a box that misses the grid to the east");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_box_just_south_of_the_grid_is_empty_not_a_panic() {
    let grid = Grid::write(
        &field_data(20, 20),
        20,
        20,
        16,
        BoundingBox::new(0.0, 0.0, 19.0, 19.0),
        "mrms",
        "REFL",
    );
    // north-up grid: rows count down from lat 19; this box lies below lat 0
    let got = read_region_caught(&grid, BoundingBox::new(5.0, -6.0, 10.0, -4.5)).await;
    assert_eq!(got, Ok((0, 0)), "a box that misses the grid to the south");
}

/// The real MRMS geometry, without data: same arithmetic, the tile a map sends.
/// WMTS z8 x=86 spans lon -59.0625 .. -57.65625; y=110 spans lat 23.24 .. 24.53.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_the_z8_tile_east_of_mrms_is_empty_not_a_panic() {
    // 7000 x 3500 of NaN: zarrs stores no chunk objects for an all-fill array
    let data = vec![f32::NAN; 7000 * 3500];
    let grid = Grid::write(
        &data,
        7000,
        3500,
        512,
        BoundingBox::new(-129.995, 20.005, -60.005, 54.995),
        "mrms",
        "REFL",
    );
    let tile = BoundingBox::new(-59.0625, 23.241346, -57.65625, 24.527135);
    let got = read_region_caught(&grid, tile).await;
    assert_eq!(
        got,
        Ok((0, 0)),
        "WMTS tile 8/86/110, east of the MRMS domain"
    );
}

/// West and north of the grid, and far east / far south (beyond the last chunk's nominal
/// extent), the same read is a clean empty region. Only the strip above panics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_boxes_far_outside_the_grid_are_empty() {
    let grid = Grid::write(
        &field_data(20, 20),
        20,
        20,
        16,
        BoundingBox::new(0.0, 0.0, 19.0, 19.0),
        "mrms",
        "REFL",
    );
    for b in [
        BoundingBox::new(-30.0, 5.0, -20.0, 10.0), // west
        BoundingBox::new(5.0, 40.0, 10.0, 50.0),   // north
        BoundingBox::new(60.0, 5.0, 70.0, 10.0),   // far east
        BoundingBox::new(5.0, -60.0, 10.0, -50.0), // far south
        BoundingBox::new(20.5, 5.0, 22.0, 10.0),   // within 3 cells east: empty or the edge
    ] {
        let got = read_region_caught(&grid, b).await;
        assert!(got.is_ok(), "{b:?}: {got:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// The 0/360 seam and the antimeridian on a global grid
// ---------------------------------------------------------------------------------------------

/// GFS in miniature: 36 x 19 points of 10 degrees, 0..350 east, 90..-90, 16-cell chunks.
fn mini_gfs() -> Grid {
    Grid::write(
        &field_data(36, 19),
        36,
        19,
        16,
        BoundingBox::new(0.0, -90.0, 350.0, 90.0),
        "gfs",
        "TMP",
    )
}

/// Check a region against the grid by the position its bbox gives it.
fn assert_region_is_grid_window(
    region: &grid_processor::GridRegion,
    want_cols: std::ops::Range<usize>,
    what: &str,
) {
    let c0 = (region.bbox.min_lon / 10.0).round() as usize;
    let r0 = ((90.0 - region.bbox.max_lat) / 10.0).round() as usize;
    assert_eq!(c0..c0 + region.width, want_cols, "{what}: columns");
    for j in 0..region.height {
        for i in 0..region.width {
            assert_eq!(
                region.data[j * region.width + i],
                field(c0 + i, r0 + j),
                "{what} ({i},{j})"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_boxes_in_either_longitude_convention_read_the_same_cells_of_a_0_360_grid() {
    let grid = mini_gfs();
    let p = grid.processor();

    // western hemisphere, -180..180 notation: -125..-95 is 235..265, plus the 2-cell margin
    let west = p
        .read_region(&BoundingBox::new(-125.0, 20.0, -95.0, 50.0))
        .await
        .unwrap();
    assert_region_is_grid_window(&west, 21..29, "-125..-95");
    // the same box in 0..360 notation
    let same = p
        .read_region(&BoundingBox::new(235.0, 20.0, 265.0, 50.0))
        .await
        .unwrap();
    assert_eq!(
        (same.width, same.height, same.bbox),
        (west.width, west.height, west.bbox)
    );
    assert_eq!(same.data, west.data);

    // across the antimeridian, three spellings of 170E..170W
    let crossing = p
        .read_region(&BoundingBox::new(170.0, -20.0, -170.0, 20.0))
        .await
        .unwrap();
    assert_region_is_grid_window(&crossing, 15..22, "170..-170");
    for b in [
        BoundingBox::new(170.0, -20.0, 190.0, 20.0),
        BoundingBox::new(-190.0, -20.0, -170.0, 20.0),
    ] {
        let r = p.read_region(&b).await.unwrap();
        assert_eq!((r.width, r.bbox), (crossing.width, crossing.bbox), "{b:?}");
        assert_eq!(r.data, crossing.data, "{b:?}");
    }

    // across the prime meridian: the whole grid comes back for the caller to cut
    let greenwich = p
        .read_region(&BoundingBox::new(-15.0, 30.0, 15.0, 60.0))
        .await
        .unwrap();
    assert_eq!((greenwich.width, greenwich.height), (36, 19));
    assert_eq!(greenwich.data, field_data(36, 19));
    // the globe in -180..180
    let globe = p
        .read_region(&BoundingBox::new(-180.0, -90.0, 180.0, 90.0))
        .await
        .unwrap();
    assert_eq!((globe.width, globe.height), (36, 19));
}

/// F-GRID-11 (WX-060): a box entirely west of the seam (-25..-1, i.e. 335..359) needs column 0
/// to interpolate the strip between the last column (350) and 360, and the read promises 2 cells
/// of margin for exactly that purpose. The margin used to be clamped at the last column (this
/// test pinned that: columns 31..36, `bbox.max_lon == 360`); it now carries on across the seam:
/// columns 31..36 followed by columns 0 and 1, which the region's bbox places at 360 and 370.
/// A box starting at Greenwich gets the last columns in front in the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_a_region_west_of_the_seam_carries_the_wrap_columns() {
    let grid = mini_gfs();
    let p = grid.processor();
    let r = p
        .read_region(&BoundingBox::new(-25.0, 30.0, -1.0, 60.0))
        .await
        .unwrap();
    // cell i is at bbox.min_lon + i * 10 degrees, on the meridian of column (31 + i) mod 36
    assert_eq!(r.width, 7, "columns 31..36, then 0 and 1");
    assert!((r.bbox.min_lon - 310.0).abs() < 1e-9, "{}", r.bbox.min_lon);
    assert!((r.bbox.max_lon - 380.0).abs() < 1e-9, "{}", r.bbox.max_lon);
    let r0 = ((90.0 - r.bbox.max_lat) / 10.0).round() as usize;
    for j in 0..r.height {
        for i in 0..r.width {
            assert_eq!(
                r.data[j * r.width + i],
                field((31 + i) % 36, r0 + j),
                "cell ({i},{j})"
            );
        }
    }
    // 359 lies between column 35 (350) and column 0 (360): the point reader wraps, and the
    // region now holds the same two neighbours side by side
    let between = p.read_point(-5.0, 40.0).await.unwrap().unwrap();
    let want = 0.5 * field(35, 5) + 0.5 * field(0, 5);
    assert!((between - want).abs() < 1e-3, "{between} vs {want}");
    let row = 5 - r0;
    let from_region = 0.5 * r.data[row * r.width + 4] + 0.5 * r.data[row * r.width + 5];
    assert!((from_region - want).abs() < 1e-3, "{from_region} vs {want}");

    // East of the seam: 0..20 gets columns 34 and 35 in front, placed at -20 and -10
    let east = p
        .read_region(&BoundingBox::new(0.0, 30.0, 20.0, 60.0))
        .await
        .unwrap();
    assert_eq!(east.width, 7, "columns 34, 35, then 0..5");
    assert!(
        (east.bbox.min_lon + 20.0).abs() < 1e-9,
        "{}",
        east.bbox.min_lon
    );
    assert!(
        (east.bbox.max_lon - 50.0).abs() < 1e-9,
        "{}",
        east.bbox.max_lon
    );
    for i in 0..east.width {
        assert_eq!(east.data[i], field((34 + i) % 36, r0), "east cell {i}");
    }

    // Away from the seam nothing changes
    let mid = p
        .read_region(&BoundingBox::new(100.0, 30.0, 130.0, 60.0))
        .await
        .unwrap();
    assert_region_is_grid_window(&mid, 8..16, "100..130");
}

// ---------------------------------------------------------------------------------------------
// F-GRID-13: registration of a region's bbox
// ---------------------------------------------------------------------------------------------

/// Every cell holds its own longitude (and latitude in a second grid), so a consumer's
/// coordinate formula can be compared with the truth directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_region_cell_i_is_at_bbox_min_plus_i_spacings_not_i_plus_a_half() {
    let (w, h, res) = (40usize, 30usize, 0.25f64);
    let bbox = BoundingBox::new(-100.0, 30.0, -100.0 + 39.0 * res, 30.0 + 29.0 * res);
    let lons: Vec<f32> = (0..h)
        .flat_map(|_| (0..w).map(move |c| (-100.0 + c as f64 * res) as f32))
        .collect();
    let lats: Vec<f32> = (0..h)
        .flat_map(|r| (0..w).map(move |_| (30.0 + 29.0 * res - r as f64 * res) as f32))
        .collect();
    let lon_grid = Grid::write(&lons, w, h, 16, bbox, "gfs", "TMP");
    let lat_grid = Grid::write(&lats, w, h, 16, bbox, "gfs", "TMP");

    let request = BoundingBox::new(-97.0, 32.0, -94.0, 35.0);
    let lon_region = lon_grid.processor().read_region(&request).await.unwrap();
    let lat_region = lat_grid.processor().read_region(&request).await.unwrap();

    let mut worst_point = 0.0f64;
    let mut worst_edr = 0.0f64;
    for j in 0..lon_region.height {
        for i in 0..lon_region.width {
            let true_lon = lon_region.data[j * lon_region.width + i] as f64;
            let true_lat = lat_region.data[j * lat_region.width + i] as f64;
            // the point convention: the bbox's first corner IS cell 0
            let lon = lon_region.bbox.min_lon + i as f64 * lon_region.resolution.0;
            let lat = lat_region.bbox.max_lat - j as f64 * lat_region.resolution.1;
            worst_point = worst_point
                .max((lon - true_lon).abs())
                .max((lat - true_lat).abs());
            // what edr-api's area / radius handlers compute for a lat/lon region
            // (handlers/area.rs:1051-1054, 1607-1610; handlers/radius.rs:668-671, 736-738)
            let edr_lon = lon_region.bbox.min_lon + (i as f64 + 0.5) * lon_region.resolution.0;
            let edr_lat = lat_region.bbox.max_lat - (j as f64 + 0.5) * lat_region.resolution.1;
            worst_edr = worst_edr
                .max((edr_lon - true_lon).abs())
                .max((edr_lat - true_lat).abs());
        }
    }
    println!("point convention error {worst_point:.6} deg; (i + 0.5) convention error {worst_edr:.6} deg = {} cells", worst_edr / res);
    assert!(
        worst_point < 1e-6,
        "cell i is at bbox.min_lon + i * res: off by {worst_point}"
    );
    assert!(
        (worst_edr - res / 2.0).abs() < 1e-6,
        "the (i + 0.5) formula is half a cell off: {worst_edr}"
    );
    // and the bbox is one spacing longer than first-to-last point
    assert!((lon_region.bbox.width() - lon_region.width as f64 * res).abs() < 1e-9);
}

// ---------------------------------------------------------------------------------------------
// F-GRID-06: directions
// ---------------------------------------------------------------------------------------------

/// Wind direction (NBM `WDIR`, GFS-Wave `WDIR` / `WVDIR`, degrees) is read like any quantity:
/// bilinearly. Between a 350 degree cell and a 10 degree cell (a northerly wind either side) the
/// answer is 180 (a southerly).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_point_between_two_northerly_wind_directions_is_northerly() {
    // 4 x 3 points, 1 degree apart; columns alternate 350, 10
    let data: Vec<f32> = (0..3).flat_map(|_| [350.0f32, 10.0, 350.0, 10.0]).collect();
    let grid = Grid::write(
        &data,
        4,
        3,
        16,
        BoundingBox::new(-150.0, 30.0, -147.0, 32.0),
        "gfswave",
        "WDIR",
    );
    let p = grid.processor();
    assert_eq!(p.read_point(-150.0, 31.0).await.unwrap(), Some(350.0));
    let mid = p.read_point(-149.5, 31.0).await.unwrap().unwrap();
    let from_north = mid.min(360.0 - mid);
    assert!(
        from_north <= 10.0,
        "halfway between 350 and 10 degrees the direction read is {mid} degrees"
    );
}

// ---------------------------------------------------------------------------------------------
// Row order
// ---------------------------------------------------------------------------------------------

/// North-up and south-up grids put a latitude on the right row: the same array read with the two
/// row orders gives the value of the row that latitude is on in each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_point_reads_follow_the_row_origin() {
    let (w, h) = (12usize, 7usize);
    let bbox = BoundingBox::new(10.0, 40.0, 21.0, 46.0);
    let mut grid = Grid::write(&field_data(w, h), w, h, 4, bbox, "test", "TMP");
    // north-up: row 0 is 46N
    assert_eq!(
        grid.processor().read_point(13.0, 46.0).await.unwrap(),
        Some(field(3, 0))
    );
    assert_eq!(
        grid.processor().read_point(13.0, 41.0).await.unwrap(),
        Some(field(3, 5))
    );
    assert_eq!(
        grid.processor().read_point(21.0, 40.0).await.unwrap(),
        Some(field(11, 6))
    );
    // south-up: row 0 is 40N
    grid.meta.row_origin = RowOrigin::South;
    assert_eq!(
        grid.processor().read_point(13.0, 46.0).await.unwrap(),
        Some(field(3, 6))
    );
    assert_eq!(
        grid.processor().read_point(13.0, 41.0).await.unwrap(),
        Some(field(3, 1))
    );
    assert_eq!(
        grid.processor().read_point(10.0, 40.0).await.unwrap(),
        Some(field(0, 0))
    );
    // outside, in each direction
    for (lon, lat) in [(9.9, 43.0), (21.1, 43.0), (15.0, 39.9), (15.0, 46.1)] {
        assert_eq!(
            grid.processor().read_point(lon, lat).await.unwrap(),
            None,
            "({lon},{lat})"
        );
    }
}
