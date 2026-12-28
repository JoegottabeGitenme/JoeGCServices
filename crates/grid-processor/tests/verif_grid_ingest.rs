//! Verification audit (area `grid`): the write side as ingestion uses it.
//!
//! Findings exercised (see `.verification/findings/grid.md`):
//! - F-GRID-12  `generate_pyramid` holds ~1.5 extra native-size copies while it runs
//!
//! F-GRID-07 (the streaming GeoTIFF writer packs a partial-width edge chunk at the wrong stride)
//! was reproduced here on a verbatim COPY of the private `ingestion::geotiff::write_zarr_chunk_row`,
//! which could never turn green when the real function was fixed. Its test now drives the real
//! function: `ingestion::geotiff::tests::the_streaming_writer_keeps_partial_edge_chunks_in_place`
//! (`cargo test -p ingestion --lib the_streaming_writer`).
#![allow(non_snake_case)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use grid_processor::{generate_pyramid, DownsampleMethod};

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
/// started with `data.to_vec()`, a full-size copy that lived until level 1 was done, and kept
/// every level twice for a moment (`data: new_data.clone()`).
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
