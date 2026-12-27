//! Core types for grid processing.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Indicates which edge of the grid corresponds to row 0.
///
/// This is critical for correctly reading grid data:
/// - `North`: Row 0 is at max_lat (top). Standard for most geographic grids (GFS, MRMS).
/// - `South`: Row 0 is at min_lat (bottom). Used by Lambert Conformal grids (HRRR, NDFD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RowOrigin {
    /// Row 0 is at the top (max_lat). Standard geographic convention.
    #[default]
    North,
    /// Row 0 is at the bottom (min_lat). Lambert Conformal convention.
    South,
}

/// The map projection used by a grid dataset.
///
/// This determines how geographic coordinates map to grid indices.
/// For Geographic grids, a simple linear mapping is used.
/// For projected grids (Lambert, Mercator, Polar Stereographic),
/// the projection math must be used for accurate coordinate conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionType {
    /// Geographic (lat/lon) grid - simple linear mapping.
    #[default]
    Geographic,
    /// Lambert Conformal Conic projection (HRRR, NDFD, NBM-CONUS).
    LambertConformal,
    /// Mercator projection (NBM-Hawaii, NBM-PuertoRico, NBM-Guam).
    Mercator,
    /// Polar Stereographic projection (NBM-Alaska).
    PolarStereographic,
    /// Geostationary satellite projection (GOES).
    Geostationary,
}

impl ProjectionType {
    /// Parse from string (case-insensitive).
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "geographic" | "latlon" | "lat_lon" => Self::Geographic,
            "lambert" | "lambert_conformal" | "lcc" => Self::LambertConformal,
            "mercator" => Self::Mercator,
            "polar" | "polar_stereographic" | "ps" => Self::PolarStereographic,
            "geostationary" | "geos" => Self::Geostationary,
            _ => Self::Geographic,
        }
    }

    /// Check if this projection requires special coordinate transformation.
    /// Geographic grids can use simple linear interpolation.
    pub fn requires_projection_transform(&self) -> bool {
        !matches!(self, Self::Geographic)
    }

    /// Check if this projection may cross the Date Line.
    pub fn may_cross_dateline(&self) -> bool {
        matches!(self, Self::PolarStereographic | Self::Geographic)
    }
}

impl std::fmt::Display for ProjectionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Geographic => write!(f, "geographic"),
            Self::LambertConformal => write!(f, "lambert_conformal"),
            Self::Mercator => write!(f, "mercator"),
            Self::PolarStereographic => write!(f, "polar_stereographic"),
            Self::Geostationary => write!(f, "geostationary"),
        }
    }
}

/// A geographic bounding box in WGS84 coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl BoundingBox {
    /// Create a new bounding box.
    pub fn new(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Self {
        Self {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }

    /// Check if this bounding box intersects another.
    pub fn intersects(&self, other: &BoundingBox) -> bool {
        !(self.max_lon < other.min_lon
            || self.min_lon > other.max_lon
            || self.max_lat < other.min_lat
            || self.min_lat > other.max_lat)
    }

    /// Get the width in degrees.
    pub fn width(&self) -> f64 {
        self.max_lon - self.min_lon
    }

    /// Get the height in degrees.
    pub fn height(&self) -> f64 {
        self.max_lat - self.min_lat
    }

    /// Check if a point is contained within this bounding box.
    pub fn contains(&self, lon: f64, lat: f64) -> bool {
        lon >= self.min_lon && lon <= self.max_lon && lat >= self.min_lat && lat <= self.max_lat
    }

    /// Get the center point of the bounding box.
    pub fn center(&self) -> (f64, f64) {
        (
            (self.min_lon + self.max_lon) / 2.0,
            (self.min_lat + self.max_lat) / 2.0,
        )
    }

    /// Expand the bounding box by a buffer amount (in degrees).
    pub fn expand(&self, buffer: f64) -> Self {
        Self {
            min_lon: self.min_lon - buffer,
            min_lat: self.min_lat - buffer,
            max_lon: self.max_lon + buffer,
            max_lat: self.max_lat + buffer,
        }
    }

    /// Clamp this bounding box to valid geographic coordinates.
    pub fn clamp_to_valid(&self) -> Self {
        Self {
            min_lon: self.min_lon.max(-180.0).min(180.0),
            min_lat: self.min_lat.max(-90.0).min(90.0),
            max_lon: self.max_lon.max(-180.0).min(180.0),
            max_lat: self.max_lat.max(-90.0).min(90.0),
        }
    }

    /// Check if this bounding box uses 0-360 longitude convention.
    /// Returns true if the grid spans the 0-360 range (like GFS).
    pub fn uses_0_360_longitude(&self) -> bool {
        self.min_lon >= 0.0 && self.max_lon > 180.0
    }

    /// Check if this request bbox would become inverted when normalized to a 0-360 grid.
    ///
    /// This happens when the request spans from negative to positive longitude
    /// (e.g., min_lon=-100, max_lon=50 becomes 260 to 50, which is inverted).
    ///
    /// Note: This does NOT return true for:
    /// - Extended notation (140 to 235) - this is contiguous on 0-360 grid
    /// - Crossing notation (140 to -125) - this should be rejected with an error
    pub fn crosses_dateline_on_360_grid(&self, grid_bbox: &BoundingBox) -> bool {
        if !grid_bbox.uses_0_360_longitude() {
            return false;
        }
        // Request becomes inverted if min_lon is negative and max_lon is positive
        // After normalization: min_lon + 360 > max_lon (inverted)
        // Example: -100 to 50 becomes 260 to 50 (inverted)
        self.min_lon < 0.0 && self.max_lon >= 0.0
    }

    /// Normalize a request bbox to match a grid's coordinate system.
    /// If the grid uses 0-360 longitude and the request has any negative longitudes,
    /// convert the request to 0-360.
    ///
    /// This handles:
    /// - Standard -180/180 requests (e.g., -100 to -90 → 260 to 270)
    /// - Extended notation for dateline crossing (e.g., 140 to -125 → 140 to 235)
    ///
    /// NOTE: If the result has min_lon > max_lon, the request crosses the prime
    /// meridian on a 0-360 grid and needs special handling (split read or full grid).
    pub fn normalize_to_grid(&self, grid_bbox: &BoundingBox) -> Self {
        if grid_bbox.uses_0_360_longitude() {
            // Grid uses 0-360 - convert ANY negative longitude to 0-360 range
            Self {
                min_lon: if self.min_lon < 0.0 {
                    self.min_lon + 360.0
                } else {
                    self.min_lon
                },
                min_lat: self.min_lat,
                max_lon: if self.max_lon < 0.0 {
                    self.max_lon + 360.0
                } else {
                    self.max_lon
                },
                max_lat: self.max_lat,
            }
        } else {
            *self
        }
    }

    /// Check if this bbox uses "crossing notation" for the antimeridian.
    ///
    /// Crossing notation has min_lon > 0 and max_lon < 0 (e.g., 140° to -125°).
    /// This is ambiguous because it's unclear which direction to go.
    ///
    /// Users should instead use "extended notation" where coordinates extend
    /// beyond 180° (e.g., 140° to 235°) to specify the intended direction.
    pub fn uses_crossing_notation(&self) -> bool {
        self.min_lon > 0.0 && self.max_lon < 0.0
    }

    /// Check if this bbox uses extended notation crossing the dateline.
    ///
    /// Extended notation has max_lon > 180° (e.g., 140° to 235°).
    /// This clearly indicates a region that crosses the antimeridian
    /// going eastward from Asia to the Americas via the Pacific.
    pub fn uses_extended_notation_dateline(&self) -> bool {
        self.min_lon >= 0.0 && self.min_lon <= 180.0 && self.max_lon > 180.0
    }

    /// Check if this bounding box crosses the Date Line (180°/-180° longitude).
    ///
    /// This is detected when:
    /// - min_lon > max_lon (inverted bbox, e.g., 150° to -120°)
    /// - Or the span is > 180° and includes both positive and negative longitudes
    pub fn crosses_dateline(&self) -> bool {
        // Most common case: min_lon > max_lon after normalization
        // e.g., Alaska grid: 150°E to -94°W = min_lon=150, max_lon=-94
        if self.min_lon > self.max_lon {
            return true;
        }

        // Edge case: bbox spans > 180° and crosses through 180°
        // This shouldn't normally happen with proper bbox construction
        false
    }

    /// Split this bounding box at the Date Line into two non-crossing bboxes.
    ///
    /// Returns Some((west_bbox, east_bbox)) if crossing the Date Line, None otherwise.
    /// - west_bbox: covers min_lon to 180°
    /// - east_bbox: covers -180° to max_lon
    ///
    /// This is useful for grids like NBM Alaska that span from ~150°E to ~-94°W.
    pub fn split_at_dateline(&self) -> Option<(BoundingBox, BoundingBox)> {
        if !self.crosses_dateline() {
            return None;
        }

        // min_lon is the western edge (positive, e.g., 150°)
        // max_lon is the eastern edge (negative, e.g., -94°)
        let west_bbox = BoundingBox::new(self.min_lon, self.min_lat, 180.0, self.max_lat);
        let east_bbox = BoundingBox::new(-180.0, self.min_lat, self.max_lon, self.max_lat);

        Some((west_bbox, east_bbox))
    }

    /// Normalize longitude to the -180 to 180 range.
    pub fn normalize_longitude(lon: f64) -> f64 {
        let mut normalized = lon;
        while normalized > 180.0 {
            normalized -= 360.0;
        }
        while normalized < -180.0 {
            normalized += 360.0;
        }
        normalized
    }

    /// Create a bounding box from coordinates that may be in 0-360 format,
    /// normalizing to -180/180 format.
    pub fn from_0_360(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Self {
        Self {
            min_lon: Self::normalize_longitude(min_lon),
            min_lat,
            max_lon: Self::normalize_longitude(max_lon),
            max_lat,
        }
    }
}

impl Default for BoundingBox {
    fn default() -> Self {
        // Global coverage
        Self::new(-180.0, -90.0, 180.0, 90.0)
    }
}

/// Grid data for a specific region.
///
/// # Where the cells are (`bbox` convention)
///
/// A region's `bbox` is NOT the outline of its cells, and which of two conventions it follows
/// depends on where the region came from:
///
/// - **Read from a lat/lon grid** ([`crate::GridProcessor::read_region`], and so
///   `GridDataService::read_region` / `read_area` on GFS, MRMS, ...): *grid-point registered*.
///   `bbox.min_lon` is the longitude of column 0 and the first row's latitude is `bbox.max_lat`
///   (north-up grids; `bbox.min_lat` for a south-up one), i.e. cell `(i, j)` is AT
///   `(min_lon + i * res_x, max_lat - j * res_y)`: see [`Self::lon_of`]. The bbox is nevertheless
///   `width * res_x` wide and `height * res_y` high, one spacing more than first point to last
///   point, so `bbox.max_lon` is one spacing east of the last column and `bbox.min_lat` one
///   spacing south of the last row. Do not add half a cell to label a cell. On a grid that goes
///   all the way round, a region near the 0/360 seam carries wrap columns and its bbox reaches
///   past the grid's own longitude range (above 360 or below 0 on a 0-360 grid).
/// - **Resampled onto a box** ([`crate::NativeWindow::resample`], the EDR / WMS reprojection
///   of a projected grid): *cell-edge registered*. The bbox is the outline of the pixels and
///   pixel `(i, j)` is centred at `(min_lon + (i + 0.5) * res_x, max_lat - (j + 0.5) * res_y)`.
///
/// The struct does not record which one it is; the producer's documentation does.
#[derive(Debug, Clone)]
pub struct GridRegion {
    /// The grid values (row-major order, top-to-bottom).
    pub data: Vec<f32>,
    /// Width of the region in grid points.
    pub width: usize,
    /// Height of the region in grid points.
    pub height: usize,
    /// Geographic bounds of this region; see the type's documentation for what they bound.
    pub bbox: BoundingBox,
    /// Resolution in degrees per grid point (lon, lat).
    pub resolution: (f64, f64),
}

impl GridRegion {
    /// Create a new grid region.
    pub fn new(
        data: Vec<f32>,
        width: usize,
        height: usize,
        bbox: BoundingBox,
        resolution: (f64, f64),
    ) -> Self {
        Self {
            data,
            width,
            height,
            bbox,
            resolution,
        }
    }

    /// Get the value at a specific grid coordinate.
    pub fn get(&self, col: usize, row: usize) -> Option<f32> {
        if col >= self.width || row >= self.height {
            return None;
        }
        self.data.get(row * self.width + col).copied()
    }

    /// Longitude of column `col` of a GRID-POINT registered region (one read from a lat/lon
    /// grid; see the type's documentation): `bbox.min_lon + col * res_x`.
    pub fn lon_of(&self, col: usize) -> f64 {
        self.bbox.min_lon + col as f64 * self.resolution.0
    }

    /// Latitude of row `row` of a GRID-POINT registered region whose first row is its
    /// northernmost (every lat/lon grid this crate reads north-up): `bbox.max_lat - row * res_y`.
    pub fn lat_of_north_up(&self, row: usize) -> f64 {
        self.bbox.max_lat - row as f64 * self.resolution.1
    }

    /// The value of the grid point nearest to a geographic coordinate, for a GRID-POINT
    /// registered, north-up region (see the type's documentation). `None` more than half a
    /// spacing outside the region's points.
    ///
    /// (This used to take the `floor` of the offset, the cell-edge reading of the bbox, and so
    /// answered with the point to the west / north of the nearest one for half of each cell.)
    pub fn get_at_coords(&self, lon: f64, lat: f64) -> Option<f32> {
        let col = ((lon - self.bbox.min_lon) / self.resolution.0).round();
        let row = ((self.bbox.max_lat - lat) / self.resolution.1).round();
        // negated comparisons: NaN is outside
        if !(col >= 0.0 && row >= 0.0) {
            return None;
        }
        self.get(col as usize, row as usize)
    }

    /// Get the total number of grid points.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Check if the region is empty.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Stitch two grid regions horizontally (west + east).
    ///
    /// This is used for Date Line crossing grids where we read two separate regions
    /// and need to combine them into a single continuous grid.
    ///
    /// # Arguments
    /// * `west_region` - The western region (covers min_lon to 180°)
    /// * `east_region` - The eastern region (covers -180° to max_lon)
    ///
    /// # Returns
    /// A new GridRegion combining both, or an error if they can't be stitched.
    pub fn stitch_horizontal(
        west_region: GridRegion,
        east_region: GridRegion,
    ) -> Result<GridRegion, String> {
        // Validate that heights match
        if west_region.height != east_region.height {
            return Err(format!(
                "Height mismatch: west={}, east={}",
                west_region.height, east_region.height
            ));
        }

        // Validate that resolutions are compatible
        let res_tolerance = 0.0001;
        if (west_region.resolution.0 - east_region.resolution.0).abs() > res_tolerance
            || (west_region.resolution.1 - east_region.resolution.1).abs() > res_tolerance
        {
            return Err(format!(
                "Resolution mismatch: west={:?}, east={:?}",
                west_region.resolution, east_region.resolution
            ));
        }

        let height = west_region.height;
        let west_width = west_region.width;
        let east_width = east_region.width;
        let total_width = west_width + east_width;

        // Allocate combined data buffer
        let mut combined_data = vec![f32::NAN; total_width * height];

        // Copy data row by row
        // West region goes on the left, east region on the right
        for row in 0..height {
            let west_row_start = row * west_width;
            let east_row_start = row * east_width;
            let combined_row_start = row * total_width;

            // Copy west region data
            combined_data[combined_row_start..combined_row_start + west_width]
                .copy_from_slice(&west_region.data[west_row_start..west_row_start + west_width]);

            // Copy east region data
            combined_data[combined_row_start + west_width..combined_row_start + total_width]
                .copy_from_slice(&east_region.data[east_row_start..east_row_start + east_width]);
        }

        // Compute combined bounding box
        // West bbox: (min_lon, min_lat) to (180, max_lat)
        // East bbox: (-180, min_lat) to (max_lon, max_lat)
        // Combined: uses the Date Line crossing representation (min_lon > max_lon)
        let combined_bbox = BoundingBox::new(
            west_region.bbox.min_lon,
            west_region.bbox.min_lat,
            east_region.bbox.max_lon, // Will be negative, creating a crossing bbox
            west_region.bbox.max_lat,
        );

        Ok(GridRegion {
            data: combined_data,
            width: total_width,
            height,
            bbox: combined_bbox,
            resolution: west_region.resolution,
        })
    }
}

/// Metadata about a grid dataset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridMetadata {
    /// Model identifier (e.g., "gfs", "hrrr").
    pub model: String,
    /// Parameter name (e.g., "TMP").
    pub parameter: String,
    /// Level description (e.g., "2 m above ground").
    pub level: String,
    /// Physical units (e.g., "K").
    pub units: String,
    /// Reference time (model run time).
    pub reference_time: DateTime<Utc>,
    /// Forecast hour.
    pub forecast_hour: u32,
    /// Full grid bounding box.
    pub bbox: BoundingBox,
    /// Grid dimensions (width, height).
    pub shape: (usize, usize),
    /// Chunk dimensions.
    pub chunk_shape: (usize, usize),
    /// Number of chunks (x, y).
    pub num_chunks: (usize, usize),
    /// Fill/missing value.
    pub fill_value: f32,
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

/// Spacing between adjacent grid points along one axis, given the distance from the first point
/// to the last and the number of points. `n` points span `n - 1` gaps.
pub fn point_spacing(extent: f64, n: usize) -> f64 {
    if n > 1 {
        extent / (n - 1) as f64
    } else {
        extent
    }
}

impl GridMetadata {
    /// Whether the columns go all the way round the globe: the last point sits one spacing short of
    /// the first plus 360 degrees (GFS 0..359.75 over 1440 columns), so a point between them lies
    /// between the last column and column 0, not outside the grid.
    pub fn wraps_longitude(&self) -> bool {
        let (res_x, _) = self.resolution();
        self.shape.0 > 1 && (self.bbox.width() + res_x - 360.0).abs() < res_x * 0.5
    }

    /// Calculate the grid resolution in degrees per point.
    ///
    /// The bbox runs from the first grid point to the last (GFS 0..359.75 x 90..-90 over
    /// 1440 x 721, MRMS -129.995..-60.005 over 7000 columns), and index 0 is the first point, so
    /// the spacing is the extent over `n - 1`. Dividing by `n` put every read up to a full cell
    /// off toward the far edge (15-20 km east and south for GFS over CONUS).
    pub fn resolution(&self) -> (f64, f64) {
        (
            point_spacing(self.bbox.width(), self.shape.0),
            point_spacing(self.bbox.height(), self.shape.1),
        )
    }

    /// Calculate how many chunks exist along each dimension.
    pub fn calculate_num_chunks(&self) -> (usize, usize) {
        let chunks_x = (self.shape.0 + self.chunk_shape.0 - 1) / self.chunk_shape.0;
        let chunks_y = (self.shape.1 + self.chunk_shape.1 - 1) / self.chunk_shape.1;
        (chunks_x, chunks_y)
    }

    /// Geographic coordinates of grid point `(col, row)` of a lat/lon grid.
    ///
    /// The bbox runs from the first grid point to the last (see [`Self::resolution`]), so point
    /// `col` is at `min_lon + col * res_x`. (This used to add half a spacing, the cell-edge
    /// reading of the bbox, which no reader of this crate uses.) Not meaningful for a projected
    /// grid, whose points are not on a lat/lon lattice.
    pub fn cell_to_coords(&self, col: usize, row: usize) -> (f64, f64) {
        let (res_x, res_y) = self.resolution();
        let lon = self.bbox.min_lon + col as f64 * res_x;
        let lat = match self.row_origin {
            RowOrigin::North => self.bbox.max_lat - row as f64 * res_y,
            RowOrigin::South => self.bbox.min_lat + row as f64 * res_y,
        };
        (lon, lat)
    }

    /// Convert geographic coordinates to grid cell indices.
    pub fn coords_to_cell(&self, lon: f64, lat: f64) -> Option<(usize, usize)> {
        if !self.bbox.contains(lon, lat) {
            return None;
        }

        let (res_x, res_y) = self.resolution();
        let col = ((lon - self.bbox.min_lon) / res_x).floor() as usize;
        let row = match self.row_origin {
            RowOrigin::North => ((self.bbox.max_lat - lat) / res_y).floor() as usize,
            RowOrigin::South => ((lat - self.bbox.min_lat) / res_y).floor() as usize,
        };

        if col < self.shape.0 && row < self.shape.1 {
            Some((col, row))
        } else {
            None
        }
    }
}

/// Interpolation method for grid resampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum InterpolationMethod {
    /// Nearest neighbor (preserves exact values).
    Nearest,
    /// Bilinear interpolation (smooth, slight value changes).
    #[default]
    Bilinear,
    /// Bicubic interpolation (smoothest, more compute).
    Cubic,
}

impl InterpolationMethod {
    /// Parse from string (case-insensitive).
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "nearest" => Self::Nearest,
            "cubic" | "bicubic" => Self::Cubic,
            _ => Self::Bilinear,
        }
    }
}

impl std::fmt::Display for InterpolationMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nearest => write!(f, "nearest"),
            Self::Bilinear => write!(f, "bilinear"),
            Self::Cubic => write!(f, "cubic"),
        }
    }
}

/// Statistics about the chunk cache.
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub memory_bytes: u64,
    pub evictions: u64,
}

impl CacheStats {
    /// Calculate the cache hit rate (0.0 - 1.0).
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_spacing_counts_gaps_between_points_not_points() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
        // GFS 0.25: 0..359.75 over 1440 columns, 90..-90 over 721 rows
        assert!(close(point_spacing(359.75, 1440), 0.25));
        assert!(close(point_spacing(180.0, 721), 0.25));
        // MRMS 0.01: -129.995..-60.005 over 7000 columns
        assert!(close(point_spacing(69.99, 7000), 0.01));
        // a single point has no spacing to speak of; do not divide by zero
        assert_eq!(point_spacing(0.0, 1), 0.0);
    }

    /// The pyramid of a grid with `bbox` over `shape` cells, `levels` deep, as the writer lays it
    /// out (each level half the one before, odd cells dropped)
    fn multiscale_of(
        bbox: BoundingBox,
        shape: (usize, usize),
        levels: u32,
        row_origin: RowOrigin,
        method: &str,
    ) -> MultiscaleMetadata {
        let mut level_shape = shape;
        let levels = (0..levels)
            .map(|level| {
                let scale = 2f64.powi(level as i32);
                if level > 0 {
                    level_shape = (level_shape.0 / 2, level_shape.1 / 2);
                }
                PyramidLevel::new(level, level.to_string(), level_shape, scale, (512, 512))
            })
            .collect();
        MultiscaleMetadata {
            name: "test_TEST".to_string(),
            axes: vec![],
            levels,
            downsample_method: method.to_string(),
            native_resolution: (
                point_spacing(bbox.width(), shape.0),
                point_spacing(bbox.height(), shape.1),
            ),
            bbox,
            row_origin,
            projection: ProjectionType::Geographic,
        }
    }

    fn assert_bbox_close(got: BoundingBox, want: BoundingBox, what: &str) {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(
            close(got.min_lon, want.min_lon)
                && close(got.min_lat, want.min_lat)
                && close(got.max_lon, want.max_lon)
                && close(got.max_lat, want.max_lat),
            "{what}: got {got:?}, want {want:?}"
        );
    }

    /// MRMS as it is ingested: 7000 x 3500 cells of 0.01 degrees, north up, pyramid to level 3.
    /// Level 2 averages 4 x 4 cells, so its cell 0 is centred 1.5 cells (0.015 degrees) in from
    /// the first cell of level 0 and its cells are 0.04 degrees apart. The bbox it used to get,
    /// level 0's, made them 69.99 / 1749 degrees apart.
    #[test]
    fn a_mrms_level_is_placed_where_its_cells_are_and_spaced_by_its_scale() {
        let bbox = BoundingBox::new(-129.995, 20.005, -60.005, 54.995);
        let ms = multiscale_of(bbox, (7000, 3500), 4, RowOrigin::North, "max");
        assert_eq!(
            ms.levels.iter().map(|l| l.shape).collect::<Vec<_>>(),
            [(7000, 3500), (3500, 1750), (1750, 875), (875, 437)]
        );

        // level 0 is the dataset's bbox itself, bit for bit
        assert_eq!(ms.level_bbox(&ms.levels[0]), Some(bbox));

        let at = |level: usize| ms.level_bbox(&ms.levels[level]).unwrap();
        // level 1: cell 0 holds cells 0 and 1, centred half a cell in; 3500 cells span 3499 gaps
        assert_bbox_close(
            at(1),
            BoundingBox::new(-129.99, 20.01, -60.01, 54.99),
            "level 1",
        );
        // level 2: 1.5 cells in; its last cell holds cells 6996..=6999, centred on 6997.5
        assert_bbox_close(
            at(2),
            BoundingBox::new(-129.98, 20.02, -60.02, 54.98),
            "level 2",
        );
        // level 3: 3.5 cells in; 437 rows of 8 leave the last 4 of 3500 rows out, so the last row
        // is centred on 3.5 + 436 * 8 cells from the first
        assert_bbox_close(
            at(3),
            BoundingBox::new(-129.96, 20.08, -60.04, 54.96),
            "level 3",
        );

        for (level, spacing) in [(1, 0.02), (2, 0.04), (3, 0.08)] {
            let meta = GridMetadata {
                model: "mrms".to_string(),
                parameter: "REFL".to_string(),
                level: "surface".to_string(),
                units: String::new(),
                reference_time: chrono::Utc::now(),
                forecast_hour: 0,
                bbox: at(level),
                shape: ms.levels[level].shape,
                chunk_shape: (512, 512),
                num_chunks: (1, 1),
                fill_value: f32::NAN,
                row_origin: RowOrigin::North,
                projection: ProjectionType::Geographic,
            };
            let (dx, dy) = meta.resolution();
            assert!(
                (dx - spacing).abs() < 1e-9 && (dy - spacing).abs() < 1e-9,
                "level {level}: {dx} x {dy}, want {spacing}"
            );
        }
    }

    /// GFS: 1440 x 721 cells of 0.25 degrees, 0 to 359.75 east and 90 to -90 south. An odd row
    /// count drops the last row (the south pole) from level 1.
    #[test]
    fn a_global_gfs_level_starts_east_of_zero_and_ends_before_the_pole() {
        let bbox = BoundingBox::new(0.0, -90.0, 359.75, 90.0);
        let ms = multiscale_of(bbox, (1440, 721), 3, RowOrigin::North, "mean");
        let at = |level: usize| ms.level_bbox(&ms.levels[level]).unwrap();
        assert_eq!(ms.levels[1].shape, (720, 360));
        // cell 0 of level 1 holds columns 0 and 1: centred on 0.125; cell 719 on 359.625
        assert_bbox_close(
            at(1),
            BoundingBox::new(0.125, -89.625, 359.625, 89.875),
            "level 1",
        );
        assert_bbox_close(
            at(2),
            BoundingBox::new(0.375, -89.375, 359.375, 89.625),
            "level 2",
        );
    }

    /// A level that picks a cell per block (category codes) holds the block's first cell, so it
    /// is not shifted by half a block
    #[test]
    fn a_nearest_level_is_centred_on_the_cell_it_picked() {
        let bbox = BoundingBox::new(-129.995, 20.005, -60.005, 54.995);
        let ms = multiscale_of(bbox, (7000, 3500), 3, RowOrigin::North, "nearest");
        let level_2 = ms.level_bbox(&ms.levels[2]).unwrap();
        // cell k holds cell 4k, so 1749 is 6996 cells (69.96 degrees) on; same rows
        assert_bbox_close(
            level_2,
            BoundingBox::new(-129.995, 20.035, -60.035, 54.995),
            "nearest level 2",
        );
    }

    /// A grid whose first row is the southern one counts rows from the south
    #[test]
    fn a_south_up_level_is_placed_from_the_south_edge() {
        let bbox = BoundingBox::new(10.0, 40.0, 19.0, 49.0);
        let ms = multiscale_of(bbox, (10, 10), 2, RowOrigin::South, "mean");
        // 10 cells of 1 degree; level 1 has 5 cells 2 degrees apart, the first centred on 0.5
        assert_bbox_close(
            ms.level_bbox(&ms.levels[1]).unwrap(),
            BoundingBox::new(10.5, 40.5, 18.5, 48.5),
            "south up level 1",
        );
    }

    #[test]
    fn a_level_cannot_be_placed_without_level_0() {
        let bbox = BoundingBox::new(0.0, 0.0, 9.0, 9.0);
        let mut ms = multiscale_of(bbox, (10, 10), 2, RowOrigin::North, "mean");
        let level_1 = ms.levels[1].clone();
        ms.levels.retain(|l| l.level != 0);
        assert_eq!(ms.level_bbox(&level_1), None);
    }

    #[test]
    fn region_and_grid_helpers_use_the_grid_point_convention() {
        // a 3 x 2 region read from a 1-degree lat/lon grid: points at lon 10, 11, 12; lat 50, 49
        let region = GridRegion::new(
            vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
            3,
            2,
            BoundingBox::new(10.0, 48.0, 13.0, 50.0),
            (1.0, 1.0),
        );
        assert_eq!((region.lon_of(0), region.lon_of(2)), (10.0, 12.0));
        assert_eq!(region.lat_of_north_up(1), 49.0);
        assert_eq!(region.get_at_coords(10.0, 50.0), Some(1.0));
        // nearest point, not the one to the west / north
        assert_eq!(region.get_at_coords(10.6, 50.0), Some(2.0));
        assert_eq!(region.get_at_coords(11.4, 49.4), Some(5.0));
        assert_eq!(region.get_at_coords(9.4, 50.0), None);
        assert_eq!(region.get_at_coords(12.6, 50.0), None);
        assert_eq!(region.get_at_coords(f64::NAN, 50.0), None);

        let grid = GridMetadata {
            model: "gfs".to_string(),
            parameter: "TMP".to_string(),
            level: "surface".to_string(),
            units: "K".to_string(),
            reference_time: Utc::now(),
            forecast_hour: 0,
            bbox: BoundingBox::new(0.0, -90.0, 359.75, 90.0),
            shape: (1440, 721),
            chunk_shape: (512, 512),
            num_chunks: (3, 2),
            fill_value: f32::NAN,
            row_origin: RowOrigin::North,
            projection: ProjectionType::Geographic,
        };
        assert_eq!(grid.cell_to_coords(0, 0), (0.0, 90.0));
        assert_eq!(grid.cell_to_coords(1439, 720), (359.75, -90.0));
    }

    #[test]
    fn test_bbox_intersects() {
        let a = BoundingBox::new(0.0, 0.0, 10.0, 10.0);
        let b = BoundingBox::new(5.0, 5.0, 15.0, 15.0);
        let c = BoundingBox::new(20.0, 20.0, 30.0, 30.0);

        assert!(a.intersects(&b));
        assert!(b.intersects(&a));
        assert!(!a.intersects(&c));
        assert!(!c.intersects(&a));
    }

    #[test]
    fn test_bbox_contains() {
        let bbox = BoundingBox::new(-100.0, 30.0, -90.0, 40.0);
        assert!(bbox.contains(-95.0, 35.0));
        assert!(!bbox.contains(-105.0, 35.0));
        assert!(!bbox.contains(-95.0, 45.0));
    }

    #[test]
    fn test_bbox_dimensions() {
        let bbox = BoundingBox::new(-100.0, 30.0, -90.0, 40.0);
        assert!((bbox.width() - 10.0).abs() < f64::EPSILON);
        assert!((bbox.height() - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_grid_region_get() {
        let data: Vec<f32> = (0..9).map(|i| i as f32).collect();
        let region = GridRegion::new(data, 3, 3, BoundingBox::new(0.0, 0.0, 3.0, 3.0), (1.0, 1.0));

        assert_eq!(region.get(0, 0), Some(0.0));
        assert_eq!(region.get(2, 2), Some(8.0));
        assert_eq!(region.get(1, 1), Some(4.0));
        assert_eq!(region.get(3, 0), None);
    }

    #[test]
    fn test_interpolation_method_from_str() {
        assert_eq!(
            InterpolationMethod::from_str("nearest"),
            InterpolationMethod::Nearest
        );
        assert_eq!(
            InterpolationMethod::from_str("BILINEAR"),
            InterpolationMethod::Bilinear
        );
        assert_eq!(
            InterpolationMethod::from_str("cubic"),
            InterpolationMethod::Cubic
        );
        assert_eq!(
            InterpolationMethod::from_str("bicubic"),
            InterpolationMethod::Cubic
        );
        assert_eq!(
            InterpolationMethod::from_str("invalid"),
            InterpolationMethod::Bilinear
        );
    }

    #[test]
    fn test_cache_stats_hit_rate() {
        let mut stats = CacheStats::default();
        assert!((stats.hit_rate() - 0.0).abs() < f64::EPSILON);

        stats.hits = 80;
        stats.misses = 20;
        assert!((stats.hit_rate() - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn test_bbox_crosses_dateline() {
        // Normal bbox - doesn't cross
        let normal = BoundingBox::new(-120.0, 30.0, -80.0, 50.0);
        assert!(!normal.crosses_dateline());

        // Alaska-style bbox - crosses (min > max)
        let alaska = BoundingBox::new(150.0, 40.0, -94.0, 72.0);
        assert!(alaska.crosses_dateline());

        // Pacific bbox centered on Date Line
        let pacific = BoundingBox::new(170.0, -10.0, -170.0, 10.0);
        assert!(pacific.crosses_dateline());
    }

    #[test]
    fn test_bbox_split_at_dateline() {
        // Normal bbox - no split
        let normal = BoundingBox::new(-120.0, 30.0, -80.0, 50.0);
        assert!(normal.split_at_dateline().is_none());

        // Alaska-style bbox - should split
        let alaska = BoundingBox::new(150.0, 40.0, -94.0, 72.0);
        let split = alaska.split_at_dateline();
        assert!(split.is_some());

        let (west, east) = split.unwrap();
        // West part: 150° to 180°
        assert!((west.min_lon - 150.0).abs() < 0.01);
        assert!((west.max_lon - 180.0).abs() < 0.01);
        // East part: -180° to -94°
        assert!((east.min_lon - (-180.0)).abs() < 0.01);
        assert!((east.max_lon - (-94.0)).abs() < 0.01);
        // Latitudes preserved
        assert!((west.min_lat - 40.0).abs() < 0.01);
        assert!((west.max_lat - 72.0).abs() < 0.01);
    }

    #[test]
    fn test_grid_region_stitch_horizontal() {
        // Create west region (2x3, covers 150° to 180°)
        let west_data: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let west = GridRegion::new(
            west_data,
            2,
            3,
            BoundingBox::new(150.0, 40.0, 180.0, 70.0),
            (15.0, 10.0),
        );

        // Create east region (2x3, covers -180° to -150°)
        let east_data: Vec<f32> = vec![7.0, 8.0, 9.0, 10.0, 11.0, 12.0];
        let east = GridRegion::new(
            east_data,
            2,
            3,
            BoundingBox::new(-180.0, 40.0, -150.0, 70.0),
            (15.0, 10.0),
        );

        let combined = GridRegion::stitch_horizontal(west, east).unwrap();

        // Check dimensions
        assert_eq!(combined.width, 4);
        assert_eq!(combined.height, 3);

        // Check data order (west then east for each row)
        assert_eq!(combined.data[0], 1.0); // row 0, col 0 (west)
        assert_eq!(combined.data[1], 2.0); // row 0, col 1 (west)
        assert_eq!(combined.data[2], 7.0); // row 0, col 2 (east)
        assert_eq!(combined.data[3], 8.0); // row 0, col 3 (east)
        assert_eq!(combined.data[4], 3.0); // row 1, col 0 (west)
        assert_eq!(combined.data[5], 4.0); // row 1, col 1 (west)
        assert_eq!(combined.data[6], 9.0); // row 1, col 2 (east)
        assert_eq!(combined.data[7], 10.0); // row 1, col 3 (east)
    }

    #[test]
    fn test_normalize_longitude() {
        assert!((BoundingBox::normalize_longitude(0.0) - 0.0).abs() < 0.01);
        assert!((BoundingBox::normalize_longitude(180.0) - 180.0).abs() < 0.01);
        assert!((BoundingBox::normalize_longitude(-180.0) - (-180.0)).abs() < 0.01);
        assert!((BoundingBox::normalize_longitude(270.0) - (-90.0)).abs() < 0.01);
        assert!((BoundingBox::normalize_longitude(-270.0) - 90.0).abs() < 0.01);
        assert!((BoundingBox::normalize_longitude(360.0) - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_uses_crossing_notation() {
        // Crossing notation: positive min_lon, negative max_lon
        let crossing = BoundingBox::new(140.0, 25.0, -125.0, 55.0);
        assert!(crossing.uses_crossing_notation());

        // Normal notation (no crossing)
        let normal = BoundingBox::new(-125.0, 25.0, -100.0, 55.0);
        assert!(!normal.uses_crossing_notation());

        // Extended notation (not crossing notation)
        let extended = BoundingBox::new(140.0, 25.0, 235.0, 55.0);
        assert!(!extended.uses_crossing_notation());

        // Both negative (not crossing)
        let both_neg = BoundingBox::new(-170.0, 25.0, -150.0, 55.0);
        assert!(!both_neg.uses_crossing_notation());
    }

    #[test]
    fn test_uses_extended_notation_dateline() {
        // Extended notation: 140° to 235° (where 235 = -125 + 360)
        let extended = BoundingBox::new(140.0, 25.0, 235.0, 55.0);
        assert!(extended.uses_extended_notation_dateline());

        // Normal notation (max_lon <= 180)
        let normal = BoundingBox::new(-125.0, 25.0, -100.0, 55.0);
        assert!(!normal.uses_extended_notation_dateline());

        // Crossing notation (not extended)
        let crossing = BoundingBox::new(140.0, 25.0, -125.0, 55.0);
        assert!(!crossing.uses_extended_notation_dateline());

        // Both sides > 180 (not typical dateline crossing pattern)
        let both_extended = BoundingBox::new(190.0, 25.0, 235.0, 55.0);
        assert!(!both_extended.uses_extended_notation_dateline());
    }

    #[test]
    fn test_normalize_to_grid_extended_notation() {
        let grid_bbox = BoundingBox::new(0.0, -90.0, 360.0, 90.0);

        // Extended notation: Japan (140°) to California (235° = -125° + 360°)
        // Should remain unchanged (both coords already in 0-360 range)
        let request = BoundingBox::new(140.0, 25.0, 235.0, 55.0);
        let normalized = request.normalize_to_grid(&grid_bbox);
        assert!((normalized.min_lon - 140.0).abs() < 0.01);
        assert!((normalized.max_lon - 235.0).abs() < 0.01);
    }

    #[test]
    fn test_normalize_to_grid_negative_max_lon() {
        let grid_bbox = BoundingBox::new(0.0, -90.0, 360.0, 90.0);

        // Crossing notation: 140° to -125° should convert max_lon to 235°
        let request = BoundingBox::new(140.0, 25.0, -125.0, 55.0);
        let normalized = request.normalize_to_grid(&grid_bbox);
        assert!((normalized.min_lon - 140.0).abs() < 0.01);
        assert!((normalized.max_lon - 235.0).abs() < 0.01); // -125 + 360 = 235
    }

    #[test]
    fn test_normalize_to_grid_both_negative() {
        let grid_bbox = BoundingBox::new(0.0, -90.0, 360.0, 90.0);

        // Both negative: -170° to -150° should convert to 190° to 210°
        let request = BoundingBox::new(-170.0, 25.0, -150.0, 55.0);
        let normalized = request.normalize_to_grid(&grid_bbox);
        assert!((normalized.min_lon - 190.0).abs() < 0.01); // -170 + 360 = 190
        assert!((normalized.max_lon - 210.0).abs() < 0.01); // -150 + 360 = 210
    }

    #[test]
    fn test_crosses_dateline_on_360_grid_scenarios() {
        let grid_bbox = BoundingBox::new(0.0, -90.0, 360.0, 90.0);

        // Scenario A: min_lon negative, max_lon positive
        // This becomes inverted after normalization (260 to 50)
        let scenario_a = BoundingBox::new(-100.0, 25.0, 50.0, 55.0);
        assert!(scenario_a.crosses_dateline_on_360_grid(&grid_bbox));

        // Extended notation: 140 to 235 - NOT inverted, contiguous on 0-360
        let extended = BoundingBox::new(140.0, 25.0, 235.0, 55.0);
        assert!(!extended.crosses_dateline_on_360_grid(&grid_bbox));

        // Crossing notation: 140 to -125 - has negative max but positive min
        // After normalize_to_grid it becomes 140 to 235, which is fine
        let crossing = BoundingBox::new(140.0, 25.0, -125.0, 55.0);
        assert!(!crossing.crosses_dateline_on_360_grid(&grid_bbox));

        // Normal bbox with both negative: -170 to -150
        // After normalization: 190 to 210 (not inverted)
        let both_neg = BoundingBox::new(-170.0, 25.0, -150.0, 55.0);
        assert!(!both_neg.crosses_dateline_on_360_grid(&grid_bbox));
    }
}

// ============================================================================
// Multi-Resolution Pyramid Types
// ============================================================================

/// Information about a single pyramid level.
///
/// Pyramid levels allow efficient access to data at different resolutions.
/// Level 0 is always the native (full) resolution, with subsequent levels
/// downsampled by factors of 2.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PyramidLevel {
    /// Level index (0 = native, 1 = 2x downsampled, 2 = 4x, etc.)
    pub level: u32,
    /// Path to this level's data relative to the group root (e.g., "0", "1")
    pub path: String,
    /// Grid dimensions at this level (width, height)
    pub shape: (usize, usize),
    /// Scale factor relative to native resolution (1.0, 2.0, 4.0, ...)
    pub scale: f64,
    /// Chunk dimensions at this level
    pub chunk_shape: (usize, usize),
}

impl PyramidLevel {
    /// Create a new pyramid level descriptor.
    pub fn new(
        level: u32,
        path: impl Into<String>,
        shape: (usize, usize),
        scale: f64,
        chunk_shape: (usize, usize),
    ) -> Self {
        Self {
            level,
            path: path.into(),
            shape,
            scale,
            chunk_shape,
        }
    }

    /// Calculate the resolution at this level given native resolution.
    pub fn resolution(&self, native_resolution: (f64, f64)) -> (f64, f64) {
        (
            native_resolution.0 * self.scale,
            native_resolution.1 * self.scale,
        )
    }

    /// Calculate how many chunks exist at this level.
    pub fn num_chunks(&self) -> (usize, usize) {
        let chunks_x = (self.shape.0 + self.chunk_shape.0 - 1) / self.chunk_shape.0;
        let chunks_y = (self.shape.1 + self.chunk_shape.1 - 1) / self.chunk_shape.1;
        (chunks_x, chunks_y)
    }
}

/// Axis information following Zarr multiscales convention.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxisInfo {
    /// Axis name (e.g., "x", "y")
    pub name: String,
    /// Axis type (e.g., "space", "time")
    #[serde(rename = "type")]
    pub axis_type: String,
    /// Physical unit (e.g., "degree", "meter")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl AxisInfo {
    /// Create a spatial axis with degree units.
    pub fn spatial_degrees(name: &str) -> Self {
        Self {
            name: name.to_string(),
            axis_type: "space".to_string(),
            unit: Some("degree".to_string()),
        }
    }
}

/// Metadata for a multi-resolution (pyramid) dataset.
///
/// This follows the Zarr multiscales convention for storing
/// resolution pyramids in a Zarr group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiscaleMetadata {
    /// Dataset name
    pub name: String,
    /// Axis descriptions
    pub axes: Vec<AxisInfo>,
    /// All pyramid levels, ordered from native (0) to coarsest
    pub levels: Vec<PyramidLevel>,
    /// Downsampling method used (for documentation/reproducibility)
    pub downsample_method: String,
    /// Native resolution in degrees (lon, lat)
    pub native_resolution: (f64, f64),
    /// Full extent bounding box
    pub bbox: BoundingBox,
    /// Which edge of the grid row 0 corresponds to.
    /// - `North`: Row 0 at max_lat (standard geographic grids like GFS)
    /// - `South`: Row 0 at min_lat (Lambert Conformal grids like HRRR, NDFD)
    #[serde(default)]
    pub row_origin: RowOrigin,
    /// The map projection type used by this grid.
    /// This determines how geographic coordinates map to grid indices.
    /// Important for Lambert Conformal (HRRR, NDFD), Polar Stereographic, etc.
    #[serde(default)]
    pub projection: ProjectionType,
}

impl MultiscaleMetadata {
    /// Get a specific pyramid level by index.
    pub fn get_level(&self, level: u32) -> Option<&PyramidLevel> {
        self.levels.iter().find(|l| l.level == level)
    }

    /// Get the native (level 0) metadata.
    pub fn native_level(&self) -> Option<&PyramidLevel> {
        self.get_level(0)
    }

    /// Get the coarsest (highest level number) pyramid level.
    pub fn coarsest_level(&self) -> Option<&PyramidLevel> {
        self.levels.iter().max_by_key(|l| l.level)
    }

    /// Find the optimal pyramid level for a given output size.
    ///
    /// Returns the coarsest level that still has sufficient resolution
    /// to render the requested bbox at the given output size.
    ///
    /// # Arguments
    /// * `bbox` - The geographic region being requested
    /// * `output_size` - The desired output dimensions (width, height)
    ///
    /// # Returns
    /// The pyramid level to use, or level 0 if no suitable level is found.
    pub fn optimal_level_for(&self, bbox: &BoundingBox, output_size: (usize, usize)) -> u32 {
        // Calculate how many native pixels would cover this bbox
        let native_pixels_x = (bbox.width() / self.native_resolution.0).ceil() as usize;
        let native_pixels_y = (bbox.height() / self.native_resolution.1).ceil() as usize;

        // Find the coarsest level where the level's pixels >= output_size
        // Iterate from coarsest to finest to find the coarsest acceptable level
        for level in self.levels.iter().rev() {
            let level_pixels_x = (native_pixels_x as f64 / level.scale).ceil() as usize;
            let level_pixels_y = (native_pixels_y as f64 / level.scale).ceil() as usize;

            // This level is acceptable if it has at least as many pixels as output
            if level_pixels_x >= output_size.0 && level_pixels_y >= output_size.1 {
                return level.level;
            }
        }

        // Fall back to native resolution
        0
    }

    /// Whether the levels were downsampled by picking a cell from each block (category codes)
    /// rather than combining it (mean, max).
    pub fn uses_nearest(&self) -> bool {
        self.downsample_method.eq_ignore_ascii_case("nearest")
    }

    /// Get the number of pyramid levels.
    pub fn num_levels(&self) -> usize {
        self.levels.len()
    }

    /// The extent of a pyramid level of a lat/lon grid, as the first-to-last cell-centre bbox that
    /// level 0 has (see [`GridMetadata::resolution`]), so a level can be read with the same
    /// arithmetic as level 0. `None` when the metadata has no level 0 to place `level` against.
    ///
    /// Downsampling takes blocks of `scale` x `scale` level-0 cells starting at cell 0 (see
    /// [`crate::downsample::downsample_2x`]), so a level's cell `k` holds level-0 cells
    /// `k * scale ..= k * scale + scale - 1` and is centred on level-0 cell
    /// `k * scale + (scale - 1) / 2`: its spacing is `scale` times level 0's, and its first centre
    /// lies `(scale - 1) / 2` level-0 spacings in from level 0's first (half a cell at level 1,
    /// 1.5 at level 2). Reusing level 0's bbox with the level's smaller shape gave a spacing of
    /// extent / (cells - 1) (MRMS level 2: 69.99 / 1749 degrees, not 0.04) and put every cell away
    /// from where its data is. Blocks that do not fill (the last `n % scale` cells of an odd-sized
    /// grid) are dropped, so the last centre is `(cells - 1) * scale` past the first, not at
    /// level 0's last.
    ///
    /// A level downsampled by picking a cell (`nearest`, for category codes) holds the top-left
    /// cell of each block, so it is centred on level-0 cell `k * scale` and its first centre is
    /// level 0's.
    ///
    /// Level 0 is the metadata's own bbox, untouched. This is for lat/lon grids: a projected
    /// level is placed by index instead (see [`crate::window::level_index`]).
    pub fn level_bbox(&self, level: &PyramidLevel) -> Option<BoundingBox> {
        let native = self.native_level()?;
        if level.scale <= 1.0 {
            return Some(self.bbox);
        }
        let (native_dx, native_dy) = (
            point_spacing(self.bbox.width(), native.shape.0),
            point_spacing(self.bbox.height(), native.shape.1),
        );

        // Level-0 cells from level 0's first centre to this level's first, and to its last
        let first = if self.uses_nearest() {
            0.0
        } else {
            (level.scale - 1.0) / 2.0
        };
        let last = |cells: usize| first + cells.saturating_sub(1) as f64 * level.scale;
        let (first_x, last_x) = (first * native_dx, last(level.shape.0) * native_dx);
        let (first_y, last_y) = (first * native_dy, last(level.shape.1) * native_dy);

        Some(match self.row_origin {
            RowOrigin::North => BoundingBox::new(
                self.bbox.min_lon + first_x,
                self.bbox.max_lat - last_y,
                self.bbox.min_lon + last_x,
                self.bbox.max_lat - first_y,
            ),
            RowOrigin::South => BoundingBox::new(
                self.bbox.min_lon + first_x,
                self.bbox.min_lat + first_y,
                self.bbox.min_lon + last_x,
                self.bbox.min_lat + last_y,
            ),
        })
    }
}
