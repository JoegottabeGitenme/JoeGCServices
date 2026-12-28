//! WMS/WMTS API service library.
//!
//! This module exposes the internal modules for testing purposes.

pub mod admin;
pub mod admin_guard;
pub mod capabilities_cache;
pub mod chunk_warming;
pub mod cite;
pub mod handlers;
pub mod layer_config;
pub mod memory_pressure;
pub mod metrics;
pub mod model_config;
pub mod public_url;
pub mod rendering;
pub mod routes;
pub mod startup_validation;
pub mod state;
pub mod tile_version;
pub mod validation;
pub mod warming;
pub mod wms_checks;
pub mod wms_versions;

// Re-export handlers module for backwards compatibility
// The handlers module is now split into submodules:
// - handlers::wms - WMS handlers
// - handlers::wmts - WMTS handlers
// - handlers::api - REST API handlers
// - handlers::metrics - Health and metrics handlers
// - handlers::validation - Validation handlers
// - handlers::cache - Cache management handlers
// - handlers::common - Shared utilities
