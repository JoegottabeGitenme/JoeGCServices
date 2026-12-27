//! Coordinate Reference System types and utilities.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Well-known CRS codes supported by the WMS server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CrsCode {
    /// WGS84 Geographic (lat/lon in degrees)
    Epsg4326,
    /// Web Mercator (meters)
    Epsg3857,
    /// NAD83 Geographic
    Epsg4269,
    /// NAD83 / Conus Albers (equal-area conic; not Lambert conformal)
    Epsg5070,
    /// Polar Stereographic North
    Epsg3413,
    /// Polar Stereographic South
    Epsg3031,
}

impl CrsCode {
    /// Parse a CRS string from WMS request (supports both SRS and CRS parameter formats).
    ///
    /// Accepts formats like:
    /// - "EPSG:4326"
    /// - "epsg:4326"
    /// - "CRS:84" (the WGS84 datum of EPSG:4326, but with lon/lat axis order)
    ///
    /// The result is a [`WmsCrs`]: the coordinate system (`code`) TOGETHER with the
    /// name it was requested under, because the name decides the axis order.
    /// `CRS:84` and `EPSG:4326` are the same `CrsCode` (same datum, same cache keys)
    /// but `CRS:84` is longitude,latitude in every WMS version (WMS 1.3.0 Annex
    /// B.3), while `EPSG:4326` is latitude,longitude in 1.3.0. Returning a bare
    /// `CrsCode::Epsg4326` for `CRS:84` made `axis_order_wms_1_3()` answer lat/lon.
    pub fn from_wms_string(s: &str) -> Result<WmsCrs, CrsParseError> {
        let normalized = s.trim().to_uppercase();

        let (code, lon_lat_by_name) = match normalized.as_str() {
            "EPSG:4326" => (CrsCode::Epsg4326, false),
            "CRS:84" | "OGC:CRS84" => (CrsCode::Epsg4326, true),
            "EPSG:3857" | "EPSG:900913" => (CrsCode::Epsg3857, false),
            "EPSG:4269" => (CrsCode::Epsg4269, false),
            "EPSG:5070" => (CrsCode::Epsg5070, false),
            "EPSG:3413" => (CrsCode::Epsg3413, false),
            "EPSG:3031" => (CrsCode::Epsg3031, false),
            _ => return Err(CrsParseError::UnsupportedCrs(s.to_string())),
        };
        Ok(WmsCrs {
            code,
            lon_lat_by_name,
        })
    }

    /// Get the axis order for this CRS in WMS 1.3.0.
    ///
    /// WMS 1.3.0 uses the "natural" axis order of the CRS:
    /// - Geographic CRS: lat, lon (y, x)
    /// - Projected CRS: easting, northing (x, y)
    pub fn axis_order_wms_1_3(&self) -> AxisOrder {
        match self {
            CrsCode::Epsg4326 | CrsCode::Epsg4269 => AxisOrder::LatLon,
            _ => AxisOrder::XY,
        }
    }

    /// Get the axis order for WMS 1.1.1 (always x, y regardless of CRS).
    pub fn axis_order_wms_1_1(&self) -> AxisOrder {
        AxisOrder::XY
    }

    /// Check if this is a geographic (lat/lon) CRS.
    pub fn is_geographic(&self) -> bool {
        matches!(self, CrsCode::Epsg4326 | CrsCode::Epsg4269)
    }
}

impl fmt::Display for CrsCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            CrsCode::Epsg4326 => "EPSG:4326",
            CrsCode::Epsg3857 => "EPSG:3857",
            CrsCode::Epsg4269 => "EPSG:4269",
            CrsCode::Epsg5070 => "EPSG:5070",
            CrsCode::Epsg3413 => "EPSG:3413",
            CrsCode::Epsg3031 => "EPSG:3031",
        };
        write!(f, "{}", code)
    }
}

/// A CRS as named in a WMS request: the coordinate system plus what the NAME says
/// about the axis order (see [`CrsCode::from_wms_string`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WmsCrs {
    /// The coordinate system (datum / projection); `CRS:84` is `Epsg4326`.
    pub code: CrsCode,
    /// True when the request named the CRS `CRS:84`: longitude,latitude order.
    lon_lat_by_name: bool,
}

impl WmsCrs {
    /// True for `CRS:84` (as opposed to `EPSG:4326`).
    pub fn is_crs84(&self) -> bool {
        self.lon_lat_by_name
    }

    /// Axis order of a BBOX given in this CRS in a WMS 1.3.0 request: `CRS:84` is
    /// always x = longitude, y = latitude; otherwise the EPSG axis order.
    pub fn axis_order_wms_1_3(&self) -> AxisOrder {
        if self.lon_lat_by_name {
            AxisOrder::XY
        } else {
            self.code.axis_order_wms_1_3()
        }
    }

    /// Axis order for WMS 1.1.1 (always x, y regardless of CRS).
    pub fn axis_order_wms_1_1(&self) -> AxisOrder {
        AxisOrder::XY
    }

    /// Check if this is a geographic (lat/lon) CRS.
    pub fn is_geographic(&self) -> bool {
        self.code.is_geographic()
    }
}

impl fmt::Display for WmsCrs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.lon_lat_by_name {
            write!(f, "CRS:84")
        } else {
            write!(f, "{}", self.code)
        }
    }
}

impl From<WmsCrs> for CrsCode {
    fn from(crs: WmsCrs) -> Self {
        crs.code
    }
}

impl PartialEq<CrsCode> for WmsCrs {
    /// Same coordinate system (the axis order of the name is not compared).
    fn eq(&self, other: &CrsCode) -> bool {
        self.code == *other
    }
}

/// Axis order for coordinate interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxisOrder {
    /// X (longitude/easting), Y (latitude/northing)
    XY,
    /// Y (latitude/northing), X (longitude/easting)
    LatLon,
}

/// Full CRS definition with projection parameters.
///
/// This will be expanded to include full projection math.
#[derive(Debug, Clone)]
pub struct Crs {
    pub code: CrsCode,
    // TODO: Add projection parameters for transformation
}

impl Crs {
    pub fn new(code: CrsCode) -> Self {
        Self { code }
    }

    /// Get the valid bounds for this CRS.
    pub fn valid_bounds(&self) -> crate::BoundingBox {
        use crate::BoundingBox;

        match self.code {
            CrsCode::Epsg4326 | CrsCode::Epsg4269 => BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
            CrsCode::Epsg3857 => {
                // Web Mercator bounds (approx ±85.06° latitude)
                let max_extent = 20037508.342789244;
                BoundingBox::new(-max_extent, -max_extent, max_extent, max_extent)
            }
            CrsCode::Epsg5070 => {
                // NAD83 / Conus Albers Equal Area - approximate bounds in meters
                BoundingBox::new(-2500000.0, -2500000.0, 2500000.0, 2500000.0)
            }
            CrsCode::Epsg3413 | CrsCode::Epsg3031 => {
                // Polar stereographic - approximate bounds
                BoundingBox::new(-4000000.0, -4000000.0, 4000000.0, 4000000.0)
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CrsParseError {
    #[error("Unsupported CRS: {0}")]
    UnsupportedCrs(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_crs() {
        assert_eq!(
            CrsCode::from_wms_string("EPSG:4326").unwrap(),
            CrsCode::Epsg4326
        );
        assert_eq!(
            CrsCode::from_wms_string("epsg:3857").unwrap(),
            CrsCode::Epsg3857
        );
        assert_eq!(
            CrsCode::from_wms_string("CRS:84").unwrap(),
            CrsCode::Epsg4326
        );
        assert!(CrsCode::from_wms_string("EPSG:99999").is_err());
    }

    #[test]
    fn test_parse_crs_all_supported() {
        assert_eq!(
            CrsCode::from_wms_string("EPSG:4269").unwrap(),
            CrsCode::Epsg4269
        );
        assert_eq!(
            CrsCode::from_wms_string("EPSG:5070").unwrap(),
            CrsCode::Epsg5070
        );
        assert_eq!(
            CrsCode::from_wms_string("EPSG:3413").unwrap(),
            CrsCode::Epsg3413
        );
        assert_eq!(
            CrsCode::from_wms_string("EPSG:3031").unwrap(),
            CrsCode::Epsg3031
        );
    }

    #[test]
    fn test_parse_crs_web_mercator_alias() {
        // EPSG:900913 is the legacy code for Web Mercator
        assert_eq!(
            CrsCode::from_wms_string("EPSG:900913").unwrap(),
            CrsCode::Epsg3857
        );
    }

    #[test]
    fn test_parse_crs_error() {
        let err = CrsCode::from_wms_string("INVALID:CRS").unwrap_err();
        assert!(matches!(err, CrsParseError::UnsupportedCrs(_)));
        let msg = format!("{}", err);
        assert!(msg.contains("Unsupported CRS"));
    }

    #[test]
    fn test_axis_order() {
        assert_eq!(CrsCode::Epsg4326.axis_order_wms_1_3(), AxisOrder::LatLon);
        assert_eq!(CrsCode::Epsg3857.axis_order_wms_1_3(), AxisOrder::XY);

        // WMS 1.1.1 always uses X,Y
        assert_eq!(CrsCode::Epsg4326.axis_order_wms_1_1(), AxisOrder::XY);
    }

    #[test]
    fn test_axis_order_geographic_crs() {
        // Geographic CRS use lat/lon in WMS 1.3.0
        assert_eq!(CrsCode::Epsg4326.axis_order_wms_1_3(), AxisOrder::LatLon);
        assert_eq!(CrsCode::Epsg4269.axis_order_wms_1_3(), AxisOrder::LatLon);

        // Projected CRS use X/Y
        assert_eq!(CrsCode::Epsg5070.axis_order_wms_1_3(), AxisOrder::XY);
        assert_eq!(CrsCode::Epsg3413.axis_order_wms_1_3(), AxisOrder::XY);
        assert_eq!(CrsCode::Epsg3031.axis_order_wms_1_3(), AxisOrder::XY);
    }

    #[test]
    fn test_is_geographic() {
        assert!(CrsCode::Epsg4326.is_geographic());
        assert!(CrsCode::Epsg4269.is_geographic());
        assert!(!CrsCode::Epsg3857.is_geographic());
        assert!(!CrsCode::Epsg5070.is_geographic());
        assert!(!CrsCode::Epsg3413.is_geographic());
        assert!(!CrsCode::Epsg3031.is_geographic());
    }

    #[test]
    fn test_crs_display() {
        assert_eq!(format!("{}", CrsCode::Epsg4326), "EPSG:4326");
        assert_eq!(format!("{}", CrsCode::Epsg3857), "EPSG:3857");
        assert_eq!(format!("{}", CrsCode::Epsg4269), "EPSG:4269");
        assert_eq!(format!("{}", CrsCode::Epsg5070), "EPSG:5070");
        assert_eq!(format!("{}", CrsCode::Epsg3413), "EPSG:3413");
        assert_eq!(format!("{}", CrsCode::Epsg3031), "EPSG:3031");
    }

    #[test]
    fn test_crs_new() {
        let crs = Crs::new(CrsCode::Epsg4326);
        assert_eq!(crs.code, CrsCode::Epsg4326);
    }

    #[test]
    fn test_crs_valid_bounds_geographic() {
        let crs = Crs::new(CrsCode::Epsg4326);
        let bounds = crs.valid_bounds();
        assert_eq!(bounds.min_x, -180.0);
        assert_eq!(bounds.max_x, 180.0);
        assert_eq!(bounds.min_y, -90.0);
        assert_eq!(bounds.max_y, 90.0);

        // NAD83 has same geographic bounds
        let crs = Crs::new(CrsCode::Epsg4269);
        let bounds = crs.valid_bounds();
        assert_eq!(bounds.min_x, -180.0);
        assert_eq!(bounds.max_x, 180.0);
    }

    #[test]
    fn test_crs_valid_bounds_web_mercator() {
        let crs = Crs::new(CrsCode::Epsg3857);
        let bounds = crs.valid_bounds();
        // Web Mercator extends to approximately ±20037508 meters
        assert!(bounds.min_x < -20_000_000.0);
        assert!(bounds.max_x > 20_000_000.0);
        assert_eq!(bounds.min_x, -bounds.max_x); // Symmetric
        assert_eq!(bounds.min_y, -bounds.max_y); // Symmetric
    }

    #[test]
    fn test_crs_valid_bounds_albers() {
        let crs = Crs::new(CrsCode::Epsg5070);
        let bounds = crs.valid_bounds();
        // CONUS Albers Equal Area
        assert_eq!(bounds.min_x, -2500000.0);
        assert_eq!(bounds.max_x, 2500000.0);
    }

    #[test]
    fn test_crs_valid_bounds_polar() {
        // North polar
        let crs = Crs::new(CrsCode::Epsg3413);
        let bounds = crs.valid_bounds();
        assert_eq!(bounds.min_x, -4000000.0);
        assert_eq!(bounds.max_x, 4000000.0);

        // South polar
        let crs = Crs::new(CrsCode::Epsg3031);
        let bounds = crs.valid_bounds();
        assert_eq!(bounds.min_x, -4000000.0);
        assert_eq!(bounds.max_x, 4000000.0);
    }

    /// WX-005: CRS:84 keeps its lon/lat axis order through the parser.
    #[test]
    fn test_crs84_is_lon_lat_in_every_wms_version() {
        let crs84 = CrsCode::from_wms_string("CRS:84").unwrap();
        assert_eq!(crs84.code, CrsCode::Epsg4326);
        assert!(crs84.is_crs84());
        assert_eq!(crs84.axis_order_wms_1_3(), AxisOrder::XY);
        assert_eq!(crs84.axis_order_wms_1_1(), AxisOrder::XY);
        assert_eq!(crs84.to_string(), "CRS:84");
        assert!(crs84.is_geographic());

        let epsg = CrsCode::from_wms_string("epsg:4326").unwrap();
        assert_eq!(epsg.code, CrsCode::Epsg4326);
        assert!(!epsg.is_crs84());
        assert_eq!(epsg.axis_order_wms_1_3(), AxisOrder::LatLon);
        assert_eq!(epsg.axis_order_wms_1_1(), AxisOrder::XY);
        assert_eq!(epsg.to_string(), "EPSG:4326");
        assert_ne!(crs84, epsg);

        let merc = CrsCode::from_wms_string("EPSG:3857").unwrap();
        assert_eq!(merc.axis_order_wms_1_3(), AxisOrder::XY);
        assert_eq!(CrsCode::from(merc), CrsCode::Epsg3857);
    }
}
