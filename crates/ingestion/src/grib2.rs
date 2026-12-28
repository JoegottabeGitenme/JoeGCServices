//! GRIB2 file ingestion logic.

use bytes::Bytes;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use tracing::{debug, info, warn};
use zarrs_filesystem::FilesystemStore;

use grid_processor::{
    BoundingBox as GpBoundingBox, DownsampleMethod, GridProcessorConfig, ProjectionType,
    PyramidConfig, RowOrigin, ZarrWriter,
};
use projection::{LambertConformal, Mercator, PolarStereographic};
use storage::{Catalog, CatalogEntry, ObjectStorage};

use crate::error::{IngestionError, Result};
use crate::metadata::{get_bbox_from_grid, get_model_bbox};
use crate::tables::{
    build_filter_for_model, build_tables_for_model, IngestionFilter, Preference, ValidRange,
};
use crate::upload::upload_zarr_directory;
use crate::wind::{Staged, WindPairing, WindPairs, WindStage};
use crate::{IngestOptions, IngestionResult};

/// Ingest a GRIB2 file into Zarr format.
///
/// Parses the GRIB2 file, extracts target parameters, writes Zarr pyramids,
/// uploads to object storage, and registers in the catalog.
pub async fn ingest_grib2(
    storage: &Arc<ObjectStorage>,
    catalog: &Catalog,
    data: Bytes,
    file_path: &str,
    options: &IngestOptions,
) -> Result<IngestionResult> {
    let model = options
        .model
        .clone()
        .or_else(|| crate::metadata::extract_model_from_filename(file_path))
        .ok_or_else(|| IngestionError::MissingMetadata("Could not determine model".into()))?;

    let forecast_hour = options
        .forecast_hour
        .or_else(|| crate::metadata::extract_forecast_hour(file_path))
        .unwrap_or(0);

    info!(
        model = %model,
        forecast_hour = forecast_hour,
        file_size = data.len(),
        "Ingesting GRIB2 file"
    );

    // Build GRIB2 lookup tables from model config
    let tables = build_tables_for_model(&model);

    // Build ingestion filter from model config (fail-fast if config is missing/invalid)
    let filter = build_filter_for_model(&model)?;
    let lead_from_messages = filter.lead_time_from_messages();

    // Pass 1: decide which message becomes which dataset (see `plan_messages`)
    let plan = plan_messages(data.clone(), tables.clone(), &filter);
    let grib_reference_time = plan.reference_time;
    if let Some(reference_time) = grib_reference_time {
        info!(reference_time = %reference_time, "Extracted reference time");
    }
    let chosen_by_ordinal = plan.chosen;
    let plan_unreadable = plan.unreadable;
    // Grid-relative U/V (HRRR) are rotated to earth-relative in pairs before they are stored
    let mut wind_stage = WindStage::new(plan.wind);
    // Pass 2: decode and store the chosen messages
    let mut reader = grib2_parser::Grib2Reader::new(data, tables);

    // Track registered parameters
    let mut datasets_registered = 0usize;
    let mut bytes_written = 0u64;
    let mut registered_param_names: HashSet<String> = HashSet::new();
    let mut ordinal = 0usize;

    let mut seen_unreadable = Vec::new();
    while let Some(message) = next_readable(&mut reader, file_path, &mut seen_unreadable) {
        let this = ordinal;
        ordinal += 1;
        // The fields this message completes: itself, or (second half of a wind pair) both
        // halves, rotated. `None` values are decoded below.
        let ready: Vec<(usize, grib2_parser::Grib2Message, Option<Vec<f32>>)> =
            match wind_stage.accept(this, message) {
                Staged::NotWind(message) => vec![(this, *message, None)],
                Staged::Held => continue,
                Staged::Ready(pair) => pair
                    .into_iter()
                    .map(|(ordinal, message, values)| (ordinal, message, Some(values)))
                    .collect(),
                Staged::Skipped(reason) => {
                    if let Some(planned) = chosen_by_ordinal.get(&this) {
                        warn!(
                            file = %file_path,
                            param = %planned.param,
                            reason = %reason,
                            "Wind component NOT stored: it is grid-relative and was not rotated"
                        );
                    }
                    continue;
                }
            };
        for (this, message, decoded) in ready {
            let Some(planned) = chosen_by_ordinal.get(&this) else {
                continue;
            };
            let param = &planned.param;
            let rotated = decoded.is_some();

            let level = planned
                .level
                .as_ref()
                .unwrap_or(&message.product_definition.level_description);

            // Lead time of this message. Normally the one forecast hour from the file name; for
            // models that opt in (sub-hourly files hold 15, 30, 45 and 60 minutes of the same
            // parameter) the message's own, split into whole hours and minutes.
            let (msg_hour, msg_minute) = if lead_from_messages {
                let lead = message.product_definition.lead_minutes;
                (lead / 60, lead % 60)
            } else {
                (forecast_hour, 0)
            };

            let reference_time = grib_reference_time.unwrap_or_else(Utc::now);

            // Sanitize level for path
            let level_sanitized = level.replace([' ', '/'], "_").to_lowercase();

            // Storage path format
            let zarr_storage_path = build_storage_path(
                &model,
                &reference_time,
                param,
                &level_sanitized,
                msg_hour,
                msg_minute,
            );

            // Extract grid dimensions
            let width = message.grid_definition.num_points_longitude as usize;
            let height = message.grid_definition.num_points_latitude as usize;

            // Unpack the grid data
            let grid_data = match decoded {
                Some(values) => values,
                None => match message.unpack_data() {
                    Ok(data) => data,
                    Err(e) => {
                        warn!(error = %e, param = %param, "Failed to unpack GRIB2 data, skipping");
                        continue;
                    }
                },
            };

            // valid_range of this parameter AT THIS LEVEL: the config block that matched the
            // message (required - config validation ensures it exists)
            let valid_range = match planned.valid_range {
                Some(range) => range,
                None => {
                    // This should not happen if config is valid, but handle gracefully
                    warn!(
                        param = %param,
                        "Missing valid_range in config, skipping parameter"
                    );
                    continue;
                }
            };

            // Convert values outside valid_range to NaN (sentinel value handling)
            let mut out_of_range_count = 0usize;
            let grid_data: Vec<f32> = grid_data
                .into_iter()
                .map(|v| {
                    if valid_range.is_valid(v) {
                        v
                    } else {
                        out_of_range_count += 1;
                        f32::NAN
                    }
                })
                .collect();

            // Masking is routine (land/sea masks, no-echo radar, fill values hit
            // this on most files), so log at debug rather than warn
            let total_points = grid_data.len();
            let out_of_range_pct = (out_of_range_count as f64 / total_points as f64) * 100.0;
            if out_of_range_count > 0 && out_of_range_pct > 0.1 {
                debug!(
                    param = %param,
                    level = %level,
                    out_of_range = out_of_range_count,
                    total = total_points,
                    pct = format!("{:.2}%", out_of_range_pct),
                    valid_min = valid_range.min,
                    valid_max = valid_range.max,
                    "Values outside valid_range converted to NaN - check valid_range config"
                );
            }

            if grid_data.len() != width * height {
                warn!(
                    expected = width * height,
                    actual = grid_data.len(),
                    param = %param,
                    "Grid data size mismatch, skipping"
                );
                continue;
            }

            // Row and column order of the decoded values.
            //
            // `Grib2Message::unpack_data` returns the rows in the order of the file (first row
            // south when the scanning mode has +j, 0x40; north otherwise), each row west to
            // east: it undoes alternating rows (0x10) and east-to-west scanning (0x80). The
            // `grib` crate itself does NOT normalise anything. NDFD (scan mode 0x50) therefore
            // arrives with j=0 at the south, data index = j * width + i, which is the Lambert
            // convention used below; the row origin stored with the grid is taken from the flag.

            // Log diagnostic values to verify correct indexing
            if model == "ndfd" {
                // LA at (-118.2°, 34°N): grid i=239, j=572
                // NY at (-74°, 41°N): grid i=1810, j=856
                let la_idx = 572 * width + 239;
                let ny_idx = 856 * width + 1810;
                let la_val = grid_data.get(la_idx).copied().unwrap_or(f32::NAN);
                let ny_val = grid_data.get(ny_idx).copied().unwrap_or(f32::NAN);
                info!(
                    param = %param,
                    la_idx = la_idx,
                    la_val = la_val,
                    ny_idx = ny_idx,
                    ny_val = ny_val,
                    width = width,
                    height = height,
                    "NDFD diagnostic: values at known coordinates (LA should be ~68, NY should be ~85 for SKY)"
                );
            }

            // Calculate bounding box, row origin, and projection type
            // Different models use different projections and scanning conventions:
            //
            // Lambert Conformal (HRRR, NDFD, NBM-CONUS):
            //   - Row 0 is at the south (min_lat), row increases northward
            //   - Requires projection transform for coordinate conversion
            //
            // Polar Stereographic (NBM-Alaska):
            //   - Row 0 is at the south edge of the grid
            //   - May cross the Date Line (180°/-180°)
            //   - Requires projection transform
            //
            // Mercator (NBM-Hawaii, NBM-PuertoRico, NBM-Guam):
            //   - Row 0 is at the south (min_lat)
            //   - Requires projection transform (though simpler than Lambert)
            //
            // Geographic (GFS, MRMS, etc.):
            //   - Row 0 is at the north (max_lat)
            //   - Simple linear coordinate mapping
            //
            // Which row comes first is NOT a property of the model: it is the +j flag of the
            // message's scanning mode (0x40 = south to north). unpack_data returns rows in file
            // order and every row west to east. Today's sources agree with the list above (GFS,
            // MRMS: 0x00; HRRR, NBM, NDFD: 0x40 / 0x50); a file that does not is stored with the
            // origin its flag declares instead of upside down.
            let row_origin = row_origin_of(message.grid_definition.scanning_mode);
            let (gp_bbox, row_origin, projection_type) = if is_hrrr_grid(&model) {
                let proj = LambertConformal::hrrr();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::LambertConformal,
                )
            } else if model == "ndfd" {
                let proj = LambertConformal::ndfd();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::LambertConformal,
                )
            } else if model == "nbm-conus" {
                // NBM CONUS uses Lambert Conformal
                let proj = LambertConformal::nbm_conus();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::LambertConformal,
                )
            } else if model == "nbm-alaska" {
                // NBM Alaska uses Polar Stereographic
                let proj = PolarStereographic::nbm_alaska();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::PolarStereographic,
                )
            } else if model == "nbm-hawaii" {
                // NBM Hawaii uses Mercator
                let proj = Mercator::nbm_hawaii();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds_normalized();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::Mercator,
                )
            } else if model == "nbm-puertorico" {
                // NBM Puerto Rico uses Mercator
                let proj = Mercator::nbm_puertorico();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds_normalized();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::Mercator,
                )
            } else if model == "nbm-guam" {
                // NBM Guam uses Mercator
                let proj = Mercator::nbm_guam();
                let (min_lon, min_lat, max_lon, max_lat) = proj.geographic_bounds();
                (
                    GpBoundingBox::new(min_lon, min_lat, max_lon, max_lat),
                    row_origin,
                    ProjectionType::Mercator,
                )
            } else if model.starts_with("goes") {
                // GOES satellites use Geostationary projection
                let grib_bbox = get_bbox_from_grid(&message.grid_definition);
                (
                    GpBoundingBox::new(
                        grib_bbox.min_x,
                        grib_bbox.min_y,
                        grib_bbox.max_x,
                        grib_bbox.max_y,
                    ),
                    row_origin,
                    ProjectionType::Geostationary,
                )
            } else {
                // Default: Geographic grid (GFS, MRMS, etc.)
                let grib_bbox = get_bbox_from_grid(&message.grid_definition);
                (
                    GpBoundingBox::new(
                        grib_bbox.min_x,
                        grib_bbox.min_y,
                        grib_bbox.max_x,
                        grib_bbox.max_y,
                    ),
                    row_origin,
                    ProjectionType::Geographic,
                )
            };

            // Units of the matched config block ("unknown" if not specified)
            let units = planned.units.as_str();

            // Write Zarr and upload
            match write_and_upload_zarr(
                storage,
                &grid_data,
                width,
                height,
                &gp_bbox,
                &model,
                param,
                level,
                units,
                reference_time,
                msg_hour,
                &zarr_storage_path,
                row_origin,
                projection_type,
                planned.downsample,
            )
            .await
            {
                Ok((zarr_file_size, mut zarr_metadata)) => {
                    // Record which upstream file this grid came from. For MRMS QPE_01H that is how
                    // you tell a Pass2 hour from one filled in from Pass1.
                    annotate_source_file(&mut zarr_metadata, file_path);
                    if msg_minute != 0 {
                        annotate_forecast_minute(&mut zarr_metadata, msg_minute);
                    }
                    if let Some(range) = &message.product_definition.time_range {
                        // which accumulation / averaging window the raw values cover (WX-111)
                        annotate_statistical_window(&mut zarr_metadata, range);
                    }
                    // U/V are stored earth-relative (rotated above when the grid needed it)
                    if crate::wind::vector_component(
                        message.indicator.discipline,
                        message.product_definition.parameter_category,
                        message.product_definition.parameter_number,
                    )
                    .is_some()
                    {
                        crate::wind::annotate_earth_relative(&mut zarr_metadata, rotated);
                    }

                    // Register in catalog
                    let bbox = get_model_bbox(&model);
                    let entry = CatalogEntry {
                        model: model.clone(),
                        parameter: param.to_string(),
                        level: level.clone(),
                        reference_time,
                        forecast_hour: msg_hour,
                        forecast_minute: msg_minute,
                        bbox,
                        storage_path: zarr_storage_path,
                        file_size: zarr_file_size,
                        zarr_metadata: Some(zarr_metadata),
                    };

                    match catalog.register_dataset(&entry).await {
                        Ok(id) => {
                            debug!(id = %id, param = %param, level = %level, "Registered Zarr dataset");
                            registered_param_names.insert(param.to_string());
                            datasets_registered += 1;
                            bytes_written += zarr_file_size;
                        }
                        Err(e) => {
                            // Registration upserts, so an error here is a real failure (not a
                            // duplicate), and a grid written but not registered is invisible.
                            warn!(
                                param = %param,
                                level = %level,
                                error = %e,
                                "Could not register dataset in the catalog"
                            );
                        }
                    }
                }
                Err(e) => {
                    warn!(error = %e, param = %param, "Failed to write/upload Zarr, skipping");
                }
            }
        }
    }
    for ordinal in wind_stage.left_over() {
        if let Some(planned) = chosen_by_ordinal.get(&ordinal) {
            warn!(
                file = %file_path,
                param = %planned.param,
                "Wind component NOT stored: its partner could not be read, so it was not rotated"
            );
        }
    }

    let parameters: Vec<String> = registered_param_names.into_iter().collect();

    // Downloads are selective, so a file normally holds only configured parameters; nothing
    // registered means the model or its messages were not understood (GFS-Wave went weeks this
    // way, read as `gfs` and then undecodable), not that the file was legitimately empty.
    if datasets_registered == 0 {
        warn!(
            model = %model,
            file = %file_path,
            "GRIB2 file registered no datasets"
        );
    }

    info!(
        model = %model,
        datasets = datasets_registered,
        parameters = ?parameters,
        "GRIB2 ingestion complete"
    );

    // A truncated or corrupt file: everything readable was stored above, but the file is
    // reported as failed so that it is retried / downloaded again (see `damage_error`).
    if let Some(error) = damage_error(file_path, &plan_unreadable, datasets_registered) {
        return Err(error);
    }

    Ok(IngestionResult {
        datasets_registered,
        model,
        reference_time: grib_reference_time.unwrap_or_else(Utc::now),
        parameters,
        bytes_written,
    })
}

/// The grid processor's method for a model config's `downsample:` value.
///
/// The value is read with `DownsampleMethod`'s own names (`mean`, `max`, `nearest`), so a
/// method added there is understood here without another change. One it does not have
/// (`min` today) is reported and gives `None`: the caller then falls back to the
/// name heuristic, which is what every parameter got before this key was read at all.
pub(crate) fn configured_downsample(value: &str, parameter: &str) -> Option<DownsampleMethod> {
    match serde_json::from_value::<DownsampleMethod>(serde_json::Value::String(
        value.trim().to_ascii_lowercase(),
    )) {
        Ok(method) => Some(method),
        Err(_) => {
            warn!(
                parameter = %parameter,
                downsample = %value,
                "Model config asks for a downsample method the grid processor does not have; \
                 using the default for this parameter"
            );
            None
        }
    }
}

/// Where row 0 of `Grib2Message::unpack_data` lies: at the south when the scanning mode has
/// the +j flag (0x40, points scan south to north), at the north otherwise.
pub(crate) fn row_origin_of(scanning_mode: u8) -> RowOrigin {
    if scanning_mode & 0x40 != 0 {
        RowOrigin::South
    } else {
        RowOrigin::North
    }
}

/// One stretch of a file the reader could not make a message of.
#[derive(Debug, Clone, PartialEq)]
pub struct Unreadable {
    /// Reader position after the stretch was passed over.
    pub position: usize,
    pub reason: String,
    /// `true` when a MESSAGE was lost (it started with `GRIB` and could not be read:
    /// truncated download, damaged sections). `false` for bytes after the last message that
    /// are no GRIB message at all (a trailer), with which no field is lost.
    pub lost_message: bool,
}

/// The error an ingest of a damaged file ends with (WX-128), `None` for an intact one.
///
/// How this fits with WX-117: an unreadable message does NOT end the ingest. The reader
/// resynchronises on the next `GRIB` and every readable, configured message of the file is
/// stored and registered as usual. But the file as a whole is then reported as FAILED, so
/// the ingester answers non-2xx and the downloader keeps the source file, retries it and
/// finally deletes it together with its `completed` record, which lets it be downloaded
/// again. Returning `Ok` instead (the old behaviour) made the downloader delete a truncated
/// download and never fetch the missing fields. Re-ingesting the readable part on a retry is
/// harmless: registration upserts.
///
/// Trailing bytes that contain no `GRIB` are not damage in this sense.
pub fn damage_error(
    file_path: &str,
    unreadable: &[Unreadable],
    datasets_stored: usize,
) -> Option<IngestionError> {
    let lost: Vec<&Unreadable> = unreadable.iter().filter(|u| u.lost_message).collect();
    let first = lost.first()?;
    Some(IngestionError::Grib2Parse(format!(
        "{file_path}: {} unreadable message(s), first before byte {}: {} \
         (truncated or corrupt file; the {datasets_stored} readable dataset(s) were stored)",
        lost.len(),
        first.position,
        first.reason,
    )))
}

/// The next field of the file that can be read, or `None` at the end.
///
/// An unreadable message (damaged, truncated, not GRIB2) is recorded in `unreadable` and
/// passed over: the reader resynchronises on the next `GRIB`, so one bad message does not
/// silently end the file. Both passes over a file (planning and ingesting) use this, so
/// their message ordinals agree. `file_path` is empty in the planning pass, which leaves the
/// warning to the ingesting pass.
fn next_readable(
    reader: &mut grib2_parser::Grib2Reader,
    file_path: &str,
    unreadable: &mut Vec<Unreadable>,
) -> Option<grib2_parser::Grib2Message> {
    loop {
        match reader.next_message() {
            Ok(message) => return message,
            Err(e) => {
                let lost_message = !e.is_trailing_non_grib();
                if !file_path.is_empty() {
                    warn!(
                        file = %file_path,
                        position = reader.position(),
                        error = %e,
                        lost_message,
                        "Unreadable GRIB2 message skipped"
                    );
                }
                unreadable.push(Unreadable {
                    position: reader.position(),
                    reason: e.to_string(),
                    lost_message,
                });
            }
        }
    }
}

/// What one chosen message is ingested as.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedDataset {
    /// Parameter name the dataset is stored under.
    pub param: String,
    /// Valid range of that parameter at the message's level (values outside become NaN).
    pub valid_range: Option<ValidRange>,
    /// Units recorded with the dataset.
    pub units: String,
    /// Downsampling method for the overview levels, from the config's `downsample:`;
    /// `None` = not configured (or not a method the grid processor has).
    pub downsample: Option<DownsampleMethod>,
    /// Level name to store under instead of the message's own level description: set when
    /// the config entry that matched names a second fixed surface (`layer_to:`).
    pub level: Option<String>,
}

/// Which messages of a GRIB2 file are ingested, and as which parameter.
#[derive(Debug, Clone, Default)]
pub struct MessagePlan {
    /// Ordinal of the message in the file (0-based, in `Grib2Reader` order) -> what its
    /// dataset is stored as.
    pub chosen: HashMap<usize, PlannedDataset>,
    /// Reference time of the first message.
    pub reference_time: Option<DateTime<Utc>>,
    /// Grid-relative vector components that are rotated to earth-relative in pairs before
    /// they are stored (see [`crate::wind`]).
    pub wind: WindPairs,
    /// Stretches of the file that could not be read as a message (see [`damage_error`]).
    pub unreadable: Vec<Unreadable>,
}

/// Decide which message of a file becomes which dataset.
///
/// A file can hold several messages for one parameter and level: two accumulation windows of
/// APCP, an instantaneous and an averaged TCDC, a field and its probability / ensemble spread
/// twins. [`IngestionFilter::select`] says which parameter (if any) each message is and how
/// well it matches; the best message per dataset (parameter, level and, for models with
/// per-message lead times, lead) is ingested, the first in the file on a tie. The choice does
/// not depend on the order of the messages in the file.
pub fn plan_messages(
    data: Bytes,
    tables: Arc<grib2_parser::Grib2Tables>,
    filter: &IngestionFilter,
) -> MessagePlan {
    struct Candidate {
        ordinal: usize,
        dataset: PlannedDataset,
        preference: Preference,
    }
    let lead_from_messages = filter.lead_time_from_messages();
    let mut chosen: Vec<Candidate> = Vec::new();
    let mut chosen_by_key: HashMap<String, usize> = HashMap::new();
    let mut reference_time = None;
    let mut wind_pairing = WindPairing::default();

    let mut reader = grib2_parser::Grib2Reader::new(data, tables);
    let mut ordinal = 0usize;
    let mut unreadable = Vec::new();
    while let Some(message) = next_readable(&mut reader, "", &mut unreadable) {
        let this = ordinal;
        ordinal += 1;
        if reference_time.is_none() {
            reference_time = Some(message.identification.reference_time);
        }
        wind_pairing.observe(this, &message);

        let pd = &message.product_definition;
        let Some(selection) = filter.select_layer(
            (
                message.indicator.discipline,
                pd.parameter_category,
                pd.parameter_number,
            ),
            pd.level_type,
            pd.level_value,
            pd.second_level.map(|s| (s.level_type, s.raw_value)),
            &pd.product,
            pd.time_range.as_ref(),
        ) else {
            continue;
        };

        let level_name = selection.level_name.unwrap_or(&pd.level_description);
        let key = if lead_from_messages {
            format!("{}:{}:{}", selection.name, level_name, pd.lead_minutes)
        } else {
            format!("{}:{}", selection.name, level_name)
        };
        let candidate = Candidate {
            ordinal: this,
            dataset: PlannedDataset {
                param: selection.name.to_string(),
                valid_range: selection.valid_range,
                units: selection.units.to_string(),
                downsample: selection
                    .downsample
                    .and_then(|d| configured_downsample(d, selection.name)),
                level: selection.level_name.map(str::to_string),
            },
            preference: selection.preference,
        };
        match chosen_by_key.get(&key) {
            Some(&i) if chosen[i].preference <= candidate.preference => {
                debug!(
                    param = %candidate.dataset.param,
                    level = %pd.level_description,
                    time_range = ?pd.time_range,
                    "Another message of this file is a better match for the dataset, skipping"
                );
            }
            Some(&i) => chosen[i] = candidate,
            None => {
                chosen_by_key.insert(key, chosen.len());
                chosen.push(candidate);
            }
        }
    }

    let chosen: HashMap<usize, PlannedDataset> =
        chosen.into_iter().map(|c| (c.ordinal, c.dataset)).collect();
    let wind = wind_pairing.finish(|ordinal| chosen.contains_key(&ordinal));
    MessagePlan {
        chosen,
        reference_time,
        wind,
        unreadable,
    }
}

/// Add `source_file` (the ingested file's name, without directories) to a dataset's zarr
/// metadata. Anything that is not a JSON object is left alone.
fn annotate_source_file(zarr_metadata: &mut serde_json::Value, file_path: &str) {
    let name = std::path::Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str());
    if let (serde_json::Value::Object(map), Some(name)) = (zarr_metadata, name) {
        map.insert("source_file".to_string(), serde_json::Value::from(name));
    }
}

/// Add the minute past `forecast_hour` to a dataset's zarr metadata (the writer records only
/// the hour). Anything that is not a JSON object is left alone.
fn annotate_forecast_minute(zarr_metadata: &mut serde_json::Value, minute: u32) {
    if let serde_json::Value::Object(map) = zarr_metadata {
        map.insert(
            "forecast_minute".to_string(),
            serde_json::Value::from(minute),
        );
    }
}

/// What a statistically processed field (an accumulation, average, maximum or minimum) covers,
/// for the dataset's zarr metadata key `statistical_window` (WX-111).
///
/// The stored values are NOAA's, untouched; this says which window they belong to, because
/// one parameter name means different windows per model and per step: GFS `APCP` is the
/// accumulation since the last 6-hourly reset ("6-9 hour"), HRRR `APCP` the total since the
/// start of the run ("0-6 hour").
pub fn statistical_window_json(range: &grib2_parser::StatisticalRange) -> serde_json::Value {
    let process = match range.process {
        0 => "average",
        1 => "accumulation",
        2 => "maximum",
        3 => "minimum",
        4 => "difference",
        _ => "other",
    };
    let hours = |minutes: u32| {
        if minutes % 60 == 0 {
            (minutes / 60).to_string()
        } else {
            format!("{:.2}", minutes as f64 / 60.0)
        }
    };
    serde_json::json!({
        "process": process,
        "process_code": range.process,
        "start_minutes": range.start_minutes,
        "end_minutes": range.end_minutes,
        "length_minutes": range.length_minutes(),
        // true: the window began at the reference time (a run total at this step)
        "since_run_start": range.start_minutes == 0,
        "label": format!(
            "{}-{} hour {}",
            hours(range.start_minutes),
            hours(range.end_minutes),
            process
        ),
    })
}

/// Add [`statistical_window_json`] to a dataset's zarr metadata.
fn annotate_statistical_window(
    zarr_metadata: &mut serde_json::Value,
    range: &grib2_parser::StatisticalRange,
) {
    if let serde_json::Value::Object(map) = zarr_metadata {
        map.insert(
            "statistical_window".to_string(),
            statistical_window_json(range),
        );
    }
}

/// Models on HRRR's Lambert conformal grid (hourly output and the 15-minute sub-hourly output).
fn is_hrrr_grid(model: &str) -> bool {
    model == "hrrr" || model == "hrrr-subh"
}

/// Build storage path for a parameter.
///
/// `forecast_minute` is 0 for every hourly product, whose paths are unchanged
/// (`..._f003.zarr`); a sub-hourly step gets it appended (`..._f001m15.zarr`) so that the four
/// steps of an hour do not share one path.
fn build_storage_path(
    model: &str,
    reference_time: &DateTime<Utc>,
    param: &str,
    level_sanitized: &str,
    forecast_hour: u32,
    forecast_minute: u32,
) -> String {
    // For observation data like MRMS, use minute-level paths
    // For forecast models, use hourly paths
    let run_date = if model == "mrms" || model.starts_with("mrms-") {
        reference_time.format("%Y%m%d_%H%Mz").to_string()
    } else {
        reference_time.format("%Y%m%d_%Hz").to_string()
    };

    let step = if forecast_minute == 0 {
        format!("f{:03}", forecast_hour)
    } else {
        format!("f{:03}m{:02}", forecast_hour, forecast_minute)
    };

    format!(
        "grids/{}/{}/{}_{}_{}.zarr",
        model,
        run_date,
        param.to_lowercase(),
        level_sanitized,
        step
    )
}

/// Write Zarr pyramid and upload to storage.
async fn write_and_upload_zarr(
    storage: &Arc<ObjectStorage>,
    grid_data: &[f32],
    width: usize,
    height: usize,
    bbox: &GpBoundingBox,
    model: &str,
    param: &str,
    level: &str,
    units: &str,
    reference_time: DateTime<Utc>,
    forecast_hour: u32,
    storage_path: &str,
    row_origin: RowOrigin,
    projection: ProjectionType,
    downsample: Option<DownsampleMethod>,
) -> Result<(u64, serde_json::Value)> {
    // Create temporary directory for Zarr output
    let temp_dir = tempfile::tempdir()?;
    let zarr_path = temp_dir.path().join("grid.zarr");
    std::fs::create_dir_all(&zarr_path)?;

    // Create Zarr writer
    let config = GridProcessorConfig::default();
    let writer = ZarrWriter::new(config);

    // Create filesystem store
    let store = FilesystemStore::new(&zarr_path).map_err(|e| {
        IngestionError::ZarrWrite(format!("Failed to create filesystem store: {}", e))
    })?;

    // Configure pyramid generation
    let pyramid_config = PyramidConfig::from_env();
    // The method the model config asks for (`downsample:`); the name heuristic only when
    // the config has none. Category codes and flags are never blended, whatever it says.
    let downsample_method = match downsample {
        Some(configured) if !grid_processor::downsample::is_categorical_parameter(param) => {
            configured
        }
        _ => DownsampleMethod::for_parameter(param),
    };

    // Write Zarr with pyramid levels
    let write_result = writer
        .write_multiscale(
            store,
            "/",
            grid_data,
            width,
            height,
            bbox,
            model,
            param,
            level,
            units,
            reference_time,
            forecast_hour,
            &pyramid_config,
            downsample_method,
            row_origin,
            projection,
        )
        .map_err(|e| IngestionError::ZarrWrite(format!("Failed to write Zarr: {}", e)))?;

    debug!(
        param = %param,
        level = %level,
        width = width,
        height = height,
        pyramid_levels = write_result.num_levels,
        "Wrote Zarr grid with pyramid levels"
    );

    // Upload to object storage
    let zarr_file_size = upload_zarr_directory(storage, &zarr_path, storage_path).await?;

    info!(
        param = %param,
        level = %level,
        path = %storage_path,
        size = zarr_file_size,
        pyramid_levels = write_result.num_levels,
        "Stored Zarr grid with pyramid levels"
    );

    // Build metadata with multiscale info for pyramid level selection during rendering
    let mut zarr_json = write_result.zarr_metadata.to_json();
    if let serde_json::Value::Object(ref mut map) = zarr_json {
        map.insert(
            "multiscale".to_string(),
            serde_json::to_value(&write_result.multiscale_metadata).unwrap_or_default(),
        );
    }

    Ok((zarr_file_size, zarr_json))
}

/// Decompress gzip-compressed GRIB2 data.
pub fn decompress_gzip(data: &[u8]) -> Result<Bytes> {
    let mut decoder = flate2::read::GzDecoder::new(data);
    let mut decompressed = Vec::new();
    decoder
        .read_to_end(&mut decompressed)
        .map_err(|e| IngestionError::Decompression(e.to_string()))?;
    Ok(Bytes::from(decompressed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn test_decompress_gzip_valid() {
        // Create gzip-compressed test data
        let original = b"Hello, GRIB2 world!";
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(original).unwrap();
        let compressed = encoder.finish().unwrap();

        // Decompress and verify
        let result = decompress_gzip(&compressed).expect("Should decompress");
        assert_eq!(result.as_ref(), original);
    }

    #[test]
    fn test_decompress_gzip_empty() {
        // Compress empty data
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"").unwrap();
        let compressed = encoder.finish().unwrap();

        let result = decompress_gzip(&compressed).expect("Should decompress empty");
        assert!(result.is_empty());
    }

    #[test]
    fn test_decompress_gzip_invalid() {
        // Invalid gzip data should fail
        let invalid = b"not gzip data";
        let result = decompress_gzip(invalid);
        assert!(result.is_err());
    }

    #[test]
    fn test_decompress_gzip_large() {
        // Test with larger data
        let original: Vec<u8> = (0..10000).map(|i| (i % 256) as u8).collect();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let result = decompress_gzip(&compressed).expect("Should decompress");
        assert_eq!(result.as_ref(), original.as_slice());
    }

    #[test]
    fn test_build_storage_path_gfs() {
        let reference_time = Utc.with_ymd_and_hms(2024, 12, 17, 12, 0, 0).unwrap();
        let path = build_storage_path("gfs", &reference_time, "TMP", "2m_above_ground", 6, 0);

        assert_eq!(path, "grids/gfs/20241217_12z/tmp_2m_above_ground_f006.zarr");
    }

    #[test]
    fn test_build_storage_path_hrrr() {
        let reference_time = Utc.with_ymd_and_hms(2024, 12, 17, 0, 0, 0).unwrap();
        let path = build_storage_path("hrrr", &reference_time, "UGRD", "10m_above_ground", 12, 0);

        // Note: %Hz format produces "0z" for hour 0 (no leading zero)
        assert_eq!(
            path,
            "grids/hrrr/20241217_00z/ugrd_10m_above_ground_f012.zarr"
        );
    }

    #[test]
    fn test_build_storage_path_mrms_qpe_also_uses_minute_paths() {
        let reference_time = Utc.with_ymd_and_hms(2026, 10, 9, 15, 0, 0).unwrap();
        let path = build_storage_path("mrms-qpe", &reference_time, "QPE_01H", "surface", 0, 0);
        assert_eq!(
            path,
            "grids/mrms-qpe/20261009_1500z/qpe_01h_surface_f000.zarr"
        );
        // other models keep hourly paths
        let hrrr = build_storage_path("hrrr", &reference_time, "TMP", "2m", 3, 0);
        assert!(hrrr.contains("20261009_15z"), "{hrrr}");
    }

    #[test]
    fn source_file_is_recorded_without_directories_and_only_on_objects() {
        let mut m = serde_json::json!({"shape": [1, 2]});
        annotate_source_file(
            &mut m,
            "/data/downloads/mrms-qpe_MRMS_MultiSensor_QPE_01H_Pass1_00.00_20261009-150000.grib2.gz",
        );
        assert_eq!(
            m["source_file"],
            "mrms-qpe_MRMS_MultiSensor_QPE_01H_Pass1_00.00_20261009-150000.grib2.gz"
        );
        assert_eq!(
            m["shape"],
            serde_json::json!([1, 2]),
            "existing keys are kept"
        );
        let mut not_object = serde_json::json!([1, 2, 3]);
        annotate_source_file(&mut not_object, "x.grib2");
        assert_eq!(not_object, serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn test_build_storage_path_mrms() {
        // MRMS uses minute-level timestamps
        let reference_time = Utc.with_ymd_and_hms(2024, 12, 17, 14, 32, 0).unwrap();
        let path = build_storage_path("mrms", &reference_time, "REFL", "surface", 0, 0);

        assert_eq!(path, "grids/mrms/20241217_1432z/refl_surface_f000.zarr");
    }

    #[test]
    fn test_build_storage_path_parameter_lowercase() {
        let reference_time = Utc.with_ymd_and_hms(2024, 12, 17, 0, 0, 0).unwrap();
        let path = build_storage_path("gfs", &reference_time, "CAPE", "surface", 0, 0);

        // Parameter should be lowercase in path
        assert!(path.contains("/cape_"));
    }

    #[test]
    fn sub_hourly_steps_get_their_own_storage_path() {
        let reference_time = Utc.with_ymd_and_hms(2026, 10, 11, 18, 0, 0).unwrap();
        let path = |hour, minute| {
            build_storage_path(
                "hrrr-subh",
                &reference_time,
                "REFC",
                "entire_atmosphere",
                hour,
                minute,
            )
        };
        // the four steps of an hour are four files; the hour step itself is unchanged in form
        let steps = [
            path(0, 15),
            path(0, 30),
            path(0, 45),
            path(1, 0),
            path(1, 15),
        ];
        let mut unique = steps.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 5, "{steps:?}");
        assert!(
            steps[0].ends_with("refc_entire_atmosphere_f000m15.zarr"),
            "{}",
            steps[0]
        );
        assert!(
            steps[3].ends_with("refc_entire_atmosphere_f001.zarr"),
            "{}",
            steps[3]
        );
        assert!(
            steps[4].ends_with("refc_entire_atmosphere_f001m15.zarr"),
            "{}",
            steps[4]
        );
        // hourly models never get a minute suffix
        assert_eq!(
            build_storage_path("hrrr", &reference_time, "TMP", "2m", 3, 0),
            "grids/hrrr/20261011_18z/tmp_2m_f003.zarr"
        );
    }

    #[test]
    fn the_hrrr_grid_covers_both_hrrr_models_and_only_them() {
        assert!(is_hrrr_grid("hrrr"));
        assert!(is_hrrr_grid("hrrr-subh"));
        for m in ["gfs", "nbm-conus", "ndfd", "mrms", "hrrr-ak", ""] {
            assert!(!is_hrrr_grid(m), "{m}");
        }
    }

    #[test]
    fn the_configured_downsample_method_is_understood() {
        // WX-119: `downsample:` of the model configs was never read
        assert_eq!(
            configured_downsample("mean", "TMP"),
            Some(DownsampleMethod::Mean)
        );
        assert_eq!(
            configured_downsample("max", "GUST"),
            Some(DownsampleMethod::Max)
        );
        assert_eq!(
            configured_downsample("Nearest", "WDIR"),
            Some(DownsampleMethod::Nearest)
        );
        // not a method at all
        assert_eq!(configured_downsample("sum", "APCP"), None);
        assert_eq!(configured_downsample("average", "TMP"), None);
    }

    #[test]
    fn real_configs_carry_their_downsample_method_into_the_plan() {
        std::env::set_var(
            "CONFIG_DIR",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
        );
        let method = |model: &str, code: (u8, u8, u8), level: (u8, u32)| {
            let filter = build_filter_for_model(model).unwrap();
            let selection = filter
                .select(
                    code,
                    level.0,
                    level.1,
                    &grib2_parser::ProductKind::Deterministic,
                    None,
                )
                .unwrap_or_else(|| panic!("{model} {code:?} {level:?} is not configured"));
            selection
                .downsample
                .and_then(|d| configured_downsample(d, selection.name))
        };
        // configured `max`, used to be averaged by the name heuristic (peaks flattened)
        assert_eq!(
            method("gfs", (0, 2, 22), (1, 0)),
            Some(DownsampleMethod::Max),
            "GUST"
        );
        assert_eq!(
            method("hrrr", (0, 16, 196), (10, 0)),
            Some(DownsampleMethod::Max),
            "REFC"
        );
        // configured `mean`
        assert_eq!(
            method("gfs", (0, 0, 0), (103, 2)),
            Some(DownsampleMethod::Mean),
            "TMP"
        );
        // every value in every real config is one of the documented four
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models");
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let yaml: serde_yaml::Value =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for param in yaml["parameters"].as_sequence().into_iter().flatten() {
                if let Some(value) = param.get("downsample") {
                    let value = value.as_str().unwrap_or("<not a string>");
                    assert!(
                        ["mean", "max", "min", "nearest"].contains(&value),
                        "{path:?}: {:?} has downsample: {value}",
                        param["name"]
                    );
                }
            }
        }
    }

    #[test]
    fn row_origin_follows_the_scanning_mode_flag() {
        // 0x40 = +j: rows scan south to north. GFS and MRMS files are 0x00, HRRR 0x40,
        // NBM and NDFD 0x50 (alternating rows, undone by unpack_data).
        for (scan, origin) in [
            (0x00u8, RowOrigin::North),
            (0x80, RowOrigin::North),
            (0x10, RowOrigin::North),
            (0x40, RowOrigin::South),
            (0x50, RowOrigin::South),
            (0xC0, RowOrigin::South),
        ] {
            assert_eq!(row_origin_of(scan), origin, "scanning mode {scan:#04x}");
        }
    }

    #[test]
    fn test_build_storage_path_forecast_hour_padding() {
        let reference_time = Utc.with_ymd_and_hms(2024, 12, 17, 0, 0, 0).unwrap();

        // Single digit should be zero-padded to 3 digits
        let path = build_storage_path("gfs", &reference_time, "TMP", "surface", 3, 0);
        assert!(path.ends_with("_f003.zarr"));

        // Double digit
        let path = build_storage_path("gfs", &reference_time, "TMP", "surface", 48, 0);
        assert!(path.ends_with("_f048.zarr"));

        // Triple digit
        let path = build_storage_path("gfs", &reference_time, "TMP", "surface", 120, 0);
        assert!(path.ends_with("_f120.zarr"));
    }

    #[test]
    fn test_ingestion_result_bytes_written() {
        // Verify IngestionResult properly tracks bytes_written
        let result = IngestionResult {
            datasets_registered: 5,
            model: "gfs".to_string(),
            reference_time: Utc.with_ymd_and_hms(2024, 12, 17, 12, 0, 0).unwrap(),
            parameters: vec!["TMP".to_string(), "UGRD".to_string()],
            bytes_written: 1024 * 1024 * 50, // 50 MB
        };

        assert_eq!(result.datasets_registered, 5);
        assert_eq!(result.bytes_written, 52_428_800);
        assert_eq!(result.model, "gfs");
        assert_eq!(result.parameters.len(), 2);
    }

    #[test]
    fn test_ingestion_result_zero_bytes() {
        // When no datasets are registered, bytes_written should be 0
        let result = IngestionResult {
            datasets_registered: 0,
            model: "gfs".to_string(),
            reference_time: Utc::now(),
            parameters: vec![],
            bytes_written: 0,
        };

        assert_eq!(result.datasets_registered, 0);
        assert_eq!(result.bytes_written, 0);
        assert!(result.parameters.is_empty());
    }

    #[test]
    fn test_zarr_json_includes_multiscale_metadata() {
        // This test verifies the JSON-building logic that adds multiscale metadata
        // to the zarr_json for catalog storage. This is critical for pyramid level
        // selection during rendering.
        use grid_processor::types::{
            BoundingBox, MultiscaleMetadata, ProjectionType, PyramidLevel, RowOrigin,
        };
        use grid_processor::writer::ZarrMetadata;

        // Create mock ZarrMetadata (basic metadata without multiscale)
        let zarr_metadata = ZarrMetadata {
            model: "mrms".to_string(),
            parameter: "REFL".to_string(),
            level: "surface".to_string(),
            units: "dBZ".to_string(),
            reference_time: Utc.with_ymd_and_hms(2024, 12, 17, 14, 32, 0).unwrap(),
            forecast_hour: 0,
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            shape: (7000, 3500),
            chunk_shape: (512, 512),
            num_chunks: (14, 7),
            fill_value: f32::NAN,
            dtype: "float32".to_string(),
            compression: "blosc".to_string(),
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        // Create mock MultiscaleMetadata (pyramid levels)
        let multiscale_metadata = MultiscaleMetadata {
            name: "mrms_REFL".to_string(),
            axes: vec![],
            levels: vec![
                PyramidLevel {
                    level: 0,
                    path: "0".to_string(),
                    shape: (7000, 3500),
                    chunk_shape: (512, 512),
                    scale: 1.0,
                },
                PyramidLevel {
                    level: 1,
                    path: "1".to_string(),
                    shape: (3500, 1750),
                    chunk_shape: (512, 512),
                    scale: 2.0,
                },
                PyramidLevel {
                    level: 2,
                    path: "2".to_string(),
                    shape: (1750, 875),
                    chunk_shape: (512, 512),
                    scale: 4.0,
                },
            ],
            downsample_method: "max".to_string(),
            native_resolution: (0.01, 0.01),
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        // Simulate the JSON-building logic from write_and_upload_zarr
        let mut zarr_json = zarr_metadata.to_json();
        if let serde_json::Value::Object(ref mut map) = zarr_json {
            map.insert(
                "multiscale".to_string(),
                serde_json::to_value(&multiscale_metadata).unwrap_or_default(),
            );
        }

        // Verify the zarr_json contains the multiscale key
        assert!(
            zarr_json.get("multiscale").is_some(),
            "zarr_json should contain 'multiscale' key"
        );

        // Verify the multiscale metadata can be parsed back
        let parsed_multiscale: MultiscaleMetadata =
            serde_json::from_value(zarr_json.get("multiscale").unwrap().clone())
                .expect("Should parse multiscale metadata");

        assert_eq!(parsed_multiscale.levels.len(), 3);
        assert_eq!(parsed_multiscale.levels[0].level, 0);
        assert_eq!(parsed_multiscale.levels[0].shape, (7000, 3500));
        assert_eq!(parsed_multiscale.levels[1].level, 1);
        assert_eq!(parsed_multiscale.levels[1].scale, 2.0);
        assert_eq!(parsed_multiscale.levels[2].level, 2);
        assert_eq!(parsed_multiscale.levels[2].scale, 4.0);

        // Verify the basic zarr_metadata fields are still present
        assert_eq!(
            zarr_json.get("model").and_then(|v| v.as_str()),
            Some("mrms")
        );
        assert_eq!(
            zarr_json.get("parameter").and_then(|v| v.as_str()),
            Some("REFL")
        );
    }

    #[test]
    fn test_zarr_json_multiscale_used_by_parse_multiscale_metadata() {
        // This test verifies that the multiscale metadata we add to zarr_json
        // can be correctly parsed by the rendering code's parse_multiscale_metadata
        use grid_processor::parse_multiscale_metadata;
        use grid_processor::types::{
            BoundingBox, MultiscaleMetadata, ProjectionType, PyramidLevel, RowOrigin,
        };
        use grid_processor::writer::ZarrMetadata;

        // Create mock metadata
        let zarr_metadata = ZarrMetadata {
            model: "mrms".to_string(),
            parameter: "REFL".to_string(),
            level: "surface".to_string(),
            units: "dBZ".to_string(),
            reference_time: Utc.with_ymd_and_hms(2024, 12, 17, 14, 32, 0).unwrap(),
            forecast_hour: 0,
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            shape: (7000, 3500),
            chunk_shape: (512, 512),
            num_chunks: (14, 7),
            fill_value: f32::NAN,
            dtype: "float32".to_string(),
            compression: "blosc".to_string(),
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        let multiscale_metadata = MultiscaleMetadata {
            name: "mrms_REFL".to_string(),
            axes: vec![],
            levels: vec![
                PyramidLevel {
                    level: 0,
                    path: "0".to_string(),
                    shape: (7000, 3500),
                    chunk_shape: (512, 512),
                    scale: 1.0,
                },
                PyramidLevel {
                    level: 1,
                    path: "1".to_string(),
                    shape: (3500, 1750),
                    chunk_shape: (512, 512),
                    scale: 2.0,
                },
            ],
            downsample_method: "max".to_string(),
            native_resolution: (0.01, 0.01),
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        // Build zarr_json with multiscale (same as write_and_upload_zarr)
        let mut zarr_json = zarr_metadata.to_json();
        if let serde_json::Value::Object(ref mut map) = zarr_json {
            map.insert(
                "multiscale".to_string(),
                serde_json::to_value(&multiscale_metadata).unwrap_or_default(),
            );
        }

        // Use the same function that rendering uses to parse multiscale metadata
        let parsed = parse_multiscale_metadata(&zarr_json);

        assert!(
            parsed.is_some(),
            "parse_multiscale_metadata should successfully parse the metadata"
        );

        let parsed = parsed.unwrap();
        assert_eq!(parsed.num_levels(), 2);
        assert_eq!(parsed.native_resolution, (0.01, 0.01));
    }
}
