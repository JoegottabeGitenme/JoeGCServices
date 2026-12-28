//! LRU cache for decompressed grid chunks.

use lru::LruCache;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::OnceCell;

use crate::types::CacheStats;

/// Cache key for chunks: (zarr_path_hash, chunk_x, chunk_y).
pub type ChunkKey = (u64, usize, usize);

/// A decoded chunk as the cache holds and hands it out: shared, so a hit is a reference-count
/// bump and not a copy of the chunk (1 MiB for a full 512 x 512 chunk).
pub type CachedChunk = Arc<[f32]>;

/// The fetch of one chunk that is under way: everyone who misses the cache for the same chunk
/// while it runs waits on the same cell instead of fetching the chunk again
/// (see [`ChunkCache::join_flight`]).
pub type ChunkFlight = Arc<OnceCell<CachedChunk>>;

/// An array as it was last opened from the store: what is needed to build it again without
/// reading its `zarr.json` (see [`ChunkCache::opened_array`]).
#[derive(Debug, Clone)]
pub struct OpenedArray {
    /// The array's metadata document.
    pub metadata: Arc<zarrs::metadata::ArrayMetadata>,
    /// Node path the array was found at (the path asked for, or its `/0` for a pyramid group).
    pub array_path: String,
    /// When the document was read from the store.
    pub opened_at: std::time::Instant,
}

/// Most arrays whose metadata document is remembered (a few hundred bytes to a few KiB each).
const OPENED_ARRAYS: usize = 8192;

/// LRU cache for decompressed chunks with memory-bounded eviction.
pub struct ChunkCache {
    cache: LruCache<ChunkKey, CachedChunk>,
    /// Chunks being fetched right now, by key.
    in_flight: HashMap<ChunkKey, ChunkFlight>,
    /// Metadata documents of arrays opened before, by (storage path, catalog revision).
    opened: LruCache<(String, String), OpenedArray>,
    memory_limit: usize,
    current_memory: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

impl ChunkCache {
    /// Create a new chunk cache with the given memory limit in bytes.
    pub fn new(memory_limit: usize) -> Self {
        Self {
            // Bytes are the bound, not entries: chunks come in every size (edge chunks, small
            // overview levels), and an entry cap made the LRU drop entries behind the memory
            // accounting's back.
            cache: LruCache::unbounded(),
            in_flight: HashMap::new(),
            opened: LruCache::new(
                std::num::NonZeroUsize::new(OPENED_ARRAYS).expect("a non-zero constant"),
            ),
            memory_limit,
            current_memory: 0,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Try to get a chunk from the cache.
    ///
    /// Returns `Some(data)` if found (cache hit), `None` if not found (cache miss). The chunk is
    /// shared with the cache, not copied.
    pub fn get(&mut self, key: &ChunkKey) -> Option<CachedChunk> {
        if let Some(data) = self.cache.get(key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(Arc::clone(data))
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// The fetch of `key` that is under way, or a new one if there is none: the caller (and
    /// everyone else who gets the same flight) runs `flight.get_or_try_init(fetch)`, so the
    /// chunk is fetched by one of them and the rest wait for it. Whoever fetched it calls
    /// [`Self::end_flight`]. Call after a miss, under the same lock as the `get`.
    pub fn join_flight(&mut self, key: ChunkKey) -> ChunkFlight {
        Arc::clone(self.in_flight.entry(key).or_default())
    }

    /// Forget the flight of `key` (if it still is `flight`): the chunk is in the cache now, or
    /// its fetch failed and the next request should start afresh.
    pub fn end_flight(&mut self, key: &ChunkKey, flight: &ChunkFlight) {
        if self
            .in_flight
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            self.in_flight.remove(key);
        }
    }

    /// Number of chunk fetches under way.
    pub fn flights(&self) -> usize {
        self.in_flight.len()
    }

    /// The metadata document of the array at `path`, as read from the store when the catalog
    /// entry of that dataset had `revision`. The catalog gives a dataset a new revision every
    /// time it is (re-)registered, so the pair names one stored version of the array, and a
    /// request that finds it need not read `zarr.json` again.
    pub fn opened_array(&mut self, path: &str, revision: &str) -> Option<OpenedArray> {
        self.opened
            .get(&(path.to_string(), revision.to_string()))
            .cloned()
    }

    /// Remember the metadata document read for `path` at catalog `revision`.
    pub fn remember_opened_array(&mut self, path: &str, revision: &str, opened: OpenedArray) {
        self.opened
            .put((path.to_string(), revision.to_string()), opened);
    }

    /// Check if a key exists in the cache without updating LRU order.
    pub fn contains(&self, key: &ChunkKey) -> bool {
        self.cache.contains(key)
    }

    /// Insert a chunk into the cache.
    ///
    /// If the cache is at capacity, the least recently used entries
    /// will be evicted to make room. Inserting a key that is already cached replaces its
    /// value (and its share of the memory accounting).
    pub fn insert(&mut self, key: ChunkKey, data: impl Into<CachedChunk>) {
        let data: CachedChunk = data.into();
        let data_size = Self::size_of(&data);

        // The entry being replaced no longer counts (concurrent misses of one chunk each insert
        // it; without this every duplicate left its bytes accounted for good).
        if let Some(replaced) = self.cache.pop(&key) {
            self.current_memory = self.current_memory.saturating_sub(Self::size_of(&replaced));
        }

        // Only insert if the data fits at all; do not empty the cache for a chunk that cannot
        if data_size > self.memory_limit {
            return;
        }

        // Evict if necessary to make room
        while self.current_memory + data_size > self.memory_limit {
            let Some((_, evicted)) = self.cache.pop_lru() else {
                break;
            };
            self.current_memory = self.current_memory.saturating_sub(Self::size_of(&evicted));
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }

        self.cache.put(key, data);
        self.current_memory += data_size;
    }

    /// Bytes a cached chunk is accounted as.
    fn size_of(data: &[f32]) -> usize {
        std::mem::size_of_val(data)
    }

    /// Get cache statistics.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries: self.cache.len(),
            memory_bytes: self.current_memory as u64,
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    /// Clear all entries from the cache.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.opened.clear();
        self.current_memory = 0;
    }

    /// Evict entries to reach target memory usage.
    ///
    /// Returns the number of entries evicted.
    pub fn evict_to_target(&mut self, target_bytes: usize) -> usize {
        let mut evicted = 0;
        while self.current_memory > target_bytes && !self.cache.is_empty() {
            if let Some((_, data)) = self.cache.pop_lru() {
                let data_size = data.len() * std::mem::size_of::<f32>();
                self.current_memory = self.current_memory.saturating_sub(data_size);
                self.evictions.fetch_add(1, Ordering::Relaxed);
                evicted += 1;
            }
        }
        evicted
    }

    /// Partial eviction for memory pressure: drop least-recently-used chunks until the cache
    /// holds at most half of its byte budget ([`Self::memory_limit`] / 2).
    ///
    /// The most recently used chunks (the ones the tiles being rendered right now read) stay,
    /// so a pressure pass no longer makes every render re-read its chunks from object storage
    /// the way [`Self::clear`] does. Remembered array metadata and fetches under way are left
    /// alone (a few KiB each; dropping them frees nothing worth having). A cache that already
    /// is at or below half its budget is not touched.
    ///
    /// Returns `(entries evicted, bytes freed)`.
    pub fn evict_lru_to_half_budget(&mut self) -> (usize, u64) {
        let before = self.current_memory;
        let evicted = self.evict_to_target(self.memory_limit / 2);
        (evicted, before.saturating_sub(self.current_memory) as u64)
    }

    /// Get the current memory usage in bytes.
    pub fn memory_usage(&self) -> usize {
        self.current_memory
    }

    /// Get the memory limit in bytes.
    pub fn memory_limit(&self) -> usize {
        self.memory_limit
    }

    /// Get the number of entries in the cache.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Check if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }
}

/// Helper function to compute a hash for the zarr path.
/// Used as part of the cache key to distinguish chunks from different grids.
pub fn hash_path(path: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

/// The version of a stored array: a hash of its metadata document (`zarr.json`).
///
/// The writers stamp every write with a unique `write_id` attribute and store the metadata
/// after the data, so this changes exactly when the array at a path has been replaced. Arrays
/// written before the attribute existed still get a stable version (it changes when a
/// replacement is written by a current writer).
pub fn dataset_version(metadata: &zarrs::metadata::ArrayMetadata) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    // serde_json maps are ordered, so equal documents serialize to equal bytes
    serde_json::to_vec(metadata)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

/// First component of a [`ChunkKey`]: the dataset's path AND the version of the array stored
/// there. A path alone is not enough: re-ingesting a dataset overwrites the objects in place
/// (same model, run, parameter, level => same path), and chunks cached from the replaced array
/// would keep being served. Entries of a replaced version are never asked for again and leave
/// through the LRU.
pub fn dataset_cache_key(path: &str, version: u64) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    version.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_insert_and_get() {
        let mut cache = ChunkCache::new(1024 * 1024); // 1MB

        let key = (123, 0, 0);
        let data: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];

        assert!(cache.get(&key).is_none());
        cache.insert(key, data.clone());
        let hit = cache.get(&key).expect("cached");
        assert_eq!(&hit[..], &data[..]);
        // a hit shares the cached chunk instead of copying it
        assert!(Arc::ptr_eq(&hit, &cache.get(&key).unwrap()));
    }

    #[test]
    fn one_flight_per_key_until_it_ends() {
        let mut cache = ChunkCache::new(1024);
        let first = cache.join_flight((1, 0, 0));
        let second = cache.join_flight((1, 0, 0));
        let other = cache.join_flight((1, 1, 0));
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(cache.flights(), 2);
        // ending a flight that is not the current one of its key changes nothing
        cache.end_flight(&(1, 1, 0), &first);
        assert_eq!(cache.flights(), 2);
        cache.end_flight(&(1, 0, 0), &second);
        cache.end_flight(&(1, 1, 0), &other);
        assert_eq!(cache.flights(), 0);
        assert!(!Arc::ptr_eq(&first, &cache.join_flight((1, 0, 0))));
    }

    #[test]
    fn test_cache_lru_eviction() {
        // Small cache that can only hold a few entries
        let mut cache = ChunkCache::new(64); // 64 bytes = 16 f32s max

        // Insert entries that will fill the cache
        for i in 0..10 {
            let key = (0, i, 0);
            let data: Vec<f32> = vec![i as f32; 4]; // 16 bytes each
            cache.insert(key, data);
        }

        // Earlier entries should have been evicted
        assert!(cache.get(&(0, 0, 0)).is_none());

        // Later entries should still be present
        assert!(cache.get(&(0, 9, 0)).is_some());

        // Check eviction count
        let stats = cache.stats();
        assert!(stats.evictions > 0);
    }

    #[test]
    fn test_cache_stats() {
        let mut cache = ChunkCache::new(1024 * 1024);

        // Generate some hits and misses
        let key1 = (0, 0, 0);
        let key2 = (0, 1, 0);
        let data: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];

        cache.insert(key1, data.clone());

        // Hit
        cache.get(&key1);
        // Miss
        cache.get(&key2);

        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.entries, 1);
    }

    #[test]
    fn test_cache_clear() {
        let mut cache = ChunkCache::new(1024 * 1024);

        let key = (0, 0, 0);
        let data: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];
        cache.insert(key, data);

        assert!(!cache.is_empty());
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.memory_usage(), 0);
    }

    #[test]
    fn test_evict_to_target() {
        let mut cache = ChunkCache::new(1024);

        // Fill cache with several entries
        for i in 0..10 {
            let key = (0, i, 0);
            let data: Vec<f32> = vec![i as f32; 16]; // 64 bytes each
            cache.insert(key, data);
        }

        let before = cache.memory_usage();
        let evicted = cache.evict_to_target(before / 2);
        assert!(evicted > 0);
        assert!(cache.memory_usage() <= before / 2);
    }

    /// WX-142: memory pressure evicts the least recently used half of the budget, not the
    /// whole cache.
    #[test]
    fn evict_lru_to_half_budget_keeps_the_most_recently_used_chunks() {
        // budget 640 bytes = ten 64-byte chunks
        let mut cache = ChunkCache::new(640);
        for i in 0..10 {
            cache.insert((0, i, 0), vec![i as f32; 16]);
        }
        assert_eq!(cache.memory_usage(), 640);
        // chunk 0 is the oldest insert, but it was just used
        assert!(cache.get(&(0, 0, 0)).is_some());
        cache.remember_opened_array(
            "grids/a.zarr",
            "rev",
            OpenedArray {
                metadata: Arc::new(
                    serde_json::from_str(
                        r#"{"zarr_format":3,"node_type":"array","shape":[1],"data_type":"float32","chunk_grid":{"name":"regular","configuration":{"chunk_shape":[1]}},"chunk_key_encoding":{"name":"default"},"fill_value":0.0,"codecs":[{"name":"bytes"}]}"#,
                    )
                    .expect("array metadata"),
                ),
                array_path: "/".to_string(),
                opened_at: std::time::Instant::now(),
            },
        );
        let evictions_before = cache.stats().evictions;

        let (evicted, bytes) = cache.evict_lru_to_half_budget();

        assert_eq!((evicted, bytes), (5, 320));
        assert_eq!(cache.memory_usage(), 320);
        assert_eq!(cache.len(), 5);
        assert_eq!(cache.stats().evictions, evictions_before + 5);
        // least recently used went: 1..=5; kept: 6..=9 and the freshly used 0
        for i in 1..=5 {
            assert!(!cache.contains(&(0, i, 0)), "chunk {i} should be evicted");
        }
        for i in [0, 6, 7, 8, 9] {
            assert!(cache.contains(&(0, i, 0)), "chunk {i} should be kept");
        }
        // array metadata is not chunk memory and survives
        assert!(cache.opened_array("grids/a.zarr", "rev").is_some());

        // already at half the budget: nothing more to do
        assert_eq!(cache.evict_lru_to_half_budget(), (0, 0));
        assert_eq!(cache.len(), 5);

        // uneven sizes: stops as soon as usage is <= half, never empties needlessly
        let mut cache = ChunkCache::new(1000);
        cache.insert((1, 0, 0), vec![0.0; 100]); // 400 bytes, oldest
        cache.insert((1, 1, 0), vec![0.0; 50]); // 200
        cache.insert((1, 2, 0), vec![0.0; 75]); // 300
        assert_eq!(cache.evict_lru_to_half_budget(), (1, 400));
        assert_eq!(cache.memory_usage(), 500);
        // an empty cache is fine
        assert_eq!(ChunkCache::new(0).evict_lru_to_half_budget(), (0, 0));
    }

    /// The accounting is exactly what is held, whatever the mix of sizes, duplicate keys and
    /// evictions.
    #[test]
    fn memory_usage_is_the_sum_of_what_is_cached() {
        let mut cache = ChunkCache::new(4096);
        let mut held: std::collections::HashMap<ChunkKey, usize> = Default::default();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for _ in 0..2000 {
            let key = (next(3), next(12) as usize, 0);
            let cells = 1 + next(300) as usize;
            cache.insert(key, vec![0.0; cells]);
            held.insert(key, cells * 4);
            held.retain(|k, _| cache.contains(k));
            assert_eq!(cache.memory_usage(), held.values().sum::<usize>());
            assert_eq!(cache.len(), held.len());
            assert!(cache.memory_usage() <= cache.memory_limit());
        }
        // a chunk larger than the whole budget is not cached and does not empty the cache
        let before = cache.len();
        cache.insert((9, 9, 9), vec![0.0; 2000]);
        assert!(!cache.contains(&(9, 9, 9)));
        assert_eq!(cache.len(), before);
    }

    #[test]
    fn test_hash_path() {
        let hash1 = hash_path("grids/gfs/20241212/TMP.zarr");
        let hash2 = hash_path("grids/gfs/20241212/TMP.zarr");
        let hash3 = hash_path("grids/hrrr/20241212/TMP.zarr");

        assert_eq!(hash1, hash2);
        assert_ne!(hash1, hash3);
    }
}
