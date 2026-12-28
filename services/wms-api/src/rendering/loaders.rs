//! Grid data loading from Zarr format.
//!
//! This module provides functions for loading weather data grids from Zarr arrays,
//! which is the primary storage format for all weather data (GFS, HRRR, MRMS, GOES).
//!
//! Key features:
//! - Efficient partial reads (only loads needed chunks)
//! - Pyramid/multiscale support for resolution-optimized loading
//! - Automatic chunk caching via GridProcessorFactory

use std::time::Instant;
use storage::CatalogEntry;
use tracing::{debug, error, info, instrument};

use super::types::GridData;
use grid_processor::GridProcessorFactory;

/// The pyramid level to read for an image of `output_size` pixels over
/// `request_bbox`, when `read_bbox` is the box that will be read.
///
/// For a lat/lon grid the two boxes are the same and the level follows from the
/// cells in the box. A projected model (`requires_full_grid`) is read whole,
/// and the level used to be chosen from that whole-grid box as well: HRRR's
/// 1799 x 1059 cells against one tile's 256 x 256 pixels gave level 2 (12 km
/// cells) for every tile at every zoom, NBM CONUS 10 km instead of 2.5 km.
/// The level now follows from the cells under the REQUEST (its footprint on the
/// native grid), so a zoomed-in tile is drawn from level 0 and only tiles that
/// really cover many cells per pixel use an overview.
///
/// Falls back to the whole-box rule for a projected model whose projection is
/// not in the native-grid table (GOES), as before.
pub fn pyramid_level_for_request(
    multiscale: &grid_processor::MultiscaleMetadata,
    model: &str,
    read_bbox: &grid_processor::BoundingBox,
    request_bbox: Option<[f32; 4]>,
    requires_full_grid: bool,
    output_size: (usize, usize),
) -> u32 {
    if let (true, Some(bbox)) = (requires_full_grid, request_bbox) {
        // Only the part of the request that lies over the grid draws data. A
        // request much larger than the grid (a z0 tile) is cut to the grid's
        // extent, with the share of the output pixels that falls there; that
        // also keeps the footprint away from boxes the projection cannot
        // measure (a 360 degree wide box has no width on the grid).
        let grid = &multiscale.bbox;
        let (west, east) = (
            (bbox[0] as f64).max(grid.min_lon),
            (bbox[2] as f64).min(grid.max_lon),
        );
        let (south, north) = (
            (bbox[1] as f64).max(grid.min_lat),
            (bbox[3] as f64).min(grid.max_lat),
        );
        let (request_width, request_height) =
            ((bbox[2] - bbox[0]) as f64, (bbox[3] - bbox[1]) as f64);
        if east > west && north > south && request_width > 0.0 && request_height > 0.0 {
            let over_grid = grid_processor::BoundingBox::new(west, south, east, north);
            let share = |pixels: usize, part: f64, whole: f64| {
                ((pixels as f64 * part / whole).ceil() as usize).max(1)
            };
            let pixels_over_grid = (
                share(output_size.0, east - west, request_width),
                share(output_size.1, north - south, request_height),
            );
            if let Some(footprint) = super::resampling::native_grid_for_model(model)
                .and_then(|native| grid_processor::Footprint::of(&native, &over_grid))
            {
                return footprint.coarsest_level_for(&multiscale.levels, pixels_over_grid);
            }
        }
    }
    multiscale.optimal_level_for(read_bbox, output_size)
}

// ============================================================================
// ============================================================================
// Zarr loading (primary data loading path)
// ============================================================================

/// Load grid data from Zarr storage.
///
/// This is the primary function for loading grid data. All weather data (GFS, HRRR,
/// MRMS, GOES) is stored in Zarr format and loaded through this path.
///
/// # Arguments
/// * `factory` - GridProcessorFactory for Zarr data access (contains chunk cache)
/// * `entry` - Catalog entry with zarr_metadata
/// * `bbox` - Optional bounding box (for partial reads)
/// * `output_size` - Optional output tile dimensions (for pyramid level selection)
/// * `requires_full_grid` - If true, always read full grid (for non-geographic projections)
///
/// # Returns
/// GridData containing the grid values and dimensions
pub async fn load_grid_data(
    factory: &GridProcessorFactory,
    entry: &CatalogEntry,
    bbox: Option<[f32; 4]>,
    output_size: Option<(usize, usize)>,
    requires_full_grid: bool,
) -> Result<GridData, String> {
    // Verify entry has Zarr metadata
    if entry.zarr_metadata.is_none() {
        return Err(format!(
            "No zarr_metadata in catalog entry for {}/{}/{}. All data must be in Zarr format.",
            entry.model, entry.parameter, entry.level
        ));
    }

    load_grid_data_from_zarr(factory, entry, bbox, output_size, requires_full_grid).await
}

/// Load grid data from a Zarr file stored in MinIO.
///
/// This function uses the GridProcessor abstraction for efficient partial reads
/// from Zarr V3 formatted data. It only loads the chunks needed for the requested
/// bounding box, significantly reducing data transfer for tile requests.
///
/// # Arguments
/// * `factory` - GridProcessorFactory containing MinIO client and shared cache
/// * `entry` - Catalog entry with zarr_metadata
/// * `bbox` - Optional bounding box to load (if None, loads full grid)
/// * `output_size` - Optional output dimensions for pyramid level selection
/// * `requires_full_grid` - If true, always read full grid (for non-geographic projections)
///
/// # Returns
/// GridData containing the grid values and dimensions
#[instrument(skip(factory, entry), fields(
    model = %entry.model,
    parameter = %entry.parameter,
    level = %entry.level,
    storage_path = %entry.storage_path,
))]
pub async fn load_grid_data_from_zarr(
    factory: &GridProcessorFactory,
    entry: &CatalogEntry,
    bbox: Option<[f32; 4]>,
    output_size: Option<(usize, usize)>,
    requires_full_grid: bool,
) -> Result<GridData, String> {
    use grid_processor::{
        parse_multiscale_metadata, BoundingBox as GpBoundingBox, LevelPlacement,
        MultiscaleGridProcessorFactory, ZarrMetadata,
    };

    // Parse zarr_metadata from catalog entry
    let zarr_json = entry.zarr_metadata.as_ref()
        .ok_or_else(|| {
            error!(model = %entry.model, parameter = %entry.parameter, "No zarr_metadata in catalog entry");
            "No zarr_metadata in catalog entry".to_string()
        })?;

    let zarr_meta = ZarrMetadata::from_json(zarr_json)
        .map_err(|e| {
            error!(model = %entry.model, parameter = %entry.parameter, error = %e, "Failed to parse zarr_metadata");
            format!("Failed to parse zarr_metadata: {}", e)
        })?;

    info!(
        storage_path = %entry.storage_path,
        shape = ?zarr_meta.shape,
        chunk_shape = ?zarr_meta.chunk_shape,
        "Loading grid data from Zarr"
    );

    // Build storage path - the storage_path in catalog points to the Zarr directory
    // e.g., "grids/gfs/20241212_00z/TMP_2m_f006.zarr"
    // zarrs expects paths to start with / for object_store backends
    let zarr_path = if entry.storage_path.starts_with('/') {
        entry.storage_path.clone()
    } else {
        format!("/{}", entry.storage_path)
    };

    // Use the shared MinIO storage client from the factory (single connection pool)
    let store = factory.storage();

    // Determine bbox to read
    // For non-geographic projections (Lambert Conformal, etc.), we must read the
    // full grid because the relationship between grid indices and geographic
    // coordinates is non-linear. Partial bbox reads only work for regular lat/lon grids.
    // The `requires_full_grid` flag is set in model YAML configs based on projection.

    let read_bbox = if let Some(bbox_arr) = bbox {
        if !requires_full_grid {
            GpBoundingBox::new(
                bbox_arr[0] as f64,
                bbox_arr[1] as f64,
                bbox_arr[2] as f64,
                bbox_arr[3] as f64,
            )
        } else {
            // For non-geographic grids (HRRR Lambert), always read full grid
            // The resampling step will handle the projection transformation
            debug!(
                model = %entry.model,
                "Using full grid read for non-geographic projection"
            );
            zarr_meta.bbox
        }
    } else {
        // Read full grid
        zarr_meta.bbox
    };

    // Check if this dataset has multiscale (pyramid) data
    // If so, use resolution-aware loading to fetch from the optimal pyramid level
    let multiscale_metadata = parse_multiscale_metadata(zarr_json);
    // The catalog's revision of the dataset: with it the arrays' zarr.json documents
    // are read from the store once per revision, not for every request.
    let revision = grid_processor::catalog_revision(zarr_json);

    let mut level_placement = LevelPlacement::NATIVE;
    let (region, pyramid_level_used) = if let (Some(ms_meta), Some(out_size)) =
        (multiscale_metadata, output_size)
    {
        // Use multiscale loading - select optimal pyramid level based on output size
        if ms_meta.num_levels() > 1 {
            let ms_factory = MultiscaleGridProcessorFactory::new(
                store.clone(),
                &zarr_path,
                ms_meta,
                factory.chunk_cache(),
                factory.config().clone(),
            )
            .with_revision(revision.clone());

            let start = Instant::now();
            // Which level: by the REQUEST's footprint on the grid, not by the box
            // that is read (see `pyramid_level_for_request`).
            let level = pyramid_level_for_request(
                ms_factory.metadata(),
                &entry.model,
                &read_bbox,
                bbox,
                requires_full_grid,
                out_size,
            );
            // The level the request calls for, or the next finer one that has data
            // when that level's shard is not in the store; `level` and the
            // placement below are those of the level the region really came from.
            let (region, level, placement) = read_pyramid_region(&ms_factory, level, &read_bbox)
                .await
                .map_err(|e| {
                    error!(
                        error = %e,
                        zarr_path = %zarr_path,
                        bbox = ?read_bbox,
                        output_size = ?out_size,
                        "Failed to read multiscale Zarr region"
                    );
                    format!("Failed to read multiscale Zarr region: {}", e)
                })?;
            let read_duration = start.elapsed();

            info!(
                width = region.width,
                height = region.height,
                pyramid_level = level,
                read_ms = read_duration.as_millis(),
                output_size = ?out_size,
                "Loaded from pyramid level {} (optimal for output size {:?})",
                level, out_size
            );

            level_placement = placement;
            (region, Some(level))
        } else {
            // Only native level available, use standard loading
            let region = load_region_from_native(
                store.clone(),
                &zarr_path,
                &zarr_meta,
                revision.as_deref(),
                &read_bbox,
                factory,
            )
            .await?;
            (region, Some(0u32))
        }
    } else {
        // No multiscale metadata or no output_size specified - use standard single-level loading
        let region = load_region_from_native(
            store.clone(),
            &zarr_path,
            &zarr_meta,
            revision.as_deref(),
            &read_bbox,
            factory,
        )
        .await?;
        (region, None)
    };

    if let Some(level) = pyramid_level_used {
        debug!(
            zarr_path = %zarr_path,
            pyramid_level = level,
            region_width = region.width,
            region_height = region.height,
            "Used pyramid level for data loading"
        );
    }

    // Return actual bbox from the region (important for partial reads)
    let actual_bbox = [
        region.bbox.min_lon as f32,
        region.bbox.min_lat as f32,
        region.bbox.max_lon as f32,
        region.bbox.max_lat as f32,
    ];

    info!(
        width = region.width,
        height = region.height,
        data_points = region.data.len(),
        actual_bbox_min_lon = actual_bbox[0],
        actual_bbox_max_lon = actual_bbox[2],
        pyramid_level = ?pyramid_level_used,
        "Loaded Zarr region"
    );

    // Check if source grid uses 0-360 longitude (like GFS)
    // This must be based on the full grid bbox, not the partial region bbox
    let grid_uses_360 = zarr_meta.bbox.min_lon >= 0.0 && zarr_meta.bbox.max_lon > 180.0;

    // Check if this is GOES data (has geostationary projection metadata in zarr)
    // GOES data stored in Zarr is already reprojected to geographic coordinates,
    // so we don't need the goes_projection params for rendering
    let goes_projection = None;

    Ok(GridData {
        data: region.data,
        width: region.width,
        height: region.height,
        bbox: Some(actual_bbox),
        goes_projection,
        grid_uses_360,
        level: level_placement,
    })
}

/// Read `read_bbox` from pyramid level `level`, or from the next finer level that has
/// data when that level's data object is not in the store (retention or a re-ingest
/// caught half way), down to level 0.
///
/// Returns the region, the level it was READ from and that level's placement. The
/// caller must place the region's cells with the returned placement: a finer level
/// has more, smaller cells than the level that was asked for, and describing them
/// with the asked level's scale draws the data in the wrong place. Each fall back is
/// logged and counted by grid-processor (`pyramid_level_fallbacks_total`).
pub(crate) async fn read_pyramid_region<S>(
    ms_factory: &grid_processor::MultiscaleGridProcessorFactory<S>,
    level: u32,
    read_bbox: &grid_processor::BoundingBox,
) -> grid_processor::Result<(
    grid_processor::GridRegion,
    u32,
    grid_processor::LevelPlacement,
)>
where
    S: grid_processor::ReadableStorageTraits + Clone + Send + Sync + 'static,
{
    use grid_processor::LevelPlacement;

    let (region, level_read) = ms_factory
        .read_region_at_or_below_level(level, read_bbox)
        .await?;
    let placement = ms_factory
        .metadata()
        .get_level(level_read)
        .map_or(LevelPlacement::NATIVE, |info| {
            LevelPlacement::of(ms_factory.metadata(), info)
        });
    Ok((region, level_read, placement))
}

/// Helper to load a region from the native (level 0) Zarr array.
/// Used when multiscale is not available or not needed.
async fn load_region_from_native<S>(
    store: S,
    zarr_path: &str,
    zarr_meta: &grid_processor::ZarrMetadata,
    revision: Option<&str>,
    read_bbox: &grid_processor::BoundingBox,
    factory: &GridProcessorFactory,
) -> Result<grid_processor::GridRegion, String>
where
    S: grid_processor::ReadableStorageTraits + Clone + Send + Sync + 'static,
{
    use grid_processor::{GridProcessor, ZarrGridProcessor};

    // Convert zarr_meta to GridMetadata for the processor
    let grid_metadata = grid_processor::GridMetadata {
        model: zarr_meta.model.clone(),
        parameter: zarr_meta.parameter.clone(),
        level: zarr_meta.level.clone(),
        units: zarr_meta.units.clone(),
        reference_time: zarr_meta.reference_time,
        forecast_hour: zarr_meta.forecast_hour,
        bbox: zarr_meta.bbox,
        shape: zarr_meta.shape,
        chunk_shape: zarr_meta.chunk_shape,
        num_chunks: zarr_meta.num_chunks,
        fill_value: zarr_meta.fill_value,
        row_origin: zarr_meta.row_origin,
        projection: zarr_meta.projection,
    };

    // For native loading, we need to append /0 to get level 0
    // Check if zarr_path already ends with a level number
    let level_path = if zarr_path.ends_with(".zarr") || zarr_path.ends_with(".zarr/") {
        format!("{}/0", zarr_path.trim_end_matches('/'))
    } else {
        zarr_path.to_string()
    };

    // Create processor with metadata from catalog (zarr.json is read once per catalog revision)
    let processor = ZarrGridProcessor::with_catalog_metadata(
        store,
        &level_path,
        grid_metadata.clone(),
        revision,
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| {
        error!(
            error = %e,
            level_path = %level_path,
            shape = ?grid_metadata.shape,
            chunk_shape = ?grid_metadata.chunk_shape,
            "Failed to open Zarr array"
        );
        format!("Failed to open Zarr: {}", e)
    })?;

    // Read the region
    let start = std::time::Instant::now();
    let region = processor.read_region(read_bbox).await.map_err(|e| {
        error!(
            error = %e,
            level_path = %level_path,
            bbox = ?read_bbox,
            "Failed to read Zarr region"
        );
        format!("Failed to read Zarr region: {}", e)
    })?;
    let read_duration = start.elapsed();

    debug!(
        level_path = %level_path,
        width = region.width,
        height = region.height,
        read_ms = read_duration.as_millis(),
        "Loaded native Zarr region"
    );

    Ok(region)
}

/// Query a single point value from Zarr storage.
///
/// This is optimized for GetFeatureInfo requests - it reads only the single chunk
/// containing the requested point, making it much more efficient than loading
/// the entire grid.
///
/// # Arguments
/// * `factory` - Grid processor factory with chunk cache
/// * `entry` - Catalog entry with zarr_metadata
/// * `lon` - Longitude in degrees (-180 to 180 or 0 to 360)
/// * `lat` - Latitude in degrees (-90 to 90)
///
/// # Returns
/// * `Ok(Some(value))` - The data value at the point
/// * `Ok(None)` - Point is outside grid bounds or contains fill/NaN value
/// * `Err(...)` - Failed to read data
#[instrument(skip(factory, entry), fields(
    model = %entry.model,
    parameter = %entry.parameter,
    level = %entry.level,
    storage_path = %entry.storage_path,
))]
pub async fn query_point_from_zarr(
    factory: &GridProcessorFactory,
    entry: &CatalogEntry,
    lon: f64,
    lat: f64,
) -> Result<Option<f32>, String> {
    query_point_from_zarr_sampled(factory, entry, lon, lat, PointSampling::Bilinear).await
}

/// How a point query takes its value from the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointSampling {
    /// Bilinear interpolation between the four surrounding cells.
    Bilinear,
    /// The value of the nearest cell, unblended. For fields where a weighted
    /// mean of neighbours is not a value of the field: directions (350 and 10
    /// degrees average to 180, the opposite direction).
    Nearest,
}

/// [`query_point_from_zarr`] with the sampling chosen by the caller.
pub async fn query_point_from_zarr_sampled(
    factory: &GridProcessorFactory,
    entry: &CatalogEntry,
    lon: f64,
    lat: f64,
    sampling: PointSampling,
) -> Result<Option<f32>, String> {
    use grid_processor::{GridProcessor, ZarrGridProcessor, ZarrMetadata};

    // Parse zarr_metadata from catalog entry
    let zarr_json = entry.zarr_metadata.as_ref()
        .ok_or_else(|| {
            error!(model = %entry.model, parameter = %entry.parameter, "No zarr_metadata in catalog entry");
            "No zarr_metadata in catalog entry".to_string()
        })?;

    let zarr_meta = ZarrMetadata::from_json(zarr_json)
        .map_err(|e| {
            error!(model = %entry.model, parameter = %entry.parameter, error = %e, "Failed to parse zarr_metadata");
            format!("Failed to parse zarr_metadata: {}", e)
        })?;

    // Check if source grid uses 0-360 longitude (like GFS)
    let grid_uses_360 = zarr_meta.bbox.min_lon >= 0.0 && zarr_meta.bbox.max_lon > 180.0;

    // Normalize longitude to match grid coordinate system
    let query_lon = if grid_uses_360 && lon < 0.0 {
        lon + 360.0
    } else if !grid_uses_360 && lon > 180.0 {
        lon - 360.0
    } else {
        lon
    };

    debug!(
        lon = lon,
        lat = lat,
        query_lon = query_lon,
        grid_uses_360 = grid_uses_360,
        grid_bbox = ?zarr_meta.bbox,
        "Querying point from Zarr"
    );

    // Build storage path
    let zarr_path = if entry.storage_path.starts_with('/') {
        entry.storage_path.clone()
    } else {
        format!("/{}", entry.storage_path)
    };

    // Use the shared MinIO storage client from the factory (single connection pool)
    let store = factory.storage();

    // Convert zarr_meta to GridMetadata for the processor
    let grid_metadata = grid_processor::GridMetadata {
        model: zarr_meta.model.clone(),
        parameter: zarr_meta.parameter.clone(),
        level: zarr_meta.level.clone(),
        units: zarr_meta.units.clone(),
        reference_time: zarr_meta.reference_time,
        forecast_hour: zarr_meta.forecast_hour,
        bbox: zarr_meta.bbox,
        shape: zarr_meta.shape,
        chunk_shape: zarr_meta.chunk_shape,
        num_chunks: zarr_meta.num_chunks,
        fill_value: zarr_meta.fill_value,
        row_origin: zarr_meta.row_origin,
        projection: zarr_meta.projection,
    };

    // Create processor with metadata from catalog (zarr.json is read once per catalog revision)
    let processor = ZarrGridProcessor::with_catalog_metadata(
        store,
        &zarr_path,
        grid_metadata,
        grid_processor::catalog_revision(zarr_json).as_deref(),
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| {
        error!(error = %e, zarr_path = %zarr_path, "Failed to open Zarr array");
        format!("Failed to open Zarr: {}", e)
    })?;

    // Query the point value (reads only the chunk containing this point)
    let start = Instant::now();
    let read = match sampling {
        PointSampling::Bilinear => processor.read_point(query_lon, lat).await,
        PointSampling::Nearest => processor.read_point_nearest(query_lon, lat).await,
    };
    let value = read.map_err(|e| {
        error!(error = %e, lon = query_lon, lat = lat, "Failed to read point from Zarr");
        format!("Failed to read point: {}", e)
    })?;
    let read_duration = start.elapsed();

    info!(
        lon = lon,
        lat = lat,
        value = ?value,
        read_ms = read_duration.as_millis(),
        "Zarr point query complete"
    );

    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::pyramid_level_for_request;
    use grid_processor::{
        BoundingBox, MultiscaleMetadata, ProjectionType, PyramidLevel, RowOrigin,
    };
    use wms_common::tile::{tile_to_latlon_bounds, TileCoord};

    fn multiscale(
        bbox: BoundingBox,
        shapes: &[(usize, usize)],
        projection: ProjectionType,
        row_origin: RowOrigin,
    ) -> MultiscaleMetadata {
        MultiscaleMetadata {
            name: "test_TEST".to_string(),
            axes: vec![],
            levels: shapes
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    PyramidLevel::new(i as u32, i.to_string(), *s, 2f64.powi(i as i32), (512, 512))
                })
                .collect(),
            downsample_method: "mean".to_string(),
            native_resolution: (
                bbox.width() / (shapes[0].0 - 1) as f64,
                bbox.height() / (shapes[0].1 - 1) as f64,
            ),
            bbox,
            row_origin,
            projection,
        }
    }

    /// The Web Mercator tile of zoom `z` containing (lon, lat), as GetTile passes it.
    fn tile_at(z: u32, lon: f64, lat: f64) -> [f32; 4] {
        let n = 2f64.powi(z as i32);
        let x = ((lon + 180.0) / 360.0 * n).floor() as u32;
        let y = ((1.0 - lat.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * n).floor()
            as u32;
        let b = tile_to_latlon_bounds(&TileCoord::new(z, x, y));
        [
            b.min_x as f32,
            b.min_y as f32,
            b.max_x as f32,
            b.max_y as f32,
        ]
    }

    /// WX-056: HRRR and NBM CONUS tiles were read from level 2 at every zoom,
    /// because the level was chosen from the whole grid's box. It must follow
    /// the tile: native cells when zoomed in, overviews only when zoomed out,
    /// and never a level with fewer cells than pixels under the tile.
    #[test]
    fn projected_models_pick_their_level_from_the_tiles_footprint() {
        let hrrr = multiscale(
            BoundingBox::new(-134.09548, 21.138123, -60.917193, 47.842195),
            &[(1799, 1059), (899, 529), (449, 264)],
            ProjectionType::LambertConformal,
            RowOrigin::South,
        );
        let nbm = multiscale(
            BoundingBox::new(-138.3732, 19.229, -59.0419, 54.3725),
            &[(2345, 1597), (1172, 798), (586, 399)],
            ProjectionType::LambertConformal,
            RowOrigin::South,
        );
        for (model, ms, cell_km) in [("hrrr", &hrrr, 3.0), ("nbm-conus", &nbm, 2.5)] {
            let level_at = |z: u32| {
                pyramid_level_for_request(
                    ms,
                    model,
                    &ms.bbox,
                    Some(tile_at(z, -97.0, 39.0)),
                    true,
                    (256, 256),
                )
            };
            // the old rule, for contrast: level 2 whatever the tile
            assert_eq!(ms.optimal_level_for(&ms.bbox, (256, 256)), 2);

            // zoomed in: native resolution
            for z in 6..=14 {
                assert_eq!(level_at(z), 0, "{model} z{z}");
            }
            // zoomed out far enough: an overview
            assert_eq!(level_at(2), 2, "{model} z2");
            // never coarser as the zoom grows, and never coarser than the pixels:
            // the chosen level has at least one cell per pixel across the tile
            let mut previous = u32::MAX;
            for z in 0..=14 {
                let level = level_at(z);
                assert!(
                    level <= previous,
                    "{model} z{z}: level {level} after {previous}"
                );
                previous = level;
                if level > 0 {
                    // tile width on the ground at 39N, in km
                    let tile_km = 40075.0 * 39f64.to_radians().cos() / 2f64.powi(z as i32);
                    let level_cell_km = cell_km * 2f64.powi(level as i32);
                    assert!(
                        tile_km / level_cell_km >= 256.0 * 0.9,
                        "{model} z{z}: level {level} has {:.0} cells across a 256 px tile",
                        tile_km / level_cell_km
                    );
                }
            }
        }

        // No request box (whole-grid render), a lat/lon model, and a projected
        // model without a native-grid entry keep the whole-box rule.
        assert_eq!(
            pyramid_level_for_request(&hrrr, "hrrr", &hrrr.bbox, None, true, (256, 256)),
            2
        );
        let tile = Some(tile_at(10, -97.0, 39.0));
        assert_eq!(
            pyramid_level_for_request(&hrrr, "goes19", &hrrr.bbox, tile, true, (256, 256)),
            2
        );
        let gfs_like = multiscale(
            BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            &[(7000, 3500), (3500, 1750), (1750, 875)],
            ProjectionType::Geographic,
            RowOrigin::North,
        );
        let read = BoundingBox::new(-100.0, 35.0, -95.0, 40.0);
        assert_eq!(
            pyramid_level_for_request(&gfs_like, "mrms", &read, tile, false, (256, 256)),
            gfs_like.optimal_level_for(&read, (256, 256))
        );
    }
}
