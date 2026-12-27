//! Cache warming module for pre-rendering tiles at startup.
//!
//! This module warms the L1 and L2 caches by pre-rendering tiles for zoom levels 0-4
//! across all configured layers and forecast hours. This dramatically improves cold
//! start performance by ensuring frequently accessed tiles are already cached.

use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info, warn};
use wms_common::TileCoord;

use crate::handlers::wmts::{render_tile_png_pooled, OwnedTileRender};
use crate::state::AppState;
use crate::tile_version::{
    resolve_latest_version, tile_cache_keys, ResolvedTileDims, TileCacheKeys, TileCachePlan,
};

/// Cache warming configuration.
#[derive(Clone, Debug)]
pub struct WarmingConfig {
    /// Enable cache warming at startup
    pub enabled: bool,
    /// Maximum zoom level to warm (0-4 recommended)
    pub max_zoom: u32,
    /// Forecast hours to warm (e.g., [0, 3, 6])
    pub forecast_hours: Vec<u32>,
    /// Layers to warm with their styles
    pub layers: Vec<WarmingLayer>,
    /// Number of concurrent warming tasks
    pub concurrency: usize,
}

/// Layer configuration for cache warming.
#[derive(Clone, Debug)]
pub struct WarmingLayer {
    /// Layer name (e.g., "gfs_TMP")
    pub name: String,
    /// Style name (e.g., "temperature")
    pub style: String,
}

/// Result of warming a single tile.
#[derive(Debug)]
#[allow(dead_code)]
enum WarmResult {
    /// Tile was rendered successfully
    Rendered,
    /// Tile was already in cache
    AlreadyCached,
    /// Tile warming failed
    Failed(String),
}

/// Cache warmer for pre-rendering tiles.
pub struct CacheWarmer {
    state: Arc<AppState>,
    config: WarmingConfig,
}

impl CacheWarmer {
    /// Create a new cache warmer.
    pub fn new(state: Arc<AppState>, config: WarmingConfig) -> Self {
        Self { state, config }
    }

    /// Run initial cache warming at startup.
    pub async fn warm_startup(&self) {
        if !self.config.enabled {
            info!("Cache warming disabled");
            return;
        }

        info!(
            max_zoom = self.config.max_zoom,
            layers = self.config.layers.len(),
            hours = ?self.config.forecast_hours,
            concurrency = self.config.concurrency,
            "Starting cache warming"
        );

        let start = Instant::now();

        // Generate all tiles to warm
        let tiles = self.generate_warming_tiles();
        let total_tiles = tiles.len();

        info!(total_tiles = total_tiles, "Generated warming tile list");

        // Process with limited concurrency using semaphore
        let semaphore = Arc::new(tokio::sync::Semaphore::new(self.config.concurrency));
        let mut handles = Vec::new();

        for (layer, style, coord, hour) in tiles {
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let state = self.state.clone();

            let handle = tokio::spawn(async move {
                let result = warm_single_tile(&state, &layer, &style, coord, hour).await;
                drop(permit); // Release permit
                result
            });

            handles.push(handle);
        }

        // Collect results
        let mut success = 0;
        let mut cached = 0;
        let mut failed = 0;

        for handle in handles {
            match handle.await {
                Ok(WarmResult::Rendered) => success += 1,
                Ok(WarmResult::AlreadyCached) => cached += 1,
                Ok(WarmResult::Failed(_)) => failed += 1,
                Err(e) => {
                    warn!(error = %e, "Warming task panicked");
                    failed += 1;
                }
            }

            // Log progress every 100 tiles
            let completed = success + cached + failed;
            if completed % 100 == 0 {
                info!(
                    progress = format!("{}/{}", completed, total_tiles),
                    rendered = success,
                    cached = cached,
                    failed = failed,
                    "Warming progress"
                );
            }
        }

        let duration = start.elapsed();
        let tiles_per_sec = total_tiles as f64 / duration.as_secs_f64();

        info!(
            duration_secs = duration.as_secs(),
            duration_ms = duration.as_millis(),
            total = total_tiles,
            rendered = success,
            already_cached = cached,
            failed = failed,
            tiles_per_sec = format!("{:.1}", tiles_per_sec),
            "Cache warming complete"
        );
    }

    /// Generate list of all tiles to warm.
    fn generate_warming_tiles(&self) -> Vec<(String, String, TileCoord, u32)> {
        let mut tiles = Vec::new();

        for layer in &self.config.layers {
            for hour in &self.config.forecast_hours {
                for z in 0..=self.config.max_zoom {
                    let max_xy = 2u32.pow(z);
                    for x in 0..max_xy {
                        for y in 0..max_xy {
                            tiles.push((
                                layer.name.clone(),
                                layer.style.clone(),
                                TileCoord::new(z, x, y),
                                *hour,
                            ));
                        }
                    }
                }
            }
        }

        tiles
    }
}

/// The cache keys and dimensions of a warmed tile: those of the GetTile request
/// `FORECAST=<hour>` on the layer, without `ELEVATION`, for a WebMercatorQuad
/// tile. Built with the functions GetTile itself uses
/// ([`ResolvedTileDims::for_request`], [`tile_cache_keys`]); warming used to
/// format its own L1 key and leave the default level out of the suffix, so
/// neither the L1 nor the L2 entry it wrote could be read by any request.
pub fn warming_dims(
    is_observation: bool,
    forecast_hour: u32,
    default_level: Option<&str>,
) -> ResolvedTileDims {
    ResolvedTileDims::for_request(
        is_observation,
        None,
        None,
        Some(forecast_hour),
        None,
        default_level,
    )
}

/// The TileMatrixSet warming renders: XYZ / WebMercatorQuad tiles.
pub const WARMING_TILE_MATRIX_SET: &str = "WebMercatorQuad";

/// Warm a single tile by rendering it and storing in cache.
async fn warm_single_tile(
    state: &Arc<AppState>,
    layer: &str,
    style: &str,
    coord: TileCoord,
    forecast_hour: u32,
) -> WarmResult {
    // Parse layer name (format: "model_parameter")
    let parts: Vec<&str> = layer.split('_').collect();
    if parts.len() < 2 {
        return WarmResult::Failed("Invalid layer format".to_string());
    }

    let model = parts[0];
    // Uppercase parameter for case-insensitive layer config lookup, then resolve
    // canonical name from config to match database storage (CF NetCDF uses mixed-case)
    let mut parameter = parts[1..].join("_").to_uppercase();

    // Get default level and style file from the layer config registry (single
    // source of truth, as GetTile). A layer named in CACHE_WARMING_LAYERS that
    // is not configured cannot be rendered; report it instead of panicking.
    let (default_level, style_file, config_revision): (Option<String>, String, String) = {
        let configs = state.layer_configs.read().await;
        match configs.get_layer_by_param(model, &parameter) {
            Some(lc) => {
                parameter = lc.parameter.clone();
                (
                    lc.default_level().map(|s| s.to_string()),
                    configs.get_style_path(lc),
                    configs.config_revision(model).to_string(),
                )
            }
            None => {
                return WarmResult::Failed(format!("Layer '{}' is not configured", layer));
            }
        }
    };

    // Build cache key with time dimension. A forecast hour does not pin the run
    // (the newest run holding that hour is rendered), so the key carries the run
    // the same way GetTile's does; otherwise warmed tiles would never be found,
    // or would outlive the run they were rendered from. See `tile_version`.
    let resolved_dims = warming_dims(
        state.model_dimensions.is_observation(model),
        forecast_hour,
        default_level.as_deref(),
    );
    let dims = resolved_dims.dims();
    let latest_version = if dims.needs_latest_lookup() {
        resolve_latest_version(
            &state.catalog,
            &state.latest_versions,
            model,
            &parameter,
            Some(forecast_hour),
            resolved_dims.elevation.as_deref(),
            resolved_dims.run,
        )
        .await
    } else {
        None
    };
    let TileCachePlan {
        dimension_suffix,
        entry_ttl,
        ..
    } = dims.cache_plan(latest_version.as_ref());

    // The keys GetTile looks up, from the function GetTile builds them with.
    let TileCacheKeys {
        l1: cache_key_str,
        l2: cache_key,
    } = tile_cache_keys(
        WARMING_TILE_MATRIX_SET,
        layer,
        style,
        coord.z,
        coord.x,
        coord.y,
        dimension_suffix.as_deref(),
        &style_file,
        &config_revision,
    );

    // Check if already in L1 cache
    if state.tile_memory_cache.get(&cache_key_str).await.is_some() {
        debug!(layer = %layer, z = coord.z, x = coord.x, y = coord.y, "Already in L1 cache");
        return WarmResult::AlreadyCached;
    }

    // Check if already in L2 cache
    {
        let mut cache = state.cache.lock().await;
        if let Ok(Some(_)) = cache.get(&cache_key).await {
            debug!(layer = %layer, z = coord.z, x = coord.x, y = coord.y, "Already in L2 cache");
            return WarmResult::AlreadyCached;
        }
    }

    // Not cached - render the tile
    debug!(layer = %layer, z = coord.z, x = coord.x, y = coord.y, hour = forecast_hour, "Rendering tile for warming");

    // Render with the renderer GetTile uses, from the dimensions the key was
    // built from, so the warmed entry holds what GetTile would have rendered.
    // On the render pool, like every other tile render: warming must not block
    // the async workers the first requests are served by.
    let result = render_tile_png_pooled(
        state.clone(),
        OwnedTileRender {
            model: model.to_string(),
            parameter: parameter.to_string(),
            style: style.to_string(),
            style_file: style_file.to_string(),
            tile_matrix_set: WARMING_TILE_MATRIX_SET.to_string(),
            coord,
            dims: resolved_dims.clone(),
        },
    )
    .await;

    match result {
        Ok(tile_data) => {
            // Store in L1 cache
            let data_bytes = bytes::Bytes::from(tile_data.clone());
            state
                .tile_memory_cache
                .set(&cache_key_str, data_bytes, entry_ttl)
                .await;

            // Store in L2 cache
            {
                let mut cache = state.cache.lock().await;
                if let Err(e) = cache.set(&cache_key, &tile_data, entry_ttl).await {
                    warn!(error = %e, layer = %layer, "Failed to store in L2 cache");
                }
            }

            debug!(layer = %layer, z = coord.z, x = coord.x, y = coord.y, "Tile warmed successfully");
            WarmResult::Rendered
        }
        Err(e) => {
            debug!(error = %e, layer = %layer, z = coord.z, x = coord.x, y = coord.y, "Failed to warm tile");
            WarmResult::Failed(e.to_string())
        }
    }
}

impl Default for WarmingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_zoom: 4,
            forecast_hours: vec![0],
            layers: Vec::new(),
            concurrency: 10,
        }
    }
}
