//! Wind barb rendering and wind component loading.
//!
//! This module provides functions for rendering wind barbs from U (UGRD) and V (VGRD)
//! wind component data using Zarr storage.
//!
//! Key features:
//! - Tile-based wind barb rendering with expanded tile support for seamless boundaries
//! - Level-aware wind component loading (e.g., 10m, 850mb)
//! - Zarr-based data access with efficient chunked reads
//! - Geographic alignment for consistent barb positioning across tiles
//! - Style-driven configuration (spacing, size, color) via wind_barbs.json

use renderer::barbs::BarbConfig;
use renderer::style::StyleConfig;
use renderer::{barbs, gradient};
use std::time::Instant;
use storage::{Catalog, CatalogEntry};
use tracing::{debug, info, warn};

use super::resampling::{
    buffered_tile_render, resample_direction_with, resample_for_model_geographic,
    resample_for_rows, RowSpacing,
};
use grid_processor::GridProcessorFactory;

// ============================================================================
// Style loading helper
// ============================================================================

/// Load BarbConfig from a style file, falling back to defaults if the file doesn't exist
/// or doesn't contain valid wind barb configuration.
fn load_barb_config_from_style(style_file: Option<&str>, style_name: Option<&str>) -> BarbConfig {
    let Some(path) = style_file else {
        return BarbConfig::default();
    };

    // Try to load the style config
    let config = match StyleConfig::from_file(path) {
        Ok(c) => c,
        Err(e) => {
            warn!(path = path, error = %e, "Failed to load wind barb style, using defaults");
            return BarbConfig::default();
        }
    };

    // Get the requested style or the default
    let style = if let Some(name) = style_name {
        config.get_style(name)
    } else {
        config.get_default_style().map(|(_, s)| s)
    };

    match style {
        Some(s) => {
            let barb_config = s.get_barb_config();
            info!(
                spacing = barb_config.spacing,
                size = barb_config.size,
                color = %barb_config.color,
                "Loaded wind barb config from style"
            );
            barb_config
        }
        None => {
            warn!(path = path, "No wind barb style found, using defaults");
            BarbConfig::default()
        }
    }
}

// ============================================================================
// Public rendering functions
// ============================================================================

/// Render wind barbs for an XYZ / WebMercatorQuad tile from U and V components
/// at the default level. See [`render_wind_barbs_tile_with_level`].
pub async fn render_wind_barbs_tile(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    tile_coord: Option<wms_common::TileCoord>,
    width: u32,
    height: u32,
    bbox: [f32; 4],
    forecast_hour: Option<u32>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    render_wind_barbs_tile_with_level(
        catalog,
        grid_processor_factory,
        model,
        tile_coord,
        width,
        height,
        bbox,
        forecast_hour,
        None,
        style_file,
        style_name,
    )
    .await
}

/// What `tile_coord` means to the functions that take one: an XYZ /
/// WebMercatorQuad tile index. Returns the row spacing and lat/lon bounds of
/// that tile, or `bbox` unchanged (not a tile, no buffer) for `None`.
///
/// A `WorldCRS84Quad` index is NOT a valid `tile_coord`: the same z/x/y is a
/// different area there. Callers with a CRS84 tile use the `*_uv` /
/// `*_speed_direction` functions and pass the tile's own bbox and row spacing.
fn web_mercator_tile(
    tile_coord: Option<wms_common::TileCoord>,
    bbox: [f32; 4],
) -> (Option<RowSpacing>, [f32; 4]) {
    match tile_coord {
        Some(coord) => {
            let b = wms_common::tile::tile_bbox(&coord);
            (
                Some(RowSpacing::Mercator),
                [
                    b.min_x as f32,
                    b.min_y as f32,
                    b.max_x as f32,
                    b.max_y as f32,
                ],
            )
        }
        None => (None, bbox),
    }
}

/// Render wind barbs combining U and V component data with optional level/elevation,
/// for an XYZ / WebMercatorQuad tile (`tile_coord`) or, with `tile_coord = None`,
/// for `bbox` as a plain geographic image.
///
/// # Arguments
/// - `catalog`: Catalog for finding datasets
/// - `grid_processor_factory`: Factory for Zarr data access
/// - `model`: Weather model name (e.g., "gfs")
/// - `tile_coord`: Optional XYZ / WebMercatorQuad tile coordinate for buffered rendering
/// - `width`: Output image width (single tile)
/// - `height`: Output image height (single tile)
/// - `bbox`: Bounding box [min_lon, min_lat, max_lon, max_lat] (used when `tile_coord` is None)
/// - `forecast_hour`: Optional forecast hour; if None, uses latest
/// - `level`: Optional vertical level/elevation (e.g., "500 mb", "10 m above ground")
/// - `style_file`: Optional path to wind_barbs.json style file
/// - `style_name`: Optional style name within the file (defaults to the default style)
///
/// # Returns
/// PNG image data as bytes
pub async fn render_wind_barbs_tile_with_level(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    tile_coord: Option<wms_common::TileCoord>,
    width: u32,
    height: u32,
    bbox: [f32; 4],
    forecast_hour: Option<u32>,
    level: Option<&str>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    let (tile_rows, bbox) = web_mercator_tile(tile_coord, bbox);
    render_wind_barbs_uv(
        catalog,
        grid_processor_factory,
        model,
        tile_rows,
        width,
        height,
        bbox,
        forecast_hour,
        None,
        level,
        style_file,
        style_name,
    )
    .await
}

/// Render wind barbs from U and V components over `bbox`.
///
/// `tile_rows = Some(rows)` says `bbox` is a map tile whose pixel rows are
/// spaced as `rows` (Mercator for WebMercatorQuad, linear latitude for
/// WorldCRS84Quad): it is rendered with a pixel margin and cropped, so barbs
/// are continuous across tile edges. `None` renders `bbox` as it is, rows
/// linear in latitude.
pub async fn render_wind_barbs_uv(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    tile_rows: Option<RowSpacing>,
    width: u32,
    height: u32,
    bbox: [f32; 4],
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    use wms_common::tile::TileBufferConfig;

    // Get the catalog entries for wind components
    let u_entry = get_wind_entry(catalog, model, "UGRD", forecast_hour, run, level).await?;
    let v_entry = get_wind_entry(catalog, model, "VGRD", forecast_hour, run, level).await?;

    // Ensure both entries have Zarr metadata
    if u_entry.zarr_metadata.is_none() {
        return Err(
            "UGRD data is not available - missing Zarr metadata (ingestion may be incomplete)"
                .to_string(),
        );
    }
    if v_entry.zarr_metadata.is_none() {
        return Err(
            "VGRD data is not available - missing Zarr metadata (ingestion may be incomplete)"
                .to_string(),
        );
    }

    // Load U and V component data from Zarr
    info!(
        model = model,
        u_path = %u_entry.storage_path,
        v_path = %v_entry.storage_path,
        "Loading wind components from Zarr"
    );
    let (u_data, v_data, grid_width, grid_height, data_bounds, grid_uses_360) =
        load_wind_components_from_zarr(grid_processor_factory, &u_entry, &v_entry, None).await?;

    // Use pixel buffer approach for tile rendering (4x faster than 3x3 expansion).
    // The buffer is added around the tile's OWN bbox and in its own row spacing.
    let tile = tile_rows.map(|rows| buffered_tile_render(bbox, rows, TileBufferConfig::from_env()));
    let (render_bbox, render_width, render_height) = match &tile {
        Some(t) => (t.render_bbox, t.render_width, t.render_height),
        None => (bbox, width as usize, height as usize),
    };

    info!(
        render_width = render_width,
        render_height = render_height,
        bbox_min_lon = render_bbox[0],
        bbox_max_lon = render_bbox[2],
        buffer_pixels = tile.map(|t| t.buffer.buffer_pixels).unwrap_or(0),
        level = ?level,
        "Rendering wind barbs with level"
    );

    // Resample data to the render bbox (model-aware for proper projection handling), with the
    // row spacing of the output: Mercator for a WebMercatorQuad tile, linear in latitude
    // otherwise.
    let rows = tile.map_or(RowSpacing::LinearLatitude, |t| t.rows);
    let u_resampled = resample_for_rows(
        &u_data,
        grid_width,
        grid_height,
        render_width,
        render_height,
        render_bbox,
        data_bounds,
        rows,
        model,
        grid_uses_360,
    );
    let v_resampled = resample_for_rows(
        &v_data,
        grid_width,
        grid_height,
        render_width,
        render_height,
        render_bbox,
        data_bounds,
        rows,
        model,
        grid_uses_360,
    );

    // Load barb config from style file (or use defaults)
    let barb_config = load_barb_config_from_style(style_file, style_name);

    let barb_pixels = if rows.is_mercator() {
        // Barbs sit on a global lat/lon lattice so that neighbouring tiles agree on them. In a
        // Mercator tile a lattice latitude is at a Mercator row, which only the
        // speed/direction renderer can place, so hand it speed and direction.
        let (speed, direction) = uv_to_speed_and_direction(&u_resampled, &v_resampled);
        barbs::render_wind_barbs_from_speed_direction_mercator(
            &speed,
            &direction,
            render_width,
            render_height,
            render_bbox,
            &barb_config,
        )
    } else {
        // Render wind barbs with geographic alignment
        barbs::render_wind_barbs_aligned(
            &u_resampled,
            &v_resampled,
            render_width,
            render_height,
            render_bbox,
            &barb_config,
        )
    };

    // Crop to center tile if we used buffer rendering
    let final_pixels = match &tile {
        Some(t) => t.buffer.crop_to_tile(&barb_pixels),
        None => barb_pixels,
    };

    // Encode as PNG
    renderer::png::create_png(&final_pixels, width as usize, height as usize)
        .map_err(|e| format!("PNG encoding failed: {}", e))
}

/// Wind speed (m/s) and meteorological direction (degrees the wind blows FROM, clockwise from
/// north: 0 = northerly, 90 = easterly) of U/V components, element by element. NaN stays NaN.
///
/// This is the input contract of `renderer::barbs::render_wind_barbs_from_speed_direction_*`
/// ("degrees true, meteorological convention"), so U/V data can use the Mercator-positioned
/// barb renderer, which exists for speed/direction input only.
pub(crate) fn uv_to_speed_and_direction(u: &[f32], v: &[f32]) -> (Vec<f32>, Vec<f32>) {
    u.iter()
        .zip(v)
        .map(|(&u, &v)| {
            if u.is_nan() || v.is_nan() {
                return (f32::NAN, f32::NAN);
            }
            let (u, v) = (u as f64, v as f64);
            let speed = u.hypot(v);
            // FROM direction: the wind vector reversed, as a compass bearing
            let direction = (-u).atan2(-v).to_degrees().rem_euclid(360.0);
            (speed as f32, direction as f32)
        })
        .unzip()
}

/// Render wind barbs combining U and V component data
///
/// # Arguments
/// - `catalog`: Catalog for finding datasets
/// - `grid_processor_factory`: Factory for Zarr data access
/// - `model`: Weather model name (e.g., "gfs")
/// - `width`: Output image width
/// - `height`: Output image height
/// - `bbox`: Optional bounding box [min_lon, min_lat, max_lon, max_lat]
/// - `forecast_hour`: Optional forecast hour
/// - `style_file`: Optional path to wind_barbs.json style file
/// - `style_name`: Optional style name within the file (defaults to the default style)
///
/// # Returns
/// PNG image data as bytes
pub async fn render_wind_barbs_layer(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    width: u32,
    height: u32,
    bbox: Option<[f32; 4]>,
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    // Get catalog entries for U and V components
    let u_entry = get_wind_entry(catalog, model, "UGRD", forecast_hour, run, None).await?;
    let v_entry = get_wind_entry(catalog, model, "VGRD", forecast_hour, run, None).await?;

    // Ensure both entries have Zarr metadata
    if u_entry.zarr_metadata.is_none() {
        return Err(
            "UGRD data is not available - missing Zarr metadata (ingestion may be incomplete)"
                .to_string(),
        );
    }
    if v_entry.zarr_metadata.is_none() {
        return Err(
            "VGRD data is not available - missing Zarr metadata (ingestion may be incomplete)"
                .to_string(),
        );
    }

    // Load U and V component data from Zarr
    info!(
        model = model,
        u_path = %u_entry.storage_path,
        v_path = %v_entry.storage_path,
        "Loading wind components from Zarr for layer render"
    );
    let (u_data, v_data, grid_width, grid_height, data_bounds, grid_uses_360) =
        load_wind_components_from_zarr(grid_processor_factory, &u_entry, &v_entry, bbox).await?;

    // Debug: Log data statistics
    let u_stats: (f32, f32, f32) = u_data
        .iter()
        .filter(|v| !v.is_nan())
        .fold((f32::MAX, f32::MIN, 0.0), |(min, max, sum), &v| {
            (min.min(v), max.max(v), sum + v)
        });
    let v_stats: (f32, f32, f32) = v_data
        .iter()
        .filter(|v| !v.is_nan())
        .fold((f32::MAX, f32::MIN, 0.0), |(min, max, sum), &v| {
            (min.min(v), max.max(v), sum + v)
        });

    info!(
        grid_width = grid_width,
        grid_height = grid_height,
        u_min = u_stats.0,
        u_max = u_stats.1,
        v_min = v_stats.0,
        v_max = v_stats.1,
        "Loaded wind component data"
    );

    // Validate data sizes
    if u_data.len() != grid_width * grid_height {
        return Err(format!(
            "U grid size mismatch: {} vs {}x{}",
            u_data.len(),
            grid_width,
            grid_height
        ));
    }

    if v_data.len() != grid_width * grid_height {
        return Err(format!(
            "V grid size mismatch: {} vs {}x{}",
            v_data.len(),
            grid_width,
            grid_height
        ));
    }

    // Load barb config from style file (or use defaults)
    let barb_config = load_barb_config_from_style(style_file, style_name);

    // Prepare rendering parameters
    let output_width = width as usize;
    let output_height = height as usize;
    let spacing = barb_config.spacing as usize;

    // If bbox is specified, we need to resample to that region
    let (u_to_render, v_to_render, render_width, render_height) = if let Some(bbox) = bbox {
        info!(
            bbox_min_lon = bbox[0],
            bbox_min_lat = bbox[1],
            bbox_max_lon = bbox[2],
            bbox_max_lat = bbox[3],
            output_width = output_width,
            output_height = output_height,
            "Resampling wind data for bbox"
        );

        // Resample from geographic coordinates (model-aware for proper projection handling)
        let u_resampled = resample_for_model_geographic(
            &u_data,
            grid_width,
            grid_height,
            output_width,
            output_height,
            bbox,
            data_bounds,
            model,
            grid_uses_360,
        );
        let v_resampled = resample_for_model_geographic(
            &v_data,
            grid_width,
            grid_height,
            output_width,
            output_height,
            bbox,
            data_bounds,
            model,
            grid_uses_360,
        );

        // Debug: check resampled data statistics
        let u_min = u_resampled
            .iter()
            .cloned()
            .filter(|v| !v.is_nan())
            .fold(f32::MAX, f32::min);
        let u_max = u_resampled
            .iter()
            .cloned()
            .filter(|v| !v.is_nan())
            .fold(f32::MIN, f32::max);
        let v_min = v_resampled
            .iter()
            .cloned()
            .filter(|v| !v.is_nan())
            .fold(f32::MAX, f32::min);
        let v_max = v_resampled
            .iter()
            .cloned()
            .filter(|v| !v.is_nan())
            .fold(f32::MIN, f32::max);

        // Check if data has variation
        let u_range = u_max - u_min;
        let v_range = v_max - v_min;

        info!(
            u_min = format!("{:.2}", u_min),
            u_max = format!("{:.2}", u_max),
            u_range = format!("{:.2}", u_range),
            v_min = format!("{:.2}", v_min),
            v_max = format!("{:.2}", v_max),
            v_range = format!("{:.2}", v_range),
            "Resampled wind data range"
        );

        if u_range < 0.1 && v_range < 0.1 {
            info!("WARNING: Wind data appears uniform across region - all barbs will point same direction");
        }

        // Sample some positions to verify variation
        let positions =
            renderer::barbs::calculate_barb_positions(output_width, output_height, spacing as u32);
        if positions.len() >= 4 {
            for (i, (x, y)) in positions.iter().take(4).enumerate() {
                let idx = y * output_width + x;
                if idx < u_resampled.len() {
                    let u = u_resampled[idx];
                    let v = v_resampled[idx];
                    let (speed, dir) = renderer::barbs::uv_to_speed_direction(u, v);
                    debug!(
                        pos = i,
                        x = x,
                        y = y,
                        u = u,
                        v = v,
                        speed = speed,
                        dir_deg = dir.to_degrees(),
                        "Barb position sample"
                    );
                }
            }
        }

        (u_resampled, v_resampled, output_width, output_height)
    } else {
        // Full globe or resample to output size
        let u_resampled = if grid_width != output_width || grid_height != output_height {
            gradient::resample_grid(
                &u_data,
                grid_width,
                grid_height,
                output_width,
                output_height,
            )
        } else {
            u_data.clone()
        };

        let v_resampled = if grid_width != output_width || grid_height != output_height {
            gradient::resample_grid(
                &v_data,
                grid_width,
                grid_height,
                output_width,
                output_height,
            )
        } else {
            v_data.clone()
        };

        (u_resampled, v_resampled, output_width, output_height)
    };

    info!(
        render_width = render_width,
        render_height = render_height,
        barb_spacing = barb_config.spacing,
        barb_size = barb_config.size,
        "Rendering wind barbs"
    );

    // Use geographically-aligned positioning when bbox is available
    // This ensures barbs align across tile boundaries
    let barb_pixels = if let Some(bbox) = bbox {
        barbs::render_wind_barbs_aligned(
            &u_to_render,
            &v_to_render,
            render_width,
            render_height,
            bbox,
            &barb_config,
        )
    } else {
        barbs::render_wind_barbs(
            &u_to_render,
            &v_to_render,
            render_width,
            render_height,
            &barb_config,
        )
    };

    // Debug: check rendered pixels
    let non_transparent = barb_pixels.chunks(4).filter(|c| c[3] > 0).count();
    info!(
        non_transparent = non_transparent,
        total_pixels = render_width * render_height,
        "Wind barb rendering complete"
    );

    // Encode as PNG
    renderer::png::create_png(&barb_pixels, width as usize, height as usize)
        .map_err(|e| format!("PNG encoding failed: {}", e))
}

// ============================================================================
// Helper functions
// ============================================================================

/// Get a wind component catalog entry (UGRD or VGRD) for the given parameters.
/// This is a helper function to look up catalog entries for wind components.
pub(crate) async fn get_wind_entry(
    catalog: &Catalog,
    model: &str,
    parameter: &str, // "UGRD" or "VGRD"
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
) -> Result<CatalogEntry, String> {
    if let Some(run) = run {
        // The model run the request names (RUN dimension)
        return super::find_run_entry(catalog, model, parameter, run, forecast_hour, level).await;
    }
    match (forecast_hour, level) {
        (Some(hour), Some(lev)) => catalog
            .find_by_forecast_hour_and_level(model, parameter, hour, lev)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| {
                format!(
                    "No {} data available for hour {} level {}",
                    parameter, hour, lev
                )
            }),
        (Some(hour), None) => catalog
            .find_by_forecast_hour(model, parameter, hour)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available for hour {}", parameter, hour)),
        (None, Some(lev)) => catalog
            .get_latest_run_earliest_forecast_at_level(model, parameter, lev)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available at level {}", parameter, lev)),
        (None, None) => catalog
            .get_latest_run_earliest_forecast(model, parameter)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available", parameter)),
    }
}

// ============================================================================
// Wind component loading functions (Zarr-based)
// ============================================================================

/// Load U and V wind component data from Zarr storage.
///
/// This function loads both UGRD and VGRD components from Zarr, enabling efficient
/// chunked reads for wind barb rendering.
///
/// # Arguments
/// * `factory` - Grid processor factory with shared chunk cache
/// * `u_entry` - Catalog entry for U component (UGRD)
/// * `v_entry` - Catalog entry for V component (VGRD)
/// * `bbox` - Optional bounding box for partial reads (used for tile rendering)
///
/// # Returns
/// Tuple of (u_data, v_data, grid_width, grid_height, data_bounds, grid_uses_360)
pub(crate) async fn load_wind_components_from_zarr(
    factory: &GridProcessorFactory,
    u_entry: &CatalogEntry,
    v_entry: &CatalogEntry,
    bbox: Option<[f32; 4]>,
) -> Result<(Vec<f32>, Vec<f32>, usize, usize, [f32; 4], bool), String> {
    use grid_processor::{
        BoundingBox as GpBoundingBox, GridProcessor, ZarrGridProcessor, ZarrMetadata,
    };

    // Parse zarr_metadata for U component
    let u_zarr_json = u_entry
        .zarr_metadata
        .as_ref()
        .ok_or_else(|| "No zarr_metadata in U (UGRD) catalog entry".to_string())?;
    let u_zarr_meta = ZarrMetadata::from_json(u_zarr_json)
        .map_err(|e| format!("Failed to parse U zarr_metadata: {}", e))?;

    // Parse zarr_metadata for V component
    let v_zarr_json = v_entry
        .zarr_metadata
        .as_ref()
        .ok_or_else(|| "No zarr_metadata in V (VGRD) catalog entry".to_string())?;
    let v_zarr_meta = ZarrMetadata::from_json(v_zarr_json)
        .map_err(|e| format!("Failed to parse V zarr_metadata: {}", e))?;

    // Verify both grids have the same shape
    if u_zarr_meta.shape != v_zarr_meta.shape {
        return Err(format!(
            "U and V grid shapes don't match: {:?} vs {:?}",
            u_zarr_meta.shape, v_zarr_meta.shape
        ));
    }

    info!(
        u_path = %u_entry.storage_path,
        v_path = %v_entry.storage_path,
        shape = ?u_zarr_meta.shape,
        chunk_shape = ?u_zarr_meta.chunk_shape,
        bbox = ?bbox,
        "Loading wind components from Zarr"
    );

    // Use the shared MinIO storage client from the factory (single connection pool)
    let store = factory.storage();

    // Build storage paths
    let u_zarr_path = if u_entry.storage_path.starts_with('/') {
        u_entry.storage_path.clone()
    } else {
        format!("/{}", u_entry.storage_path)
    };
    let v_zarr_path = if v_entry.storage_path.starts_with('/') {
        v_entry.storage_path.clone()
    } else {
        format!("/{}", v_entry.storage_path)
    };

    // Create GridMetadata for U processor
    let u_grid_metadata = grid_processor::GridMetadata {
        model: u_zarr_meta.model.clone(),
        parameter: u_zarr_meta.parameter.clone(),
        level: u_zarr_meta.level.clone(),
        units: u_zarr_meta.units.clone(),
        reference_time: u_zarr_meta.reference_time,
        forecast_hour: u_zarr_meta.forecast_hour,
        bbox: u_zarr_meta.bbox,
        shape: u_zarr_meta.shape,
        chunk_shape: u_zarr_meta.chunk_shape,
        num_chunks: u_zarr_meta.num_chunks,
        fill_value: u_zarr_meta.fill_value,
        row_origin: u_zarr_meta.row_origin,
        projection: u_zarr_meta.projection,
    };

    // Create U processor
    let u_processor = ZarrGridProcessor::with_catalog_metadata(
        store.clone(),
        &u_zarr_path,
        u_grid_metadata,
        grid_processor::catalog_revision(u_zarr_json).as_deref(),
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| format!("Failed to open U Zarr: {}", e))?;

    // Create GridMetadata for V processor
    let v_grid_metadata = grid_processor::GridMetadata {
        model: v_zarr_meta.model.clone(),
        parameter: v_zarr_meta.parameter.clone(),
        level: v_zarr_meta.level.clone(),
        units: v_zarr_meta.units.clone(),
        reference_time: v_zarr_meta.reference_time,
        forecast_hour: v_zarr_meta.forecast_hour,
        bbox: v_zarr_meta.bbox,
        shape: v_zarr_meta.shape,
        chunk_shape: v_zarr_meta.chunk_shape,
        num_chunks: v_zarr_meta.num_chunks,
        fill_value: v_zarr_meta.fill_value,
        row_origin: v_zarr_meta.row_origin,
        projection: v_zarr_meta.projection,
    };

    // Create V processor
    let v_processor = ZarrGridProcessor::with_catalog_metadata(
        store,
        &v_zarr_path,
        v_grid_metadata,
        grid_processor::catalog_revision(v_zarr_json).as_deref(),
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| format!("Failed to open V Zarr: {}", e))?;

    // Determine bbox to read
    let read_bbox = if let Some(bbox_arr) = bbox {
        GpBoundingBox::new(
            bbox_arr[0] as f64,
            bbox_arr[1] as f64,
            bbox_arr[2] as f64,
            bbox_arr[3] as f64,
        )
    } else {
        // Read full grid
        u_zarr_meta.bbox
    };

    // Read both regions
    let start = Instant::now();
    let u_region = u_processor
        .read_region(&read_bbox)
        .await
        .map_err(|e| format!("Failed to read U Zarr region: {}", e))?;
    let v_region = v_processor
        .read_region(&read_bbox)
        .await
        .map_err(|e| format!("Failed to read V Zarr region: {}", e))?;
    let read_duration = start.elapsed();

    // Verify regions have same dimensions
    if u_region.width != v_region.width || u_region.height != v_region.height {
        return Err(format!(
            "U and V region dimensions don't match: {}x{} vs {}x{}",
            u_region.width, u_region.height, v_region.width, v_region.height
        ));
    }

    let grid_width = u_region.width;
    let grid_height = u_region.height;

    // Use the bbox from the region (important for partial reads)
    let data_bounds = [
        u_region.bbox.min_lon as f32,
        u_region.bbox.min_lat as f32,
        u_region.bbox.max_lon as f32,
        u_region.bbox.max_lat as f32,
    ];

    // Check if source grid uses 0-360 longitude (like GFS)
    // This must be based on the full grid bbox, not the partial region bbox
    let grid_uses_360 = u_zarr_meta.bbox.min_lon >= 0.0 && u_zarr_meta.bbox.max_lon > 180.0;

    info!(
        grid_width = grid_width,
        grid_height = grid_height,
        u_level = %u_entry.level,
        v_level = %v_entry.level,
        read_ms = read_duration.as_millis(),
        grid_uses_360 = grid_uses_360,
        "Loaded wind components from Zarr"
    );

    Ok((
        u_region.data,
        v_region.data,
        grid_width,
        grid_height,
        data_bounds,
        grid_uses_360,
    ))
}

// ============================================================================
// Speed/Direction wind barb rendering (for NDFD and similar models)
// ============================================================================

/// Render wind barbs from WSPD (speed) and WDIR (direction) parameters, for an
/// XYZ / WebMercatorQuad tile (`tile_coord`) or, with `tile_coord = None`, for
/// `bbox` as a plain geographic image (WMS GetMap).
/// This is used for models like NDFD that provide speed/direction instead of U/V components.
///
/// # Arguments
/// - `catalog`: Catalog for finding datasets
/// - `grid_processor_factory`: Factory for Zarr data access
/// - `model`: Weather model name (e.g., "ndfd")
/// - `tile_coord`: Optional XYZ / WebMercatorQuad tile coordinate for buffered rendering
/// - `width`: Output image width (single tile)
/// - `height`: Output image height (single tile)
/// - `bbox`: Bounding box [min_lon, min_lat, max_lon, max_lat] (used when `tile_coord` is None)
/// - `observation_time`: Optional observation time (for NDFD-style models)
/// - `forecast_hour`: Optional forecast hour (for traditional forecast models)
/// - `level`: Optional vertical level/elevation (e.g., "10 m above ground")
/// - `style_file`: Optional path to wind_barbs.json style file
/// - `style_name`: Optional style name within the file
///
/// # Returns
/// PNG image data as bytes
pub async fn render_wind_barbs_from_speed_direction_tile(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    tile_coord: Option<wms_common::TileCoord>,
    width: u32,
    height: u32,
    bbox: [f32; 4],
    observation_time: Option<chrono::DateTime<chrono::Utc>>,
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    let (tile_rows, bbox) = web_mercator_tile(tile_coord, bbox);
    render_wind_barbs_speed_direction(
        catalog,
        grid_processor_factory,
        model,
        tile_rows,
        width,
        height,
        bbox,
        observation_time,
        forecast_hour,
        run,
        level,
        style_file,
        style_name,
    )
    .await
}

/// Render wind barbs from speed and direction grids over `bbox`.
///
/// `tile_rows` as for [`render_wind_barbs_uv`]: `Some(rows)` renders `bbox` as
/// a buffered map tile with that row spacing, `None` renders it as it is with
/// rows linear in latitude.
pub async fn render_wind_barbs_speed_direction(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    tile_rows: Option<RowSpacing>,
    width: u32,
    height: u32,
    bbox: [f32; 4],
    observation_time: Option<chrono::DateTime<chrono::Utc>>,
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
    style_file: Option<&str>,
    style_name: Option<&str>,
) -> Result<Vec<u8>, String> {
    use wms_common::tile::TileBufferConfig;

    // Get the catalog entries for wind speed and direction
    // NBM models use "WIND" for wind speed, others use "WSPD"
    let speed_param = if model.starts_with("nbm") {
        "WIND"
    } else {
        "WSPD"
    };
    let speed_entry = get_speed_direction_entry(
        catalog,
        model,
        speed_param,
        observation_time,
        forecast_hour,
        run,
        level,
    )
    .await?;
    let dir_entry = get_speed_direction_entry(
        catalog,
        model,
        "WDIR",
        observation_time,
        forecast_hour,
        run,
        level,
    )
    .await?;

    // Ensure both entries have Zarr metadata
    if speed_entry.zarr_metadata.is_none() {
        return Err(format!(
            "{} data is not available - missing Zarr metadata (ingestion may be incomplete)",
            speed_param
        ));
    }
    if dir_entry.zarr_metadata.is_none() {
        return Err(
            "WDIR data is not available - missing Zarr metadata (ingestion may be incomplete)"
                .to_string(),
        );
    }

    // Load speed and direction data from Zarr
    info!(
        model = model,
        speed_path = %speed_entry.storage_path,
        dir_path = %dir_entry.storage_path,
        "Loading wind speed/direction from Zarr"
    );
    let (speed_data, dir_data, grid_width, grid_height, data_bounds, grid_uses_360) =
        load_wind_speed_direction_from_zarr(grid_processor_factory, &speed_entry, &dir_entry, None)
            .await?;

    // Use pixel buffer approach for tile rendering.
    // The buffer is added around the tile's OWN bbox and in its own row spacing.
    let tile = tile_rows.map(|rows| buffered_tile_render(bbox, rows, TileBufferConfig::from_env()));
    let (render_bbox, render_width, render_height) = match &tile {
        Some(t) => (t.render_bbox, t.render_width, t.render_height),
        None => (bbox, width as usize, height as usize),
    };

    info!(
        render_width = render_width,
        render_height = render_height,
        bbox_min_lon = render_bbox[0],
        bbox_max_lon = render_bbox[2],
        buffer_pixels = tile.map(|t| t.buffer.buffer_pixels).unwrap_or(0),
        level = ?level,
        "Rendering wind barbs from speed/direction"
    );

    // Mercator resampling and positioning only for tiles whose rows ARE Mercator
    // (WebMercatorQuad). WorldCRS84Quad tiles and WMS images are linear in latitude.
    let rows = tile.map_or(RowSpacing::LinearLatitude, |t| t.rows);
    let use_mercator = rows.is_mercator();

    // Resample data to the render bbox using model-aware resampling
    // This handles projection transformations for different models (e.g., NBM Alaska uses Polar Stereographic)
    let speed_resampled = resample_for_rows(
        &speed_data,
        grid_width,
        grid_height,
        render_width,
        render_height,
        render_bbox,
        data_bounds,
        rows,
        model,
        grid_uses_360,
    );
    // WDIR is a compass direction: interpolate it on the circle (unit vectors), never as a
    // scalar. Between a 350 and a 10 degree cell the wind is northerly, not southerly.
    let dir_resampled = resample_direction_with(&dir_data, |direction_component| {
        resample_for_rows(
            direction_component,
            grid_width,
            grid_height,
            render_width,
            render_height,
            render_bbox,
            data_bounds,
            rows,
            model,
            grid_uses_360,
        )
    });

    // Load barb config from style file (or use defaults)
    let barb_config = load_barb_config_from_style(style_file, style_name);

    // Render wind barbs with appropriate projection
    let barb_pixels = if use_mercator {
        // Use Mercator-aware positioning for WMTS tiles
        barbs::render_wind_barbs_from_speed_direction_mercator(
            &speed_resampled,
            &dir_resampled,
            render_width,
            render_height,
            render_bbox,
            &barb_config,
        )
    } else {
        // Use geographic alignment for WMS requests
        barbs::render_wind_barbs_from_speed_direction_aligned(
            &speed_resampled,
            &dir_resampled,
            render_width,
            render_height,
            render_bbox,
            &barb_config,
        )
    };

    // Crop to center tile if we used buffer rendering
    let final_pixels = match &tile {
        Some(t) => t.buffer.crop_to_tile(&barb_pixels),
        None => barb_pixels,
    };

    // Encode as PNG
    renderer::png::create_png(&final_pixels, width as usize, height as usize)
        .map_err(|e| format!("PNG encoding failed: {}", e))
}

/// Get a wind speed or direction catalog entry (WSPD or WDIR) for the given parameters.
/// Supports both observation-time (NDFD) and forecast-hour (traditional) models.
async fn get_speed_direction_entry(
    catalog: &Catalog,
    model: &str,
    parameter: &str, // "WSPD" or "WDIR"
    observation_time: Option<chrono::DateTime<chrono::Utc>>,
    forecast_hour: Option<u32>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
) -> Result<CatalogEntry, String> {
    if let (None, Some(run)) = (observation_time, run) {
        // The model run the request names (RUN dimension)
        return super::find_run_entry(catalog, model, parameter, run, forecast_hour, level).await;
    }
    // Prefer observation_time for NDFD-style models
    match (observation_time, forecast_hour, level) {
        // Observation time with level
        (Some(obs_time), _, Some(lev)) => catalog
            .find_by_time_and_level(model, parameter, obs_time, lev)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| {
                format!(
                    "No {} data available at time {} level {}",
                    parameter, obs_time, lev
                )
            }),
        // Observation time without level
        (Some(obs_time), _, None) => catalog
            .find_by_time(model, parameter, obs_time)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available at time {}", parameter, obs_time)),
        // Forecast hour with level
        (None, Some(hour), Some(lev)) => catalog
            .find_by_forecast_hour_and_level(model, parameter, hour, lev)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| {
                format!(
                    "No {} data available for hour {} level {}",
                    parameter, hour, lev
                )
            }),
        // Forecast hour without level
        (None, Some(hour), None) => catalog
            .find_by_forecast_hour(model, parameter, hour)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available for hour {}", parameter, hour)),
        // No time with level
        (None, None, Some(lev)) => catalog
            .get_latest_run_earliest_forecast_at_level(model, parameter, lev)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available at level {}", parameter, lev)),
        // No time, no level - get latest
        (None, None, None) => catalog
            .get_latest_run_earliest_forecast(model, parameter)
            .await
            .map_err(|e| format!("Failed to get {}: {}", parameter, e))?
            .ok_or_else(|| format!("No {} data available", parameter)),
    }
}

/// Load wind speed (WSPD) and direction (WDIR) data from Zarr storage.
///
/// # Arguments
/// * `factory` - Grid processor factory with shared chunk cache
/// * `speed_entry` - Catalog entry for wind speed (WSPD)
/// * `dir_entry` - Catalog entry for wind direction (WDIR)
/// * `bbox` - Optional bounding box for partial reads
///
/// # Returns
/// Tuple of (speed_data, dir_data, grid_width, grid_height, data_bounds, grid_uses_360)
async fn load_wind_speed_direction_from_zarr(
    factory: &GridProcessorFactory,
    speed_entry: &CatalogEntry,
    dir_entry: &CatalogEntry,
    bbox: Option<[f32; 4]>,
) -> Result<(Vec<f32>, Vec<f32>, usize, usize, [f32; 4], bool), String> {
    use grid_processor::{
        BoundingBox as GpBoundingBox, GridProcessor, ZarrGridProcessor, ZarrMetadata,
    };

    // Parse zarr_metadata for speed
    let speed_zarr_json = speed_entry
        .zarr_metadata
        .as_ref()
        .ok_or_else(|| "No zarr_metadata in WSPD catalog entry".to_string())?;
    let speed_zarr_meta = ZarrMetadata::from_json(speed_zarr_json)
        .map_err(|e| format!("Failed to parse WSPD zarr_metadata: {}", e))?;

    // Parse zarr_metadata for direction
    let dir_zarr_json = dir_entry
        .zarr_metadata
        .as_ref()
        .ok_or_else(|| "No zarr_metadata in WDIR catalog entry".to_string())?;
    let dir_zarr_meta = ZarrMetadata::from_json(dir_zarr_json)
        .map_err(|e| format!("Failed to parse WDIR zarr_metadata: {}", e))?;

    // Verify both grids have the same shape
    if speed_zarr_meta.shape != dir_zarr_meta.shape {
        return Err(format!(
            "WSPD and WDIR grid shapes don't match: {:?} vs {:?}",
            speed_zarr_meta.shape, dir_zarr_meta.shape
        ));
    }

    info!(
        speed_path = %speed_entry.storage_path,
        dir_path = %dir_entry.storage_path,
        shape = ?speed_zarr_meta.shape,
        chunk_shape = ?speed_zarr_meta.chunk_shape,
        bbox = ?bbox,
        "Loading wind speed/direction from Zarr"
    );

    // Use the shared MinIO storage client from the factory (single connection pool)
    let store = factory.storage();

    // Build storage paths
    let speed_zarr_path = if speed_entry.storage_path.starts_with('/') {
        speed_entry.storage_path.clone()
    } else {
        format!("/{}", speed_entry.storage_path)
    };
    let dir_zarr_path = if dir_entry.storage_path.starts_with('/') {
        dir_entry.storage_path.clone()
    } else {
        format!("/{}", dir_entry.storage_path)
    };

    // Create GridMetadata for speed processor
    let speed_grid_metadata = grid_processor::GridMetadata {
        model: speed_zarr_meta.model.clone(),
        parameter: speed_zarr_meta.parameter.clone(),
        level: speed_zarr_meta.level.clone(),
        units: speed_zarr_meta.units.clone(),
        reference_time: speed_zarr_meta.reference_time,
        forecast_hour: speed_zarr_meta.forecast_hour,
        bbox: speed_zarr_meta.bbox,
        shape: speed_zarr_meta.shape,
        chunk_shape: speed_zarr_meta.chunk_shape,
        num_chunks: speed_zarr_meta.num_chunks,
        fill_value: speed_zarr_meta.fill_value,
        row_origin: speed_zarr_meta.row_origin,
        projection: speed_zarr_meta.projection,
    };

    // Create speed processor
    let speed_processor = ZarrGridProcessor::with_catalog_metadata(
        store.clone(),
        &speed_zarr_path,
        speed_grid_metadata,
        grid_processor::catalog_revision(speed_zarr_json).as_deref(),
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| format!("Failed to open WSPD Zarr: {}", e))?;

    // Create GridMetadata for direction processor
    let dir_grid_metadata = grid_processor::GridMetadata {
        model: dir_zarr_meta.model.clone(),
        parameter: dir_zarr_meta.parameter.clone(),
        level: dir_zarr_meta.level.clone(),
        units: dir_zarr_meta.units.clone(),
        reference_time: dir_zarr_meta.reference_time,
        forecast_hour: dir_zarr_meta.forecast_hour,
        bbox: dir_zarr_meta.bbox,
        shape: dir_zarr_meta.shape,
        chunk_shape: dir_zarr_meta.chunk_shape,
        num_chunks: dir_zarr_meta.num_chunks,
        fill_value: dir_zarr_meta.fill_value,
        row_origin: dir_zarr_meta.row_origin,
        projection: dir_zarr_meta.projection,
    };

    // Create direction processor
    let dir_processor = ZarrGridProcessor::with_catalog_metadata(
        store,
        &dir_zarr_path,
        dir_grid_metadata,
        grid_processor::catalog_revision(dir_zarr_json).as_deref(),
        factory.chunk_cache(),
        factory.config().clone(),
    )
    .await
    .map_err(|e| format!("Failed to open WDIR Zarr: {}", e))?;

    // Determine bbox to read
    let read_bbox = if let Some(bbox_arr) = bbox {
        GpBoundingBox::new(
            bbox_arr[0] as f64,
            bbox_arr[1] as f64,
            bbox_arr[2] as f64,
            bbox_arr[3] as f64,
        )
    } else {
        speed_zarr_meta.bbox
    };

    // Read both regions
    let start = Instant::now();
    let speed_region = speed_processor
        .read_region(&read_bbox)
        .await
        .map_err(|e| format!("Failed to read WSPD Zarr region: {}", e))?;
    let dir_region = dir_processor
        .read_region(&read_bbox)
        .await
        .map_err(|e| format!("Failed to read WDIR Zarr region: {}", e))?;
    let read_duration = start.elapsed();

    // Verify regions have same dimensions
    if speed_region.width != dir_region.width || speed_region.height != dir_region.height {
        return Err(format!(
            "WSPD and WDIR region dimensions don't match: {}x{} vs {}x{}",
            speed_region.width, speed_region.height, dir_region.width, dir_region.height
        ));
    }

    let grid_width = speed_region.width;
    let grid_height = speed_region.height;

    let data_bounds = [
        speed_region.bbox.min_lon as f32,
        speed_region.bbox.min_lat as f32,
        speed_region.bbox.max_lon as f32,
        speed_region.bbox.max_lat as f32,
    ];

    // Check if source grid uses 0-360 longitude
    let grid_uses_360 = speed_zarr_meta.bbox.min_lon >= 0.0 && speed_zarr_meta.bbox.max_lon > 180.0;

    info!(
        grid_width = grid_width,
        grid_height = grid_height,
        speed_level = %speed_entry.level,
        dir_level = %dir_entry.level,
        read_ms = read_duration.as_millis(),
        grid_uses_360 = grid_uses_360,
        "Loaded wind speed/direction from Zarr"
    );

    Ok((
        speed_region.data,
        dir_region.data,
        grid_width,
        grid_height,
        data_bounds,
        grid_uses_360,
    ))
}

#[cfg(test)]
mod tests {
    use super::uv_to_speed_and_direction;

    /// WX-048: U/V components handed to the speed/direction barb renderer must arrive as
    /// meteorological direction (degrees the wind blows FROM, clockwise from north).
    #[test]
    fn uv_becomes_speed_and_meteorological_from_direction() {
        // (u, v) -> (speed, direction FROM)
        let cases = [
            ((0.0f32, -5.0f32), (5.0f32, 0.0f32)), // blowing southward = northerly
            ((-5.0, 0.0), (5.0, 90.0)),            // blowing westward = easterly
            ((0.0, 5.0), (5.0, 180.0)),            // southerly
            ((5.0, 0.0), (5.0, 270.0)),            // westerly
            ((3.0, 3.0), (18.0f32.sqrt(), 225.0)), // from the south-west
            ((-3.0, -4.0), (5.0, 36.869_9)),
        ];
        let u: Vec<f32> = cases.iter().map(|c| c.0 .0).collect();
        let v: Vec<f32> = cases.iter().map(|c| c.0 .1).collect();
        let (speed, direction) = uv_to_speed_and_direction(&u, &v);
        for (i, (_, (want_speed, want_dir))) in cases.iter().enumerate() {
            assert!(
                (speed[i] - want_speed).abs() < 1e-4,
                "case {i}: speed {}",
                speed[i]
            );
            assert!(
                (direction[i] - want_dir).abs() < 1e-3,
                "case {i}: direction {} want {want_dir}",
                direction[i]
            );
            assert!((0.0..360.0).contains(&direction[i]));
        }

        let (speed, direction) = uv_to_speed_and_direction(&[f32::NAN, 1.0], &[1.0, f32::NAN]);
        assert!(speed.iter().chain(&direction).all(|x| x.is_nan()));
    }
}
