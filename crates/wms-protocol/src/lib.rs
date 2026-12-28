//! OGC WMS protocol helpers shared with the WMS/WMTS service.
//!
//! What lives here is what the live handlers in `services/wms-api` use: XML
//! escaping and the GetFeatureInfo response types / pixel-to-coordinate maths.
//! Request parsing, capabilities and exceptions for WMS 1.1.1 / 1.3.0 and WMTS
//! 1.0.0 are implemented in `services/wms-api` (`handlers::wms`,
//! `handlers::wmts`, `wms_checks`, `wms_versions`). A second, unused WMTS
//! implementation (`wmts` module: KVP/REST parsers and a capabilities builder
//! that disagreed with the handlers) used to live here and was removed so that
//! there is one implementation to fix.

pub mod getfeatureinfo;
pub mod xml;

pub use xml::xml_escape;

// Re-export GetFeatureInfo types
pub use getfeatureinfo::{
    mercator_to_wgs84, pixel_to_geographic, pixel_to_lonlat, FeatureInfo, FeatureInfoResponse,
    InfoFormat, Location,
};
