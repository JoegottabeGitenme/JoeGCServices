//! Zarr V3 grid processor implementation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

use async_trait::async_trait;
use tracing::{debug, error, warn};
use zarrs::array::Array;
use zarrs::array_subset::ArraySubset;
use zarrs::storage::{ReadableStorageTraits, StoreKey};

use crate::cache::{dataset_cache_key, dataset_version, CachedChunk, ChunkCache, OpenedArray};
use crate::config::GridProcessorConfig;
use crate::error::{GridProcessorError, Result};
use crate::projection::NativeGrid;
use crate::types::{
    BoundingBox, CacheStats, GridMetadata, GridRegion, MultiscaleMetadata, ProjectionType,
    PyramidLevel, RowOrigin,
};
use crate::window::{cell_range, Footprint, NativeWindow};
use crate::writer::SHARD_ALWAYS_STORED_ATTRIBUTE;

use super::GridProcessor;

/// Exclusive end index of the grid points at or before `offset_cells` (an offset from the first
/// point, in grid spacings), capped at `n`. Point `k` sits at offset `k`, so a request ending
/// exactly on a point includes it; `ceil` excluded it (a full-grid read lost its last column and
/// row). The epsilon absorbs floating-point error in the division.
fn end_index(offset_cells: f64, n: usize) -> usize {
    ((offset_cells + 1e-9).floor() + 1.0).clamp(0.0, n as f64) as usize
}

/// Most chunk fetches one request keeps in flight. Each occupies a blocking-pool thread while
/// it waits on storage, and holds one decoded chunk in memory.
const MAX_CONCURRENT_CHUNK_READS: usize = 8;

/// The key of an array's single data object, if a missing object there means missing DATA.
///
/// The ingester writes each pyramid level as one shard object. Zarr answers a read of an absent
/// chunk with the fill value, so a level whose shard is gone while its `zarr.json` remains
/// (retention deletes a dataset's objects one by one, a re-ingest uploads them one by one) read
/// as an all-missing grid, successfully: a transparent tile indistinguishable from "no echo".
///
/// An absent object is only proof of that when the writer always stores the shard, even for a
/// grid that is all fill value (zarrs otherwise omits it). Writers that do say so with
/// [`SHARD_ALWAYS_STORED_ATTRIBUTE`]; for arrays without it (written before the attribute
/// existed, or not sharded) an absent object keeps its Zarr meaning and this returns `None`.
fn single_data_object<S: ReadableStorageTraits + ?Sized + 'static>(
    array: &Array<S>,
) -> Option<StoreKey> {
    let promised = array
        .attributes()
        .get(SHARD_ALWAYS_STORED_ATTRIBUTE)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let one_object = array
        .chunk_grid_shape()
        .is_some_and(|shape| shape.iter().all(|n| *n == 1));
    (promised && one_object).then(|| array.chunk_key(&vec![0; array.dimensionality()]))
}

/// How long a remembered metadata document is trusted before it is read from the store again
/// (see [`ZarrGridProcessor::with_catalog_metadata`]).
pub const REVALIDATE_OPENED_AFTER: std::time::Duration = std::time::Duration::from_secs(300);

/// The catalog's revision of a dataset, from the `zarr_metadata` document of its catalog entry:
/// the `ingested_at` stamp `storage::Catalog::register_dataset` writes into it on every
/// registration. `None` for an entry registered before the stamp existed.
pub fn catalog_revision(zarr_metadata: &serde_json::Value) -> Option<String> {
    zarr_metadata
        .get("ingested_at")
        .filter(|v| !v.is_null())
        .map(|v| v.to_string())
}

/// Reads that were answered from a finer pyramid level because the level asked for had no
/// data (process-wide; see [`pyramid_level_fallbacks`]).
static LEVEL_FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// How many reads this process has answered from a finer pyramid level than the one chosen,
/// because the chosen level's data was not there. For a metric / health page: a number that
/// keeps growing means levels are missing in storage.
pub fn pyramid_level_fallbacks() -> u64 {
    LEVEL_FALLBACKS.load(Ordering::Relaxed)
}

/// Count and log one fall back from `level` of the dataset at `path` to the next finer level.
pub(crate) fn note_level_fallback(path: &str, level: u32, error: &GridProcessorError) {
    LEVEL_FALLBACKS.fetch_add(1, Ordering::Relaxed);
    warn!(
        path = %path,
        level = level,
        fallback_level = level.saturating_sub(1),
        error = %error,
        pyramid_level_fallbacks_total = pyramid_level_fallbacks(),
        "Pyramid level has no data; reading the next finer level instead"
    );
}

/// Grid processor implementation using Zarr V3 with sharding.
///
/// This processor efficiently reads grid data by:
/// 1. Calculating which chunks intersect the requested region
/// 2. Fetching only those chunks via byte-range requests
/// 3. Caching decompressed chunks for reuse across requests
pub struct ZarrGridProcessor<S: ReadableStorageTraits> {
    /// The Zarr array.
    array: Arc<Array<S>>,
    /// The store the array is read from (for the presence check of its data object).
    store: Arc<S>,
    /// Key of the array's ONE data object, when it has exactly one and its writer promised to
    /// store it whatever the data (see [`single_data_object`]). `None` otherwise.
    data_object: Option<StoreKey>,
    /// Storage path (for cache key generation).
    path: String,
    /// Hash of the path and of the version of the array stored there, for cache keys: a
    /// dataset replaced at the same path gets new keys (see `dataset_cache_key`).
    path_hash: u64,
    /// Grid metadata extracted from Zarr attributes.
    metadata: GridMetadata,
    /// The grid's own projection, for locating a point on a Lambert / polar / Mercator grid.
    /// `None` for geographic grids (and for a projected model this build does not know).
    native: Option<NativeGrid>,
    /// Shared chunk cache for decompressed data.
    chunk_cache: Arc<RwLock<ChunkCache>>,
    /// Configuration.
    #[allow(dead_code)]
    config: GridProcessorConfig,
}

impl<S: ReadableStorageTraits + Send + Sync + 'static> ZarrGridProcessor<S> {
    /// Open a Zarr array from storage.
    ///
    /// # Arguments
    /// * `storage` - The storage backend
    /// * `path` - Path to the Zarr array
    /// * `config` - Processor configuration
    ///
    /// # Returns
    /// A new ZarrGridProcessor instance
    ///
    /// For multiscale (pyramid) stores, this will automatically open level 0 (native resolution).
    pub fn open(storage: S, path: &str, config: GridProcessorConfig) -> Result<Self> {
        let store = Arc::new(storage);

        // Try to open as an array first, if that fails try level 0 for pyramid stores
        let array = match Array::open(store.clone(), path) {
            Ok(arr) => arr,
            Err(e) => {
                // Might be a group (pyramid store), try level 0
                let level0_path = format!("{}/0", path.trim_end_matches('/'));
                Array::open(store.clone(), &level0_path)
                    .map_err(|e2| Self::classify_open_error(path, &e, &e2))?
            }
        };

        // Extract metadata from Zarr attributes
        let metadata = Self::extract_metadata(&array)?;

        // Create chunk cache
        let chunk_cache = Arc::new(RwLock::new(ChunkCache::new(
            config.chunk_cache_size_bytes(),
        )));

        let path_hash = dataset_cache_key(path, dataset_version(array.metadata()));

        let native = NativeGrid::for_model(&metadata.model, metadata.projection);
        Ok(Self {
            data_object: single_data_object(&array),
            store,
            array: Arc::new(array),
            path: path.to_string(),
            path_hash,
            metadata,
            native,
            chunk_cache,
            config,
        })
    }

    /// Create a processor with pre-populated metadata (for use with catalog-cached metadata).
    ///
    /// This reads the array's `zarr.json` from the store (one round trip per call): the version
    /// of the stored array, which the chunk cache keys on, comes from that document. A caller
    /// that has the catalog's revision of the dataset uses [`Self::with_catalog_metadata`],
    /// which reads it once per revision.
    ///
    /// For multiscale (pyramid) stores, this will automatically open level 0 (native resolution).
    pub fn with_metadata(
        storage: S,
        path: &str,
        metadata: GridMetadata,
        chunk_cache: Arc<RwLock<ChunkCache>>,
        config: GridProcessorConfig,
    ) -> Result<Self> {
        Self::open_from_store(Arc::new(storage), path, metadata, chunk_cache, config)
    }

    /// [`Self::with_metadata`] for a caller that knows which revision of the dataset the
    /// catalog holds (`revision`: the `ingested_at` stamp the catalog puts into a dataset's
    /// `zarr_metadata` every time it is registered, see [`catalog_revision`]).
    ///
    /// The array's metadata document is read from the store the first time a (path, revision)
    /// pair is seen and remembered in the shared [`ChunkCache`]; later requests for the same
    /// pair build the array from the remembered document, so a request answered from cached
    /// chunks does not touch the store at all. A re-ingested dataset gets a new revision when it
    /// is registered, which reads the new document (and, through its `write_id`, gives the
    /// chunks new cache keys). A remembered document is read again after
    /// [`REVALIDATE_OPENED_AFTER`], which bounds how long a replacement that did not change the
    /// revision (two registrations within the stamp's one-second resolution) can go unnoticed.
    ///
    /// `revision: None` (an entry registered before the stamp existed) is `with_metadata`.
    pub async fn with_catalog_metadata(
        storage: S,
        path: &str,
        metadata: GridMetadata,
        revision: Option<&str>,
        chunk_cache: Arc<RwLock<ChunkCache>>,
        config: GridProcessorConfig,
    ) -> Result<Self> {
        let store = Arc::new(storage);
        let Some(revision) = revision else {
            return Self::open_from_store(store, path, metadata, chunk_cache, config);
        };

        let remembered = chunk_cache
            .write()
            .await
            .opened_array(path, revision)
            .filter(|opened| opened.opened_at.elapsed() < REVALIDATE_OPENED_AFTER);
        if let Some(opened) = remembered {
            if let Ok(array) = Array::new_with_metadata(
                store.clone(),
                &opened.array_path,
                (*opened.metadata).clone(),
            ) {
                return Ok(Self::from_array(
                    array,
                    store,
                    path,
                    metadata,
                    chunk_cache,
                    config,
                ));
            }
        }

        let processor = Self::open_from_store(store, path, metadata, chunk_cache.clone(), config)?;
        chunk_cache.write().await.remember_opened_array(
            path,
            revision,
            OpenedArray {
                metadata: Arc::new(processor.array.metadata().clone()),
                array_path: processor.array.path().as_str().to_string(),
                opened_at: std::time::Instant::now(),
            },
        );
        Ok(processor)
    }

    /// Open the array at `path` (or its level 0) from the store and wrap it.
    fn open_from_store(
        store: Arc<S>,
        path: &str,
        metadata: GridMetadata,
        chunk_cache: Arc<RwLock<ChunkCache>>,
        config: GridProcessorConfig,
    ) -> Result<Self> {
        debug!(
            path = %path,
            model = %metadata.model,
            parameter = %metadata.parameter,
            shape = ?metadata.shape,
            chunk_shape = ?metadata.chunk_shape,
            "Opening Zarr array with pre-populated metadata"
        );

        // Try to open as an array first
        let array = match Array::open(store.clone(), path) {
            Ok(arr) => arr,
            Err(e) => {
                // If it fails, it might be a group (multiscale pyramid)
                // Try opening level 0 instead
                let level0_path = format!("{}/0", path.trim_end_matches('/'));
                debug!(
                    path = %path,
                    level0_path = %level0_path,
                    error = %e,
                    "Failed to open as array, trying level 0 for pyramid store"
                );

                Array::open(store.clone(), &level0_path).map_err(|e2| {
                    error!(
                        path = %path,
                        level0_path = %level0_path,
                        error = %e2,
                        original_error = %e,
                        "Failed to open Zarr array (tried both root and level 0)"
                    );
                    Self::classify_open_error(path, &e, &e2)
                })?
            }
        };

        debug!(
            path = %path,
            model = %metadata.model,
            parameter = %metadata.parameter,
            "Successfully opened Zarr array"
        );

        Ok(Self::from_array(
            array,
            store,
            path,
            metadata,
            chunk_cache,
            config,
        ))
    }

    /// A processor over an array that is already built (opened, or made from its remembered
    /// metadata document).
    fn from_array(
        array: Array<S>,
        store: Arc<S>,
        path: &str,
        metadata: GridMetadata,
        chunk_cache: Arc<RwLock<ChunkCache>>,
        config: GridProcessorConfig,
    ) -> Self {
        let path_hash = dataset_cache_key(path, dataset_version(array.metadata()));
        let native = NativeGrid::for_model(&metadata.model, metadata.projection);
        Self {
            data_object: single_data_object(&array),
            store,
            array: Arc::new(array),
            path: path.to_string(),
            path_hash,
            metadata,
            native,
            chunk_cache,
            config,
        }
    }

    /// Classify an open error as either DataUnavailable (missing metadata = missing data)
    /// or a generic OpenFailed error.
    ///
    /// When both Array::open attempts fail with "metadata is missing", this strongly indicates
    /// the Zarr data has been removed from storage (e.g., expired by cleanup) while the catalog
    /// entry still exists. We return a clear DataUnavailable error instead of the cryptic
    /// zarrs library error.
    fn classify_open_error(
        path: &str,
        primary_error: &impl std::fmt::Display,
        fallback_error: &impl std::fmt::Display,
    ) -> GridProcessorError {
        let primary_msg = primary_error.to_string();
        let fallback_msg = fallback_error.to_string();

        if primary_msg.contains("metadata is missing")
            || fallback_msg.contains("metadata is missing")
        {
            GridProcessorError::data_unavailable(format!(
                "No grid data found at '{}' — the data may not have been ingested yet \
                 or may have expired and been cleaned up",
                path.trim_start_matches('/')
            ))
        } else {
            GridProcessorError::open_failed(format!(
                "Failed to open as array ({}) or level 0 ({})",
                primary_msg, fallback_msg
            ))
        }
    }

    /// Extract metadata from Zarr array attributes.
    fn extract_metadata(array: &Array<S>) -> Result<GridMetadata> {
        let attrs = array.attributes();
        let shape = array.shape();

        // Ensure we have at least 2 dimensions
        if shape.len() < 2 {
            return Err(GridProcessorError::invalid_metadata(
                "Array must have at least 2 dimensions",
            ));
        }

        // Get chunk shape from array configuration
        let chunk_grid = array.chunk_grid();
        // Use origin [0, 0] for getting chunk shape
        let origin = vec![0u64; shape.len()];
        let chunk_shape = chunk_grid
            .chunk_shape(&origin, array.shape())
            .map_err(|e| GridProcessorError::invalid_metadata(e.to_string()))?
            .ok_or_else(|| GridProcessorError::invalid_metadata("missing chunk shape"))?;

        let chunk_shape = (chunk_shape[1].get() as usize, chunk_shape[0].get() as usize);

        // Parse required attributes
        let model = attrs
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        let parameter = attrs
            .get("parameter")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        let level = attrs
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("surface")
            .to_string();

        let units = attrs
            .get("units")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        // Parse reference time
        let reference_time = attrs
            .get("reference_time")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now);

        // Parse forecast hour
        let forecast_hour = attrs
            .get("forecast_hour")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;

        // Parse bounding box
        let bbox = attrs
            .get("bbox")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                if arr.len() == 4 {
                    Some(BoundingBox::new(
                        arr[0].as_f64()?,
                        arr[1].as_f64()?,
                        arr[2].as_f64()?,
                        arr[3].as_f64()?,
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_else(BoundingBox::default);

        // Parse fill value
        let fill_value = array
            .fill_value()
            .as_ne_bytes()
            .try_into()
            .map(f32::from_ne_bytes)
            .unwrap_or(f32::NAN);

        // Parse row_origin (defaults to North for backward compatibility)
        // "south" means row 0 is at min_lat (Lambert Conformal convention)
        // "north" means row 0 is at max_lat (standard geographic convention)
        let row_origin = attrs
            .get("row_origin")
            .and_then(|v| v.as_str())
            .map(|s| match s.to_lowercase().as_str() {
                "south" => RowOrigin::South,
                _ => RowOrigin::North,
            })
            .unwrap_or(RowOrigin::North);

        // Grid shape: Zarr is [rows, cols] but we store as (width, height)
        let grid_shape = (shape[1] as usize, shape[0] as usize);

        // Calculate number of chunks
        let num_chunks = (
            (grid_shape.0 + chunk_shape.0 - 1) / chunk_shape.0,
            (grid_shape.1 + chunk_shape.1 - 1) / chunk_shape.1,
        );

        Ok(GridMetadata {
            model,
            parameter,
            level,
            units,
            reference_time,
            forecast_hour,
            bbox,
            shape: grid_shape,
            chunk_shape,
            num_chunks,
            fill_value,
            row_origin,
            projection: ProjectionType::Geographic, // Default for legacy paths
        })
    }

    /// Calculate which chunks intersect a bounding box.
    ///
    /// This is O(1) - pure arithmetic, no iteration or lookup needed.
    /// Handles coordinate system conversion for grids using 0-360 longitude.
    fn chunks_for_bbox(&self, bbox: &BoundingBox) -> Vec<(usize, usize)> {
        let grid_bbox = &self.metadata.bbox;
        let (grid_width, grid_height) = self.metadata.shape;
        let (chunk_w, chunk_h) = self.metadata.chunk_shape;

        // Same spacing as the reads, so the chunks chosen hold the cells they will index
        let (lon_per_cell, lat_per_cell) = self.metadata.resolution();

        // Normalize bbox to grid's coordinate system (handles 0-360 vs -180/180)
        let norm_bbox = bbox.normalize_to_grid(grid_bbox);

        // Convert bbox to grid indices
        let min_col = ((norm_bbox.min_lon - grid_bbox.min_lon) / lon_per_cell)
            .floor()
            .max(0.0) as usize;
        let max_col = end_index(
            (norm_bbox.max_lon - grid_bbox.min_lon) / lon_per_cell,
            grid_width,
        );

        // Row calculation depends on row_origin
        let (min_row, max_row) = match self.metadata.row_origin {
            RowOrigin::North => {
                // Row 0 is at max_lat (top), row increases going south
                let min_r = ((grid_bbox.max_lat - norm_bbox.max_lat) / lat_per_cell)
                    .floor()
                    .max(0.0) as usize;
                let max_r = end_index(
                    (grid_bbox.max_lat - norm_bbox.min_lat) / lat_per_cell,
                    grid_height,
                );
                (min_r, max_r)
            }
            RowOrigin::South => {
                // Row 0 is at min_lat (bottom), row increases going north
                let min_r = ((norm_bbox.min_lat - grid_bbox.min_lat) / lat_per_cell)
                    .floor()
                    .max(0.0) as usize;
                let max_r = end_index(
                    (norm_bbox.max_lat - grid_bbox.min_lat) / lat_per_cell,
                    grid_height,
                );
                (min_r, max_r)
            }
        };

        // A box that misses the grid has no cells, and so no chunks. `min` is only clamped at 0
        // and `max` only at the grid size, so a box past the east / south edge gives min > max;
        // dividing those by the chunk size could still name the last, partial chunk (its nominal
        // extent reaches past the grid), which was then read for a region of negative size.
        if min_col >= max_col || min_row >= max_row {
            return Vec::new();
        }

        // Convert grid indices to chunk indices
        let min_chunk_x = min_col / chunk_w;
        let max_chunk_x = ((max_col + chunk_w - 1) / chunk_w).min(self.metadata.num_chunks.0);
        let min_chunk_y = min_row / chunk_h;
        let max_chunk_y = ((max_row + chunk_h - 1) / chunk_h).min(self.metadata.num_chunks.1);

        // Generate list of chunk coordinates
        let chunks: Vec<(usize, usize)> = (min_chunk_y..max_chunk_y)
            .flat_map(|cy| (min_chunk_x..max_chunk_x).map(move |cx| (cx, cy)))
            .collect();

        chunks
    }

    /// Read and decompress a single chunk (synchronous).
    ///
    /// Blocks on storage I/O (the production storage is an async-to-sync adapter), so callers
    /// on the async runtime must run it via `spawn_blocking`. An associated function so the
    /// closure can own what it needs (`'static`).
    fn read_chunk_sync(
        array: &Array<S>,
        path: &str,
        chunk_shape: (usize, usize),
        grid_shape: (usize, usize),
        chunk_x: usize,
        chunk_y: usize,
        data_object: Option<(&S, &StoreKey)>,
    ) -> Result<Vec<f32>> {
        let (chunk_w, chunk_h) = chunk_shape;
        let (grid_w, grid_h) = grid_shape;

        // Calculate actual chunk bounds (may be partial at edges)
        let start_col = chunk_x * chunk_w;
        let start_row = chunk_y * chunk_h;
        let end_col = (start_col + chunk_w).min(grid_w);
        let end_row = (start_row + chunk_h).min(grid_h);
        let actual_w = end_col - start_col;
        let actual_h = end_row - start_row;

        debug!(
            path = %path,
            chunk_x = chunk_x,
            chunk_y = chunk_y,
            start_row = start_row,
            start_col = start_col,
            actual_w = actual_w,
            actual_h = actual_h,
            "Reading Zarr chunk"
        );

        // Zarr uses [row, col] indexing
        let subset = ArraySubset::new_with_start_shape(
            vec![start_row as u64, start_col as u64],
            vec![actual_h as u64, actual_w as u64],
        )
        .map_err(|e| {
            error!(
                path = %path,
                chunk_x = chunk_x,
                chunk_y = chunk_y,
                error = %e,
                "Failed to create array subset"
            );
            GridProcessorError::read_failed(e.to_string())
        })?;

        let data: Vec<f32> = array.retrieve_array_subset_elements(&subset).map_err(|e| {
            error!(
                path = %path,
                chunk_x = chunk_x,
                chunk_y = chunk_y,
                subset = ?subset,
                error = %e,
                "Failed to retrieve chunk data from Zarr"
            );
            GridProcessorError::read_failed(e.to_string())
        })?;

        // All missing: is that the data, or is the data not there? (see `single_data_object`).
        // One existence check, and only for a chunk that came back empty.
        if let Some((store, key)) = data_object {
            if data.iter().all(|v| v.is_nan()) {
                match store.size_key(key) {
                    Ok(None) => {
                        return Err(GridProcessorError::data_unavailable(format!(
                            "The data object of '{}' is missing while its metadata is there \
                             — the dataset is being replaced or has expired",
                            path.trim_start_matches('/')
                        )));
                    }
                    Ok(Some(_)) => {}
                    Err(e) => warn!(
                        path = %path,
                        error = %e,
                        "Could not check that an all-missing chunk's data object exists"
                    ),
                }
            }
        }

        debug!(
            path = %path,
            chunk_x = chunk_x,
            chunk_y = chunk_y,
            data_len = data.len(),
            "Successfully read Zarr chunk"
        );

        Ok(data)
    }

    /// Read several chunks concurrently (at most [`MAX_CONCURRENT_CHUNK_READS`] in flight),
    /// returning them in request order. The first error is returned.
    async fn read_chunks(&self, chunks: &[(usize, usize)]) -> Result<Vec<CachedChunk>> {
        use futures::stream::{StreamExt, TryStreamExt};
        futures::stream::iter(chunks.iter().copied())
            .map(|(cx, cy)| self.read_chunk(cx, cy))
            .buffered(MAX_CONCURRENT_CHUNK_READS)
            .try_collect()
            .await
    }

    /// Read and decompress a single chunk with caching.
    ///
    /// A hit shares the cached chunk (no copy under the cache lock). A miss joins the chunk's
    /// flight: of all the requests that miss the same cold chunk at once (the tiles of one map
    /// view on a new time step; one GFS chunk is 128 degrees wide) ONE fetches and decodes it
    /// and the others wait for that result, instead of each fetching, decoding and inserting it.
    async fn read_chunk(&self, chunk_x: usize, chunk_y: usize) -> Result<CachedChunk> {
        let cache_key = (self.path_hash, chunk_x, chunk_y);

        // Check cache first
        let flight = {
            let mut cache = self.chunk_cache.write().await;
            if let Some(data) = cache.get(&cache_key) {
                debug!(
                    path = %self.path,
                    chunk_x = chunk_x,
                    chunk_y = chunk_y,
                    "Chunk cache HIT"
                );
                return Ok(data);
            }
            cache.join_flight(cache_key)
        };

        // If the fetch fails, the flight is ended and each request that was waiting on it makes
        // its own attempt in turn (`get_or_try_init` hands the initialisation to the next
        // waiter); a request cancelled mid-fetch likewise leaves it to the next one.
        flight
            .get_or_try_init(|| async {
                debug!(
                    path = %self.path,
                    chunk_x = chunk_x,
                    chunk_y = chunk_y,
                    "Chunk cache MISS - fetching from storage"
                );

                // Read from Zarr on the blocking pool so the network fetch neither stalls this
                // task's siblings nor a runtime worker. No cache lock is held across the fetch.
                let array = Arc::clone(&self.array);
                let store = Arc::clone(&self.store);
                let data_object = self.data_object.clone();
                let path = self.path.clone();
                let chunk_shape = self.metadata.chunk_shape;
                let grid_shape = self.metadata.shape;
                let fetched = tokio::task::spawn_blocking(move || {
                    Self::read_chunk_sync(
                        &array,
                        &path,
                        chunk_shape,
                        grid_shape,
                        chunk_x,
                        chunk_y,
                        data_object.as_ref().map(|key| (&*store, key)),
                    )
                })
                .await
                .map_err(|e| {
                    GridProcessorError::read_failed(format!("chunk read task failed: {e}"))
                })
                .and_then(|read| read);

                let mut cache = self.chunk_cache.write().await;
                cache.end_flight(&cache_key, &flight);
                let data: CachedChunk = fetched?.into();
                cache.insert(cache_key, Arc::clone(&data));
                Ok(data)
            })
            .await
            .map(Arc::clone)
    }

    /// Assemble chunks into a contiguous grid region.
    ///
    /// This method handles both grid conventions:
    /// - `RowOrigin::North`: Row 0 is at max_lat (top) - standard geographic grids
    /// - `RowOrigin::South`: Row 0 is at min_lat (bottom) - Lambert Conformal grids
    fn assemble_region(
        &self,
        bbox: &BoundingBox,
        chunks: &[(usize, usize)],
        chunk_data: &[CachedChunk],
    ) -> Result<GridRegion> {
        let (res_x, res_y) = self.metadata.resolution();
        let grid_bbox = &self.metadata.bbox;
        let (chunk_w, chunk_h) = self.metadata.chunk_shape;
        let (grid_w, grid_h) = self.metadata.shape;
        let row_origin = self.metadata.row_origin;

        // Normalize bbox to grid's coordinate system (handles 0-360 vs -180/180)
        let norm_bbox = bbox.normalize_to_grid(grid_bbox);

        // Calculate output region bounds in grid coordinates
        // Column calculation is the same for both conventions
        let min_col = ((norm_bbox.min_lon - grid_bbox.min_lon) / res_x)
            .floor()
            .max(0.0) as usize;
        let max_col = end_index((norm_bbox.max_lon - grid_bbox.min_lon) / res_x, grid_w);

        // Row calculation depends on row_origin
        let (min_row, max_row) = match row_origin {
            RowOrigin::North => {
                // Row 0 is at max_lat (top), row increases going south
                let min_r = ((grid_bbox.max_lat - norm_bbox.max_lat) / res_y)
                    .floor()
                    .max(0.0) as usize;
                let max_r = end_index((grid_bbox.max_lat - norm_bbox.min_lat) / res_y, grid_h);
                (min_r, max_r)
            }
            RowOrigin::South => {
                // Row 0 is at min_lat (bottom), row increases going north
                let min_r = ((norm_bbox.min_lat - grid_bbox.min_lat) / res_y)
                    .floor()
                    .max(0.0) as usize;
                let max_r = end_index((norm_bbox.max_lat - grid_bbox.min_lat) / res_y, grid_h);
                (min_r, max_r)
            }
        };

        // An empty intersection is an empty region (never `max - min` on a box past the edge)
        if min_col >= max_col || min_row >= max_row {
            return Ok(GridRegion::new(vec![], 0, 0, *bbox, (res_x, res_y)));
        }

        let out_width = max_col - min_col;
        let out_height = max_row - min_row;

        // Allocate output buffer
        let mut output = vec![self.metadata.fill_value; out_width * out_height];

        // Copy data from each chunk to the output buffer
        for (chunk_idx, &(cx, cy)) in chunks.iter().enumerate() {
            let chunk = &chunk_data[chunk_idx];

            // Chunk bounds in grid coordinates
            let chunk_start_col = cx * chunk_w;
            let chunk_start_row = cy * chunk_h;
            let chunk_actual_w = chunk_w.min(grid_w - chunk_start_col);
            let chunk_actual_h = chunk_h.min(grid_h - chunk_start_row);

            // Calculate overlap between chunk and output region
            let overlap_start_col = min_col.max(chunk_start_col);
            let overlap_end_col = max_col.min(chunk_start_col + chunk_actual_w);
            let overlap_start_row = min_row.max(chunk_start_row);
            let overlap_end_row = max_row.min(chunk_start_row + chunk_actual_h);

            if overlap_start_col >= overlap_end_col || overlap_start_row >= overlap_end_row {
                continue;
            }

            // Copy rows from chunk to output
            for row in overlap_start_row..overlap_end_row {
                let chunk_row = row - chunk_start_row;
                let out_row = row - min_row;

                for col in overlap_start_col..overlap_end_col {
                    let chunk_col = col - chunk_start_col;
                    let out_col = col - min_col;

                    let chunk_idx = chunk_row * chunk_actual_w + chunk_col;
                    let out_idx = out_row * out_width + out_col;

                    if chunk_idx < chunk.len() {
                        output[out_idx] = chunk[chunk_idx];
                    }
                }
            }
        }

        // Calculate actual bbox of the output region
        let actual_bbox = match row_origin {
            RowOrigin::North => BoundingBox::new(
                grid_bbox.min_lon + min_col as f64 * res_x,
                grid_bbox.max_lat - max_row as f64 * res_y,
                grid_bbox.min_lon + max_col as f64 * res_x,
                grid_bbox.max_lat - min_row as f64 * res_y,
            ),
            RowOrigin::South => BoundingBox::new(
                grid_bbox.min_lon + min_col as f64 * res_x,
                grid_bbox.min_lat + min_row as f64 * res_y,
                grid_bbox.min_lon + max_col as f64 * res_x,
                grid_bbox.min_lat + max_row as f64 * res_y,
            ),
        };

        Ok(GridRegion::new(
            output,
            out_width,
            out_height,
            actual_bbox,
            (res_x, res_y),
        ))
    }

    /// Read a single value at grid coordinates (used for bilinear interpolation)
    /// Fractional grid coordinates `(x, y)` of a geographic point, where integer values are cell
    /// centres, or `None` if the point is outside the grid. Longitude is normalised for grids using
    /// the 0-360 convention. Shared by `read_point` (bilinear) and `read_point_nearest`.
    fn point_to_grid(&self, lon: f64, lat: f64) -> Option<(f64, f64)> {
        // A projected grid (HRRR, NDFD, NBM) is not laid out in degrees: its rows and columns follow
        // projected metres. Interpolating linearly across the bounding box is only right for a
        // regular lat/lon grid and put every such point in the wrong cell (Denver's HRRR answer
        // came from ~470 km away), so use the grid's own projection.
        if let Some(native) = &self.native {
            let (col, from_south) = native.geo_to_grid(lon, lat);
            let (w, h) = self.metadata.shape;
            let (max_col, max_row) = ((w - 1) as f64, (h - 1) as f64);
            // Cell centres are integers, so the grid's footprint reaches half a cell past the first
            // and last centre; a point there is in the grid (and a cell's own coordinates may come
            // back a rounding error beyond its centre). Negated comparisons so NaN is "outside".
            if !(col >= -0.5
                && col <= max_col + 0.5
                && from_south >= -0.5
                && from_south <= max_row + 0.5)
            {
                return None;
            }
            let (col, from_south) = (col.clamp(0.0, max_col), from_south.clamp(0.0, max_row));
            let row = match self.metadata.row_origin {
                RowOrigin::South => from_south,
                RowOrigin::North => max_row - from_south,
            };
            return Some((col, row));
        }

        let grid_bbox = &self.metadata.bbox;

        // A grid whose columns go all the way round takes any spelling of a longitude: fold it into
        // [min_lon, min_lon + 360), so the strip between the last column and the first one plus 360
        // (GFS 359.75..360, i.e. -0.25..0; GLDAS 179.875..180.125) is inside. Without this GFS
        // answered null for London (-0.12).
        if self.metadata.wraps_longitude() {
            // rem_euclid would fold NaN/inf into a column; the bbox check below rejects them.
            if !lon.is_finite() || !(lat >= grid_bbox.min_lat && lat <= grid_bbox.max_lat) {
                return None;
            }
            let (res_x, res_y) = self.metadata.resolution();
            let folded = grid_bbox.min_lon + (lon - grid_bbox.min_lon).rem_euclid(360.0);
            let grid_x = (folded - grid_bbox.min_lon) / res_x;
            let grid_y = match self.metadata.row_origin {
                RowOrigin::North => (grid_bbox.max_lat - lat) / res_y,
                RowOrigin::South => (lat - grid_bbox.min_lat) / res_y,
            };
            return Some((grid_x, grid_y));
        }

        // Normalize longitude for grids using 0-360 convention
        let normalized_lon = if grid_bbox.uses_0_360_longitude() && lon < 0.0 {
            lon + 360.0
        } else {
            lon
        };

        // Check if point is within grid bounds
        if !grid_bbox.contains(normalized_lon, lat) {
            return None;
        }

        // Calculate grid indices (floating point for interpolation)
        let (res_x, res_y) = self.metadata.resolution();
        let grid_x = (normalized_lon - grid_bbox.min_lon) / res_x;
        let grid_y = match self.metadata.row_origin {
            RowOrigin::North => (grid_bbox.max_lat - lat) / res_y,
            RowOrigin::South => (lat - grid_bbox.min_lat) / res_y,
        };
        Some((grid_x, grid_y))
    }

    /// The value of the single grid cell nearest to a point, with NO interpolation.
    ///
    /// For categorical fields (MRMS precipitation type: 0 none, 7 hail, ...) a bilinear blend of two
    /// neighbouring cells is not a value at all: halfway between a 0 cell and a 7 cell it would
    /// answer 3.5. `None` outside the grid or where the cell is missing.
    pub async fn read_point_nearest(&self, lon: f64, lat: f64) -> Result<Option<f32>> {
        let Some((grid_x, grid_y)) = self.point_to_grid(lon, lat) else {
            return Ok(None);
        };
        let (grid_w, grid_h) = self.metadata.shape;
        let col = self.wrap_col(grid_x.round() as usize);
        let row = grid_y.round() as usize;
        if col >= grid_w || row >= grid_h {
            return Ok(None);
        }
        let value = self.read_single_value(col, row).await?;
        if value.is_nan() || value == self.metadata.fill_value {
            return Ok(None);
        }
        Ok(Some(value))
    }

    /// The value at a point of a field of DIRECTIONS in degrees, interpolated on the circle
    /// whatever the dataset's parameter is called: the four surrounding cells are combined as
    /// unit vectors with the bilinear weights, and the answer is in `[0, 360)`.
    ///
    /// [`GridProcessor::read_point`] already does this for a dataset whose parameter is a
    /// direction by name ([`crate::downsample::is_direction_parameter`]); this is for a caller
    /// that knows better than the name (a layer flagged as a direction in its own config).
    pub async fn read_point_circular(&self, lon: f64, lat: f64) -> Result<Option<f32>> {
        self.read_point_interpolated(lon, lat, true).await
    }

    /// The value at a point, interpolated between the four surrounding cells: linearly, or on
    /// the circle for a field of directions in degrees (`circular`). At a grid point (within 1%
    /// of a cell) the cell's own value; where a corner is missing, the nearest cell's.
    async fn read_point_interpolated(
        &self,
        lon: f64,
        lat: f64,
        circular: bool,
    ) -> Result<Option<f32>> {
        let Some((grid_x, grid_y)) = self.point_to_grid(lon, lat) else {
            return Ok(None);
        };
        let grid_bbox = &self.metadata.bbox;
        let (grid_w, grid_h) = self.metadata.shape;

        // Check if we're very close to an exact grid point (within 1% of cell size)
        // If so, return the exact grid cell value without interpolation
        let dx_frac = grid_x - grid_x.floor();
        let dy_frac = grid_y - grid_y.floor();
        let snap_threshold = 0.01; // 1% of cell size

        let near_grid_point = (dx_frac < snap_threshold || dx_frac > (1.0 - snap_threshold))
            && (dy_frac < snap_threshold || dy_frac > (1.0 - snap_threshold));

        if near_grid_point {
            // Snap to nearest grid point and return exact value
            let col = self.wrap_col(grid_x.round() as usize);
            let row = grid_y.round() as usize;
            if col >= grid_w || row >= grid_h {
                return Ok(None);
            }
            let value = self.read_single_value(col, row).await?;
            let fill = self.metadata.fill_value;
            if value.is_nan() || value == fill {
                return Ok(None);
            }
            return Ok(Some(value));
        }

        // Calculate the four corners for bilinear interpolation
        let x1 = grid_x.floor() as usize;
        let y1 = grid_y.floor() as usize;

        // For global grids (like GFS 0-360), wrap x2 around
        let is_global =
            self.metadata.wraps_longitude() || grid_bbox.max_lon - grid_bbox.min_lon > 359.0;
        let x2 = if is_global && x1 + 1 >= grid_w {
            0 // Wrap to column 0
        } else {
            (x1 + 1).min(grid_w - 1)
        };
        let y2 = (y1 + 1).min(grid_h - 1);

        if x1 >= grid_w || y1 >= grid_h {
            return Ok(None);
        }

        // Calculate interpolation weights
        let dx = (grid_x - x1 as f64) as f32;
        let dy = (grid_y - y1 as f64) as f32;

        // Read values at the four corners
        // We may need to read up to 4 chunks if the point is near chunk boundaries
        let v11 = self.read_single_value(x1, y1).await?;
        let v21 = self.read_single_value(x2, y1).await?;
        let v12 = self.read_single_value(x1, y2).await?;
        let v22 = self.read_single_value(x2, y2).await?;

        // Check for fill/NaN values
        let fill = self.metadata.fill_value;
        if v11.is_nan()
            || v21.is_nan()
            || v12.is_nan()
            || v22.is_nan()
            || v11 == fill
            || v21 == fill
            || v12 == fill
            || v22 == fill
        {
            // If any corner is missing, fall back to nearest neighbor
            let col = self.wrap_col(grid_x.round() as usize);
            let row = grid_y.round() as usize;
            if col >= grid_w || row >= grid_h {
                return Ok(None);
            }
            let value = self.read_single_value(col, row).await?;
            if value.is_nan() || value == fill {
                return Ok(None);
            }
            return Ok(Some(value));
        }

        if circular {
            // The same weights, applied to the cells' unit vectors
            let (dx, dy) = (dx as f64, dy as f64);
            return Ok(Some(crate::downsample::circular_weighted_mean([
                (v11, (1.0 - dx) * (1.0 - dy)),
                (v21, dx * (1.0 - dy)),
                (v12, (1.0 - dx) * dy),
                (v22, dx * dy),
            ])));
        }

        // Bilinear interpolation
        let v1 = v11 * (1.0 - dx) + v21 * dx;
        let v2 = v12 * (1.0 - dx) + v22 * dx;
        let value = v1 * (1.0 - dy) + v2 * dy;

        Ok(Some(value))
    }

    /// Column `grid_w` (rounded up from the seam) is column 0 again on a grid that wraps.
    fn wrap_col(&self, col: usize) -> usize {
        if col == self.metadata.shape.0 && self.metadata.wraps_longitude() {
            0
        } else {
            col
        }
    }

    async fn read_single_value(&self, col: usize, row: usize) -> Result<f32> {
        let (grid_w, grid_h) = self.metadata.shape;
        if col >= grid_w || row >= grid_h {
            return Ok(f32::NAN);
        }

        let (chunk_w, chunk_h) = self.metadata.chunk_shape;
        let chunk_x = col / chunk_w;
        let chunk_y = row / chunk_h;

        let chunk_data = self.read_chunk(chunk_x, chunk_y).await?;

        let chunk_start_col = chunk_x * chunk_w;
        let chunk_start_row = chunk_y * chunk_h;
        let local_col = col - chunk_start_col;
        let local_row = row - chunk_start_row;

        let chunk_actual_w = chunk_w.min(grid_w - chunk_start_col);
        let idx = local_row * chunk_actual_w + local_col;

        Ok(chunk_data.get(idx).copied().unwrap_or(f32::NAN))
    }

    /// The grid's own projection, if it is a projected grid this build can place points on.
    pub fn native_grid(&self) -> Option<&NativeGrid> {
        self.native.as_ref()
    }

    /// Read the cells `cols` x `rows` (indices into this array, row 0 first) and nothing else
    /// than the chunks that hold them. Chunks come from, and go into, the shared chunk cache.
    ///
    /// Unlike [`GridProcessor::read_region`] this takes cell indices, not a longitude/latitude
    /// box: on a projected grid a box is not a rectangle of cells (see [`crate::window`]).
    /// Indices past the array are an error; callers clamp (see [`cell_range`]).
    pub async fn read_cells(
        &self,
        cols: std::ops::Range<usize>,
        rows: std::ops::Range<usize>,
    ) -> Result<Vec<f32>> {
        let (grid_w, grid_h) = self.metadata.shape;
        if cols.start >= cols.end
            || rows.start >= rows.end
            || cols.end > grid_w
            || rows.end > grid_h
        {
            return Err(GridProcessorError::read_failed(format!(
                "cells {cols:?} x {rows:?} are not inside the {grid_w} x {grid_h} grid"
            )));
        }
        let (chunk_w, chunk_h) = self.metadata.chunk_shape;
        let chunks: Vec<(usize, usize)> = (rows.start / chunk_h..=(rows.end - 1) / chunk_h)
            .flat_map(|cy| {
                (cols.start / chunk_w..=(cols.end - 1) / chunk_w).map(move |cx| (cx, cy))
            })
            .collect();

        let chunk_data = self.read_chunks(&chunks).await?;

        let out_width = cols.end - cols.start;
        let mut output = vec![self.metadata.fill_value; out_width * (rows.end - rows.start)];
        for (&(cx, cy), chunk) in chunks.iter().zip(&chunk_data) {
            let (chunk_col0, chunk_row0) = (cx * chunk_w, cy * chunk_h);
            // an edge chunk is stored at its real, smaller size (see read_chunk_sync)
            let chunk_actual_w = chunk_w.min(grid_w - chunk_col0);
            let chunk_actual_h = chunk_h.min(grid_h - chunk_row0);
            let col_from = cols.start.max(chunk_col0);
            let col_to = cols.end.min(chunk_col0 + chunk_actual_w);
            let row_from = rows.start.max(chunk_row0);
            let row_to = rows.end.min(chunk_row0 + chunk_actual_h);
            if col_from >= col_to {
                continue;
            }
            for row in row_from..row_to {
                let from = (row - chunk_row0) * chunk_actual_w + (col_from - chunk_col0);
                let to = (row - rows.start) * out_width + (col_from - cols.start);
                let run = col_to - col_from;
                if let Some(src) = chunk.get(from..from + run) {
                    output[to..to + run].copy_from_slice(src);
                }
            }
        }
        Ok(output)
    }

    /// Carry a region's interpolation margin across the seam of a grid whose columns go all the
    /// way round (GFS: 0 .. 359.75).
    ///
    /// `region` is what was read for `request` (already in the grid's longitude convention) plus
    /// `margin_cells` of margin, clamped to the grid's first and last column. Where the margin
    /// reaches past the last column the columns that follow it on the globe (0, 1, ...) are
    /// appended, and where it reaches before the first column the last ones are prepended, so
    /// that a consumer interpolating in the strip between the last column and the first (GFS
    /// 359.75 .. 360) has both neighbours, as [`GridProcessor::read_point`] has. Without them a
    /// tile ending at Greenwich repeated the last column there while the tile east of it started
    /// at column 0: a step along the meridian.
    ///
    /// The region keeps its convention: cell `i` is at `bbox.min_lon + i * resolution`. Its bbox
    /// therefore reaches past the grid's own range by the columns added (`max_lon` above 360, or
    /// `min_lon` below 0, on a 0-360 grid); those longitudes are the same meridians as the
    /// columns they hold. A region that would come to more than the whole circle is left as is.
    async fn extend_across_seam(
        &self,
        request: &BoundingBox,
        margin_cells: f64,
        region: GridRegion,
    ) -> Result<GridRegion> {
        let (grid_w, _) = self.metadata.shape;
        if region.is_empty() || !self.metadata.wraps_longitude() {
            return Ok(region);
        }
        let (res_x, res_y) = self.metadata.resolution();
        let grid = &self.metadata.bbox;

        // The columns the margined request spans, counted from column 0 without wrapping
        let first = ((request.min_lon - margin_cells * res_x - grid.min_lon) / res_x).floor();
        let end =
            ((request.max_lon + margin_cells * res_x - grid.min_lon) / res_x + 1e-9).floor() + 1.0;
        let region_col0 = ((region.bbox.min_lon - grid.min_lon) / res_x).round() as usize;
        let before = if first < 0.0 && region_col0 == 0 {
            (-first) as usize
        } else {
            0
        };
        let after = if end > grid_w as f64 && region_col0 + region.width == grid_w {
            (end - grid_w as f64) as usize
        } else {
            0
        };
        if before + after == 0 || region.width + before + after > grid_w {
            return Ok(region);
        }

        let row0 = match self.metadata.row_origin {
            RowOrigin::North => ((grid.max_lat - region.bbox.max_lat) / res_y).round(),
            RowOrigin::South => ((region.bbox.min_lat - grid.min_lat) / res_y).round(),
        } as usize;
        let rows = row0..row0 + region.height;
        let west = if before > 0 {
            self.read_cells(grid_w - before..grid_w, rows.clone())
                .await?
        } else {
            Vec::new()
        };
        let east = if after > 0 {
            self.read_cells(0..after, rows).await?
        } else {
            Vec::new()
        };

        let width = before + region.width + after;
        let mut data = Vec::with_capacity(width * region.height);
        for row in 0..region.height {
            data.extend_from_slice(&west[row * before..(row + 1) * before]);
            data.extend_from_slice(&region.data[row * region.width..(row + 1) * region.width]);
            data.extend_from_slice(&east[row * after..(row + 1) * after]);
        }
        let bbox = BoundingBox::new(
            region.bbox.min_lon - before as f64 * res_x,
            region.bbox.min_lat,
            region.bbox.max_lon + after as f64 * res_x,
            region.bbox.max_lat,
        );
        Ok(GridRegion::new(
            data,
            width,
            region.height,
            bbox,
            region.resolution,
        ))
    }

    /// Read the window of this grid that `footprint` needs. This grid may be any pyramid level of
    /// a projected dataset; `scale` is how many level-0 cells make one cell of it (1 for level 0,
    /// 2 for level 1, ...). `None` when the footprint misses the grid.
    ///
    /// The footprint is in level-0 cells, so one footprint serves every level, and the window
    /// carries `scale` so that sampling it puts each pixel on the cell that holds it.
    pub async fn read_native_window(
        &self,
        footprint: &Footprint,
        scale: f64,
    ) -> Result<Option<NativeWindow>> {
        let native = self.native.clone().ok_or_else(|| {
            GridProcessorError::invalid_metadata(format!(
                "{} is not on a projection this build can place points on",
                self.metadata.model
            ))
        })?;
        let (level_width, level_height) = self.metadata.shape;
        let Some((cols, rows)) = cell_range(footprint, scale, level_width, level_height) else {
            return Ok(None);
        };
        let data = self.read_cells(cols.clone(), rows.clone()).await?;
        Ok(Some(NativeWindow {
            data,
            width: cols.len(),
            height: rows.len(),
            col0: cols.start,
            row0: rows.start,
            level_width,
            level_height,
            scale,
            native,
            cells: footprint.cells,
        }))
    }
}

#[async_trait]
impl<S: ReadableStorageTraits + Send + Sync + 'static> GridProcessor for ZarrGridProcessor<S> {
    async fn read_region(&self, bbox: &BoundingBox) -> Result<GridRegion> {
        // For projected coordinate systems (Lambert, Polar Stereographic, Mercator),
        // lat/lon cannot be linearly mapped to grid indices. We must read the FULL
        // native grid and let the caller's resampling handle geographic cropping.
        //
        // The resampling code (resample_to_geographic) uses proper projection math
        // (geo_to_grid) to correctly transform coordinates.
        let mut seam_request = None;
        let effective_bbox = if self.metadata.projection.requires_projection_transform() {
            tracing::debug!(
                path = %self.path,
                request_bbox = ?bbox,
                projection = ?self.metadata.projection,
                grid_bbox = ?self.metadata.bbox,
                "Projected grid requires full read - cannot subset by lat/lon"
            );
            // Use the full grid bbox for projected grids
            self.metadata.bbox.clone()
        } else if bbox.crosses_dateline_on_360_grid(&self.metadata.bbox) {
            // Check if this request crosses the dateline on a 0-360 grid
            // If so, we need to read the FULL grid and let the caller handle resampling
            tracing::debug!(
                path = %self.path,
                request_bbox = ?bbox,
                grid_bbox = ?self.metadata.bbox,
                "Request crosses dateline on 0-360 grid, reading full grid"
            );
            // Use the full grid bbox instead of the request bbox
            self.metadata.bbox.clone()
        } else {
            // Add a buffer of 2 grid cells around the requested bbox to ensure
            // bilinear interpolation works correctly at tile boundaries.
            // Without this buffer, edge pixels would clamp to the last available
            // grid cell value instead of interpolating with neighbors.
            let (res_x, res_y) = self.metadata.resolution();
            let buffer_cells = 2.0; // 2 cells on each side for safety

            // First, normalize the request bbox to the grid's coordinate system
            // (e.g., convert -180/180 to 0/360 if needed)
            let norm_bbox = bbox.normalize_to_grid(&self.metadata.bbox);

            // Then apply the buffer and clamp to grid bounds
            let buffered = BoundingBox::new(
                (norm_bbox.min_lon - res_x * buffer_cells).max(self.metadata.bbox.min_lon),
                (norm_bbox.min_lat - res_y * buffer_cells).max(self.metadata.bbox.min_lat),
                (norm_bbox.max_lon + res_x * buffer_cells).min(self.metadata.bbox.max_lon),
                (norm_bbox.max_lat + res_y * buffer_cells).min(self.metadata.bbox.max_lat),
            );
            tracing::debug!(
                path = %self.path,
                request_bbox = ?bbox,
                normalized_bbox = ?norm_bbox,
                buffered_bbox = ?buffered,
                buffer_cells = buffer_cells,
                "Added interpolation buffer to bbox"
            );
            seam_request = Some((norm_bbox, buffer_cells));
            buffered
        };

        // 1. Calculate needed chunks
        let chunks = self.chunks_for_bbox(&effective_bbox);

        tracing::debug!(
            path = %self.path,
            bbox = ?effective_bbox,
            chunks = ?chunks,
            "Reading region from {} chunks",
            chunks.len()
        );

        if chunks.is_empty() {
            return Ok(GridRegion::new(
                vec![],
                0,
                0,
                effective_bbox,
                self.metadata.resolution(),
            ));
        }

        // 2. Read all needed chunks in parallel
        // This significantly reduces latency when multiple chunks are needed
        // (e.g., 4 chunks @ 50ms each: sequential=200ms, parallel=50ms)
        let chunk_data = self.read_chunks(&chunks).await?;

        // 3. Assemble chunks into contiguous region
        let region = self.assemble_region(&effective_bbox, &chunks, &chunk_data)?;

        // 4. The margin does not stop at the 0/360 seam of a grid that goes all the way round
        match seam_request {
            Some((request, margin_cells)) => {
                self.extend_across_seam(&request, margin_cells, region)
                    .await
            }
            None => Ok(region),
        }
    }

    async fn read_point(&self, lon: f64, lat: f64) -> Result<Option<f32>> {
        // A direction in degrees (WDIR, WVDIR, ...) is interpolated on the circle: between a
        // 350 degree cell and a 10 degree cell the wind is northerly, not the 180 the scalar
        // blend gives. The dataset's parameter decides, so every caller of `read_point` (EDR
        // position / trajectory / corridor, WMS GetFeatureInfo) gets it.
        let circular = crate::downsample::is_direction_parameter(&self.metadata.parameter);
        self.read_point_interpolated(lon, lat, circular).await
    }

    fn metadata(&self) -> &GridMetadata {
        &self.metadata
    }

    async fn prefetch(&self, bboxes: &[BoundingBox]) {
        for bbox in bboxes {
            let chunks = self.chunks_for_bbox(bbox);
            for (cx, cy) in chunks {
                // Fire and forget - errors are logged but not propagated
                if let Err(e) = self.read_chunk(cx, cy).await {
                    tracing::warn!(
                        path = %self.path,
                        chunk_x = cx,
                        chunk_y = cy,
                        error = %e,
                        "Failed to prefetch chunk"
                    );
                }
            }
        }
    }

    fn cache_stats(&self) -> CacheStats {
        // Note: We can't easily get stats without blocking here.
        // For now, return default stats. A more sophisticated implementation
        // would use a separate stats tracker.
        CacheStats::default()
    }

    async fn read_grid_cell(&self, col: usize, row: usize) -> Result<Option<f32>> {
        let (grid_w, grid_h) = self.metadata.shape;
        if col >= grid_w || row >= grid_h {
            return Ok(None);
        }

        let value = self.read_single_value(col, row).await?;

        // Check for fill value
        let fill = self.metadata.fill_value;
        if value.is_nan() || value == fill {
            return Ok(None);
        }

        Ok(Some(value))
    }
}

// ============================================================================
// Multi-Resolution Pyramid Support
// ============================================================================

/// A factory for creating ZarrGridProcessors at different pyramid levels.
///
/// This struct holds the multiscale metadata and provides methods to:
/// 1. Select the optimal pyramid level for a given request
/// 2. Create a processor for reading from that level
pub struct MultiscaleGridProcessorFactory<S: ReadableStorageTraits + Clone> {
    /// Base storage
    storage: S,
    /// Base path to the multiscale group (e.g., "grids/gfs/...")
    base_path: String,
    /// Multiscale metadata describing all pyramid levels
    multiscale: MultiscaleMetadata,
    /// Shared chunk cache across all levels
    chunk_cache: Arc<RwLock<ChunkCache>>,
    /// Configuration
    config: GridProcessorConfig,
    /// The dataset's own metadata (native level), if the caller has it. A level's metadata is
    /// built from this when present; see [`Self::metadata_for_level`].
    dataset: Option<GridMetadata>,
    /// The catalog's revision of the dataset, if the caller has it (see
    /// [`ZarrGridProcessor::with_catalog_metadata`]).
    revision: Option<String>,
}

impl<S: ReadableStorageTraits + Clone + Send + Sync + 'static> MultiscaleGridProcessorFactory<S> {
    /// Create a new factory from multiscale metadata.
    ///
    /// The metadata should be deserialized from the catalog's zarr_metadata.multiscale field.
    pub fn new(
        storage: S,
        base_path: &str,
        multiscale: MultiscaleMetadata,
        chunk_cache: Arc<RwLock<ChunkCache>>,
        config: GridProcessorConfig,
    ) -> Self {
        Self {
            storage,
            base_path: base_path.to_string(),
            multiscale,
            chunk_cache,
            config,
            dataset: None,
            revision: None,
        }
    }

    /// Give the factory the catalog's revision of the dataset ([`catalog_revision`]), so that
    /// the levels it opens for a read are built from their remembered metadata documents
    /// instead of reading `zarr.json` for every request.
    pub fn with_revision(mut self, revision: Option<String>) -> Self {
        self.revision = revision;
        self
    }

    /// Open the processor for one pyramid level, for a read: as [`Self::processor_for_level`],
    /// without the store round trip when the factory knows the dataset's revision and the level
    /// was opened at that revision before.
    pub async fn open_level(&self, level: u32) -> Result<ZarrGridProcessor<S>> {
        let (level_path, level_metadata) = self.level_path_and_metadata(level)?;
        ZarrGridProcessor::with_catalog_metadata(
            self.storage.clone(),
            &level_path,
            level_metadata,
            self.revision.as_deref(),
            self.chunk_cache.clone(),
            self.config.clone(),
        )
        .await
    }

    /// Give the factory the dataset's own metadata, so the processors it opens for a level carry
    /// the dataset's model, parameter, units and fill value instead of values guessed from the
    /// multiscale name (see `metadata_for_level`).
    pub fn with_dataset_metadata(mut self, dataset: GridMetadata) -> Self {
        self.dataset = Some(dataset);
        self
    }

    /// Get the multiscale metadata.
    pub fn metadata(&self) -> &MultiscaleMetadata {
        &self.multiscale
    }

    /// Select the optimal pyramid level for a given request.
    ///
    /// Returns the level number (0 = native, 1 = 2x downsampled, etc.)
    pub fn optimal_level_for(&self, bbox: &BoundingBox, output_size: (usize, usize)) -> u32 {
        self.multiscale.optimal_level_for(bbox, output_size)
    }

    /// Read a region at the optimal resolution for the given output size.
    ///
    /// This is the main entry point for resolution-aware reading.
    /// It selects the appropriate pyramid level and returns data from that level, or from the
    /// nearest finer level that has data (see [`Self::read_region_at_or_below_level`]); the
    /// level returned is the one the region really came from.
    pub async fn read_region_for_output(
        &self,
        bbox: &BoundingBox,
        output_size: (usize, usize),
    ) -> Result<(GridRegion, u32)> {
        let level = self.optimal_level_for(bbox, output_size);
        self.read_region_at_or_below_level(level, bbox).await
    }

    /// Read a region from a specific pyramid level, and from that level only: a level whose
    /// data is not there is the `DataUnavailable` error. A caller that can work with whatever
    /// level has the data uses [`Self::read_region_at_or_below_level`].
    pub async fn read_region_at_level(&self, level: u32, bbox: &BoundingBox) -> Result<GridRegion> {
        let processor = self.open_level(level).await?;
        processor.read_region(bbox).await
    }

    /// Read a region from pyramid level `level`, or, when that level's data is not in the store
    /// (`DataUnavailable`: its metadata or its data object is missing), from the next finer level
    /// that has it, down to level 0. Returns the region and the level it came from, which the
    /// caller must use to place the region's cells (a finer level has more of them).
    ///
    /// Each fall back is logged and counted ([`pyramid_level_fallbacks`]). The error of level 0
    /// is returned when no level is readable; any other error is returned at once.
    pub async fn read_region_at_or_below_level(
        &self,
        level: u32,
        bbox: &BoundingBox,
    ) -> Result<(GridRegion, u32)> {
        let mut current = level;
        loop {
            let attempt = match self.open_level(current).await {
                Ok(processor) => processor.read_region(bbox).await,
                Err(e) => Err(e),
            };
            match attempt {
                Err(e) if e.is_data_unavailable() && current > 0 => {
                    note_level_fallback(&self.base_path, current, &e);
                    current -= 1;
                }
                other => return other.map(|region| (region, current)),
            }
        }
    }

    /// Open the processor for one pyramid level.
    pub fn processor_for_level(&self, level: u32) -> Result<ZarrGridProcessor<S>> {
        let (level_path, level_metadata) = self.level_path_and_metadata(level)?;
        ZarrGridProcessor::with_metadata(
            self.storage.clone(),
            &level_path,
            level_metadata,
            self.chunk_cache.clone(),
            self.config.clone(),
        )
    }

    /// Storage path and grid metadata of one pyramid level.
    fn level_path_and_metadata(&self, level: u32) -> Result<(String, GridMetadata)> {
        let level_info = self.multiscale.get_level(level).ok_or_else(|| {
            GridProcessorError::invalid_metadata(format!("Pyramid level {} not found", level))
        })?;

        // Construct path to this level's array
        let level_path = format!(
            "{}/{}",
            self.base_path.trim_end_matches('/'),
            level_info.path
        );

        // Create GridMetadata for this level
        let level_metadata = self.metadata_for_level(level_info)?;

        debug!(
            base_path = %self.base_path,
            level = level,
            level_path = %level_path,
            shape = ?level_info.shape,
            scale = level_info.scale,
            "Opening pyramid level"
        );

        Ok((level_path, level_metadata))
    }

    /// Create GridMetadata for a specific pyramid level.
    ///
    /// The multiscale metadata knows a level's geometry (shape, chunking, extent, row order,
    /// projection) but not what the dataset is. With the dataset's own metadata (see
    /// [`Self::with_dataset_metadata`]) everything else is that dataset's: its model, parameter,
    /// units and fill value. Without it they are guessed: the model and parameter from the
    /// multiscale name split on `_` (wrong for a parameter such as `PRECIP_FLAG`), the units
    /// empty and the fill value NaN. Nothing a response reports comes from here -- units and the
    /// value range come from the catalog entry -- but the model selects a projected grid's
    /// projection, so a level of a projected dataset needs the right one.
    ///
    /// A lat/lon level gets its own `bbox`: the first-to-last cell-centre extent of the cells it
    /// holds (see [`MultiscaleMetadata::level_bbox`]). Its `resolution()` is then the level's
    /// real spacing (MRMS level 2: 0.04 degrees) and a read draws each cell where its data is.
    /// Reusing level 0's bbox, whose extent is first to last point of ITS cells, with the level's
    /// shape made the spacing extent over one less than the level's cell count (69.99 / 1749
    /// degrees at MRMS level 2) and put cell `k` at the wrong place, by up to `(scale - 1) / 2`
    /// native cells and growing east and south (about 1.5 km at MRMS level 2). A projected level
    /// is placed by index instead (see [`crate::window::level_index`]), and keeps the dataset's
    /// bbox because a read of a projected grid takes the whole grid.
    fn metadata_for_level(&self, level: &PyramidLevel) -> Result<GridMetadata> {
        // Note: level.resolution() returns the resolution at this pyramid level,
        // but GridMetadata calculates resolution from bbox/shape, so we don't need it here
        let level_name = format!("pyramid_level_{}", level.level);

        let bbox = if self.multiscale.projection.requires_projection_transform() {
            self.multiscale.bbox
        } else {
            self.multiscale.level_bbox(level).ok_or_else(|| {
                GridProcessorError::invalid_metadata(format!(
                    "Pyramid level {} cannot be placed: the multiscale metadata has no level 0",
                    level.level
                ))
            })?
        };

        if let Some(dataset) = &self.dataset {
            return Ok(GridMetadata {
                level: level_name,
                bbox,
                shape: level.shape,
                chunk_shape: level.chunk_shape,
                num_chunks: level.num_chunks(),
                row_origin: self.multiscale.row_origin,
                projection: self.multiscale.projection,
                ..dataset.clone()
            });
        }

        Ok(GridMetadata {
            model: self
                .multiscale
                .name
                .split('_')
                .next()
                .unwrap_or("unknown")
                .to_string(),
            parameter: self
                .multiscale
                .name
                .split('_')
                .nth(1)
                .unwrap_or("unknown")
                .to_string(),
            level: level_name,
            units: String::new(),
            reference_time: chrono::Utc::now(), // Will be overwritten if available
            forecast_hour: 0,
            bbox,
            shape: level.shape,
            chunk_shape: level.chunk_shape,
            num_chunks: level.num_chunks(),
            fill_value: f32::NAN,
            row_origin: self.multiscale.row_origin,
            projection: self.multiscale.projection,
        })
    }

    /// Check if multiscale data is available (has more than just native level).
    pub fn has_pyramids(&self) -> bool {
        self.multiscale.num_levels() > 1
    }

    /// Get the number of available pyramid levels.
    pub fn num_levels(&self) -> usize {
        self.multiscale.num_levels()
    }
}

/// Helper function to parse MultiscaleMetadata from catalog JSON.
pub fn parse_multiscale_metadata(zarr_json: &serde_json::Value) -> Option<MultiscaleMetadata> {
    zarr_json
        .get("multiscale")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunks_for_bbox_calculation() {
        // Test the chunk calculation logic with a mock metadata
        let metadata = GridMetadata {
            model: "gfs".to_string(),
            parameter: "TMP".to_string(),
            level: "2 m".to_string(),
            units: "K".to_string(),
            reference_time: chrono::Utc::now(),
            forecast_hour: 0,
            bbox: BoundingBox::new(0.0, -90.0, 360.0, 90.0),
            shape: (1440, 721), // 0.25 degree resolution
            chunk_shape: (512, 512),
            num_chunks: (3, 2),
            fill_value: f32::NAN,
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        // Calculate chunks for a small bbox
        let bbox = BoundingBox::new(-100.0, 30.0, -90.0, 40.0);

        // Manually calculate expected chunks
        // lon -100 to -90 maps to cols: (260-0)/0.25 to (270-0)/0.25 = 1040 to 1080
        // lat 30 to 40 maps to rows: (90-40)/0.25 to (90-30)/0.25 = 200 to 240
        // With 512 chunk size:
        // col chunks: 1040/512=2, 1080/512=2 -> chunk_x = 2
        // row chunks: 200/512=0, 240/512=0 -> chunk_y = 0
        // Expected: [(2, 0)]

        let (chunk_w, chunk_h) = metadata.chunk_shape;
        let (grid_w, grid_h) = metadata.shape;
        let grid_bbox = &metadata.bbox;

        let lon_per_cell = grid_bbox.width() / grid_w as f64;
        let lat_per_cell = grid_bbox.height() / grid_h as f64;

        // Add 360 to handle negative longitudes for GFS (0-360 range)
        let adjusted_min_lon = if bbox.min_lon < 0.0 {
            bbox.min_lon + 360.0
        } else {
            bbox.min_lon
        };
        let adjusted_max_lon = if bbox.max_lon < 0.0 {
            bbox.max_lon + 360.0
        } else {
            bbox.max_lon
        };

        let min_col = ((adjusted_min_lon - grid_bbox.min_lon) / lon_per_cell)
            .floor()
            .max(0.0) as usize;
        let max_col = ((adjusted_max_lon - grid_bbox.min_lon) / lon_per_cell)
            .ceil()
            .min(grid_w as f64) as usize;
        let min_row = ((grid_bbox.max_lat - bbox.max_lat) / lat_per_cell)
            .floor()
            .max(0.0) as usize;
        let max_row = ((grid_bbox.max_lat - bbox.min_lat) / lat_per_cell)
            .ceil()
            .min(grid_h as f64) as usize;

        let min_chunk_x = min_col / chunk_w;
        let max_chunk_x = (max_col + chunk_w - 1) / chunk_w;
        let min_chunk_y = min_row / chunk_h;
        let max_chunk_y = (max_row + chunk_h - 1) / chunk_h;

        // Verify the calculation produces reasonable results
        assert!(min_chunk_x <= max_chunk_x);
        assert!(min_chunk_y <= max_chunk_y);
        assert!(max_chunk_x <= metadata.num_chunks.0);
        assert!(max_chunk_y <= metadata.num_chunks.1);
    }
}
