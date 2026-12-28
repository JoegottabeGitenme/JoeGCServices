//! Zarr V3 writer for converting grid data to chunked format.
//!
//! This module is used during ingestion to write grid data
//! in Zarr V3 format with optional sharding and compression.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use zarrs::array::codec::array_to_bytes::sharding::ShardingCodecBuilder;
use zarrs::array::codec::bytes_to_bytes::blosc::{
    BloscCodec, BloscCompressionLevel, BloscCompressor, BloscShuffleMode,
};
use zarrs::array::{ArrayBuilder, DataType, FillValue};
use zarrs::array_subset::ArraySubset;
use zarrs::storage::{ReadableStorageTraits, StoreKey, WritableStorageTraits};

use crate::config::{GridProcessorConfig, PyramidConfig, ZarrCompression};
use crate::downsample::{generate_pyramid, DownsampleMethod};
use crate::error::{GridProcessorError, Result};
use crate::types::{
    AxisInfo, BoundingBox, MultiscaleMetadata, ProjectionType, PyramidLevel, RowOrigin,
};

/// Array attribute holding a token that is unique to one write of the array.
///
/// A dataset re-ingested to the same storage path (MRMS QPE Pass2 replacing Pass1, a corrected
/// re-download) has the same model, run, parameter, level and shape as the one it replaces, so
/// its `zarr.json` would be byte-identical and a reader could not tell the two apart. This
/// attribute makes every write's metadata differ; readers key their chunk cache on it (see
/// `crate::cache::dataset_version`).
pub const WRITE_ID_ATTRIBUTE: &str = "write_id";

/// Array attribute (`true`) by which a writer promises that the array's shard object is stored
/// whatever the data, even when every cell is the fill value (zarrs otherwise stores nothing
/// for an all-fill chunk). For such an array a missing shard object means the DATA is missing
/// (a half-deleted or half-uploaded dataset), not that the grid is empty, and readers report
/// `DataUnavailable` instead of an all-missing grid.
pub const SHARD_ALWAYS_STORED_ATTRIBUTE: &str = "shard_always_stored";

/// Codec options of the sharded writers: the shard is stored even when it is all fill value
/// (see [`SHARD_ALWAYS_STORED_ATTRIBUTE`]). All-fill inner chunks are still left out of the
/// shard by the sharding codec, so an empty grid costs one small object (the shard index).
fn always_store_shard() -> zarrs::array::codec::CodecOptions {
    let mut options = zarrs::array::codec::CodecOptions::default();
    options.set_store_empty_chunks(true);
    options
}

/// A token no other write of any array shares: wall-clock nanoseconds, process id and a
/// per-process counter. For [`WRITE_ID_ATTRIBUTE`].
pub fn new_write_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}-{:x}-{:x}",
        nanos,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Helper for serde to skip NaN values.
fn is_nan_f32(v: &f32) -> bool {
    v.is_nan()
}

/// Default fill value (NaN).
fn default_fill_value() -> f32 {
    f32::NAN
}

/// Metadata for a Zarr grid to be stored in the catalog.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ZarrMetadata {
    /// Grid dimensions (width, height).
    pub shape: (usize, usize),
    /// Chunk dimensions.
    pub chunk_shape: (usize, usize),
    /// Number of chunks (x, y).
    pub num_chunks: (usize, usize),
    /// Data type.
    pub dtype: String,
    /// Fill value (stored as Option to handle NaN serialization).
    #[serde(default = "default_fill_value", skip_serializing_if = "is_nan_f32")]
    pub fill_value: f32,
    /// Bounding box.
    pub bbox: BoundingBox,
    /// Compression codec used.
    pub compression: String,
    /// Model identifier.
    pub model: String,
    /// Parameter name.
    pub parameter: String,
    /// Level description.
    pub level: String,
    /// Physical units.
    pub units: String,
    /// Reference time.
    pub reference_time: DateTime<Utc>,
    /// Forecast hour.
    pub forecast_hour: u32,
    /// Which edge of the grid row 0 corresponds to.
    /// - `North`: Row 0 at max_lat (standard geographic grids like GFS)
    /// - `South`: Row 0 at min_lat (Lambert Conformal grids like HRRR, NDFD)
    #[serde(default)]
    pub row_origin: RowOrigin,
    /// The map projection type used by this grid.
    /// This determines how geographic coordinates map to grid indices.
    #[serde(default)]
    pub projection: ProjectionType,
}

impl ZarrMetadata {
    /// Serialize to JSON for storage in catalog.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// Deserialize from JSON.
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        serde_json::from_value(value.clone())
            .map_err(|e| GridProcessorError::InvalidMetadata(e.to_string()))
    }
}

/// Result of writing a Zarr array.
#[derive(Debug)]
pub struct ZarrWriteResult {
    /// Metadata to store in catalog.
    pub metadata: ZarrMetadata,
    /// Total bytes written.
    pub bytes_written: u64,
}

/// Writer for creating Zarr V3 arrays from grid data.
pub struct ZarrWriter {
    config: GridProcessorConfig,
}

impl ZarrWriter {
    /// Create a new ZarrWriter with the given configuration.
    pub fn new(config: GridProcessorConfig) -> Self {
        Self { config }
    }

    /// Write grid data to a Zarr array.
    ///
    /// # Arguments
    /// * `storage` - The storage backend to write to (must be readable AND writable)
    /// * `path` - Path for the Zarr array (e.g., "/")
    /// * `data` - Grid data in row-major order (top-to-bottom, left-to-right)
    /// * `width` - Grid width (number of columns)
    /// * `height` - Grid height (number of rows)
    /// * `bbox` - Geographic bounding box
    /// * `model` - Model identifier
    /// * `parameter` - Parameter name
    /// * `level` - Level description
    /// * `units` - Physical units
    /// * `reference_time` - Reference time
    /// * `forecast_hour` - Forecast hour
    ///
    /// # Returns
    /// `ZarrWriteResult` containing metadata and bytes written
    pub fn write<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: S,
        path: &str,
        data: &[f32],
        width: usize,
        height: usize,
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
    ) -> Result<ZarrWriteResult> {
        let chunk_size = self.config.zarr_chunk_size;

        // Calculate number of chunks
        let chunks_x = (width + chunk_size - 1) / chunk_size;
        let chunks_y = (height + chunk_size - 1) / chunk_size;

        // Create storage
        let store = Arc::new(storage);

        // Build the array
        let array = self.build_array(
            store.clone(),
            path,
            width,
            height,
            chunk_size,
            bbox,
            model,
            parameter,
            level,
            units,
            reference_time,
            forecast_hour,
        )?;

        // Write data
        let subset =
            ArraySubset::new_with_start_shape(vec![0, 0], vec![height as u64, width as u64])
                .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        array
            .store_array_subset_elements(&subset, data)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Store the metadata LAST: `zarr.json` (with its fresh `write_id`) is what readers take
        // a dataset's version from, so it must only change once the data it describes is there.
        array
            .store_metadata()
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Calculate bytes written (approximate)
        let bytes_written = (data.len() * std::mem::size_of::<f32>()) as u64;

        // Create metadata for catalog
        let metadata = ZarrMetadata {
            shape: (width, height),
            chunk_shape: (chunk_size, chunk_size),
            num_chunks: (chunks_x, chunks_y),
            dtype: "float32".to_string(),
            fill_value: f32::NAN,
            bbox: *bbox,
            compression: self.config.zarr_compression.as_str().to_string(),
            model: model.to_string(),
            parameter: parameter.to_string(),
            level: level.to_string(),
            units: units.to_string(),
            reference_time,
            forecast_hour,
            row_origin: RowOrigin::North, // Default; caller should override for Lambert grids
            projection: ProjectionType::Geographic, // Default; caller should override if needed
        };

        Ok(ZarrWriteResult {
            metadata,
            bytes_written,
        })
    }

    /// Build a Zarr array with the configured settings.
    fn build_array<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: Arc<S>,
        path: &str,
        width: usize,
        height: usize,
        chunk_size: usize,
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
    ) -> Result<zarrs::array::Array<S>> {
        // Build attributes
        let mut attrs = serde_json::Map::new();
        attrs.insert("model".to_string(), serde_json::json!(model));
        attrs.insert("parameter".to_string(), serde_json::json!(parameter));
        attrs.insert("level".to_string(), serde_json::json!(level));
        attrs.insert("units".to_string(), serde_json::json!(units));
        attrs.insert(
            "reference_time".to_string(),
            serde_json::json!(reference_time.to_rfc3339()),
        );
        attrs.insert(
            "forecast_hour".to_string(),
            serde_json::json!(forecast_hour),
        );
        attrs.insert(
            "bbox".to_string(),
            serde_json::json!([bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat]),
        );
        attrs.insert(
            WRITE_ID_ATTRIBUTE.to_string(),
            serde_json::json!(new_write_id()),
        );

        // Create chunk grid
        let chunk_grid: zarrs::array::ChunkGrid = vec![chunk_size as u64, chunk_size as u64]
            .try_into()
            .map_err(|e| GridProcessorError::ConfigError(format!("{:?}", e)))?;

        // Create array builder
        let mut binding = ArrayBuilder::new(
            vec![height as u64, width as u64], // shape [rows, cols]
            DataType::Float32,
            chunk_grid,
            FillValue::from(f32::NAN),
        );
        let mut builder = binding.attributes(attrs);

        // Add compression if configured
        if self.config.zarr_compression != ZarrCompression::None {
            let codec = self.create_compression_codec()?;
            builder = builder.bytes_to_bytes_codecs(vec![codec]);
        }

        // Build the array
        builder
            .build(storage, path)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))
    }

    /// Create the compression codec based on configuration.
    fn create_compression_codec(
        &self,
    ) -> Result<Arc<dyn zarrs::array::codec::BytesToBytesCodecTraits>> {
        let level =
            BloscCompressionLevel::try_from(self.config.zarr_compression_level).map_err(|_| {
                GridProcessorError::ConfigError("Invalid compression level".to_string())
            })?;

        let shuffle = if self.config.zarr_shuffle {
            BloscShuffleMode::Shuffle
        } else {
            BloscShuffleMode::NoShuffle
        };

        // typesize is required when shuffle is enabled
        let typesize = if self.config.zarr_shuffle {
            Some(4) // f32 = 4 bytes
        } else {
            None
        };

        let compressor = match self.config.zarr_compression {
            ZarrCompression::None => {
                return Err(GridProcessorError::ConfigError(
                    "No compression configured".to_string(),
                ))
            }
            ZarrCompression::Lz4 | ZarrCompression::BloscLz4 => BloscCompressor::LZ4,
            ZarrCompression::Zstd | ZarrCompression::BloscZstd => BloscCompressor::Zstd,
        };

        // BloscCodec::new(cname, clevel, blocksize, shuffle_mode, typesize)
        let codec = BloscCodec::new(compressor, level, None, shuffle, typesize)
            .map_err(|e| GridProcessorError::ConfigError(e.to_string()))?;

        Ok(Arc::new(codec))
    }

    /// Write grid data with sharding (single file containing all chunks).
    ///
    /// This is more efficient for object storage as it reduces the number of objects.
    pub fn write_sharded<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: S,
        path: &str,
        data: &[f32],
        width: usize,
        height: usize,
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
    ) -> Result<ZarrWriteResult> {
        let chunk_size = self.config.zarr_chunk_size;

        // Calculate number of chunks
        let chunks_x = (width + chunk_size - 1) / chunk_size;
        let chunks_y = (height + chunk_size - 1) / chunk_size;

        // Shard shape covers entire grid (single shard)
        let shard_shape = vec![
            (chunks_y * chunk_size) as u64,
            (chunks_x * chunk_size) as u64,
        ];

        // Create storage
        let store = Arc::new(storage);

        // Build sharding codec
        let sharding_codec = self.build_sharding_codec(chunk_size)?;

        // Build attributes
        let mut attrs = serde_json::Map::new();
        attrs.insert("model".to_string(), serde_json::json!(model));
        attrs.insert("parameter".to_string(), serde_json::json!(parameter));
        attrs.insert("level".to_string(), serde_json::json!(level));
        attrs.insert("units".to_string(), serde_json::json!(units));
        attrs.insert(
            "reference_time".to_string(),
            serde_json::json!(reference_time.to_rfc3339()),
        );
        attrs.insert(
            "forecast_hour".to_string(),
            serde_json::json!(forecast_hour),
        );
        attrs.insert(
            "bbox".to_string(),
            serde_json::json!([bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat]),
        );
        attrs.insert(
            WRITE_ID_ATTRIBUTE.to_string(),
            serde_json::json!(new_write_id()),
        );
        attrs.insert(
            SHARD_ALWAYS_STORED_ATTRIBUTE.to_string(),
            serde_json::json!(true),
        );

        // Create chunk grid for shard
        let chunk_grid: zarrs::array::ChunkGrid = shard_shape
            .clone()
            .try_into()
            .map_err(|e| GridProcessorError::ConfigError(format!("{:?}", e)))?;

        // Create array with sharding
        let mut binding = ArrayBuilder::new(
            vec![height as u64, width as u64],
            DataType::Float32,
            chunk_grid,
            FillValue::from(f32::NAN),
        );
        let array = binding
            .array_to_bytes_codec(Arc::new(sharding_codec))
            .attributes(attrs)
            .build(store, path)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Write data
        let subset =
            ArraySubset::new_with_start_shape(vec![0, 0], vec![height as u64, width as u64])
                .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        array
            .store_array_subset_elements_opt(&subset, data, &always_store_shard())
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Store the metadata LAST: `zarr.json` (with its fresh `write_id`) is what readers take
        // a dataset's version from, so it must only change once the data it describes is there.
        array
            .store_metadata()
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Calculate bytes written
        let bytes_written = (data.len() * std::mem::size_of::<f32>()) as u64;

        // Create metadata for catalog
        let metadata = ZarrMetadata {
            shape: (width, height),
            chunk_shape: (chunk_size, chunk_size),
            num_chunks: (chunks_x, chunks_y),
            dtype: "float32".to_string(),
            fill_value: f32::NAN,
            bbox: *bbox,
            compression: format!("sharded_{}", self.config.zarr_compression.as_str()),
            model: model.to_string(),
            parameter: parameter.to_string(),
            level: level.to_string(),
            units: units.to_string(),
            reference_time,
            forecast_hour,
            row_origin: RowOrigin::North, // Default; caller should override for Lambert grids
            projection: ProjectionType::Geographic, // Default; caller should override if needed
        };

        Ok(ZarrWriteResult {
            metadata,
            bytes_written,
        })
    }

    /// Build a sharding codec with compression.
    fn build_sharding_codec(
        &self,
        chunk_size: usize,
    ) -> Result<zarrs::array::codec::array_to_bytes::sharding::ShardingCodec> {
        // Create inner chunk shape
        let inner_chunk_shape: Vec<std::num::NonZeroU64> = vec![
            std::num::NonZeroU64::new(chunk_size as u64).unwrap(),
            std::num::NonZeroU64::new(chunk_size as u64).unwrap(),
        ];

        let builder = if self.config.zarr_compression != ZarrCompression::None {
            let codec = self.create_compression_codec()?;
            ShardingCodecBuilder::new(inner_chunk_shape.into())
                .bytes_to_bytes_codecs(vec![codec])
                .build()
        } else {
            ShardingCodecBuilder::new(inner_chunk_shape.into()).build()
        };

        Ok(builder)
    }

    /// Write grid data as a multi-resolution pyramid.
    ///
    /// This writes the native resolution plus downsampled pyramid levels
    /// following the Zarr multiscales convention. Each level is stored
    /// as a separate array within a group (paths "0", "1", "2", etc.).
    ///
    /// # Arguments
    /// * `storage` - The storage backend to write to
    /// * `group_path` - Path for the Zarr group containing all levels
    /// * `data` - Grid data at native resolution
    /// * `width` - Native grid width
    /// * `height` - Native grid height
    /// * `bbox` - Geographic bounding box
    /// * `model` - Model identifier
    /// * `parameter` - Parameter name
    /// * `level` - Level description (e.g., "2 m above ground")
    /// * `units` - Physical units
    /// * `reference_time` - Reference time
    /// * `forecast_hour` - Forecast hour
    /// * `pyramid_config` - Configuration for pyramid generation
    /// * `downsample_method` - Method to use for downsampling
    /// * `row_origin` - Which edge of the grid row 0 corresponds to
    ///   (`North` for standard grids like GFS, `South` for Lambert grids like HRRR/NDFD)
    /// * `projection` - The map projection type used by this grid
    ///
    /// # Returns
    /// `MultiscaleWriteResult` containing metadata and bytes written
    pub fn write_multiscale<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: S,
        group_path: &str,
        data: &[f32],
        width: usize,
        height: usize,
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
        pyramid_config: &PyramidConfig,
        downsample_method: DownsampleMethod,
        row_origin: RowOrigin,
        projection: ProjectionType,
    ) -> Result<MultiscaleWriteResult> {
        let store = Arc::new(storage);
        let chunk_size = self.config.zarr_chunk_size;

        // A direction (WDIR, WVDIR, ...) is never reduced arithmetically, whatever was asked for
        // (the model configs say `mean`): its levels are built on the circle, and the metadata
        // records that, which is how readers tell them from the arithmetic levels of older grids.
        let downsample_method = DownsampleMethod::for_dataset(parameter, downsample_method);

        // Calculate native resolution (the bbox spans first to last grid point)
        let native_resolution = (
            crate::types::point_spacing(bbox.width(), width),
            crate::types::point_spacing(bbox.height(), height),
        );

        // Generate pyramid levels
        let pyramid_levels = if pyramid_config.enabled {
            generate_pyramid(
                data,
                width,
                height,
                pyramid_config.min_dimension,
                downsample_method,
            )
        } else {
            // Just native level
            vec![crate::downsample::PyramidLevelData {
                data: Vec::new(),
                width,
                height,
                level: 0,
                scale: 1,
            }]
        };

        let mut pyramid_metadata = Vec::new();
        let mut total_bytes_written = 0u64;

        // Write each level
        for (idx, level_data) in pyramid_levels.iter().enumerate() {
            // Build the level path - must start with / for zarrs node paths
            let level_path = if group_path == "/" || group_path.is_empty() {
                format!("/{}", idx)
            } else {
                format!("{}/{}", group_path.trim_end_matches('/'), idx)
            };

            // For level 0, use the original data; for others, use the downsampled data
            let level_data_slice = if level_data.level == 0 {
                data
            } else {
                &level_data.data
            };

            let level_width = if level_data.level == 0 {
                width
            } else {
                level_data.width
            };
            let level_height = if level_data.level == 0 {
                height
            } else {
                level_data.height
            };

            // Write this level as a sharded array
            let result = self.write_level_sharded(
                store.clone(),
                &level_path,
                level_data_slice,
                level_width,
                level_height,
                bbox,
                model,
                parameter,
                level,
                units,
                reference_time,
                forecast_hour,
                level_data.level,
                level_data.scale as f64,
            )?;

            total_bytes_written += result.bytes_written;

            // Track pyramid level metadata
            pyramid_metadata.push(PyramidLevel::new(
                level_data.level,
                idx.to_string(),
                (level_width, level_height),
                level_data.scale as f64,
                (chunk_size, chunk_size),
            ));
        }

        // Write group metadata with multiscales info
        self.write_group_metadata(
            store.clone(),
            group_path,
            &pyramid_metadata,
            native_resolution,
            bbox,
            model,
            parameter,
            level,
            units,
            reference_time,
            forecast_hour,
            downsample_method,
        )?;

        // Create multiscale metadata for catalog
        let multiscale_metadata = MultiscaleMetadata {
            name: format!("{}_{}", model, parameter),
            axes: vec![
                AxisInfo::spatial_degrees("y"),
                AxisInfo::spatial_degrees("x"),
            ],
            levels: pyramid_metadata,
            downsample_method: format!("{:?}", downsample_method).to_lowercase(),
            native_resolution,
            bbox: *bbox,
            row_origin,
            projection,
        };

        // Create ZarrMetadata for backward compatibility with existing catalog code
        let zarr_metadata = ZarrMetadata {
            shape: (width, height),
            chunk_shape: (chunk_size, chunk_size),
            num_chunks: (
                (width + chunk_size - 1) / chunk_size,
                (height + chunk_size - 1) / chunk_size,
            ),
            dtype: "float32".to_string(),
            fill_value: f32::NAN,
            bbox: *bbox,
            compression: format!(
                "multiscale_sharded_{}",
                self.config.zarr_compression.as_str()
            ),
            model: model.to_string(),
            parameter: parameter.to_string(),
            level: level.to_string(),
            units: units.to_string(),
            reference_time,
            forecast_hour,
            row_origin,
            projection,
        };

        Ok(MultiscaleWriteResult {
            zarr_metadata,
            multiscale_metadata,
            bytes_written: total_bytes_written,
            num_levels: pyramid_levels.len(),
        })
    }

    /// Write a single pyramid level as a sharded array.
    fn write_level_sharded<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: Arc<S>,
        path: &str,
        data: &[f32],
        width: usize,
        height: usize,
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
        pyramid_level: u32,
        scale: f64,
    ) -> Result<ZarrWriteResult> {
        let chunk_size = self.config.zarr_chunk_size;

        // Calculate number of chunks
        let chunks_x = (width + chunk_size - 1) / chunk_size;
        let chunks_y = (height + chunk_size - 1) / chunk_size;

        // Shard shape covers entire grid (single shard per level)
        let shard_shape = vec![
            (chunks_y * chunk_size) as u64,
            (chunks_x * chunk_size) as u64,
        ];

        // Build sharding codec
        let sharding_codec = self.build_sharding_codec(chunk_size)?;

        // Build attributes for this level
        let mut attrs = serde_json::Map::new();
        attrs.insert("model".to_string(), serde_json::json!(model));
        attrs.insert("parameter".to_string(), serde_json::json!(parameter));
        attrs.insert("level".to_string(), serde_json::json!(level));
        attrs.insert("units".to_string(), serde_json::json!(units));
        attrs.insert(
            "reference_time".to_string(),
            serde_json::json!(reference_time.to_rfc3339()),
        );
        attrs.insert(
            "forecast_hour".to_string(),
            serde_json::json!(forecast_hour),
        );
        attrs.insert(
            "bbox".to_string(),
            serde_json::json!([bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat]),
        );
        attrs.insert(
            "pyramid_level".to_string(),
            serde_json::json!(pyramid_level),
        );
        attrs.insert("scale".to_string(), serde_json::json!(scale));
        attrs.insert(
            WRITE_ID_ATTRIBUTE.to_string(),
            serde_json::json!(new_write_id()),
        );
        attrs.insert(
            SHARD_ALWAYS_STORED_ATTRIBUTE.to_string(),
            serde_json::json!(true),
        );

        // Create chunk grid for shard
        let chunk_grid: zarrs::array::ChunkGrid = shard_shape
            .clone()
            .try_into()
            .map_err(|e| GridProcessorError::ConfigError(format!("{:?}", e)))?;

        // Create array with sharding
        let mut binding = ArrayBuilder::new(
            vec![height as u64, width as u64],
            DataType::Float32,
            chunk_grid,
            FillValue::from(f32::NAN),
        );
        let array = binding
            .array_to_bytes_codec(Arc::new(sharding_codec))
            .attributes(attrs)
            .build(storage, path)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Write data
        let subset =
            ArraySubset::new_with_start_shape(vec![0, 0], vec![height as u64, width as u64])
                .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        array
            .store_array_subset_elements_opt(&subset, data, &always_store_shard())
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Store the metadata LAST: `zarr.json` (with its fresh `write_id`) is what readers take
        // a dataset's version from, so it must only change once the data it describes is there.
        array
            .store_metadata()
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        // Calculate bytes written
        let bytes_written = (data.len() * std::mem::size_of::<f32>()) as u64;

        // Create metadata for this level
        let metadata = ZarrMetadata {
            shape: (width, height),
            chunk_shape: (chunk_size, chunk_size),
            num_chunks: (chunks_x, chunks_y),
            dtype: "float32".to_string(),
            fill_value: f32::NAN,
            bbox: *bbox,
            compression: format!("sharded_{}", self.config.zarr_compression.as_str()),
            model: model.to_string(),
            parameter: parameter.to_string(),
            level: level.to_string(),
            units: units.to_string(),
            reference_time,
            forecast_hour,
            row_origin: RowOrigin::North, // Default; caller should override for Lambert grids
            projection: ProjectionType::Geographic, // Default; caller should override if needed
        };

        Ok(ZarrWriteResult {
            metadata,
            bytes_written,
        })
    }

    /// Write group-level metadata following the Zarr multiscales convention.
    fn write_group_metadata<S: ReadableStorageTraits + WritableStorageTraits + 'static>(
        &self,
        storage: Arc<S>,
        group_path: &str,
        levels: &[PyramidLevel],
        native_resolution: (f64, f64),
        bbox: &BoundingBox,
        model: &str,
        parameter: &str,
        level: &str,
        units: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: u32,
        downsample_method: DownsampleMethod,
    ) -> Result<()> {
        // Build datasets array for multiscales
        let datasets: Vec<serde_json::Value> = levels
            .iter()
            .map(|l| {
                let scale_y = native_resolution.1 * l.scale;
                let scale_x = native_resolution.0 * l.scale;
                serde_json::json!({
                    "path": l.path,
                    "coordinateTransformations": [
                        {
                            "type": "scale",
                            "scale": [scale_y, scale_x]
                        }
                    ]
                })
            })
            .collect();

        // Build multiscales metadata following OME-Zarr/Zarr convention
        let multiscales = serde_json::json!([{
            "name": format!("{}_{}", model, parameter),
            "version": "0.5",
            "axes": [
                {"name": "y", "type": "space", "unit": "degree"},
                {"name": "x", "type": "space", "unit": "degree"}
            ],
            "datasets": datasets,
            "type": format!("{:?}", downsample_method).to_lowercase(),
            "metadata": {
                "method": "weather-wms pyramid",
                "description": "Downsampled using 2x2 block aggregation"
            }
        }]);

        // Build full group attributes
        let group_attrs = serde_json::json!({
            "multiscales": multiscales,
            "model": model,
            "parameter": parameter,
            "level": level,
            "units": units,
            "reference_time": reference_time.to_rfc3339(),
            "forecast_hour": forecast_hour,
            "bbox": [bbox.min_lon, bbox.min_lat, bbox.max_lon, bbox.max_lat],
            "native_resolution": [native_resolution.1, native_resolution.0],
            "num_levels": levels.len()
        });

        // Write zarr.json for the group
        let group_metadata = serde_json::json!({
            "zarr_format": 3,
            "node_type": "group",
            "attributes": group_attrs
        });

        // Handle root path specially - strip leading slash for store key
        let metadata_path = if group_path == "/" || group_path.is_empty() {
            "zarr.json".to_string()
        } else {
            format!(
                "{}/zarr.json",
                group_path.trim_start_matches('/').trim_end_matches('/')
            )
        };
        let store_key = StoreKey::new(&metadata_path)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;
        let metadata_bytes = serde_json::to_vec_pretty(&group_metadata)
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        storage
            .set(&store_key, metadata_bytes.into())
            .map_err(|e| GridProcessorError::StorageError(e.to_string()))?;

        Ok(())
    }
}

/// Result of writing a multi-resolution pyramid.
#[derive(Debug)]
pub struct MultiscaleWriteResult {
    /// Basic Zarr metadata (for backward compatibility with catalog)
    pub zarr_metadata: ZarrMetadata,
    /// Full multiscale metadata including all pyramid levels
    pub multiscale_metadata: MultiscaleMetadata,
    /// Total bytes written across all levels
    pub bytes_written: u64,
    /// Number of pyramid levels written
    pub num_levels: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zarrs_filesystem::FilesystemStore;

    fn create_test_data(width: usize, height: usize) -> Vec<f32> {
        (0..width * height).map(|i| i as f32).collect()
    }

    #[test]
    fn test_zarr_writer_simple() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let zarr_path = temp_dir.path().join("test.zarr");
        std::fs::create_dir_all(&zarr_path).expect("Failed to create dir");

        let store = FilesystemStore::new(&zarr_path).expect("Failed to create store");

        let config = GridProcessorConfig {
            zarr_compression: ZarrCompression::None,
            ..Default::default()
        };
        let writer = ZarrWriter::new(config);

        let data = create_test_data(100, 80);
        let bbox = BoundingBox::new(0.0, 0.0, 100.0, 80.0);

        let result = writer
            .write(
                store,
                "/",
                &data,
                100,
                80,
                &bbox,
                "test",
                "TEST_VAR",
                "surface",
                "K",
                Utc::now(),
                0,
            )
            .expect("Failed to write");

        assert_eq!(result.metadata.shape, (100, 80));
        assert_eq!(result.metadata.model, "test");
        assert_eq!(result.metadata.parameter, "TEST_VAR");
    }

    #[test]
    fn test_zarr_writer_with_compression() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let zarr_path = temp_dir.path().join("test_compressed.zarr");
        std::fs::create_dir_all(&zarr_path).expect("Failed to create dir");

        let store = FilesystemStore::new(&zarr_path).expect("Failed to create store");

        let config = GridProcessorConfig {
            zarr_compression: ZarrCompression::BloscZstd,
            zarr_compression_level: 1,
            zarr_shuffle: true,
            zarr_chunk_size: 32,
            ..Default::default()
        };
        let writer = ZarrWriter::new(config);

        let data = create_test_data(100, 80);
        let bbox = BoundingBox::new(0.0, 0.0, 100.0, 80.0);

        let result = writer
            .write(
                store,
                "/",
                &data,
                100,
                80,
                &bbox,
                "test",
                "TEST_VAR",
                "surface",
                "K",
                Utc::now(),
                0,
            )
            .expect("Failed to write");

        assert_eq!(result.metadata.compression, "blosc_zstd");
    }

    #[test]
    fn test_zarr_metadata_serialization() {
        let metadata = ZarrMetadata {
            shape: (1440, 721),
            chunk_shape: (512, 512),
            num_chunks: (3, 2),
            dtype: "float32".to_string(),
            fill_value: f32::NAN,
            bbox: BoundingBox::new(0.0, -90.0, 360.0, 90.0),
            compression: "blosc_zstd".to_string(),
            model: "gfs".to_string(),
            parameter: "TMP".to_string(),
            level: "2 m".to_string(),
            units: "K".to_string(),
            reference_time: Utc::now(),
            forecast_hour: 6,
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };

        let json = metadata.to_json();
        let restored = ZarrMetadata::from_json(&json).expect("Failed to deserialize");

        assert_eq!(restored.shape, metadata.shape);
        assert_eq!(restored.model, metadata.model);
        assert_eq!(restored.parameter, metadata.parameter);
    }
}
