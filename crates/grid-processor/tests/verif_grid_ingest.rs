//! Verification audit (area `grid`): the write side as ingestion uses it.
//!
//! Findings exercised (see `.verification/findings/grid.md`):
//! - F-GRID-07  the streaming GeoTIFF writer packs a partial-width edge chunk at the wrong stride
//! - F-GRID-12  `generate_pyramid` holds ~1.5 extra native-size copies while it runs
//!
//! Tests named `*_FAILS_*` are expected to fail today; they state the property that should hold.
#![allow(non_snake_case)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use grid_processor::{generate_pyramid, DownsampleMethod};
use zarrs::array::{Array, ArrayBuilder, DataType, FillValue};
use zarrs::array_subset::ArraySubset;
use zarrs_filesystem::FilesystemStore;

// ---------------------------------------------------------------------------------------------
// A peak-tracking allocator (this test binary only)
// ---------------------------------------------------------------------------------------------

struct Peak;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Peak = Peak;

/// Serialises the tests of this binary: the allocator counters are process-wide.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------------------------------------
// F-GRID-12
// ---------------------------------------------------------------------------------------------

/// docs/incident-2026-10-ingester-oom.md: a full-disk GOES band-2 grid is 1.9 GB per f32 copy
/// and the fix removed two full-size copies from `ingest_netcdf`. The pyramid step it then calls
/// starts with `data.to_vec()` (downsample.rs:238), a full-size copy that lives until level 1 is
/// done, and keeps every level twice for a moment (`data: new_data.clone()`, :266).
///
/// The levels themselves are 1/4 + 1/16 + ... < 1/3 of the native grid, and making level 1 from a
/// borrowed slice needs nothing more than level 1.
#[test]
fn verif_FAILS_building_a_pyramid_needs_less_than_one_extra_copy_of_the_native_grid() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (w, h) = (4096usize, 4096usize);
    let data = vec![1.0f32; w * h]; // 64 MiB
    let native = w * h * 4;

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let levels = generate_pyramid(&data, w, h, 256, DownsampleMethod::Mean);
    let peak = PEAK.load(Ordering::Relaxed) - before;
    let kept: usize = levels.iter().map(|l| l.data.len() * 4).sum();

    println!(
        "native grid {} MiB; pyramid keeps {} MiB; peak extra while building {} MiB = {:.2} x native",
        native >> 20,
        kept >> 20,
        peak >> 20,
        peak as f64 / native as f64
    );
    assert!(kept < native / 2);
    assert!(
        (peak as f64) < 0.75 * native as f64,
        "building the pyramid of a {} MiB grid held {} MiB beyond the grid itself ({:.2} x): {:.1} GB for a 1.9 GB full-disk band-2 grid",
        native >> 20,
        peak >> 20,
        peak as f64 / native as f64,
        1.9 * peak as f64 / native as f64
    );
}

// ---------------------------------------------------------------------------------------------
// F-GRID-07
// ---------------------------------------------------------------------------------------------

/// `ingestion::geotiff::write_zarr_chunk_row` (geotiff.rs:559-600), copied here verbatim apart
/// from the error type, because it is private to a crate whose public entry point needs object
/// storage and a catalog. It is what `stream_geotiff_to_zarr` writes every chunk with (any
/// GeoTIFF over 64 M pixels, and every large gzip one: the VIIRS night-lights grid).
fn write_zarr_chunk_row(
    array: &Array<FilesystemStore>,
    row_buffer: &[Vec<f32>],
    chunk_row: usize,
    width: usize,
    chunk_size: usize,
) -> Result<(), String> {
    let chunks_x = (width + chunk_size - 1) / chunk_size;

    for chunk_x in 0..chunks_x {
        let start_col = chunk_x * chunk_size;
        let end_col = (start_col + chunk_size).min(width);
        let chunk_width = end_col - start_col;
        let chunk_height = row_buffer.len();

        // Extract chunk data
        let mut chunk_data = Vec::with_capacity(chunk_height * chunk_width);
        for row in row_buffer {
            for col in start_col..end_col {
                chunk_data.push(if col < row.len() { row[col] } else { f32::NAN });
            }
        }

        // Pad to full chunk size if needed
        let full_chunk_size = chunk_size * chunk_size;
        while chunk_data.len() < full_chunk_size {
            chunk_data.push(f32::NAN);
        }

        // Write chunk
        let chunk_indices = vec![chunk_row as u64, chunk_x as u64];
        array
            .store_chunk_elements(&chunk_indices, &chunk_data)
            .map_err(|e| format!("Failed to write chunk [{}, {}]: {}", chunk_row, chunk_x, e))?;
    }

    Ok(())
}

/// A 20 x 12 image in 8-cell chunks (the real writer: 512): the last chunk column holds 4
/// columns. The rows of that chunk are pushed back to back, 4 values each, and the padding goes
/// at the END; the chunk is 8 wide, so row r of the image's last 4 columns must sit at offset
/// `r * 8`, not `r * 4`.
#[test]
fn verif_FAILS_the_streaming_geotiff_writer_keeps_the_last_partial_chunk_column_in_place() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (width, height, chunk) = (20usize, 12usize, 8usize);
    let value = |col: usize, row: usize| (col * 1000 + row) as f32;

    let dir = tempfile::tempdir().unwrap();
    let store = FilesystemStore::new(dir.path()).unwrap();
    let array = ArrayBuilder::new(
        vec![height as u64, width as u64],
        DataType::Float32,
        vec![chunk as u64, chunk as u64].try_into().unwrap(),
        FillValue::from(f32::NAN),
    )
    .build(Arc::new(store), "/0")
    .unwrap();

    // as stream_geotiff_to_zarr drives it: a buffer of up to `chunk` full-width rows per call
    let mut chunk_row = 0;
    let mut row_buffer: Vec<Vec<f32>> = Vec::new();
    for row in 0..height {
        row_buffer.push((0..width).map(|col| value(col, row)).collect());
        if (row + 1) % chunk == 0 {
            write_zarr_chunk_row(&array, &row_buffer, chunk_row, width, chunk).unwrap();
            chunk_row += 1;
            row_buffer.clear();
        }
    }
    if !row_buffer.is_empty() {
        write_zarr_chunk_row(&array, &row_buffer, chunk_row, width, chunk).unwrap();
    }
    array.store_metadata().unwrap();

    let back: Vec<f32> = array
        .retrieve_array_subset_elements(
            &ArraySubset::new_with_start_shape(vec![0, 0], vec![height as u64, width as u64])
                .unwrap(),
        )
        .unwrap();

    let mut wrong = Vec::new();
    for row in 0..height {
        for col in 0..width {
            let got = back[row * width + col];
            if got != value(col, row) {
                wrong.push((col, row, got));
            }
        }
    }
    // full-width chunk columns are intact
    assert!(wrong.iter().all(|(col, _, _)| *col >= 16), "{wrong:?}");
    let sample: Vec<String> = wrong
        .iter()
        .take(6)
        .map(|(c, r, got)| format!("({c},{r}) = {got}, want {}", value(*c, *r)))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of the {} cells in the last (4-wide) chunk column hold another cell's value or NaN: {}",
        wrong.len(),
        4 * height,
        sample.join("; ")
    );
}
