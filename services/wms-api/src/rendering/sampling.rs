//! Grid value sampling for point queries.
//!
//! This module provides functions for sampling weather data grid values at
//! specific geographic points, used primarily for GetFeatureInfo requests.
//!
//! Key features:
//! - Model-aware projection handling (GFS global, HRRR Lambert, MRMS regional, GOES geostationary)
//! - Bilinear interpolation for smooth value queries
//! - Unit conversion for display values (using native units from Zarr metadata)

use projection::{Geostationary, LambertConformal, Mercator, PolarStereographic};
use storage::Catalog;
use tracing::info;

use super::loaders::{
    load_grid_data, query_point_from_zarr, query_point_from_zarr_sampled, PointSampling,
};
use super::resampling::{bilinear_interpolate, is_direction_parameter};
use super::types::GoesProjectionParams;
use crate::layer_config::LayerConfigRegistry;
use crate::metrics::MetricsCollector;
use grid_processor::GridProcessorFactory;

// ============================================================================
// Public query functions
// ============================================================================

/// Query data value at a specific point for GetFeatureInfo
///
/// # Arguments
/// - `catalog`: Catalog for finding datasets
/// - `metrics`: Metrics collector
/// - `grid_processor_factory`: Factory for Zarr-based point queries
/// - `layer_configs`: Layer configuration registry for unit conversion
/// - `layer`: Layer name (e.g., "gfs_TMP")
/// - `bbox`: Bounding box [min_lon, min_lat, max_lon, max_lat]
/// - `width`: Map width in pixels
/// - `height`: Map height in pixels
/// - `i`: Pixel column (0-based from left)
/// - `j`: Pixel row (0-based from top)
/// - `crs`: Coordinate reference system (e.g., "EPSG:4326", "EPSG:3857")
/// - `forecast_hour`: Optional forecast hour for forecast models (e.g., GFS, HRRR)
/// - `valid_time`: Optional valid time for observation data (e.g., GOES satellite)
/// - `run`: Optional model run (RUN dimension); `None` is the newest run with the hour
/// - `level`: Optional vertical level/elevation (e.g., "500 mb", "2 m above ground")
///
/// # Returns
/// Vector of FeatureInfo with data values at the queried point
pub async fn query_point_value(
    catalog: &Catalog,
    _metrics: &MetricsCollector,
    grid_processor_factory: &GridProcessorFactory,
    layer_configs: &LayerConfigRegistry,
    layer: &str,
    bbox: [f64; 4],
    width: u32,
    height: u32,
    i: u32,
    j: u32,
    crs: &str,
    forecast_hour: Option<u32>,
    valid_time: Option<chrono::DateTime<chrono::Utc>>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
) -> Result<Vec<wms_protocol::FeatureInfo>, String> {
    use wms_protocol::{pixel_to_lonlat, FeatureInfo, Location};

    // Parse layer name (format: "model_parameter")
    let parts: Vec<&str> = layer.split('_').collect();
    if parts.len() < 2 {
        return Err("Invalid layer format".to_string());
    }

    let model = parts[0];
    // Uppercase parameter for case-insensitive layer config lookup, then resolve
    // canonical name from config to match database storage (CF NetCDF uses mixed-case)
    let mut parameter = parts[1..].join("_").to_uppercase();
    if let Some(lc) = layer_configs.get_layer_by_param(model, &parameter) {
        parameter = lc.parameter.clone();
    }

    // Convert pixel coordinates to geographic coordinates.
    // `bbox` is [min_x, min_y, max_x, max_y] in map-CRS units with x = lon/easting
    // (the handler has already undone the WMS 1.3.0 EPSG:4326 axis order). For
    // EPSG:3857 the pixel is located in metres and unprojected afterwards, which
    // is where GetMap draws it; interpolating between corner latitudes is wrong.
    let (lon, lat) = pixel_to_lonlat(i, j, width, height, bbox, crs.contains("3857"));

    info!(
        layer = layer,
        lon = lon,
        lat = lat,
        pixel_i = i,
        pixel_j = j,
        level = ?level,
        "GetFeatureInfo query"
    );

    // Handle special composite layers
    if parameter == "WIND_BARBS" {
        return query_wind_barbs_value(
            catalog,
            grid_processor_factory,
            model,
            lon,
            lat,
            forecast_hour,
            valid_time,
            run,
            level,
        )
        .await;
    }

    // Get dataset for this parameter
    // Priority: valid_time (ISO timestamp) > forecast_hour (integer) > latest
    let entry = if let Some(vt) = valid_time {
        // Use valid_time for observation/satellite data (e.g., GOES)
        info!(
            model = model,
            parameter = %parameter,
            valid_time = %vt,
            "Querying by valid_time (ISO timestamp)"
        );
        catalog
            .find_by_time(model, &parameter, vt)
            .await
            .map_err(|e| format!("Catalog query failed: {}", e))?
            .ok_or_else(|| format!("No data found for {}/{} at time {}", model, parameter, vt))?
    } else if let Some(run) = run {
        // The model run the request names (RUN dimension), as GetMap draws it
        super::find_run_entry(catalog, model, &parameter, run, forecast_hour, level).await?
    } else {
        // Use forecast_hour for forecast models, or fall back to latest
        match (forecast_hour, level) {
            (Some(hour), Some(lev)) => catalog
                .find_by_forecast_hour_and_level(model, &parameter, hour, lev)
                .await
                .map_err(|e| format!("Catalog query failed: {}", e))?
                .ok_or_else(|| {
                    format!(
                        "No data found for {}/{} at hour {} level {}",
                        model, parameter, hour, lev
                    )
                })?,
            (Some(hour), None) => catalog
                .find_by_forecast_hour(model, &parameter, hour)
                .await
                .map_err(|e| format!("Catalog query failed: {}", e))?
                .ok_or_else(|| {
                    format!("No data found for {}/{} at hour {}", model, parameter, hour)
                })?,
            (None, Some(lev)) => catalog
                .get_latest_run_earliest_forecast_at_level(model, &parameter, lev)
                .await
                .map_err(|e| format!("Catalog query failed: {}", e))?
                .ok_or_else(|| {
                    format!("No data found for {}/{} at level {}", model, parameter, lev)
                })?,
            (None, None) => catalog
                .get_latest_run_earliest_forecast(model, &parameter)
                .await
                .map_err(|e| format!("Catalog query failed: {}", e))?
                .ok_or_else(|| format!("No data found for {}/{}", model, parameter))?,
        }
    };

    // Ensure data has Zarr metadata (required for all data access)
    if entry.zarr_metadata.is_none() {
        return Err(format!(
            "Data for {}/{} is not available - missing Zarr metadata (ingestion may be incomplete)",
            model, parameter
        ));
    }

    let is_netcdf = entry.storage_path.ends_with(".nc")
        || entry.parameter.starts_with("CMI_")
        || model.starts_with("goes");

    // Load and sample grid data from Zarr
    // For point sampling, we always load full grid (efficient query happens in query_point_from_zarr)
    let value = if is_netcdf {
        // Handle NetCDF (GOES satellite) data via Zarr path
        let grid_result = load_grid_data(grid_processor_factory, &entry, None, None, true).await?;
        let grid_data = grid_result.data;
        let grid_width = grid_result.width;
        let grid_height = grid_result.height;
        let goes_projection = grid_result.goes_projection;
        let grid_bbox = grid_result.bbox;

        // Sample value at the point using projection-aware sampling
        sample_grid_value_with_projection(
            &grid_data,
            grid_width,
            grid_height,
            lon,
            lat,
            model,
            goes_projection.as_ref(),
            grid_bbox,
        )?
    } else {
        // Use Zarr for efficient point query (reads only one chunk)
        match query_point_from_zarr_sampled(
            grid_processor_factory,
            &entry,
            lon,
            lat,
            point_sampling_for(&parameter),
        )
        .await?
        {
            Some(v) => v,
            None => {
                // Point outside grid or fill value - return no-data response
                return Ok(vec![wms_protocol::FeatureInfo {
                    layer_name: layer.to_string(),
                    parameter: parameter.clone(),
                    value: f64::NAN,
                    unit: "N/A".to_string(),
                    raw_value: f64::NAN,
                    raw_unit: "no data".to_string(),
                    location: wms_protocol::Location {
                        longitude: lon,
                        latitude: lat,
                    },
                    forecast_hour: Some(entry.forecast_hour),
                    reference_time: Some(entry.reference_time.to_rfc3339()),
                    level: Some(entry.level.clone()),
                }]);
            }
        }
    };

    // Missing / no-data check. Only NaN means "no data": sentinel values (MRMS -99
    // / -999 and the like) are converted to NaN at ingestion via each parameter's
    // valid_range, and `query_point_from_zarr` already maps the Zarr fill value to
    // `None`. A blanket `value <= -90` test here reported every legitimate large
    // negative value (CIN of -150 J/kg, net long-wave or ground heat flux below
    // -90 W/m2) as missing.
    if is_missing_point_value(value) {
        // Return a "no data" response with NaN value
        // The JSON serialization will handle NaN appropriately
        return Ok(vec![FeatureInfo {
            layer_name: layer.to_string(),
            parameter: parameter.clone(),
            value: f64::NAN,
            unit: "N/A".to_string(),
            raw_value: value as f64,
            raw_unit: "no data".to_string(),
            location: Location {
                longitude: lon,
                latitude: lat,
            },
            forecast_hour: Some(entry.forecast_hour),
            reference_time: Some(entry.reference_time.to_rfc3339()),
            level: Some(entry.level.clone()),
        }]);
    }

    // Get native units from Zarr metadata (source of truth)
    let native_units = entry
        .zarr_metadata
        .as_ref()
        .and_then(|m| m.get("units").and_then(|v| v.as_str()))
        .unwrap_or("");

    // Get layer config for display unit preferences
    let layer_config = layer_configs.get_layer_by_param(model, &parameter);

    // Create unit config using native units from Zarr + display from layer config
    let unit_config =
        UnitConfig::from_zarr_and_config(native_units, layer_config.map(|lc| &lc.units));

    // Convert value using the unit config
    let (display_value, display_unit, raw_unit, param_name) =
        convert_value_with_config(value, &unit_config, &parameter);

    Ok(vec![FeatureInfo {
        layer_name: layer.to_string(),
        parameter: param_name,
        value: display_value,
        unit: display_unit,
        raw_value: value as f64,
        raw_unit,
        location: Location {
            longitude: lon,
            latitude: lat,
        },
        forecast_hour: Some(entry.forecast_hour),
        reference_time: Some(entry.reference_time.to_rfc3339()),
        level: Some(entry.level.clone()),
    }])
}

/// How GetFeatureInfo reads the value of `parameter` at a point.
///
/// A direction (WDIR, wave directions, ...) lives on a circle. The grid
/// processor's point query blends the four surrounding cells as plain numbers,
/// so between a 350 degree cell and a 10 degree cell it answered 180: the
/// opposite of what the map, which interpolates directions as unit vectors
/// (`resampling::resample_direction_with`), draws there. A direction is
/// therefore read from the nearest cell, which is always a direction the
/// field holds. Everything else stays bilinear.
pub fn point_sampling_for(parameter: &str) -> PointSampling {
    if is_direction_parameter(parameter) {
        PointSampling::Nearest
    } else {
        PointSampling::Bilinear
    }
}

/// True when a sampled grid value means "no data at this point".
///
/// Missing data reaches the sampler as NaN (see the call site); any finite
/// value, however negative, is data.
pub fn is_missing_point_value(value: f32) -> bool {
    value.is_nan()
}

/// Catalog entry for one wind component (`UGRD` / `VGRD`).
///
/// Selection order matches the scalar path in [`query_point_value`]: an explicit
/// valid time (observation-style TIME) first, then forecast hour / level, then
/// the latest run's earliest forecast.
async fn find_wind_component(
    catalog: &Catalog,
    model: &str,
    component: &str,
    forecast_hour: Option<u32>,
    valid_time: Option<chrono::DateTime<chrono::Utc>>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
) -> Result<storage::CatalogEntry, String> {
    if let (None, Some(run)) = (valid_time, run) {
        return super::find_run_entry(catalog, model, component, run, forecast_hour, level).await;
    }
    let failed = |e| format!("Failed to get {}: {}", component, e);
    if let Some(vt) = valid_time {
        let found = match level {
            Some(lev) => catalog
                .find_by_time_and_level(model, component, vt, lev)
                .await
                .map_err(failed)?,
            None => catalog
                .find_by_time(model, component, vt)
                .await
                .map_err(failed)?,
        };
        return found.ok_or_else(|| {
            format!(
                "No data found: no {} data available at time {}",
                component, vt
            )
        });
    }
    match (forecast_hour, level) {
        (Some(hour), Some(lev)) => catalog
            .find_by_forecast_hour_and_level(model, component, hour, lev)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                format!(
                    "No data found: no {} data available for hour {} level {}",
                    component, hour, lev
                )
            }),
        (Some(hour), None) => catalog
            .find_by_forecast_hour(model, component, hour)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                format!(
                    "No data found: no {} data available for hour {}",
                    component, hour
                )
            }),
        (None, Some(lev)) => catalog
            .get_latest_run_earliest_forecast_at_level(model, component, lev)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                format!(
                    "No data found: no {} data available at level {}",
                    component, lev
                )
            }),
        (None, None) => catalog
            .get_latest_run_earliest_forecast(model, component)
            .await
            .map_err(failed)?
            .ok_or_else(|| format!("No data found: no {} data available", component)),
    }
}

/// Query wind barbs value (combines UGRD and VGRD) using Zarr data
pub async fn query_wind_barbs_value(
    catalog: &Catalog,
    grid_processor_factory: &GridProcessorFactory,
    model: &str,
    lon: f64,
    lat: f64,
    forecast_hour: Option<u32>,
    valid_time: Option<chrono::DateTime<chrono::Utc>>,
    run: Option<chrono::DateTime<chrono::Utc>>,
    level: Option<&str>,
) -> Result<Vec<wms_protocol::FeatureInfo>, String> {
    use wms_protocol::{FeatureInfo, Location};

    // Load U and V components for the same time / level selection the map uses
    let u_entry = find_wind_component(
        catalog,
        model,
        "UGRD",
        forecast_hour,
        valid_time,
        run,
        level,
    )
    .await?;
    let v_entry = find_wind_component(
        catalog,
        model,
        "VGRD",
        forecast_hour,
        valid_time,
        run,
        level,
    )
    .await?;

    // Ensure both components have Zarr metadata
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

    // Query U and V values from Zarr (efficient single-chunk reads)
    let u = query_point_from_zarr(grid_processor_factory, &u_entry, lon, lat)
        .await?
        .ok_or_else(|| format!("No UGRD data at point ({}, {})", lon, lat))?;

    let v = query_point_from_zarr(grid_processor_factory, &v_entry, lon, lat)
        .await?
        .ok_or_else(|| format!("No VGRD data at point ({}, {})", lon, lat))?;

    // Calculate speed and direction
    let speed = (u * u + v * v).sqrt();
    let direction_rad = v.atan2(u);
    let direction_deg = direction_rad.to_degrees();
    // Convert from mathematical angle to meteorological (from north, clockwise)
    let wind_direction = (270.0 - direction_deg).rem_euclid(360.0);

    Ok(vec![
        FeatureInfo {
            layer_name: format!("{}_WIND_BARBS", model),
            parameter: "Wind Speed".to_string(),
            value: speed as f64,
            unit: "m/s".to_string(),
            raw_value: speed as f64,
            raw_unit: "m/s".to_string(),
            location: Location {
                longitude: lon,
                latitude: lat,
            },
            forecast_hour: Some(u_entry.forecast_hour),
            reference_time: Some(u_entry.reference_time.to_rfc3339()),
            level: Some(u_entry.level.clone()),
        },
        FeatureInfo {
            layer_name: format!("{}_WIND_BARBS", model),
            parameter: "Wind Direction".to_string(),
            value: wind_direction as f64,
            unit: "degrees".to_string(),
            raw_value: wind_direction as f64,
            raw_unit: "degrees".to_string(),
            location: Location {
                longitude: lon,
                latitude: lat,
            },
            forecast_hour: Some(u_entry.forecast_hour),
            reference_time: Some(u_entry.reference_time.to_rfc3339()),
            level: Some(u_entry.level.clone()),
        },
    ])
}

// ============================================================================
// Grid sampling functions
// ============================================================================

/// Sample a grid value at a geographic point using bilinear interpolation
pub fn sample_grid_value(
    grid_data: &[f32],
    grid_width: usize,
    grid_height: usize,
    lon: f64,
    lat: f64,
    model: &str,
) -> Result<f32, String> {
    // Handle Lambert Conformal projections (HRRR, NDFD)
    if model == "hrrr" || model == "ndfd" {
        return sample_lambert_grid_value(grid_data, grid_width, grid_height, lon, lat, model);
    }

    // Handle MRMS regional lat/lon grid (radar `mrms` and the `mrms-qpe` accumulations share it)
    if is_mrms_grid(model) {
        return sample_mrms_grid_value(grid_data, grid_width, grid_height, lon, lat);
    }

    // GFS and other models use global lat/lon grids: lat 90 to -90, lon 0 to 360.
    // Longitude wraps (1440 columns cover 360 degrees); latitude has points at both poles
    // (721 rows span 180 degrees in 720 steps).
    let lon_step = 360.0 / grid_width as f64;
    let lat_step = 180.0 / (grid_height as f64 - 1.0);

    // Normalize longitude to 0-360
    let norm_lon = if lon < 0.0 { lon + 360.0 } else { lon };

    // Convert to grid coordinates
    let grid_x = norm_lon / lon_step;
    let grid_y = (90.0 - lat) / lat_step;

    // Bounds check
    if grid_x < 0.0 || grid_y < 0.0 || grid_x >= grid_width as f64 || grid_y >= grid_height as f64 {
        return Err(format!("Point ({}, {}) outside grid bounds", lon, lat));
    }

    bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, true)
}

/// Sample a Lambert Conformal grid (HRRR, NDFD) at a geographic point
pub fn sample_lambert_grid_value(
    grid_data: &[f32],
    grid_width: usize,
    grid_height: usize,
    lon: f64,
    lat: f64,
    model: &str,
) -> Result<f32, String> {
    // Select appropriate Lambert projection based on model
    let proj = if model == "ndfd" {
        LambertConformal::ndfd()
    } else {
        LambertConformal::hrrr()
    };

    // Convert geographic coordinates (lat, lon) to Lambert grid coordinates (i, j)
    let (grid_x, grid_y) = proj.geo_to_grid(lat, lon);

    // Bounds check
    if grid_x < 0.0 || grid_y < 0.0 || grid_x >= grid_width as f64 || grid_y >= grid_height as f64 {
        return Err(format!(
            "Point ({}, {}) outside {} grid bounds (grid coords: {}, {})",
            lon,
            lat,
            model.to_uppercase(),
            grid_x,
            grid_y
        ));
    }

    bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false)
}

/// Sample an MRMS regional lat/lon grid at a geographic point
/// MRMS grid: 7000x3500, lat 54.995° to 20.005°, lon -129.995° to -60.005° (0.01° resolution)
/// Models on the MRMS CONUS 0.01-degree grid: `mrms` and `mrms-*` (e.g. `mrms-qpe`).
/// Anything else that reaches the global lat/lon fallback would sample the wrong cells.
pub fn is_mrms_grid(model: &str) -> bool {
    model == "mrms" || model.starts_with("mrms-")
}

pub fn sample_mrms_grid_value(
    grid_data: &[f32],
    grid_width: usize,
    grid_height: usize,
    lon: f64,
    lat: f64,
) -> Result<f32, String> {
    // MRMS grid parameters (from GRIB2 grid definition)
    // Grid starts at NW corner: (54.995°N, -129.995°E) = (54.995°N, 230.005°E in 0-360)
    // Resolution: 0.01° in both directions
    // Scan mode 0: rows go from north to south, columns go from west to east
    let first_lat = 54.995; // Northern edge
    let last_lat = 20.005; // Southern edge
    let first_lon = -129.995; // Western edge
    let last_lon = -60.005; // Eastern edge

    // Calculate step sizes from grid dimensions
    let lon_step = (last_lon - first_lon) / (grid_width as f64 - 1.0); // ~0.01°
    let lat_step = (first_lat - last_lat) / (grid_height as f64 - 1.0); // ~0.01°

    // Bounds check
    if lat < last_lat || lat > first_lat || lon < first_lon || lon > last_lon {
        return Err(format!(
            "Point ({}, {}) outside MRMS grid bounds (lon: {} to {}, lat: {} to {})",
            lon, lat, first_lon, last_lon, last_lat, first_lat
        ));
    }

    // Convert to grid coordinates
    // Column: distance from west edge divided by lon step
    let grid_x = (lon - first_lon) / lon_step;
    // Row: distance from north edge divided by lat step (rows go south)
    let grid_y = (first_lat - lat) / lat_step;

    // Final bounds check on grid coordinates
    if grid_x < 0.0 || grid_y < 0.0 || grid_x >= grid_width as f64 || grid_y >= grid_height as f64 {
        return Err(format!(
            "Point ({}, {}) maps to invalid grid coords ({}, {})",
            lon, lat, grid_x, grid_y
        ));
    }

    bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false)
}

/// Sample grid value with projection awareness (for GOES geostationary projection and NBM models)
pub fn sample_grid_value_with_projection(
    grid_data: &[f32],
    grid_width: usize,
    grid_height: usize,
    lon: f64,
    lat: f64,
    model: &str,
    goes_projection: Option<&GoesProjectionParams>,
    grid_bbox: Option<[f32; 4]>,
) -> Result<f32, String> {
    // Handle Lambert Conformal projections (HRRR, NDFD, NBM-CONUS)
    if model == "hrrr" || model == "ndfd" {
        return sample_lambert_grid_value(grid_data, grid_width, grid_height, lon, lat, model);
    }

    // NBM CONUS uses Lambert Conformal
    if model == "nbm-conus" {
        let proj = LambertConformal::nbm_conus();
        let (native_i, native_j) = proj.geo_to_grid(lat, lon);

        // Scale indices if data dimensions differ from native projection dimensions
        let scale_x = grid_width as f64 / proj.nx as f64;
        let scale_y = grid_height as f64 / proj.ny as f64;
        let grid_x = native_i * scale_x;
        let grid_y = native_j * scale_y;

        // Bounds check
        if grid_x < 0.0
            || grid_y < 0.0
            || grid_x >= grid_width as f64 - 1.0
            || grid_y >= grid_height as f64 - 1.0
        {
            return Err(format!(
                "Point ({}, {}) outside NBM CONUS coverage (grid coords: {:.2}, {:.2})",
                lon, lat, grid_x, grid_y
            ));
        }

        return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
    }

    // NBM Alaska uses Polar Stereographic
    if model == "nbm-alaska" {
        let proj = PolarStereographic::nbm_alaska();
        let (native_i, native_j) = proj.geo_to_grid(lat, lon);

        // Scale indices if data dimensions differ from native projection dimensions
        let scale_x = grid_width as f64 / proj.nx as f64;
        let scale_y = grid_height as f64 / proj.ny as f64;
        let grid_x = native_i * scale_x;
        let grid_y = native_j * scale_y;

        // Bounds check
        if grid_x < 0.0
            || grid_y < 0.0
            || grid_x >= grid_width as f64 - 1.0
            || grid_y >= grid_height as f64 - 1.0
        {
            return Err(format!(
                "Point ({}, {}) outside NBM Alaska coverage (grid coords: {:.2}, {:.2})",
                lon, lat, grid_x, grid_y
            ));
        }

        return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
    }

    // NBM Hawaii uses Mercator
    if model == "nbm-hawaii" {
        let proj = Mercator::nbm_hawaii();
        let (native_i, native_j) = proj.geo_to_grid(lat, lon);

        // Scale indices if data dimensions differ from native projection dimensions
        let scale_x = grid_width as f64 / proj.nx as f64;
        let scale_y = grid_height as f64 / proj.ny as f64;
        let grid_x = native_i * scale_x;
        let grid_y = native_j * scale_y;

        // Bounds check
        if grid_x < 0.0
            || grid_y < 0.0
            || grid_x >= grid_width as f64 - 1.0
            || grid_y >= grid_height as f64 - 1.0
        {
            return Err(format!(
                "Point ({}, {}) outside NBM Hawaii coverage (grid coords: {:.2}, {:.2})",
                lon, lat, grid_x, grid_y
            ));
        }

        return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
    }

    // NBM Puerto Rico uses Mercator
    if model == "nbm-puertorico" {
        let proj = Mercator::nbm_puertorico();
        let (native_i, native_j) = proj.geo_to_grid(lat, lon);

        // Scale indices if data dimensions differ from native projection dimensions
        let scale_x = grid_width as f64 / proj.nx as f64;
        let scale_y = grid_height as f64 / proj.ny as f64;
        let grid_x = native_i * scale_x;
        let grid_y = native_j * scale_y;

        // Bounds check
        if grid_x < 0.0
            || grid_y < 0.0
            || grid_x >= grid_width as f64 - 1.0
            || grid_y >= grid_height as f64 - 1.0
        {
            return Err(format!(
                "Point ({}, {}) outside NBM Puerto Rico coverage (grid coords: {:.2}, {:.2})",
                lon, lat, grid_x, grid_y
            ));
        }

        return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
    }

    // NBM Guam uses Mercator
    if model == "nbm-guam" {
        let proj = Mercator::nbm_guam();
        let (native_i, native_j) = proj.geo_to_grid(lat, lon);

        // Scale indices if data dimensions differ from native projection dimensions
        let scale_x = grid_width as f64 / proj.nx as f64;
        let scale_y = grid_height as f64 / proj.ny as f64;
        let grid_x = native_i * scale_x;
        let grid_y = native_j * scale_y;

        // Bounds check
        if grid_x < 0.0
            || grid_y < 0.0
            || grid_x >= grid_width as f64 - 1.0
            || grid_y >= grid_height as f64 - 1.0
        {
            return Err(format!(
                "Point ({}, {}) outside NBM Guam coverage (grid coords: {:.2}, {:.2})",
                lon, lat, grid_x, grid_y
            ));
        }

        return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
    }

    // Handle MRMS regional lat/lon grid (radar `mrms` and the `mrms-qpe` accumulations share it)
    if is_mrms_grid(model) {
        return sample_mrms_grid_value(grid_data, grid_width, grid_height, lon, lat);
    }

    // Handle GOES geostationary projection
    // Only use geostationary projection if we have projection params
    // If goes_projection is None, the data is already reprojected to geographic coordinates
    if model == "goes18"
        || model == "goes19"
        || model == "goes18-fulldisk"
        || model == "goes19-fulldisk"
        || model == "goes"
    {
        if let Some(params) = goes_projection {
            let proj = Geostationary::from_goes(
                params.perspective_point_height,
                params.semi_major_axis,
                params.semi_minor_axis,
                params.longitude_origin,
                params.x_origin,
                params.y_origin,
                params.dx,
                params.dy,
                grid_width,
                grid_height,
            );

            // Convert geographic to geostationary grid indices
            let grid_coords = proj.geo_to_grid(lat, lon);

            let (grid_x, grid_y) = match grid_coords {
                Some((i, j)) => (i, j),
                None => {
                    return Err(format!(
                        "Point ({}, {}) not visible from satellite",
                        lon, lat
                    ))
                }
            };

            // Bounds check
            if grid_x < 0.0
                || grid_y < 0.0
                || grid_x >= grid_width as f64 - 1.0
                || grid_y >= grid_height as f64 - 1.0
            {
                return Err(format!(
                    "Point ({}, {}) outside GOES coverage (grid coords: {}, {})",
                    lon, lat, grid_x, grid_y
                ));
            }

            return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
        } else if let Some(bbox) = grid_bbox {
            // Data is already reprojected to geographic coordinates with known bbox
            // Use the bbox to compute grid coordinates
            let [min_lon, min_lat, max_lon, max_lat] = [
                bbox[0] as f64,
                bbox[1] as f64,
                bbox[2] as f64,
                bbox[3] as f64,
            ];

            // Check if point is within bbox
            if lon < min_lon || lon > max_lon || lat < min_lat || lat > max_lat {
                return Err(format!(
                    "Point ({}, {}) outside GOES coverage (bbox: {:.2} to {:.2} lon, {:.2} to {:.2} lat)",
                    lon, lat, min_lon, max_lon, min_lat, max_lat
                ));
            }

            // Convert geographic coordinates to grid indices
            // Grid origin is top-left (NW corner), Y increases downward
            let lon_step = (max_lon - min_lon) / (grid_width as f64 - 1.0);
            let lat_step = (max_lat - min_lat) / (grid_height as f64 - 1.0);

            let grid_x = (lon - min_lon) / lon_step;
            let grid_y = (max_lat - lat) / lat_step; // Flip Y: top of image = max lat

            // Bounds check
            if grid_x < 0.0
                || grid_y < 0.0
                || grid_x >= grid_width as f64 - 1.0
                || grid_y >= grid_height as f64 - 1.0
            {
                return Err(format!(
                    "Point ({}, {}) outside GOES grid bounds (grid coords: {:.2}, {:.2})",
                    lon, lat, grid_x, grid_y
                ));
            }

            return bilinear_interpolate(grid_data, grid_width, grid_height, grid_x, grid_y, false);
        }
        // If no projection and no bbox, fall through to standard sampling (shouldn't happen)
    }

    // Fall back to standard geographic grid sampling
    sample_grid_value(grid_data, grid_width, grid_height, lon, lat, model)
}

// ============================================================================
// Unit conversion
// ============================================================================

use crate::layer_config::UnitConfig;

/// Convert parameter value using UnitConfig (preferred method).
///
/// This function uses native units from Zarr metadata and display preferences
/// from layer config to perform the appropriate conversion.
///
/// # Arguments
/// * `value` - Raw value from Zarr data
/// * `unit_config` - Unit configuration with native/display/conversion info
/// * `parameter` - Parameter name for display purposes
///
/// # Returns
/// Tuple of (converted_value, display_unit, native_unit, parameter_name)
pub fn convert_value_with_config(
    value: f32,
    unit_config: &UnitConfig,
    parameter: &str,
) -> (f64, String, String, String) {
    let converted = unit_config.conversion.apply(value as f64);
    let display_name = get_parameter_display_name(parameter);

    (
        converted,
        unit_config.effective_display().to_string(),
        unit_config.native.clone(),
        display_name,
    )
}

/// Get a human-readable display name for a parameter code.
fn get_parameter_display_name(parameter: &str) -> String {
    match parameter.to_uppercase().as_str() {
        "TMP" => "Temperature".to_string(),
        "DPT" => "Dew Point Temperature".to_string(),
        "RH" => "Relative Humidity".to_string(),
        "UGRD" => "U Wind Component".to_string(),
        "VGRD" => "V Wind Component".to_string(),
        "GUST" => "Wind Gust".to_string(),
        "PRES" | "PRMSL" => "Pressure".to_string(),
        "HGT" => "Geopotential Height".to_string(),
        "APCP" => "Precipitation".to_string(),
        "CAPE" => "CAPE".to_string(),
        "CIN" => "CIN".to_string(),
        "VIS" => "Visibility".to_string(),
        "PWAT" => "Precipitable Water".to_string(),
        "TCDC" => "Total Cloud Cover".to_string(),
        "LCDC" => "Low Cloud Cover".to_string(),
        "MCDC" => "Medium Cloud Cover".to_string(),
        "HCDC" => "High Cloud Cover".to_string(),
        "REFC" => "Composite Reflectivity".to_string(),
        "SBT124" => "Simulated IR Brightness Temperature".to_string(),
        _ => parameter.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WX-049: GetFeatureInfo must not blend direction cells as scalars.
    #[test]
    fn directions_are_read_from_the_nearest_cell_not_blended() {
        for direction in ["WDIR", "wdir", "WVDIR", "SWDIR", "DIRPW", "DIRSW", "DIRC"] {
            assert_eq!(
                point_sampling_for(direction),
                PointSampling::Nearest,
                "{direction}"
            );
        }
        for scalar in ["TMP", "WIND", "WSPD", "UGRD", "REFL", "HTSGW"] {
            assert_eq!(
                point_sampling_for(scalar),
                PointSampling::Bilinear,
                "{scalar}"
            );
        }
        // what the scalar blend does to a northerly wind: 350 and 10 -> 180
        let row = [350.0_f32, 10.0, 350.0, 10.0];
        let blended = bilinear_interpolate(&row, 2, 2, 0.5, 0.5, false).unwrap();
        assert!((blended - 180.0).abs() < 1e-3, "{blended}");
    }

    /// WX-037 / F-REND-08: only NaN is "no data"; large negative values are data.
    #[test]
    fn large_negative_values_are_data_not_missing() {
        // CIN (J/kg), net long-wave / sensible / ground heat flux (W/m2), and the old
        // MRMS sentinels, which never reach the sampler (NaN after ingestion).
        for v in [
            -90.0f32, -90.5, -150.0, -200.0, -500.0, -99.0, -999.0, 0.0, 42.0,
        ] {
            assert!(
                !is_missing_point_value(v),
                "{v} must be reported as a value"
            );
        }
        assert!(is_missing_point_value(f32::NAN));
    }
    use crate::layer_config::{UnitConfig, UnitConversion};

    // ==================== MRMS-family grid sampling ====================

    /// A small grid with a different value in every cell, so sampling the wrong cell is visible.
    fn numbered_grid(w: usize, h: usize) -> Vec<f32> {
        (0..w * h).map(|i| i as f32).collect()
    }

    #[test]
    fn is_mrms_grid_covers_radar_and_qpe_but_nothing_else() {
        assert!(is_mrms_grid("mrms"));
        assert!(is_mrms_grid("mrms-qpe"));
        for other in ["hrrr", "gfs", "goes19", "nbm-conus", "mrmsx", "qpe"] {
            assert!(!is_mrms_grid(other), "{other}");
        }
    }

    /// The 0.25-degree global grid (GFS, AIGFS) has 721 rows, one at each pole: 720 steps of
    /// 0.25 degrees. Dividing 180 by 721 rows put a point read south of its row, by up to a
    /// full row near the south pole.
    #[test]
    fn a_global_grid_point_reads_its_own_cell() {
        let (w, h) = (1440, 721);
        let grid = numbered_grid(w, h);
        for (lon, lat, row, col) in [(10.0, -60.0, 600, 40), (260.0, 40.0, 200, 1040)] {
            let got = sample_grid_value(&grid, w, h, lon, lat, "gfs").expect("sample");
            assert_eq!(got, (row * w + col) as f32, "({lon}, {lat})");
        }
    }

    #[test]
    fn mrms_qpe_samples_the_same_cells_as_mrms_not_the_global_grid() {
        // 7000x3500 would be 24.5M floats; the same geometry on a coarser grid is enough.
        let (w, h) = (700, 350);
        let grid = numbered_grid(w, h);
        // Boulder, CO
        let (lon, lat) = (-105.27, 40.01);

        let radar = sample_grid_value(&grid, w, h, lon, lat, "mrms").expect("mrms sample");
        let qpe = sample_grid_value(&grid, w, h, lon, lat, "mrms-qpe").expect("mrms-qpe sample");
        assert_eq!(radar, qpe, "mrms-qpe must use the MRMS grid geometry");

        // The global lat/lon fallback (what an unrecognised model gets) lands on a
        // different cell, so equality above is not vacuous.
        let global =
            sample_grid_value(&grid, w, h, lon, lat, "some-other-model").expect("global sample");
        assert_ne!(
            qpe, global,
            "the fallback geometry must differ for this test to mean anything"
        );

        // the projection-aware entry point (GetFeatureInfo) has its own copy of the check
        let with_proj = |m: &str| {
            sample_grid_value_with_projection(&grid, w, h, lon, lat, m, None, None).expect(m)
        };
        assert_eq!(with_proj("mrms"), with_proj("mrms-qpe"));
        assert_ne!(with_proj("mrms-qpe"), with_proj("some-other-model"));

        // a point outside the MRMS domain is an error for both, not a silently wrong value
        assert!(sample_grid_value(&grid, w, h, 10.0, 50.0, "mrms").is_err());
        assert!(sample_grid_value(&grid, w, h, 10.0, 50.0, "mrms-qpe").is_err());
    }

    // ==================== get_parameter_display_name tests ====================

    #[test]
    fn test_get_parameter_display_name_temperature() {
        assert_eq!(get_parameter_display_name("TMP"), "Temperature");
        assert_eq!(get_parameter_display_name("tmp"), "Temperature");
        assert_eq!(get_parameter_display_name("Tmp"), "Temperature");
    }

    #[test]
    fn test_get_parameter_display_name_dew_point() {
        assert_eq!(get_parameter_display_name("DPT"), "Dew Point Temperature");
    }

    #[test]
    fn test_get_parameter_display_name_humidity() {
        assert_eq!(get_parameter_display_name("RH"), "Relative Humidity");
    }

    #[test]
    fn test_get_parameter_display_name_wind_components() {
        assert_eq!(get_parameter_display_name("UGRD"), "U Wind Component");
        assert_eq!(get_parameter_display_name("VGRD"), "V Wind Component");
        assert_eq!(get_parameter_display_name("GUST"), "Wind Gust");
    }

    #[test]
    fn test_get_parameter_display_name_pressure() {
        assert_eq!(get_parameter_display_name("PRES"), "Pressure");
        assert_eq!(get_parameter_display_name("PRMSL"), "Pressure");
    }

    #[test]
    fn test_get_parameter_display_name_height() {
        assert_eq!(get_parameter_display_name("HGT"), "Geopotential Height");
    }

    #[test]
    fn test_get_parameter_display_name_precipitation() {
        assert_eq!(get_parameter_display_name("APCP"), "Precipitation");
        assert_eq!(get_parameter_display_name("PWAT"), "Precipitable Water");
    }

    #[test]
    fn test_get_parameter_display_name_instability() {
        assert_eq!(get_parameter_display_name("CAPE"), "CAPE");
        assert_eq!(get_parameter_display_name("CIN"), "CIN");
    }

    #[test]
    fn test_get_parameter_display_name_visibility() {
        assert_eq!(get_parameter_display_name("VIS"), "Visibility");
    }

    #[test]
    fn test_get_parameter_display_name_cloud_cover() {
        assert_eq!(get_parameter_display_name("TCDC"), "Total Cloud Cover");
        assert_eq!(get_parameter_display_name("LCDC"), "Low Cloud Cover");
        assert_eq!(get_parameter_display_name("MCDC"), "Medium Cloud Cover");
        assert_eq!(get_parameter_display_name("HCDC"), "High Cloud Cover");
    }

    #[test]
    fn test_get_parameter_display_name_reflectivity() {
        assert_eq!(get_parameter_display_name("REFC"), "Composite Reflectivity");
    }

    #[test]
    fn test_get_parameter_display_name_unknown_returns_original() {
        assert_eq!(get_parameter_display_name("UNKNOWN"), "UNKNOWN");
        assert_eq!(get_parameter_display_name("custom_param"), "custom_param");
        assert_eq!(get_parameter_display_name("XYZ123"), "XYZ123");
    }

    // ==================== convert_value_with_config tests ====================

    #[test]
    fn test_convert_value_with_config_kelvin_to_celsius() {
        let unit_config = UnitConfig {
            native: "K".to_string(),
            display: "°C".to_string(),
            conversion: UnitConversion::KToC,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(300.0, &unit_config, "TMP");

        // 300K - 273.15 = 26.85°C
        assert!((converted - 26.85).abs() < 0.01);
        assert_eq!(display_unit, "°C");
        assert_eq!(native_unit, "K");
        assert_eq!(param_name, "Temperature");
    }

    #[test]
    fn test_convert_value_with_config_kelvin_to_fahrenheit() {
        let unit_config = UnitConfig {
            native: "K".to_string(),
            display: "°F".to_string(),
            conversion: UnitConversion::KToF,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(300.0, &unit_config, "TMP");

        // (300 - 273.15) * 9/5 + 32 = 80.33°F
        assert!((converted - 80.33).abs() < 0.01);
        assert_eq!(display_unit, "°F");
        assert_eq!(native_unit, "K");
        assert_eq!(param_name, "Temperature");
    }

    #[test]
    fn test_convert_value_with_config_pascal_to_hpa() {
        let unit_config = UnitConfig {
            native: "Pa".to_string(),
            display: "hPa".to_string(),
            conversion: UnitConversion::PaToHPa,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(101325.0, &unit_config, "PRMSL");

        // 101325 Pa / 100 = 1013.25 hPa
        assert!((converted - 1013.25).abs() < 0.01);
        assert_eq!(display_unit, "hPa");
        assert_eq!(native_unit, "Pa");
        assert_eq!(param_name, "Pressure");
    }

    #[test]
    fn test_convert_value_with_config_no_conversion() {
        let unit_config = UnitConfig {
            native: "%".to_string(),
            display: "%".to_string(),
            conversion: UnitConversion::None,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(75.0, &unit_config, "RH");

        assert!((converted - 75.0).abs() < 0.01);
        assert_eq!(display_unit, "%");
        assert_eq!(native_unit, "%");
        assert_eq!(param_name, "Relative Humidity");
    }

    #[test]
    fn test_convert_value_with_config_meters_to_km() {
        let unit_config = UnitConfig {
            native: "m".to_string(),
            display: "km".to_string(),
            conversion: UnitConversion::MToKm,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(5000.0, &unit_config, "VIS");

        // 5000m / 1000 = 5km
        assert!((converted - 5.0).abs() < 0.01);
        assert_eq!(display_unit, "km");
        assert_eq!(native_unit, "m");
        assert_eq!(param_name, "Visibility");
    }

    #[test]
    fn test_convert_value_with_config_ms_to_mph() {
        let unit_config = UnitConfig {
            native: "m/s".to_string(),
            display: "mph".to_string(),
            conversion: UnitConversion::MsToMph,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(10.0, &unit_config, "GUST");

        // 10 m/s * 2.237 = 22.37 mph
        assert!((converted - 22.37).abs() < 0.1);
        assert_eq!(display_unit, "mph");
        assert_eq!(native_unit, "m/s");
        assert_eq!(param_name, "Wind Gust");
    }

    #[test]
    fn test_convert_value_with_config_uses_effective_display() {
        // When display is empty, effective_display returns native
        let unit_config = UnitConfig {
            native: "K".to_string(),
            display: String::new(),
            conversion: UnitConversion::None,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(300.0, &unit_config, "TMP");

        assert!((converted - 300.0).abs() < 0.01);
        assert_eq!(display_unit, "K"); // Falls back to native
        assert_eq!(native_unit, "K");
        assert_eq!(param_name, "Temperature");
    }

    #[test]
    fn test_convert_value_with_config_unknown_parameter() {
        let unit_config = UnitConfig {
            native: "units".to_string(),
            display: "units".to_string(),
            conversion: UnitConversion::None,
        };

        let (converted, display_unit, native_unit, param_name) =
            convert_value_with_config(42.0, &unit_config, "CUSTOM_PARAM");

        assert!((converted - 42.0).abs() < 0.01);
        assert_eq!(display_unit, "units");
        assert_eq!(native_unit, "units");
        assert_eq!(param_name, "CUSTOM_PARAM"); // Returns original for unknown
    }
}
