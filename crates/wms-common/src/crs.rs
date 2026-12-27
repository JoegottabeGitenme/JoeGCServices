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

#[cfg(test)]
mod tests {
    use super::*;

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
}
