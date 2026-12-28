//! Verification audit (area `grid`): write -> read exactness, chunk boundaries, missing data.
//!
//! Everything here goes through the public API with the real writers (`ZarrWriter::write`, one
//! object per chunk; `ZarrWriter::write_multiscale`, sharded + blosc as the ingester writes) and a
//! filesystem store. Grids are asymmetric (37 x 23, value = col * 1000 + row) with a chunk size
//! (16) that leaves partial edge chunks (5 columns, 7 rows), so a transposition, a flip or an
//! off-by-one at a chunk edge changes a value.
//!
//! Findings exercised: F-GRID-10 (a level whose shard object is gone reads as all-missing with no
//! error). The rest are properties that were verified to hold.

#![allow(non_snake_case)]

use std::sync::Arc;

use chrono::TimeZone;
use grid_processor::{
    BoundingBox, ChunkCache, DownsampleMethod, GridMetadata, GridProcessor, GridProcessorConfig,
    MultiscaleGridProcessorFactory, MultiscaleWriteResult, ProjectionType, PyramidConfig,
    RowOrigin, ZarrCompression, ZarrGridProcessor, ZarrWriter,
};
use tokio::sync::RwLock;
use zarrs_filesystem::FilesystemStore;

const W: usize = 37;
const H: usize = 23;
const CHUNK: usize = 16;
/// First-to-last point extent: 0.5 degree spacing, exactly representable
const GRID: (f64, f64, f64, f64) = (-100.0, 30.0, -82.0, 41.0);
const RES: f64 = 0.5;

fn field(col: usize, row: usize) -> f32 {
    (col * 1000 + row) as f32 + 0.25
}

fn field_data() -> Vec<f32> {
    (0..H)
        .flat_map(|r| (0..W).map(move |c| field(c, r)))
        .collect()
}

fn cfg(compression: ZarrCompression) -> GridProcessorConfig {
    GridProcessorConfig {
        zarr_chunk_size: CHUNK,
        zarr_compression: compression,
        ..GridProcessorConfig::default()
    }
}

fn when() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
}

fn cache() -> Arc<RwLock<ChunkCache>> {
    Arc::new(RwLock::new(ChunkCache::new(64 << 20)))
}

struct Plain {
    dir: tempfile::TempDir,
    store: Arc<FilesystemStore>,
    meta: GridMetadata,
}

impl Plain {
    /// Unsharded: `<dir>/g.zarr/c/<cy>/<cx>` is one chunk.
    fn write(data: &[f32], row_origin: RowOrigin) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
        let bbox = BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3);
        let result = ZarrWriter::new(cfg(ZarrCompression::None))
            .write(
                store.clone(),
                "/g.zarr",
                data,
                W,
                H,
                &bbox,
                "test",
                "TMP",
                "surface",
                "K",
                when(),
                0,
            )
            .unwrap();
        let mut meta = GridMetadata::from(&result.metadata);
        meta.row_origin = row_origin;
        Self { dir, store, meta }
    }

    fn processor(&self) -> ZarrGridProcessor<Arc<FilesystemStore>> {
        ZarrGridProcessor::with_metadata(
            self.store.clone(),
            "/g.zarr",
            self.meta.clone(),
            cache(),
            cfg(ZarrCompression::None),
        )
        .unwrap()
    }

    fn chunk_file(&self, cy: usize, cx: usize) -> std::path::PathBuf {
        self.dir
            .path()
            .join("g.zarr")
            .join("c")
            .join(cy.to_string())
            .join(cx.to_string())
    }
}

fn same_bits(a: &[f32], b: &[f32]) -> Option<usize> {
    if a.len() != b.len() {
        return Some(usize::MAX);
    }
    a.iter()
        .zip(b)
        .position(|(x, y)| x.to_bits() != y.to_bits() && !(x.is_nan() && y.is_nan()))
}

fn xorshift(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut state = seed;
    move |n| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    }
}

// ---------------------------------------------------------------------------------------------
// Exactness
// ---------------------------------------------------------------------------------------------

/// f32 -> zarr (float32, blosc-zstd + byte shuffle, sharded) -> f32 is bit exact: no packing, no
/// quantisation. Includes the values a lossy or "smart" path would change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_sharded_blosc_roundtrip_is_bit_exact_for_every_level_0_cell() {
    let mut data = field_data();
    let specials = [
        0.0f32,
        -0.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MIN_POSITIVE,
        1.0e-40, // subnormal
        f32::MAX,
        f32::MIN,
        273.15,
        -999.0,
        9.999e20, // the GRIB "undefined" sentinel some decoders leave in
    ];
    for (i, v) in specials.iter().enumerate() {
        data[i * 41 % (W * H)] = *v;
        data[(W * H - 1) - i * 13] = *v; // into the partial edge chunks too
    }
    for compression in [
        ZarrCompression::BloscZstd,
        ZarrCompression::BloscLz4,
        ZarrCompression::None,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
        let bbox = BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3);
        let MultiscaleWriteResult {
            zarr_metadata,
            multiscale_metadata,
            ..
        } = ZarrWriter::new(cfg(compression))
            .write_multiscale(
                store.clone(),
                "/g.zarr",
                &data,
                W,
                H,
                &bbox,
                "test",
                "TMP",
                "surface",
                "K",
                when(),
                3,
                &PyramidConfig {
                    min_dimension: 4,
                    ..PyramidConfig::default()
                },
                DownsampleMethod::Mean,
                RowOrigin::North,
                ProjectionType::Geographic,
            )
            .unwrap();
        // metadata agrees with what was written
        assert_eq!(zarr_metadata.shape, (W, H));
        assert_eq!(zarr_metadata.chunk_shape, (CHUNK, CHUNK));
        assert_eq!(zarr_metadata.num_chunks, (3, 2));
        assert_eq!(zarr_metadata.bbox, bbox);
        assert_eq!(zarr_metadata.dtype, "float32");
        assert!(zarr_metadata.fill_value.is_nan());
        assert_eq!(
            multiscale_metadata
                .levels
                .iter()
                .map(|l| l.shape)
                .collect::<Vec<_>>(),
            [(37, 23), (18, 11), (9, 5)],
            "odd sizes drop their last column / row at each halving"
        );

        let factory = MultiscaleGridProcessorFactory::new(
            store.clone(),
            "/g.zarr",
            multiscale_metadata.clone(),
            cache(),
            cfg(compression),
        )
        .with_dataset_metadata(GridMetadata::from(&zarr_metadata));
        let level0 = factory.processor_for_level(0).unwrap();
        let back = level0.read_cells(0..W, 0..H).await.unwrap();
        assert_eq!(
            same_bits(&back, &data),
            None,
            "{compression:?}: level 0 differs"
        );

        // The array's own attributes (what `open` reads) agree with the catalog metadata
        let opened = ZarrGridProcessor::open(
            FilesystemStore::new(dir.path()).unwrap(),
            "/g.zarr/0",
            cfg(compression),
        )
        .unwrap();
        let m = opened.metadata();
        assert_eq!(m.shape, (W, H));
        // NOTE: for a sharded array `open` reports the SHARD as the chunk (48 x 32, one chunk),
        // not the 16 x 16 inner chunks the catalog metadata describes: a processor made with
        // `open` reads a whole level per request. Production always uses `with_metadata`.
        assert_eq!((m.chunk_shape, m.num_chunks), ((48, 32), (1, 1)));
        assert_eq!(m.bbox, bbox);
        assert_eq!(
            (m.model.as_str(), m.parameter.as_str(), m.units.as_str()),
            ("test", "TMP", "K")
        );
        assert_eq!((m.reference_time, m.forecast_hour), (when(), 3));
        assert!(m.fill_value.is_nan());
    }
}

/// Every rectangle of cells, including ones that start/end exactly on chunk edges and in the
/// partial edge chunks, comes back as the cells that were written, in the order written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_read_cells_returns_exactly_the_written_cells_for_any_window() {
    let fx = Plain::write(&field_data(), RowOrigin::North);
    let p = fx.processor();
    let mut next = xorshift(0x9E37_79B9_7F4A_7C15);
    let mut windows: Vec<(usize, usize, usize, usize)> = vec![
        (0, W, 0, H),
        (15, 17, 15, 17), // straddles both chunk edges
        (16, 17, 16, 17), // first cell of chunk (1,1)
        (15, 16, 15, 16), // last cell of chunk (0,0)
        (32, 37, 16, 23), // the partial corner chunk whole
        (36, 37, 22, 23), // the last cell
        (31, 33, 0, H),   // across the edge into the partial column chunk
        (0, W, 22, 23),   // last row
        (36, 37, 0, H),   // last column
    ];
    for _ in 0..600 {
        let c0 = next(W as u64) as usize;
        let c1 = c0 + 1 + next((W - c0) as u64) as usize;
        let r0 = next(H as u64) as usize;
        let r1 = r0 + 1 + next((H - r0) as u64) as usize;
        windows.push((c0, c1, r0, r1));
    }
    for (c0, c1, r0, r1) in windows {
        let got = p.read_cells(c0..c1, r0..r1).await.unwrap();
        assert_eq!(got.len(), (c1 - c0) * (r1 - r0));
        for r in r0..r1 {
            for c in c0..c1 {
                let v = got[(r - r0) * (c1 - c0) + (c - c0)];
                assert_eq!(
                    v,
                    field(c, r),
                    "window {c0}..{c1} x {r0}..{r1} at ({c},{r})"
                );
            }
        }
    }
    // out-of-range windows are refused, not clamped or wrapped
    assert!(p.read_cells(0..W + 1, 0..H).await.is_err());
    assert!(p.read_cells(0..W, 0..H + 1).await.is_err());
    assert!(p.read_cells(5..5, 0..H).await.is_err());
}

/// `read_grid_cell(col, row)` addresses the same cell as the written `data[row * width + col]`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_read_grid_cell_is_not_transposed_or_flipped() {
    let fx = Plain::write(&field_data(), RowOrigin::North);
    let p = fx.processor();
    for (c, r) in [
        (0, 0),
        (36, 0),
        (0, 22),
        (36, 22),
        (16, 15),
        (15, 16),
        (31, 7),
        (32, 16),
    ] {
        assert_eq!(
            p.read_grid_cell(c, r).await.unwrap(),
            Some(field(c, r)),
            "({c},{r})"
        );
    }
    assert_eq!(p.read_grid_cell(W, 0).await.unwrap(), None);
    assert_eq!(p.read_grid_cell(0, H).await.unwrap(), None);
}

// ---------------------------------------------------------------------------------------------
// bbox -> cells
// ---------------------------------------------------------------------------------------------

/// What `read_region` promises for a lat/lon grid, checked against brute force for random boxes
/// that intersect the grid, for both row orders:
/// - `region.bbox.min_lon` (and `max_lat` north-up / `min_lat` south-up) is the coordinate of the
///   region's first POINT, and `bbox` is `width * res` x `height * res` (one spacing more than
///   first-to-last point: a hybrid of the point and edge conventions; see F-GRID-13);
/// - cell (i, j) of the region is the grid cell at that offset, bit for bit;
/// - every grid point inside the request is in the region, with 2 more on each side where the
///   grid has them, and never more than 3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_read_region_returns_the_cells_of_the_box_plus_its_margin() {
    for origin in [RowOrigin::North, RowOrigin::South] {
        let fx = Plain::write(&field_data(), origin);
        let p = fx.processor();
        let mut next = xorshift(0xD1B5_4A32_D192_ED03);
        let mut boxes = vec![
            BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3), // the grid exactly
            BoundingBox::new(-180.0, -90.0, 180.0, 90.0),     // larger than the grid
            BoundingBox::new(-92.5, 37.5, -92.5, 37.5),       // a single point, on a chunk corner
            BoundingBox::new(-92.0, 33.0, -91.5, 33.5),       // ends exactly on grid points
            BoundingBox::new(-82.2, 30.1, -82.1, 30.2),       // inside the last cell
            BoundingBox::new(-81.9, 41.1, -70.0, 50.0),       // just off the NE corner
        ];
        for _ in 0..500 {
            // corners on a 1/8 degree lattice from 4 degrees outside the grid
            let lon0 = GRID.0 - 4.0 + next(8 * 26) as f64 / 8.0;
            let lat0 = GRID.1 - 4.0 + next(8 * 19) as f64 / 8.0;
            let lon1 = lon0 + next(8 * 26) as f64 / 8.0 + next(1000) as f64 / 7919.0;
            let lat1 = lat0 + next(8 * 19) as f64 / 8.0 + next(1000) as f64 / 7919.0;
            // keep the ones that intersect the grid (the others are F-GRID-03's subject)
            if lon0 <= GRID.2 && lon1 >= GRID.0 && lat0 <= GRID.3 && lat1 >= GRID.1 {
                boxes.push(BoundingBox::new(lon0, lat0, lon1, lat1));
            }
        }
        assert!(boxes.len() > 100);

        for b in &boxes {
            let region = p.read_region(b).await.unwrap();
            let what = format!(
                "{origin:?} {b:?} -> {}x{} {:?}",
                region.width, region.height, region.bbox
            );
            if b.min_lon > GRID.2 || b.min_lat > GRID.3 {
                continue; // off the corner: only "does not panic / error"
            }
            assert_eq!(region.data.len(), region.width * region.height, "{what}");
            assert!(region.width > 0 && region.height > 0, "{what}");
            assert_eq!(region.resolution, (RES, RES), "{what}");

            let c0f = (region.bbox.min_lon - GRID.0) / RES;
            let r0f = match origin {
                RowOrigin::North => (GRID.3 - region.bbox.max_lat) / RES,
                RowOrigin::South => (region.bbox.min_lat - GRID.1) / RES,
            };
            assert!(
                (c0f - c0f.round()).abs() < 1e-9 && (r0f - r0f.round()).abs() < 1e-9,
                "{what}"
            );
            let (c0, r0) = (c0f.round() as usize, r0f.round() as usize);
            assert!(c0 + region.width <= W && r0 + region.height <= H, "{what}");
            assert!(
                (region.bbox.width() - region.width as f64 * RES).abs() < 1e-9,
                "{what}"
            );
            assert!(
                (region.bbox.height() - region.height as f64 * RES).abs() < 1e-9,
                "{what}"
            );

            for j in 0..region.height {
                for i in 0..region.width {
                    assert_eq!(
                        region.data[j * region.width + i],
                        field(c0 + i, r0 + j),
                        "{what} at ({i},{j})"
                    );
                }
            }

            // coverage: the grid columns / rows whose point lies in the request
            let lon_of = |c: usize| GRID.0 + c as f64 * RES;
            let lat_of = |r: usize| match origin {
                RowOrigin::North => GRID.3 - r as f64 * RES,
                RowOrigin::South => GRID.1 + r as f64 * RES,
            };
            let cols: Vec<usize> = (0..W)
                .filter(|c| lon_of(*c) >= b.min_lon && lon_of(*c) <= b.max_lon)
                .collect();
            let rows: Vec<usize> = (0..H)
                .filter(|r| lat_of(*r) >= b.min_lat && lat_of(*r) <= b.max_lat)
                .collect();
            if let (Some(&first), Some(&last)) = (cols.first(), cols.last()) {
                assert!(c0 <= first.saturating_sub(2), "{what}: west margin");
                assert!(
                    c0 + region.width > (last + 2).min(W - 1),
                    "{what}: east margin"
                );
                assert!(
                    c0 + 3 >= first.saturating_sub(1) && c0 + region.width <= last + 5,
                    "{what}: too wide"
                );
            }
            if let (Some(&first), Some(&last)) = (rows.first(), rows.last()) {
                assert!(r0 <= first.saturating_sub(2), "{what}: first-row margin");
                assert!(
                    r0 + region.height > (last + 2).min(H - 1),
                    "{what}: last-row margin"
                );
            }
        }
    }
}

/// Boxes that miss the grid to the west or north come back empty (0 x 0) without touching data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_boxes_west_and_north_of_the_grid_are_empty() {
    let fx = Plain::write(&field_data(), RowOrigin::North);
    let p = fx.processor();
    for b in [
        BoundingBox::new(-120.0, 32.0, -110.0, 38.0), // west
        BoundingBox::new(-95.0, 50.0, -90.0, 60.0),   // north
    ] {
        let r = p.read_region(&b).await.unwrap();
        assert_eq!((r.width, r.height, r.data.len()), (0, 0, 0), "{b:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Missing data
// ---------------------------------------------------------------------------------------------

/// GRIB bitmap -> NaN -> zarr -> read: NaN cells stay NaN, 0.0 cells stay 0.0 (a valid 0 mm / 0 K),
/// a chunk that is entirely NaN (zarrs does not store it: it equals the fill value) reads as NaN,
/// and a chunk that is entirely 0.0 reads as 0.0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_missing_is_nan_and_zero_is_zero_end_to_end() {
    let mut data = field_data();
    for r in 0..H {
        for c in 0..W {
            let i = r * W + c;
            if c < 16 && r < 16 {
                data[i] = f32::NAN; // chunk (0,0) wholly missing
            } else if (16..32).contains(&c) && r < 16 {
                data[i] = 0.0; // chunk (1,0) wholly zero
            } else if c >= 32 && r < 16 && (c + r) % 2 == 0 {
                data[i] = f32::NAN; // chunk (2,0): bitmap-like holes
            }
        }
    }
    let fx = Plain::write(&data, RowOrigin::North);
    assert!(
        !fx.chunk_file(0, 0).exists(),
        "an all-fill chunk is not stored"
    );
    assert!(
        fx.chunk_file(0, 1).exists(),
        "an all-zero chunk IS stored: zero is not the fill value"
    );

    let p = fx.processor();
    let back = p.read_cells(0..W, 0..H).await.unwrap();
    assert_eq!(same_bits(&back, &data), None);
    assert!(back[0].is_nan());
    assert_eq!(back[16].to_bits(), 0.0f32.to_bits());

    // the value-level readers agree: missing is None, zero is Some(0.0)
    assert_eq!(p.read_grid_cell(3, 3).await.unwrap(), None);
    assert_eq!(p.read_grid_cell(20, 3).await.unwrap(), Some(0.0));
    let (lon, lat) = (GRID.0 + 20.0 * RES, GRID.3 - 3.0 * RES);
    assert_eq!(p.read_point(lon, lat).await.unwrap(), Some(0.0));
    assert_eq!(p.read_point(GRID.0 + 3.0 * RES, lat).await.unwrap(), None);

    // and the region reader
    let region = p
        .read_region(&BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3))
        .await
        .unwrap();
    assert_eq!(same_bits(&region.data, &data), None);
}

/// A chunk object that has disappeared from the store reads as missing (NaN), never as zeros,
/// and the neighbouring chunks are unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_a_chunk_absent_from_the_store_reads_as_missing_not_zero() {
    let data = field_data();
    let fx = Plain::write(&data, RowOrigin::North);
    std::fs::remove_file(fx.chunk_file(1, 1)).unwrap(); // rows 16..23, cols 16..32
    let back = fx.processor().read_cells(0..W, 0..H).await.unwrap();
    for r in 0..H {
        for c in 0..W {
            let v = back[r * W + c];
            if (16..32).contains(&c) && r >= 16 {
                assert!(v.is_nan(), "({c},{r}) = {v}, expected missing");
            } else {
                assert_eq!(v, field(c, r), "({c},{r})");
            }
        }
    }
}

/// A truncated (corrupt) chunk is an error, not silently wrong or missing data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_a_truncated_chunk_is_an_error() {
    let fx = Plain::write(&field_data(), RowOrigin::North);
    let f = fx.chunk_file(0, 0);
    let bytes = std::fs::read(&f).unwrap();
    std::fs::write(&f, &bytes[..bytes.len() / 2]).unwrap();
    let p = fx.processor();
    assert!(p.read_cells(0..4, 0..4).await.is_err());
    // an untouched chunk still reads
    assert_eq!(p.read_cells(20..21, 20..21).await.unwrap(), [field(20, 20)]);
}

/// As the ingester writes it (one shard object per level): a level whose shard object is gone
/// while its `zarr.json` remains reads as ALL missing, successfully. Retention deletes a
/// dataset's objects one by one and re-ingestion uploads them one by one, so readers can meet
/// this state; they get an empty tile / null values that are indistinguishable from "no echo
/// here", and that answer is cached like any other (chunk cache, tile cache, CDN).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_level_whose_data_object_is_gone_is_an_error_not_an_all_missing_grid() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let bbox = BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3);
    let written = ZarrWriter::new(cfg(ZarrCompression::BloscZstd))
        .write_multiscale(
            store.clone(),
            "/g.zarr",
            &field_data(),
            W,
            H,
            &bbox,
            "test",
            "TMP",
            "surface",
            "K",
            when(),
            0,
            &PyramidConfig {
                min_dimension: 4,
                ..PyramidConfig::default()
            },
            DownsampleMethod::Mean,
            RowOrigin::North,
            ProjectionType::Geographic,
        )
        .unwrap();
    let shard = dir
        .path()
        .join("g.zarr")
        .join("0")
        .join("c")
        .join("0")
        .join("0");
    assert!(shard.exists(), "level 0 is one shard object");
    std::fs::remove_file(&shard).unwrap();

    let p = ZarrGridProcessor::with_metadata(
        store,
        "/g.zarr/0",
        GridMetadata::from(&written.zarr_metadata),
        cache(),
        cfg(ZarrCompression::BloscZstd),
    )
    .unwrap();
    let result = p.read_region(&bbox).await;
    assert!(
        result.is_err(),
        "the level's only data object is missing and the read succeeded with {} cells, {} of them missing",
        result.as_ref().map(|r| r.data.len()).unwrap_or(0),
        result.as_ref().map(|r| r.data.iter().filter(|v| v.is_nan()).count()).unwrap_or(0),
    );
}

// ---------------------------------------------------------------------------------------------
// F-GRID-10, owner decision: fall back to the next finer level; error only if none is readable
// ---------------------------------------------------------------------------------------------

fn write_pyramid(store: Arc<FilesystemStore>, data: &[f32]) -> MultiscaleWriteResult {
    ZarrWriter::new(cfg(ZarrCompression::BloscZstd))
        .write_multiscale(
            store,
            "/g.zarr",
            data,
            W,
            H,
            &BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3),
            "test",
            "TMP",
            "surface",
            "K",
            when(),
            0,
            &PyramidConfig {
                min_dimension: 4,
                ..PyramidConfig::default()
            },
            DownsampleMethod::Mean,
            RowOrigin::North,
            ProjectionType::Geographic,
        )
        .unwrap()
}

fn levels_of(
    store: &Arc<FilesystemStore>,
    written: &MultiscaleWriteResult,
) -> MultiscaleGridProcessorFactory<Arc<FilesystemStore>> {
    MultiscaleGridProcessorFactory::new(
        store.clone(),
        "/g.zarr",
        written.multiscale_metadata.clone(),
        cache(),
        cfg(ZarrCompression::BloscZstd),
    )
    .with_dataset_metadata(GridMetadata::from(&written.zarr_metadata))
}

/// Levels 2 and 1 have lost their shard objects (their `zarr.json` is still there). Asking for
/// exactly level 2 is the `DataUnavailable` error; asking for "level 2 or finer" answers from
/// level 0, says so, and counts the two fall backs. With level 0 gone too there is nothing to
/// read and the answer is the error, not an all-missing grid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_level_whose_data_object_is_gone_is_answered_from_the_next_finer_level() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let bbox = BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3);
    let written = write_pyramid(store.clone(), &field_data());
    assert_eq!(written.num_levels, 3, "37 x 23 -> 18 x 11 -> 9 x 5");
    let shard = |level: usize| {
        dir.path()
            .join("g.zarr")
            .join(level.to_string())
            .join("c")
            .join("0")
            .join("0")
    };

    // intact: level 2 answers for itself
    let (region, level) = levels_of(&store, &written)
        .read_region_at_or_below_level(2, &bbox)
        .await
        .unwrap();
    assert_eq!((level, region.width, region.height), (2, 9, 5));

    std::fs::remove_file(shard(2)).unwrap();
    std::fs::remove_file(shard(1)).unwrap();
    let levels = levels_of(&store, &written);
    let strict = levels.read_region_at_level(2, &bbox).await;
    assert!(
        matches!(&strict, Err(e) if e.is_data_unavailable()),
        "exactly level 2: {:?}",
        strict.map(|r| r.data.len())
    );
    let before = grid_processor::pyramid_level_fallbacks();
    let (region, level) = levels
        .read_region_at_or_below_level(2, &bbox)
        .await
        .unwrap();
    assert_eq!((level, region.width, region.height), (0, W, H));
    assert_eq!(same_bits(&region.data, &field_data()), None);
    assert!(grid_processor::pyramid_level_fallbacks() >= before + 2);
    let (_, level) = levels.read_region_for_output(&bbox, (4, 4)).await.unwrap();
    assert_eq!(level, 0, "read_region_for_output reports the level it read");

    std::fs::remove_file(shard(0)).unwrap();
    let none = levels_of(&store, &written)
        .read_region_at_or_below_level(2, &bbox)
        .await;
    assert!(
        matches!(&none, Err(e) if e.is_data_unavailable()),
        "no level is readable: {:?}",
        none.map(|(r, l)| (r.data.len(), l))
    );
}

/// The other side of that check: a grid that really is all missing (a field with no data at
/// this hour) is written with its shard objects, and reads as an all-missing grid, not as an
/// error. zarrs leaves an all-fill chunk out of the store unless told otherwise; the writer
/// tells it otherwise and marks the array, and only marked arrays are checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_all_missing_grid_is_stored_and_reads_as_all_missing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let bbox = BoundingBox::new(GRID.0, GRID.1, GRID.2, GRID.3);
    let written = write_pyramid(store.clone(), &vec![f32::NAN; W * H]);
    for level in 0..written.num_levels {
        let shard = dir
            .path()
            .join("g.zarr")
            .join(level.to_string())
            .join("c")
            .join("0")
            .join("0");
        assert!(shard.exists(), "level {level} has its shard object");
    }
    let levels = levels_of(&store, &written);
    for want in 0..written.num_levels as u32 {
        let (region, level) = levels
            .read_region_at_or_below_level(want, &bbox)
            .await
            .unwrap();
        assert_eq!(level, want);
        assert!(!region.data.is_empty() && region.data.iter().all(|v| v.is_nan()));
    }
}
