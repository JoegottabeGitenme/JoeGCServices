//! Zarr writer for converting grid data to Zarr format.
//!
//! This module is used during ingestion to write grid data
//! in Zarr V3 format with sharding and optional multi-resolution pyramids.

mod zarr_writer;

pub use zarr_writer::{
    new_write_id, MultiscaleWriteResult, ZarrMetadata, ZarrWriteResult, ZarrWriter,
    SHARD_ALWAYS_STORED_ATTRIBUTE, WRITE_ID_ATTRIBUTE,
};
