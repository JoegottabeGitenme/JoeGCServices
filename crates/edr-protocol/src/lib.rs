//! OGC API - Environmental Data Retrieval (EDR) Protocol
//!
//! This crate provides types and utilities for implementing an OGC EDR API server.
//! It follows the OGC API - Environmental Data Retrieval specification v1.0.
//!
//! # Conformance Classes
//!
//! This implementation targets the following conformance classes:
//! - Core
//! - Collections
//! - Position Query
//! - Instances
//! - CoverageJSON
//!
//! # Example
//!
//! ```rust
//! use edr_protocol::{LandingPage, Link, Collection};
//!
//! // Build a landing page response
//! let landing = LandingPage::new(
//!     "Weather EDR API",
//!     "Environmental data retrieval for weather models",
//!     "http://localhost:8083/edr",
//! );
//! ```

pub mod collections;
pub mod coverage_json;
pub mod crs;
pub mod errors;
pub mod geojson;
pub mod locations;
pub mod parameters;
pub mod queries;
pub mod responses;
pub mod types;

// Re-export commonly used types
pub use collections::{
    Collection, CollectionList, ConditionsCoverage, DataQueries, Instance, InstanceList,
};
pub use coverage_json::{
    Axis, CoverageCollection, CoverageJson, Domain, DomainType, NdArray, ReferenceSystem,
    ReferenceSystemConnection,
};
pub use crs::{CrsError, OutputCrs};
pub use errors::EdrError;
pub use geojson::{EdrFeature, EdrFeatureCollection, EdrGeometry, EdrProperties, ParameterValue};
pub use locations::{Location, LocationFeature, LocationFeatureCollection, LocationsConfig};
pub use parameters::{ObservedProperty, Parameter, Unit};
pub use queries::{
    AreaQuery, BboxQuery, CoordinateParseError, CorridorQuery, DateTimeQuery, DistanceUnit,
    ForecastHourQuery, LineStringType, ParsedCoords, ParsedPolygons, ParsedTrajectory,
    PositionQuery, RadiusQuery, TrajectoryQuery, TrajectoryWaypoint, VerticalUnit, ZQuery,
};
pub use responses::{ConformanceClasses, LandingPage};
pub use types::{
    Crs, CustomDimension, Extent, Link, LinkVariables, SpatialExtent, TemporalExtent,
    VerticalExtent, VerticalReference,
};

/// EDR API conformance class URIs (OGC API - EDR v1.0)
pub mod conformance {
    /// Core conformance class
    pub const CORE: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/core";
    /// Collections conformance class
    pub const COLLECTIONS: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/collections";
    /// JSON encoding of the metadata resources
    pub const JSON: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/json";
    /// OpenAPI 3.0 API definition
    pub const OAS30: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/oas30";
    /// The data queries (position, area, radius, cube, trajectory, corridor, locations,
    /// instances are all part of this one class)
    pub const QUERIES: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/queries";
    /// OGC API - Common Part 1: core
    pub const COMMON_CORE: &str = "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core";
    /// OGC API - Common Part 2: collections
    pub const COMMON_COLLECTIONS: &str =
        "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections";

    // The per-query URIs below are defined by NO version of the standard (19-086r5 / r6 have
    // one `conf/queries` class). They are kept as constants for callers that name them, but
    // are no longer declared by `ConformanceClasses::current`.

    /// Position query conformance class
    pub const POSITION: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/position";
    /// Area query conformance class
    pub const AREA: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/area";
    /// Radius query conformance class
    pub const RADIUS: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/radius";
    /// Cube query conformance class
    pub const CUBE: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/cube";
    /// Trajectory query conformance class
    pub const TRAJECTORY: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/trajectory";
    /// Corridor query conformance class
    pub const CORRIDOR: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/corridor";
    /// Locations query conformance class
    pub const LOCATIONS: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/locations";
    /// Instances conformance class
    pub const INSTANCES: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/instances";
    /// CoverageJSON conformance class
    pub const COVJSON: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/covjson";
    /// GeoJSON conformance class (basic RFC 7946)
    pub const GEOJSON: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/geojson";
    /// EDR GeoJSON conformance class (EDR-specific GeoJSON for data query responses)
    pub const EDR_GEOJSON: &str = "http://www.opengis.net/spec/ogcapi-edr-1/1.0/conf/edr-geojson";
}

/// Media types used in EDR responses
pub mod media_types {
    /// CoverageJSON media type
    pub const COVERAGE_JSON: &str = "application/vnd.cov+json";
    /// GeoJSON media type
    pub const GEO_JSON: &str = "application/geo+json";
    /// JSON media type
    pub const JSON: &str = "application/json";
    /// OpenAPI JSON media type (OAI vendor prefix)
    pub const OPENAPI_JSON: &str = "application/vnd.oai.openapi+json;version=3.0";
}
