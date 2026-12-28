//! Verification audit (area `grid`): chunk cache correctness.
//!
//! Findings exercised here (see `.verification/findings/grid.md`):
//! - F-GRID-01  a dataset rewritten at the same storage path keeps serving the old chunks
//! - F-GRID-02  `ChunkCache::insert` leaks its memory accounting (duplicate key, entry-cap eviction)
//! - F-GRID-08  no single-flight: N concurrent cold reads of one chunk fetch it N times
//! - F-GRID-09  `with_metadata` still fetches `zarr.json` from the store for every request
//!
//! Tests named `*_FAILS_*` are expected to fail today; they state the property that should hold.

#![allow(non_snake_case)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::TimeZone;
use grid_processor::{
    BoundingBox, ChunkCache, GridMetadata, GridProcessorConfig, ZarrCompression, ZarrGridProcessor,
    ZarrWriter,
};
use tokio::sync::RwLock;
use zarrs_filesystem::FilesystemStore;

const MIB: usize = 1024 * 1024;

fn config(chunk: usize) -> GridProcessorConfig {
    GridProcessorConfig {
        zarr_chunk_size: chunk,
        zarr_compression: ZarrCompression::None,
        ..GridProcessorConfig::default()
    }
}

/// Write an unsharded array (one object per chunk) at `path` of `store`, every cell = `value`
/// plus a small per-cell term so transposition would show.
fn write_grid(
    store: Arc<FilesystemStore>,
    path: &str,
    width: usize,
    height: usize,
    chunk: usize,
    value: f32,
) -> GridMetadata {
    let data: Vec<f32> = (0..height)
        .flat_map(|r| (0..width).map(move |c| value + (c as f32) * 0.001 + (r as f32) * 0.000_01))
        .collect();
    let bbox = BoundingBox::new(0.0, 0.0, (width - 1) as f64, (height - 1) as f64);
    let result = ZarrWriter::new(config(chunk))
        .write(
            store,
            path,
            &data,
            width,
            height,
            &bbox,
            "mrms-qpe",
            "QPE_01H",
            "0 m above MSL",
            "mm",
            chrono::Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap(),
            0,
        )
        .expect("write");
    GridMetadata::from(&result.metadata)
}

// ---------------------------------------------------------------------------------------------
// F-GRID-01
// ---------------------------------------------------------------------------------------------

/// The ingester writes a grid to a path derived from model/run/parameter/level/step only
/// (`ingestion::grib2::build_storage_path`), and re-ingesting replaces the objects in place
/// (MRMS QPE_01H Pass1 -> Pass2 "replaces the Pass1 grid for that hour", docs/mrms-qpe-history.md;
/// every retried ingest, docs/ingest-cancel-safety.md). The chunk cache key is
/// `(hash(path), chunk_x, chunk_y)`: nothing in it changes when the data does, and nothing ever
/// invalidates it. A long-running reader therefore keeps answering with the replaced grid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_dataset_replaced_at_the_same_path_is_read_fresh_not_from_cached_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let cache = Arc::new(RwLock::new(ChunkCache::new(64 * MIB)));
    let path = "/grids/mrms-qpe/20261201_1200z/qpe_01h_0_m_above_msl_f000.zarr";

    // Pass1 grid: ~5 mm everywhere
    let meta = write_grid(store.clone(), path, 20, 12, 8, 5.0);
    let first = ZarrGridProcessor::with_metadata(
        store.clone(),
        path,
        meta.clone(),
        cache.clone(),
        config(8),
    )
    .unwrap()
    .read_cells(0..20, 0..12)
    .await
    .unwrap();
    assert!((first[0] - 5.0).abs() < 1e-6);

    // Pass2 arrives and replaces the grid at the same path: ~9 mm everywhere
    let meta2 = write_grid(store.clone(), path, 20, 12, 8, 9.0);

    // A new request (a new processor, as every request builds) sharing the service's cache
    let second =
        ZarrGridProcessor::with_metadata(store.clone(), path, meta2, cache.clone(), config(8))
            .unwrap()
            .read_cells(0..20, 0..12)
            .await
            .unwrap();

    // What is on disk now
    let truth = ZarrGridProcessor::with_metadata(
        store.clone(),
        path,
        meta,
        Arc::new(RwLock::new(ChunkCache::new(64 * MIB))),
        config(8),
    )
    .unwrap()
    .read_cells(0..20, 0..12)
    .await
    .unwrap();
    assert!(
        (truth[0] - 9.0).abs() < 1e-6,
        "the store holds the new grid"
    );

    assert_eq!(
        second[0], truth[0],
        "reader with a warm chunk cache answered {} (the replaced grid); the store holds {}",
        second[0], truth[0]
    );
}

/// What the fix rests on: two writes of the very same grid to the same path are told apart by
/// the array metadata (the writer's `write_id`), and one stored array always has one version.
#[test]
fn verif_each_write_of_a_grid_has_its_own_version() {
    use grid_processor::cache::dataset_version;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let version = || {
        dataset_version(
            zarrs::array::Array::open(store.clone(), "/g.zarr")
                .unwrap()
                .metadata(),
        )
    };
    write_grid(store.clone(), "/g.zarr", 20, 12, 8, 5.0);
    let first = version();
    assert_eq!(first, version(), "re-reading the same array");
    write_grid(store.clone(), "/g.zarr", 20, 12, 8, 5.0);
    assert_ne!(first, version(), "the same grid written again");
}

// ---------------------------------------------------------------------------------------------
// F-GRID-02
// ---------------------------------------------------------------------------------------------

/// `insert` adds the new size to `current_memory` but `LruCache::put` REPLACES an existing key's
/// value without the old size ever being subtracted.
#[test]
fn verif_FAILS_inserting_a_key_twice_counts_its_memory_twice() {
    let mut cache = ChunkCache::new(64 * MIB);
    let chunk = vec![1.0f32; 512 * 512]; // 1 MiB
    cache.insert((7, 0, 0), chunk.clone());
    cache.insert((7, 0, 0), chunk.clone());
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.memory_usage(),
        MIB,
        "one 1 MiB chunk is cached, {} bytes are accounted",
        cache.memory_usage()
    );
}

/// The consequence: phantom bytes are never released (eviction subtracts only what it pops), so
/// after enough duplicate inserts (every concurrent miss of one chunk is one, see F-GRID-08) the
/// accounted size sits at the limit and every insert first evicts everything else. A 64 MiB cache
/// ends up holding ONE 1 MiB chunk, for the rest of the process's life.
#[test]
fn verif_FAILS_duplicate_inserts_permanently_shrink_the_cache() {
    let mut cache = ChunkCache::new(64 * MIB);
    let chunk = vec![1.0f32; 512 * 512]; // 1 MiB
    for _ in 0..64 {
        cache.insert((1, 0, 0), chunk.clone()); // 64 concurrent misses of one chunk, over time
    }
    // now cache 32 distinct chunks: 32 MiB, half the budget
    for i in 0..32 {
        cache.insert((2, i, 0), chunk.clone());
    }
    assert!(
        cache.len() >= 32,
        "a 64 MiB cache holds {} of the last 32 one-MiB chunks (accounted {} MiB)",
        cache.len(),
        cache.memory_usage() / MIB
    );
}

/// The LRU's entry capacity is `memory_limit / 1 MiB`. Chunks smaller than 1 MiB (every edge
/// chunk, every overview level smaller than 512 x 512) reach the entry cap before the byte limit;
/// `LruCache::put` then drops the oldest entry itself and its bytes stay accounted forever.
#[test]
fn verif_FAILS_entries_evicted_by_the_entry_cap_stay_in_the_memory_accounting() {
    let mut cache = ChunkCache::new(32 * MIB); // entry cap 32
    let small = vec![0.5f32; 256 * 256]; // 256 KiB
    for i in 0..100 {
        cache.insert((3, i, 0), small.clone());
    }
    let real = cache.len() * small.len() * 4;
    assert_eq!(
        cache.memory_usage(),
        real,
        "{} entries = {} KiB are cached, {} KiB are accounted",
        cache.len(),
        real / 1024,
        cache.memory_usage() / 1024
    );
}

// ---------------------------------------------------------------------------------------------
// F-GRID-08 / F-GRID-09: what a request costs the store
// ---------------------------------------------------------------------------------------------

/// Counts reads of metadata documents and of chunk objects, and sleeps on chunk reads so that
/// concurrent requests really overlap (stands in for an S3 round trip).
struct CountingStore {
    inner: FilesystemStore,
    metadata_reads: AtomicUsize,
    chunk_reads: AtomicUsize,
    delay: std::time::Duration,
}

impl zarrs::storage::ReadableStorageTraits for CountingStore {
    fn get_partial_values_key(
        &self,
        key: &zarrs::storage::StoreKey,
        byte_ranges: &[zarrs::storage::byte_range::ByteRange],
    ) -> Result<Option<Vec<bytes::Bytes>>, zarrs::storage::StorageError> {
        if key.as_str().ends_with("zarr.json") {
            self.metadata_reads.fetch_add(1, Ordering::SeqCst);
        } else {
            self.chunk_reads.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
        }
        self.inner.get_partial_values_key(key, byte_ranges)
    }

    fn size_key(
        &self,
        key: &zarrs::storage::StoreKey,
    ) -> Result<Option<u64>, zarrs::storage::StorageError> {
        self.inner.size_key(key)
    }
}

fn counting(dir: &std::path::Path, delay_ms: u64) -> Arc<CountingStore> {
    Arc::new(CountingStore {
        inner: FilesystemStore::new(dir).unwrap(),
        metadata_reads: AtomicUsize::new(0),
        chunk_reads: AtomicUsize::new(0),
        delay: std::time::Duration::from_millis(delay_ms),
    })
}

/// 16 tiles of one map view land on the same cold chunk at once (a GFS chunk is 128 degrees
/// wide). Each misses the cache, each fetches and decodes the chunk, each inserts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verif_FAILS_concurrent_cold_reads_of_one_chunk_fetch_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let meta = write_grid(
        Arc::new(FilesystemStore::new(dir.path()).unwrap()),
        "/g.zarr",
        16,
        16,
        16,
        1.0,
    );
    let store = counting(dir.path(), 150);
    let cache = Arc::new(RwLock::new(ChunkCache::new(64 * MIB)));

    let mut tasks = Vec::new();
    for _ in 0..16 {
        let (store, cache, meta) = (store.clone(), cache.clone(), meta.clone());
        tasks.push(tokio::spawn(async move {
            ZarrGridProcessor::with_metadata(store, "/g.zarr", meta, cache, config(16))
                .unwrap()
                .read_cells(0..16, 0..16)
                .await
                .unwrap()
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().len(), 256);
    }

    let fetched = store.chunk_reads.load(Ordering::SeqCst);
    let stats = cache.read().await.stats();
    println!(
        "16 concurrent requests for one chunk: {fetched} store fetches, cache accounts {} bytes for {} entry of {} bytes",
        stats.memory_bytes,
        stats.entries,
        16 * 16 * 4
    );
    assert_eq!(
        fetched, 1,
        "one chunk was fetched from the store {fetched} times by 16 concurrent requests"
    );
}

/// Same scenario, the accounting side: the 16 inserts of the one chunk are accounted 16 times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verif_FAILS_concurrent_cold_reads_do_not_inflate_the_cache_accounting() {
    let dir = tempfile::tempdir().unwrap();
    let meta = write_grid(
        Arc::new(FilesystemStore::new(dir.path()).unwrap()),
        "/g.zarr",
        16,
        16,
        16,
        1.0,
    );
    let store = counting(dir.path(), 150);
    let cache = Arc::new(RwLock::new(ChunkCache::new(64 * MIB)));
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let (store, cache, meta) = (store.clone(), cache.clone(), meta.clone());
        tasks.push(tokio::spawn(async move {
            ZarrGridProcessor::with_metadata(store, "/g.zarr", meta, cache, config(16))
                .unwrap()
                .read_cells(0..16, 0..16)
                .await
                .unwrap()
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let stats = cache.read().await.stats();
    assert_eq!(stats.entries, 1);
    assert_eq!(
        stats.memory_bytes,
        (16 * 16 * 4) as u64,
        "1 entry of 1024 bytes is cached; {} bytes are accounted",
        stats.memory_bytes
    );
}

/// `with_metadata` reads `zarr.json` from the store for every processor it builds (it must: the
/// version of the stored array, which the chunk cache keys on, is in that document, and nothing
/// else it is given says whether the array was replaced). Every request builds a processor, so
/// a request answered entirely from the chunk cache still cost one store round trip.
///
/// A request does know more: the catalog entry it found the dataset through carries the
/// revision the dataset was registered at (`ingested_at`, [`grid_processor::catalog_revision`]).
/// `with_catalog_metadata` takes it, and is what `GridDataService` (point, region and area
/// reads) now builds its processors with. The audit's test called `with_metadata`, which has no
/// revision to go by and so can never be both fresh (F-GRID-01, above) and silent; it now drives
/// the constructor the requests use, and checks the other half too: a new revision reads the
/// document again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_FAILS_a_fully_cached_request_does_not_touch_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let meta = write_grid(
        Arc::new(FilesystemStore::new(dir.path()).unwrap()),
        "/g.zarr",
        16,
        16,
        16,
        1.0,
    );
    let store = counting(dir.path(), 0);
    let cache = Arc::new(RwLock::new(ChunkCache::new(64 * MIB)));
    let entry = serde_json::json!({ "ingested_at": 1_796_000_000 });
    let revision = grid_processor::catalog_revision(&entry);
    assert_eq!(revision.as_deref(), Some("1796000000"));

    let read = |revision: Option<String>| {
        let (store, meta, cache) = (store.clone(), meta.clone(), cache.clone());
        async move {
            ZarrGridProcessor::with_catalog_metadata(
                store,
                "/g.zarr",
                meta,
                revision.as_deref(),
                cache,
                config(16),
            )
            .await
            .unwrap()
            .read_cells(0..16, 0..16)
            .await
            .unwrap()
        }
    };
    read(revision.clone()).await; // warm
    let (meta_before, chunk_before) = (
        store.metadata_reads.load(Ordering::SeqCst),
        store.chunk_reads.load(Ordering::SeqCst),
    );
    for _ in 0..10 {
        read(revision.clone()).await;
    }
    let meta_reads = store.metadata_reads.load(Ordering::SeqCst) - meta_before;
    let chunk_reads = store.chunk_reads.load(Ordering::SeqCst) - chunk_before;
    println!("10 warm requests: {meta_reads} zarr.json reads, {chunk_reads} chunk reads");
    assert_eq!(chunk_reads, 0, "chunks are served from the cache");
    assert_eq!(
        meta_reads, 0,
        "10 fully cached requests read zarr.json from the store {meta_reads} times"
    );

    // The dataset is re-ingested: new data at the same path, and the catalog entry gets a new
    // revision. The first request at that revision reads the new document and the new chunks.
    write_grid(
        Arc::new(FilesystemStore::new(dir.path()).unwrap()),
        "/g.zarr",
        16,
        16,
        16,
        7.0,
    );
    let stale = read(revision.clone()).await;
    assert!(
        (stale[0] - 1.0).abs() < 1e-6,
        "the old revision is what the catalog still says"
    );
    let next =
        grid_processor::catalog_revision(&serde_json::json!({ "ingested_at": 1_796_000_060 }));
    let fresh = read(next.clone()).await;
    assert!(
        (fresh[0] - 7.0).abs() < 1e-6,
        "a new revision read {}",
        fresh[0]
    );
    assert!(store.metadata_reads.load(Ordering::SeqCst) > meta_before);
    // an entry without a revision (registered before the stamp existed) reads the document
    let before = store.metadata_reads.load(Ordering::SeqCst);
    read(None).await;
    assert!(store.metadata_reads.load(Ordering::SeqCst) > before);
}

// ---------------------------------------------------------------------------------------------
// Properties that hold
// ---------------------------------------------------------------------------------------------

/// Distinct datasets, and distinct pyramid levels of one dataset (their paths differ by the
/// level suffix), never share cache entries even when chunk coordinates coincide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verif_distinct_paths_do_not_share_cached_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FilesystemStore::new(dir.path()).unwrap());
    let cache = Arc::new(RwLock::new(ChunkCache::new(64 * MIB)));
    let meta_a = write_grid(store.clone(), "/a.zarr/0", 16, 16, 16, 1.0);
    let meta_b = write_grid(store.clone(), "/a.zarr/1", 16, 16, 16, 2.0);
    let a = ZarrGridProcessor::with_metadata(
        store.clone(),
        "/a.zarr/0",
        meta_a,
        cache.clone(),
        config(16),
    )
    .unwrap()
    .read_cells(0..16, 0..16)
    .await
    .unwrap();
    let b = ZarrGridProcessor::with_metadata(
        store.clone(),
        "/a.zarr/1",
        meta_b,
        cache.clone(),
        config(16),
    )
    .unwrap()
    .read_cells(0..16, 0..16)
    .await
    .unwrap();
    assert!((a[0] - 1.0).abs() < 1e-6 && (b[0] - 2.0).abs() < 1e-6);
    assert_eq!(cache.read().await.stats().entries, 2);
}

/// The byte limit is never exceeded by what is really held (the accounting only errs high).
#[test]
fn verif_real_memory_never_exceeds_the_limit() {
    let mut cache = ChunkCache::new(8 * MIB);
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let mut held: std::collections::HashMap<(u64, usize, usize), usize> = Default::default();
    for _ in 0..5000 {
        let key = (next(4), next(40) as usize, 0usize);
        let cells = 1 + next(400_000) as usize;
        cache.insert(key, vec![0.0; cells]);
        held.insert(key, cells * 4);
        let real: usize = held
            .iter()
            .filter(|(k, _)| cache.contains(k))
            .map(|(_, s)| *s)
            .sum();
        assert!(
            real <= 8 * MIB,
            "really held {real} bytes of an 8 MiB cache"
        );
        assert!(cache.memory_usage() >= real, "accounting below reality");
    }
}
