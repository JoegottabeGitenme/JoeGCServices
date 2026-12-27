//! Query parameter parsing for EDR endpoints.
//!
//! This module handles parsing and validation of query parameters
//! for EDR data queries (position, area, cube, etc.).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors that can occur when parsing coordinates.
#[derive(Debug, Error, PartialEq)]
pub enum CoordinateParseError {
    /// Invalid WKT format.
    #[error("Invalid WKT format: {0}")]
    InvalidWkt(String),

    /// Invalid coordinate value.
    #[error("Invalid coordinate value: {0}")]
    InvalidCoordinate(String),

    /// Missing required coordinate.
    #[error("Missing required coordinate: {0}")]
    MissingCoordinate(String),

    /// Coordinate out of valid range.
    #[error("Coordinate out of range: {0}")]
    OutOfRange(String),
}

/// Parsed position query parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PositionQuery {
    /// Longitude.
    pub lon: f64,

    /// Latitude.
    pub lat: f64,

    /// Requested vertical level(s).
    pub z: Option<Vec<f64>>,

    /// Requested datetime or range.
    pub datetime: Option<DateTimeQuery>,

    /// Requested parameter names.
    pub parameter_names: Option<Vec<String>>,

    /// Coordinate reference system.
    pub crs: Option<String>,

    /// Output format.
    pub format: Option<String>,
}

/// Result of parsing position coordinates - can be single point or multiple points.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedCoords {
    /// Single point (lon, lat).
    Single(f64, f64),
    /// Multiple points.
    Multi(Vec<(f64, f64)>),
}

impl PositionQuery {
    /// Parse a WKT POINT or MULTIPOINT string.
    ///
    /// Accepts formats:
    /// - `POINT(lon lat)`
    /// - `POINT (lon lat)` (with space)
    /// - `MULTIPOINT((lon1 lat1),(lon2 lat2))`
    /// - Just `lon,lat`
    ///
    /// Returns ParsedCoords to handle both single and multi-point cases.
    pub fn parse_coords_multi(coords: &str) -> Result<ParsedCoords, CoordinateParseError> {
        let coords = coords.trim();
        let upper = coords.to_uppercase();

        // Try WKT MULTIPOINT format first
        if upper.starts_with("MULTIPOINT") {
            let points = Self::parse_wkt_multipoint(coords)?;
            return Ok(ParsedCoords::Multi(points));
        }

        // Try WKT POINT format
        if upper.starts_with("POINT") {
            let (lon, lat) = Self::parse_wkt_point(coords)?;
            return Ok(ParsedCoords::Single(lon, lat));
        }

        // Try simple lon,lat format
        if coords.contains(',') {
            let (lon, lat) = Self::parse_simple_coords(coords)?;
            return Ok(ParsedCoords::Single(lon, lat));
        }

        Err(CoordinateParseError::InvalidWkt(
            "Expected POINT(lon lat), MULTIPOINT((lon1 lat1),(lon2 lat2)), or lon,lat format"
                .to_string(),
        ))
    }

    /// Parse a WKT POINT string into a PositionQuery.
    ///
    /// Accepts formats:
    /// - `POINT(lon lat)`
    /// - `POINT (lon lat)` (with space)
    /// - Just `lon,lat`
    pub fn parse_coords(coords: &str) -> Result<(f64, f64), CoordinateParseError> {
        let coords = coords.trim();

        // Try WKT POINT format
        if coords.to_uppercase().starts_with("POINT") {
            return Self::parse_wkt_point(coords);
        }

        // Try simple lon,lat format
        if coords.contains(',') {
            return Self::parse_simple_coords(coords);
        }

        Err(CoordinateParseError::InvalidWkt(
            "Expected POINT(lon lat) or lon,lat format".to_string(),
        ))
    }

    /// Parse a WKT MULTIPOINT string.
    ///
    /// Accepts format: `MULTIPOINT((lon1 lat1),(lon2 lat2),...)`
    fn parse_wkt_multipoint(wkt: &str) -> Result<Vec<(f64, f64)>, CoordinateParseError> {
        // Find the outer parentheses
        let start = wkt.find('(').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parenthesis".to_string())
        })?;
        let end = wkt.rfind(')').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parenthesis".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        let inner = &wkt[start + 1..end].trim();

        // Parse each point - they are enclosed in parentheses and separated by commas
        // Format: (lon1 lat1),(lon2 lat2)
        let mut points = Vec::new();
        let mut depth = 0;
        let mut current_point = String::new();

        for ch in inner.chars() {
            match ch {
                '(' => {
                    depth += 1;
                    if depth > 1 {
                        current_point.push(ch);
                    }
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        // End of a point
                        let coords = current_point.trim();
                        if !coords.is_empty() {
                            let parts: Vec<&str> = coords.split_whitespace().collect();
                            if parts.len() != 2 {
                                return Err(CoordinateParseError::InvalidWkt(format!(
                                    "Expected 'lon lat' format, got '{}'",
                                    coords
                                )));
                            }
                            let lon: f64 = parts[0].parse().map_err(|_| {
                                CoordinateParseError::InvalidCoordinate(parts[0].to_string())
                            })?;
                            let lat: f64 = parts[1].parse().map_err(|_| {
                                CoordinateParseError::InvalidCoordinate(parts[1].to_string())
                            })?;
                            let (norm_lon, norm_lat) =
                                Self::validate_and_normalize_coordinates(lon, lat)?;
                            points.push((norm_lon, norm_lat));
                        }
                        current_point.clear();
                    } else {
                        current_point.push(ch);
                    }
                }
                ',' if depth == 0 => {
                    // Skip comma between points
                }
                _ => {
                    if depth > 0 {
                        current_point.push(ch);
                    }
                }
            }
        }

        if points.is_empty() {
            return Err(CoordinateParseError::InvalidWkt(
                "MULTIPOINT must contain at least one point".to_string(),
            ));
        }

        Ok(points)
    }

    fn parse_wkt_point(wkt: &str) -> Result<(f64, f64), CoordinateParseError> {
        // Find the parentheses
        let start = wkt.find('(').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parenthesis".to_string())
        })?;
        let end = wkt.find(')').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parenthesis".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        let coords_str = &wkt[start + 1..end].trim();

        // Split by space
        let parts: Vec<&str> = coords_str.split_whitespace().collect();
        if parts.len() != 2 {
            return Err(CoordinateParseError::InvalidWkt(format!(
                "Expected 2 coordinates, got {}",
                parts.len()
            )));
        }

        let lon: f64 = parts[0]
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;

        let lat: f64 = parts[1]
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;

        // Validate and normalize coordinates
        Self::validate_and_normalize_coordinates(lon, lat)
    }

    fn parse_simple_coords(coords: &str) -> Result<(f64, f64), CoordinateParseError> {
        let parts: Vec<&str> = coords.split(',').collect();
        if parts.len() != 2 {
            return Err(CoordinateParseError::InvalidWkt(format!(
                "Expected lon,lat format, got {} parts",
                parts.len()
            )));
        }

        let lon: f64 = parts[0]
            .trim()
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;

        let lat: f64 = parts[1]
            .trim()
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;

        // Validate and normalize coordinates
        Self::validate_and_normalize_coordinates(lon, lat)
    }

    /// Normalize longitude to [-180, 180] range.
    ///
    /// This handles coordinates that wrap around the antimeridian,
    /// e.g., 180.5 becomes -179.5, -181.0 becomes 179.0.
    fn normalize_longitude(lon: f64) -> f64 {
        let mut normalized = lon % 360.0;
        if normalized > 180.0 {
            normalized -= 360.0;
        } else if normalized < -180.0 {
            normalized += 360.0;
        }
        normalized
    }

    /// Validate and normalize coordinates.
    ///
    /// Longitude is normalized to [-180, 180] range (wrapping around).
    /// Latitude must be in [-90, 90] range (no normalization possible).
    ///
    /// Returns the normalized (lon, lat) coordinates.
    fn validate_and_normalize_coordinates(
        lon: f64,
        lat: f64,
    ) -> Result<(f64, f64), CoordinateParseError> {
        // `f64::from_str` accepts "NaN", "inf" and "infinity". A NaN latitude fails the range
        // test below, but a non-finite longitude went through (`inf % 360` is NaN) and on to the
        // grid readers and the area / radius limits, which NaN compares false against.
        if !lon.is_finite() || !lat.is_finite() {
            return Err(CoordinateParseError::OutOfRange(format!(
                "Coordinates must be finite numbers, got longitude {} latitude {}",
                lon, lat
            )));
        }

        // Latitude cannot be normalized - must be in valid range
        if !(-90.0..=90.0).contains(&lat) {
            return Err(CoordinateParseError::OutOfRange(format!(
                "Latitude {} is out of range [-90, 90]",
                lat
            )));
        }

        // Normalize longitude to [-180, 180]
        let normalized_lon = Self::normalize_longitude(lon);

        Ok((normalized_lon, lat))
    }

    /// Validate polygon coordinates with extended longitude range.
    ///
    /// For polygon vertices, we accept longitudes in [-360, 360] without normalization
    /// to support antimeridian-crossing polygons. The extra range allows polygons to
    /// be specified continuously across the antimeridian (e.g., 179 to 181 instead
    /// of 179 to -179).
    fn validate_polygon_coordinates(
        lon: f64,
        lat: f64,
    ) -> Result<(f64, f64), CoordinateParseError> {
        // Extended longitude range for polygon vertices
        if !(-360.0..=360.0).contains(&lon) {
            return Err(CoordinateParseError::OutOfRange(format!(
                "Longitude {} is out of range [-360, 360]",
                lon
            )));
        }

        // Latitude must still be in valid range
        if !(-90.0..=90.0).contains(&lat) {
            return Err(CoordinateParseError::OutOfRange(format!(
                "Latitude {} is out of range [-90, 90]",
                lat
            )));
        }

        Ok((lon, lat))
    }

    /// Parse vertical level parameter into the levels it names.
    ///
    /// Accepts formats:
    /// - Single value: `850`
    /// - Multiple values: `850,700,500`
    /// - Repeating interval: `R5/100/50` = 5 levels at 50 unit intervals starting at 100
    ///   (100, 150, 200, 250, 300)
    /// - Range: `100/550`. A range is "all data between levels 100 and 550" (19-086r6
    ///   /req/edr/z-definition), which only the collection's own levels can answer: use
    ///   [`PositionQuery::parse_z_query`] and expand [`ZQuery::Range`] against them. This
    ///   function keeps returning the two bounds for callers that have not been moved yet.
    pub fn parse_z(z_param: &str) -> Result<Vec<f64>, CoordinateParseError> {
        Ok(match Self::parse_z_query(z_param)? {
            ZQuery::Levels(levels) => levels,
            // the two bounds, in the order they were written (as before)
            ZQuery::Range { .. } => z_param
                .split('/')
                .filter_map(|bound| bound.trim().parse().ok())
                .collect(),
        })
    }

    /// Parse vertical level parameter, keeping a range (`min/max`) apart from a list of levels.
    /// See [`PositionQuery::parse_z`] for the forms. Every level is a finite number (`NaN` and
    /// `inf` parse as `f64` but are not levels).
    pub fn parse_z_query(z_param: &str) -> Result<ZQuery, CoordinateParseError> {
        let query = Self::parse_z_forms(z_param)?;
        let finite = match &query {
            ZQuery::Levels(levels) => levels.iter().all(|z| z.is_finite()),
            ZQuery::Range { min, max } => min.is_finite() && max.is_finite(),
        };
        if !finite {
            return Err(CoordinateParseError::OutOfRange(format!(
                "z values must be finite numbers, got '{}'",
                z_param.trim()
            )));
        }
        Ok(query)
    }

    fn parse_z_forms(z_param: &str) -> Result<ZQuery, CoordinateParseError> {
        let z_param = z_param.trim();

        // Check for recurring interval format: R{count}/{min}/{increment}
        if z_param.starts_with('R') || z_param.starts_with('r') {
            return Self::parse_z_recurring(&z_param[1..]).map(ZQuery::Levels);
        }

        // Check for range format
        if z_param.contains('/') {
            let parts: Vec<&str> = z_param.split('/').collect();
            if parts.len() != 2 {
                return Err(CoordinateParseError::InvalidWkt(
                    "Invalid z range format, expected min/max".to_string(),
                ));
            }

            let from: f64 = parts[0]
                .trim()
                .parse()
                .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;
            let to: f64 = parts[1]
                .trim()
                .parse()
                .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;

            // either order: pressure levels are often written top-down (1000/250)
            return Ok(ZQuery::Range {
                min: from.min(to),
                max: from.max(to),
            });
        }

        // Check for multiple values
        if z_param.contains(',') {
            let values: Result<Vec<f64>, _> = z_param
                .split(',')
                .map(|s| {
                    s.trim()
                        .parse::<f64>()
                        .map_err(|_| CoordinateParseError::InvalidCoordinate(s.to_string()))
                })
                .collect();
            return values.map(ZQuery::Levels);
        }

        // Single value
        let value: f64 = z_param
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(z_param.to_string()))?;

        Ok(ZQuery::Levels(vec![value]))
    }

    /// Parse repeating z interval format: {count}/{min}/{increment}
    /// Example: "5/100/50" -> [100, 150, 200, 250, 300]
    ///
    /// 19-086r6 /req/edr/z-definition: `"R" number-of-intervals "/" min-level "/"
    /// height-to-increment-by`; `R20/100/50` is "20 levels at 50 unit intervals starting at
    /// level 100". The increment is ADDED (a negative one counts down).
    fn parse_z_recurring(s: &str) -> Result<Vec<f64>, CoordinateParseError> {
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() != 3 {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid recurring z format, expected R{count}/{min}/{increment}".to_string(),
            ));
        }

        let count: usize = parts[0]
            .trim()
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;
        let start: f64 = parts[1]
            .trim()
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;
        let increment: f64 = parts[2]
            .trim()
            .parse()
            .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[2].to_string()))?;

        if count == 0 || count > 100 {
            return Err(CoordinateParseError::OutOfRange(
                "Recurring count must be between 1 and 100".to_string(),
            ));
        }

        // Generate the levels: min, min+increment, min+2*increment, etc.
        let levels: Vec<f64> = (0..count).map(|i| start + (i as f64 * increment)).collect();

        Ok(levels)
    }

    /// Parse parameter-name query parameter.
    pub fn parse_parameter_names(param: &str) -> Vec<String> {
        param
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// A number that is a number: `f64::from_str` also accepts `NaN`, `inf` and `infinity`, none of
/// which is a coordinate, a level or a distance.
fn parse_finite(s: &str) -> Result<f64, CoordinateParseError> {
    match s.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => Err(CoordinateParseError::InvalidCoordinate(s.to_string())),
    }
}

/// What a `z` parameter asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum ZQuery {
    /// These levels: a single value, a list, or a repeating interval written out
    Levels(Vec<f64>),
    /// All the levels the collection has between `min` and `max`, both included
    Range { min: f64, max: f64 },
}

/// Datetime query specification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum DateTimeQuery {
    /// A specific instant.
    Instant(String),

    /// Multiple specific instants (comma-separated list).
    List(Vec<String>),

    /// An interval with start and end.
    Interval {
        start: Option<String>,
        end: Option<String>,
    },
}

impl DateTimeQuery {
    /// Check one instant of a `datetime` value and return it as an RFC 3339 string every
    /// consumer can parse.
    ///
    /// RFC 3339 is kept exactly as given. Two looser forms are accepted and made explicit, so
    /// that what was validated is what gets honoured (they used to pass validation and then be
    /// unparseable downstream: an interval bound silently became "unbounded", an instant
    /// became "no datetime at all"):
    /// - `YYYY-MM-DDTHH:MM:SS` (no zone) is UTC: `Z` is appended;
    /// - `YYYY-MM-DD` is the start of that day (`T00:00:00Z`), or its last second
    ///   (`T23:59:59Z`) when it is the END of an interval, so `2024-12-29/2024-12-29` is that
    ///   day.
    ///
    /// `..` is not an instant: it only means something as one side of an interval, which
    /// [`DateTimeQuery::parse`] handles before calling this.
    fn normalize_datetime(dt: &str, interval_end: bool) -> Result<String, CoordinateParseError> {
        // RFC 3339 (ISO 8601 subset)
        if chrono::DateTime::parse_from_rfc3339(dt).is_ok() {
            return Ok(dt.to_string());
        }

        // Without timezone (common format): UTC
        if chrono::NaiveDateTime::parse_from_str(dt, "%Y-%m-%dT%H:%M:%S").is_ok() {
            return Ok(format!("{dt}Z"));
        }

        // Date only
        if chrono::NaiveDate::parse_from_str(dt, "%Y-%m-%d").is_ok() {
            return Ok(if interval_end {
                format!("{dt}T23:59:59Z")
            } else {
                format!("{dt}T00:00:00Z")
            });
        }

        Err(CoordinateParseError::InvalidWkt(format!(
            "Invalid datetime format '{}'. Expected ISO 8601 format (e.g., 2024-12-29T12:00:00Z)",
            dt
        )))
    }

    fn to_utc(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&chrono::Utc))
    }

    /// Parse a datetime parameter.
    ///
    /// Accepts formats:
    /// - Instant: `2024-12-29T12:00:00Z`
    /// - List: `2024-12-29T12:00:00Z,2024-12-29T13:00:00Z,2024-12-29T14:00:00Z`
    /// - Interval: `2024-12-29T00:00:00Z/2024-12-29T23:59:59Z`
    /// - Open start: `../2024-12-29T23:59:59Z`
    /// - Open end: `2024-12-29T00:00:00Z/..`
    ///
    /// Every instant held by the result is RFC 3339 (see `normalize_datetime` for the two
    /// looser forms that are accepted). An interval whose start is after its end, and a `..`
    /// that is not one side of an interval, are errors.
    pub fn parse(datetime: &str) -> Result<Self, CoordinateParseError> {
        let datetime = datetime.trim();

        // Check for interval format first (contains / but not as part of a comma list)
        if datetime.contains('/') && !datetime.contains(',') {
            let parts: Vec<&str> = datetime.split('/').collect();
            if parts.len() != 2 {
                return Err(CoordinateParseError::InvalidWkt(
                    "Invalid datetime interval format".to_string(),
                ));
            }

            let start = if parts[0] == ".." {
                None
            } else {
                Some(Self::normalize_datetime(parts[0], false)?)
            };

            let end = if parts[1] == ".." {
                None
            } else {
                Some(Self::normalize_datetime(parts[1], true)?)
            };

            if let (Some(s), Some(e)) = (
                start.as_deref().and_then(Self::to_utc),
                end.as_deref().and_then(Self::to_utc),
            ) {
                if s > e {
                    return Err(CoordinateParseError::InvalidWkt(format!(
                        "Invalid datetime interval '{}': the start is after the end",
                        datetime
                    )));
                }
            }

            return Ok(DateTimeQuery::Interval { start, end });
        }

        // Check for comma-separated list
        if datetime.contains(',') {
            let times = datetime
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| Self::normalize_datetime(t, false))
                .collect::<Result<Vec<String>, _>>()?;

            if times.is_empty() {
                return Err(CoordinateParseError::InvalidWkt(
                    "Invalid datetime: empty list".to_string(),
                ));
            }

            if times.len() == 1 {
                return Ok(DateTimeQuery::Instant(times.into_iter().next().unwrap()));
            }

            return Ok(DateTimeQuery::List(times));
        }

        // Single instant
        Ok(DateTimeQuery::Instant(Self::normalize_datetime(
            datetime, false,
        )?))
    }

    /// Get all datetime values as a vector of strings.
    ///
    /// For instants, returns a single-element vector.
    /// For lists, returns all values.
    /// For intervals, returns start and end (if present).
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            DateTimeQuery::Instant(s) => vec![s.clone()],
            DateTimeQuery::List(list) => list.clone(),
            DateTimeQuery::Interval { start, end } => {
                let mut result = Vec::new();
                if let Some(s) = start {
                    result.push(s.clone());
                }
                if let Some(e) = end {
                    result.push(e.clone());
                }
                result
            }
        }
    }

    /// Check if this query contains multiple time values.
    pub fn is_multi_time(&self) -> bool {
        match self {
            DateTimeQuery::Instant(_) => false,
            DateTimeQuery::List(list) => list.len() > 1,
            DateTimeQuery::Interval { .. } => true,
        }
    }

    /// Get the number of discrete time values.
    ///
    /// For intervals, this returns 2 (start and end) - actual resolution
    /// depends on the collection's temporal resolution.
    pub fn len(&self) -> usize {
        match self {
            DateTimeQuery::Instant(_) => 1,
            DateTimeQuery::List(list) => list.len(),
            DateTimeQuery::Interval { start, end } => {
                (start.is_some() as usize) + (end.is_some() as usize)
            }
        }
    }

    /// Check if the datetime query is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Expand an interval query against available times.
    ///
    /// For open-ended intervals (e.g., `2024-01-01/..` or `../2024-12-31`),
    /// this resolves them to concrete time values from the provided list.
    ///
    /// Returns a list of time strings that fall within the interval.
    pub fn expand_against_available_times(&self, available_times: &[String]) -> Vec<String> {
        match self {
            DateTimeQuery::Instant(s) => vec![s.clone()],
            DateTimeQuery::List(list) => list.clone(),
            DateTimeQuery::Interval { start, end } => {
                // Filter available times to those within the interval
                let start_bound = start.as_ref().and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                });
                let end_bound = end.as_ref().and_then(|e| {
                    chrono::DateTime::parse_from_rfc3339(e)
                        .ok()
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                });

                available_times
                    .iter()
                    .filter(|t| {
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
                            let dt_utc = dt.with_timezone(&chrono::Utc);
                            let after_start = start_bound.map_or(true, |s| dt_utc >= s);
                            let before_end = end_bound.map_or(true, |e| dt_utc <= e);
                            after_start && before_end
                        } else {
                            false
                        }
                    })
                    .cloned()
                    .collect()
            }
        }
    }

    /// Check if this is an interval query (with potential open ends).
    pub fn is_interval(&self) -> bool {
        matches!(self, DateTimeQuery::Interval { .. })
    }

    /// Check if this interval has an open end (no end bound).
    pub fn has_open_end(&self) -> bool {
        matches!(self, DateTimeQuery::Interval { end: None, .. })
    }

    /// Check if this interval has an open start (no start bound).
    pub fn has_open_start(&self) -> bool {
        matches!(self, DateTimeQuery::Interval { start: None, .. })
    }
}

/// Temporal interpolation method for queries requesting times between available data points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TemporalInterpolationMethod {
    /// No interpolation - only return data at exact available times (default).
    #[default]
    None,

    /// Nearest neighbor - return data from the closest available time.
    Nearest,

    /// Linear interpolation - interpolate linearly between bracketing times.
    Linear,
}

impl TemporalInterpolationMethod {
    /// Parse interpolation method from query parameter string.
    pub fn parse(s: &str) -> Result<Self, CoordinateParseError> {
        match s.trim().to_lowercase().as_str() {
            "none" => Ok(Self::None),
            "nearest" => Ok(Self::Nearest),
            "linear" => Ok(Self::Linear),
            _ => Err(CoordinateParseError::InvalidWkt(format!(
                "Invalid interpolation method '{}'. Expected one of: none, nearest, linear",
                s
            ))),
        }
    }

    /// Check if this method requires interpolation (i.e., not None).
    pub fn requires_interpolation(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Bounding box query parameters (for area/cube queries).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BboxQuery {
    /// Western longitude.
    pub west: f64,

    /// Southern latitude.
    pub south: f64,

    /// Eastern longitude.
    pub east: f64,

    /// Northern latitude.
    pub north: f64,
}

/// Area query parameters (polygon-based spatial query).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AreaQuery {
    /// Polygon coordinates as a ring of (lon, lat) points.
    /// The first and last point should be the same to close the ring.
    pub polygon: Vec<(f64, f64)>,

    /// Requested vertical level(s).
    pub z: Option<Vec<f64>>,

    /// Requested datetime or range.
    pub datetime: Option<DateTimeQuery>,

    /// Requested parameter names.
    pub parameter_names: Option<Vec<String>>,

    /// Coordinate reference system.
    pub crs: Option<String>,
}

/// Result of parsing polygon coordinates - can be single polygon or multiple polygons.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedPolygons {
    /// Single polygon (ring of points).
    Single(Vec<(f64, f64)>),
    /// Multiple polygons.
    Multi(Vec<Vec<(f64, f64)>>),
}

impl AreaQuery {
    /// Parse a WKT POLYGON or MULTIPOLYGON string.
    ///
    /// Accepts formats:
    /// - `POLYGON((lon1 lat1, lon2 lat2, lon3 lat3, lon1 lat1))`
    /// - `MULTIPOLYGON(((ring1)),((ring2)))`
    ///
    /// Returns ParsedPolygons to handle both cases.
    pub fn parse_polygon_multi(coords: &str) -> Result<ParsedPolygons, CoordinateParseError> {
        let coords = coords.trim();
        let upper = coords.to_uppercase();

        if upper.starts_with("MULTIPOLYGON") {
            let polygons = Self::parse_wkt_multipolygon(coords)?;
            return Ok(ParsedPolygons::Multi(polygons));
        }

        if upper.starts_with("POLYGON") {
            let polygon = Self::parse_polygon(coords)?;
            return Ok(ParsedPolygons::Single(polygon));
        }

        Err(CoordinateParseError::InvalidWkt(
            "Expected POLYGON or MULTIPOLYGON format".to_string(),
        ))
    }

    /// Parse a WKT POLYGON string.
    ///
    /// Accepts format: `POLYGON((lon1 lat1, lon2 lat2, lon3 lat3, lon1 lat1))`
    pub fn parse_polygon(coords: &str) -> Result<Vec<(f64, f64)>, CoordinateParseError> {
        let coords = coords.trim();
        let upper = coords.to_uppercase();

        if !upper.starts_with("POLYGON") {
            return Err(CoordinateParseError::InvalidWkt(
                "Expected POLYGON format".to_string(),
            ));
        }

        // Find the outer parentheses
        let start = coords.find("((").ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parentheses".to_string())
        })?;
        let end = coords.rfind("))").ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parentheses".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        // Extract the coordinate string (inside the double parens)
        let coords_str = &coords[start + 2..end].trim();

        Self::parse_ring(coords_str)
    }

    /// Parse a single polygon ring from coordinate string.
    ///
    /// For polygons, we use extended longitude validation to allow antimeridian-crossing
    /// polygons. Coordinates in the range [-360, 360] are accepted without normalization
    /// to preserve the geometric relationship between adjacent vertices.
    fn parse_ring(coords_str: &str) -> Result<Vec<(f64, f64)>, CoordinateParseError> {
        // Split by comma to get individual coordinate pairs
        let points: Result<Vec<(f64, f64)>, _> = coords_str
            .split(',')
            .map(|pair| {
                let pair = pair.trim();
                let parts: Vec<&str> = pair.split_whitespace().collect();
                if parts.len() != 2 {
                    return Err(CoordinateParseError::InvalidWkt(format!(
                        "Expected 'lon lat' format, got '{}'",
                        pair
                    )));
                }

                let lon: f64 = parts[0]
                    .parse()
                    .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;
                let lat: f64 = parts[1]
                    .parse()
                    .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;

                // For polygons, allow extended longitude range for antimeridian crossing
                // Accept [-360, 360] without normalization to preserve geometry
                PositionQuery::validate_polygon_coordinates(lon, lat)
            })
            .collect();

        let points = points?;

        if points.len() < 4 {
            return Err(CoordinateParseError::InvalidWkt(
                "Polygon must have at least 4 points (including closing point)".to_string(),
            ));
        }

        Ok(points)
    }

    /// Parse a WKT MULTIPOLYGON string.
    ///
    /// Accepts format: `MULTIPOLYGON(((ring1)),((ring2)))`
    fn parse_wkt_multipolygon(coords: &str) -> Result<Vec<Vec<(f64, f64)>>, CoordinateParseError> {
        // Find content after MULTIPOLYGON
        let start = coords.find('(').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parenthesis".to_string())
        })?;
        let end = coords.rfind(')').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parenthesis".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        let inner = &coords[start + 1..end];

        // Parse each polygon - they are enclosed in double parentheses
        // Format: ((ring1)),((ring2))
        let mut polygons = Vec::new();
        let mut depth = 0;
        let mut current_polygon = String::new();

        for ch in inner.chars() {
            match ch {
                '(' => {
                    depth += 1;
                    if depth > 1 {
                        current_polygon.push(ch);
                    }
                }
                ')' => {
                    depth -= 1;
                    if depth == 1 {
                        // End of a polygon's ring
                        let ring_str = current_polygon.trim();
                        if !ring_str.is_empty() {
                            // Remove extra parentheses if present
                            let ring_str = ring_str.trim_start_matches('(').trim_end_matches(')');
                            let ring = Self::parse_ring(ring_str)?;
                            polygons.push(ring);
                        }
                        current_polygon.clear();
                    } else if depth > 1 {
                        current_polygon.push(ch);
                    }
                }
                ',' if depth <= 1 => {
                    // Skip comma between polygons
                }
                _ => {
                    if depth > 1 {
                        current_polygon.push(ch);
                    }
                }
            }
        }

        if polygons.is_empty() {
            return Err(CoordinateParseError::InvalidWkt(
                "MULTIPOLYGON must contain at least one polygon".to_string(),
            ));
        }

        Ok(polygons)
    }

    /// Calculate the bounding box of the polygon.
    pub fn bbox(&self) -> BboxQuery {
        let mut west = f64::MAX;
        let mut south = f64::MAX;
        let mut east = f64::MIN;
        let mut north = f64::MIN;

        for (lon, lat) in &self.polygon {
            west = west.min(*lon);
            east = east.max(*lon);
            south = south.min(*lat);
            north = north.max(*lat);
        }

        BboxQuery {
            west,
            south,
            east,
            north,
        }
    }

    /// Calculate approximate area of the polygon's bounding box in square degrees.
    pub fn area_sq_degrees(&self) -> f64 {
        self.bbox().area_sq_degrees()
    }

    /// Check if this polygon uses "crossing notation" for the antimeridian.
    ///
    /// Crossing notation is when consecutive vertices jump from positive to negative
    /// longitude (or vice versa) by more than 180°, indicating an intent to cross
    /// the antimeridian. This is ambiguous and not supported.
    ///
    /// Users should instead use "extended notation" where coordinates extend
    /// beyond 180° (e.g., 170° to 190° instead of 170° to -170°).
    ///
    /// Returns Some((from_lon, to_lon)) with the first crossing edge found, or None.
    pub fn uses_crossing_notation(&self) -> Option<(f64, f64)> {
        if self.polygon.len() < 2 {
            return None;
        }

        for i in 0..self.polygon.len() - 1 {
            let (lon1, _) = self.polygon[i];
            let (lon2, _) = self.polygon[i + 1];

            // Detect crossing: one positive, one negative, and jump > 180°
            let diff = (lon2 - lon1).abs();
            if diff > 180.0 {
                // Large jump suggests crossing intent
                if (lon1 > 0.0 && lon2 < 0.0) || (lon1 < 0.0 && lon2 > 0.0) {
                    return Some((lon1, lon2));
                }
            }
        }

        None
    }

    /// Check if a point is inside the polygon using ray casting algorithm.
    ///
    /// Longitude is taken modulo 360: the point is inside if it is inside at `lon`, `lon - 360`
    /// or `lon + 360`. A polygon across the antimeridian must be written in extended notation
    /// (170..190), while grid cells come at -180..180 or 0..360, so a cell at 185E arrives as
    /// 185 or as -175 and is the same place either way. (It used to be tested as given only,
    /// which masked every cell east of 180 out of such a polygon.)
    pub fn contains_point(&self, lon: f64, lat: f64) -> bool {
        self.contains_point_as_given(lon, lat)
            || self.contains_point_as_given(lon - 360.0, lat)
            || self.contains_point_as_given(lon + 360.0, lat)
    }

    fn contains_point_as_given(&self, lon: f64, lat: f64) -> bool {
        let n = self.polygon.len();
        if n < 3 {
            return false;
        }

        let mut inside = false;
        let mut j = n - 1;

        for i in 0..n {
            let (xi, yi) = self.polygon[i];
            let (xj, yj) = self.polygon[j];

            if ((yi > lat) != (yj > lat)) && (lon < (xj - xi) * (lat - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }

        inside
    }
}

/// Distance units supported for radius queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DistanceUnit {
    /// Kilometers
    #[default]
    Kilometers,
    /// Miles
    Miles,
    /// Meters
    Meters,
    /// Nautical miles
    NauticalMiles,
}

impl DistanceUnit {
    /// Parse a distance unit string.
    ///
    /// Accepts: "km", "kilometers", "mi", "miles", "m", "meters", "nm", "nautical_miles"
    pub fn parse(unit: &str) -> Result<Self, CoordinateParseError> {
        match unit.to_lowercase().trim() {
            "km" | "kilometers" | "kilometre" | "kilometres" => Ok(DistanceUnit::Kilometers),
            "mi" | "miles" | "mile" => Ok(DistanceUnit::Miles),
            "m" | "meters" | "metre" | "metres" => Ok(DistanceUnit::Meters),
            "nm" | "nautical_miles" | "nautical miles" | "nauticalmiles" => {
                Ok(DistanceUnit::NauticalMiles)
            }
            _ => Err(CoordinateParseError::InvalidWkt(format!(
                "Unknown distance unit '{}'. Supported units: km, mi, m, nm",
                unit
            ))),
        }
    }

    /// Convert a value in this unit to meters.
    pub fn to_meters(&self, value: f64) -> f64 {
        match self {
            DistanceUnit::Kilometers => value * 1000.0,
            DistanceUnit::Miles => value * 1609.344,
            DistanceUnit::Meters => value,
            DistanceUnit::NauticalMiles => value * 1852.0,
        }
    }

    /// Convert a value in this unit to kilometers.
    pub fn to_kilometers(&self, value: f64) -> f64 {
        self.to_meters(value) / 1000.0
    }

    /// Get the string representation of this unit.
    pub fn as_str(&self) -> &'static str {
        match self {
            DistanceUnit::Kilometers => "km",
            DistanceUnit::Miles => "mi",
            DistanceUnit::Meters => "m",
            DistanceUnit::NauticalMiles => "nm",
        }
    }
}

/// Radius query parameters (circle around a point).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RadiusQuery {
    /// Center point longitude.
    pub center_lon: f64,

    /// Center point latitude.
    pub center_lat: f64,

    /// Radius value in meters (converted from original units).
    pub radius_meters: f64,

    /// Requested vertical level(s).
    pub z: Option<Vec<f64>>,

    /// Requested datetime or range.
    pub datetime: Option<DateTimeQuery>,

    /// Requested parameter names.
    pub parameter_names: Option<Vec<String>>,

    /// Coordinate reference system.
    pub crs: Option<String>,
}

impl RadiusQuery {
    /// Earth's radius in meters (WGS84 mean radius).
    const EARTH_RADIUS_M: f64 = 6_371_008.8;

    /// Parse the 'within' parameter (radius value).
    ///
    /// Accepts numeric string like "100" or "50.5"
    pub fn parse_within(within: &str) -> Result<f64, CoordinateParseError> {
        let within = within.trim();
        within
            .parse::<f64>()
            .map_err(|_| {
                CoordinateParseError::InvalidCoordinate(format!(
                    "Invalid radius value '{}'. Expected a number.",
                    within
                ))
            })
            .and_then(|v| {
                // NaN is not <= 0, and NaN > max_radius is false too: it passed both this
                // test and the radius limit
                if !v.is_finite() || v <= 0.0 {
                    Err(CoordinateParseError::OutOfRange(
                        "Radius must be a positive number".to_string(),
                    ))
                } else {
                    Ok(v)
                }
            })
    }

    /// Create a RadiusQuery from parsed parameters.
    pub fn new(center_lon: f64, center_lat: f64, within: f64, within_units: DistanceUnit) -> Self {
        Self {
            center_lon,
            center_lat,
            radius_meters: within_units.to_meters(within),
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        }
    }

    /// Get the radius in kilometers.
    pub fn radius_km(&self) -> f64 {
        self.radius_meters / 1000.0
    }

    /// Calculate the Haversine distance between two points in meters.
    ///
    /// Uses the Haversine formula for great-circle distance.
    pub fn haversine_distance(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
        let lat1_rad = lat1.to_radians();
        let lat2_rad = lat2.to_radians();
        let delta_lat = (lat2 - lat1).to_radians();
        let delta_lon = (lon2 - lon1).to_radians();

        let a = (delta_lat / 2.0).sin().powi(2)
            + lat1_rad.cos() * lat2_rad.cos() * (delta_lon / 2.0).sin().powi(2);
        let c = 2.0 * a.sqrt().asin();

        Self::EARTH_RADIUS_M * c
    }

    /// Check if a point is within the radius of the center point.
    pub fn contains_point(&self, lon: f64, lat: f64) -> bool {
        let distance = Self::haversine_distance(self.center_lon, self.center_lat, lon, lat);
        distance <= self.radius_meters
    }

    /// Calculate the bounding box that encloses this radius.
    ///
    /// Returns (west, south, east, north) in degrees.
    pub fn bounding_box(&self) -> BboxQuery {
        // Convert radius to degrees (approximate, varies with latitude)
        // At the equator, 1 degree ≈ 111.32 km
        // For latitude: 1 degree ≈ 111.32 km (constant)
        // For longitude: 1 degree ≈ 111.32 * cos(lat) km (varies with latitude)

        let lat_rad = self.center_lat.to_radians();
        let radius_km = self.radius_km();

        // Degrees per km at this latitude
        let deg_per_km_lat = 1.0 / 111.32;
        let deg_per_km_lon = 1.0 / (111.32 * lat_rad.cos().max(0.01)); // Avoid division by zero near poles

        let delta_lat = radius_km * deg_per_km_lat;
        let delta_lon = radius_km * deg_per_km_lon;

        // Longitude is NOT clamped to +-180: a circle at 179.9E reaches the cells at 180..-179,
        // which `contains_point` accepts, and a box cut at 180 never read them. Across the
        // antimeridian the box is in extended notation (west <= 180 < east, e.g. 179..180.8),
        // which is what the grid readers and the area handler take. A circle wider than the
        // globe (near a pole) is the whole globe.
        let (west, east) = if 2.0 * delta_lon >= 360.0 {
            (-180.0, 180.0)
        } else {
            let west = self.center_lon - delta_lon;
            let east = self.center_lon + delta_lon;
            if west < -180.0 {
                (west + 360.0, east + 360.0)
            } else {
                (west, east)
            }
        };

        BboxQuery {
            west,
            south: (self.center_lat - delta_lat).max(-90.0),
            east,
            north: (self.center_lat + delta_lat).min(90.0),
        }
    }

    /// Calculate approximate area of the circle in square degrees.
    ///
    /// Uses the bounding box as an approximation.
    pub fn area_sq_degrees(&self) -> f64 {
        // π * r² but in degree-space (approximate)
        let bbox = self.bounding_box();
        let width = bbox.east - bbox.west;
        let height = bbox.north - bbox.south;
        // Circle area ≈ π/4 of the bounding box area
        std::f64::consts::PI / 4.0 * width * height
    }
}

/// A single waypoint in a trajectory.
///
/// Supports 2D (lon, lat), 3D with height (lon, lat, z), 3D with time (lon, lat, m),
/// and 4D (lon, lat, z, m) waypoints.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrajectoryWaypoint {
    /// Longitude in degrees.
    pub lon: f64,

    /// Latitude in degrees.
    pub lat: f64,

    /// Optional height/vertical level (from LINESTRINGZ or LINESTRINGZM).
    /// Units depend on CRS, defaults to meters above sea level.
    pub z: Option<f64>,

    /// Optional time as Unix epoch seconds (from LINESTRINGM or LINESTRINGZM).
    pub m: Option<i64>,
}

impl TrajectoryWaypoint {
    /// Create a 2D waypoint (lon, lat).
    pub fn new_2d(lon: f64, lat: f64) -> Self {
        Self {
            lon,
            lat,
            z: None,
            m: None,
        }
    }

    /// Create a 3D waypoint with height (lon, lat, z).
    pub fn new_3d_z(lon: f64, lat: f64, z: f64) -> Self {
        Self {
            lon,
            lat,
            z: Some(z),
            m: None,
        }
    }

    /// Create a 3D waypoint with time (lon, lat, m).
    pub fn new_3d_m(lon: f64, lat: f64, m: i64) -> Self {
        Self {
            lon,
            lat,
            z: None,
            m: Some(m),
        }
    }

    /// Create a 4D waypoint (lon, lat, z, m).
    pub fn new_4d(lon: f64, lat: f64, z: f64, m: i64) -> Self {
        Self {
            lon,
            lat,
            z: Some(z),
            m: Some(m),
        }
    }
}

/// Type of LINESTRING in the trajectory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStringType {
    /// 2D: LINESTRING (lon lat, lon lat, ...)
    LineString,
    /// 3D with height: LINESTRINGZ (lon lat z, lon lat z, ...)
    LineStringZ,
    /// 3D with time: LINESTRINGM (lon lat m, lon lat m, ...)
    LineStringM,
    /// 4D: LINESTRINGZM (lon lat z m, lon lat z m, ...)
    LineStringZM,
}

impl LineStringType {
    /// Check if this type includes height (Z) coordinates.
    pub fn has_z(&self) -> bool {
        matches!(
            self,
            LineStringType::LineStringZ | LineStringType::LineStringZM
        )
    }

    /// Check if this type includes time (M) coordinates.
    pub fn has_m(&self) -> bool {
        matches!(
            self,
            LineStringType::LineStringM | LineStringType::LineStringZM
        )
    }
}

/// Result of parsing trajectory coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTrajectory {
    /// The type of LINESTRING parsed.
    pub line_type: LineStringType,

    /// The waypoints along the trajectory.
    pub waypoints: Vec<TrajectoryWaypoint>,

    /// Whether this is a MULTI* variant (multiple line segments).
    pub is_multi: bool,
}

/// Trajectory query parameters.
///
/// Represents a path through space (and optionally time) along which
/// data should be sampled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrajectoryQuery {
    /// The waypoints defining the trajectory path.
    pub waypoints: Vec<TrajectoryWaypoint>,

    /// The type of LINESTRING (indicates what coordinates are embedded).
    #[serde(skip)]
    pub line_type: Option<LineStringType>,

    /// Requested vertical level(s) - only valid if coords doesn't include Z.
    pub z: Option<Vec<f64>>,

    /// Requested datetime or range - only valid if coords doesn't include M.
    pub datetime: Option<DateTimeQuery>,

    /// Requested parameter names.
    pub parameter_names: Option<Vec<String>>,

    /// Coordinate reference system.
    pub crs: Option<String>,

    /// Output format.
    pub format: Option<String>,
}

impl Default for TrajectoryQuery {
    fn default() -> Self {
        Self::new()
    }
}

impl TrajectoryQuery {
    /// Create an empty trajectory query.
    pub fn new() -> Self {
        Self {
            waypoints: Vec::new(),
            line_type: None,
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
            format: None,
        }
    }

    /// Parse a WKT LINESTRING or MULTILINESTRING coordinate string.
    ///
    /// Supports:
    /// - LINESTRING(lon lat, lon lat, ...)
    /// - LINESTRINGZ(lon lat z, lon lat z, ...)
    /// - LINESTRINGM(lon lat m, lon lat m, ...)
    /// - LINESTRINGZM(lon lat z m, lon lat z m, ...)
    /// - MULTILINESTRING((lon lat, ...),(lon lat, ...))
    /// - And MULTI variants of Z, M, ZM
    pub fn parse_coords(coords: &str) -> Result<ParsedTrajectory, CoordinateParseError> {
        let coords = coords.trim();
        let upper = coords.to_uppercase();

        // Determine the type and whether it's a MULTI variant
        let (line_type, is_multi) = Self::detect_linestring_type(&upper)?;

        // Parse based on whether it's MULTI or single
        let waypoints = if is_multi {
            Self::parse_multi_linestring(coords, line_type)?
        } else {
            Self::parse_single_linestring(coords, line_type)?
        };

        if waypoints.is_empty() {
            return Err(CoordinateParseError::InvalidWkt(
                "LINESTRING must contain at least one waypoint".to_string(),
            ));
        }

        Ok(ParsedTrajectory {
            line_type,
            waypoints,
            is_multi,
        })
    }

    /// Detect the LINESTRING type from the WKT string.
    fn detect_linestring_type(upper: &str) -> Result<(LineStringType, bool), CoordinateParseError> {
        // Check for MULTI variants first (they contain the non-MULTI type name)
        let is_multi = upper.starts_with("MULTI");
        let check_str = if is_multi { &upper[5..] } else { upper };

        let line_type = if check_str.starts_with("LINESTRINGZM") {
            LineStringType::LineStringZM
        } else if check_str.starts_with("LINESTRINGZ") {
            LineStringType::LineStringZ
        } else if check_str.starts_with("LINESTRINGM") {
            LineStringType::LineStringM
        } else if check_str.starts_with("LINESTRING") {
            LineStringType::LineString
        } else {
            return Err(CoordinateParseError::InvalidWkt(
                "Expected LINESTRING, LINESTRINGZ, LINESTRINGM, LINESTRINGZM, or MULTI* variant"
                    .to_string(),
            ));
        };

        Ok((line_type, is_multi))
    }

    /// Parse a single LINESTRING.
    fn parse_single_linestring(
        coords: &str,
        line_type: LineStringType,
    ) -> Result<Vec<TrajectoryWaypoint>, CoordinateParseError> {
        // Find the parentheses
        let start = coords.find('(').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parenthesis".to_string())
        })?;
        let end = coords.rfind(')').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parenthesis".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        let coords_str = &coords[start + 1..end].trim();
        Self::parse_waypoints(coords_str, line_type)
    }

    /// Parse a MULTILINESTRING into waypoints (concatenates all segments).
    fn parse_multi_linestring(
        coords: &str,
        line_type: LineStringType,
    ) -> Result<Vec<TrajectoryWaypoint>, CoordinateParseError> {
        // Find content after MULTI*LINESTRING*
        let start = coords.find('(').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing opening parenthesis".to_string())
        })?;
        let end = coords.rfind(')').ok_or_else(|| {
            CoordinateParseError::InvalidWkt("Missing closing parenthesis".to_string())
        })?;

        if end <= start {
            return Err(CoordinateParseError::InvalidWkt(
                "Invalid parenthesis order".to_string(),
            ));
        }

        let inner = &coords[start + 1..end];

        // Parse each linestring segment
        let mut all_waypoints = Vec::new();
        let mut depth = 0;
        let mut current_segment = String::new();

        for ch in inner.chars() {
            match ch {
                '(' => {
                    depth += 1;
                    if depth > 1 {
                        current_segment.push(ch);
                    }
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        // End of a segment
                        let segment_str = current_segment.trim();
                        if !segment_str.is_empty() {
                            let waypoints = Self::parse_waypoints(segment_str, line_type)?;
                            all_waypoints.extend(waypoints);
                        }
                        current_segment.clear();
                    } else if depth > 0 {
                        current_segment.push(ch);
                    }
                }
                ',' if depth == 0 => {
                    // Skip comma between segments
                }
                _ => {
                    if depth > 0 {
                        current_segment.push(ch);
                    }
                }
            }
        }

        if all_waypoints.is_empty() {
            return Err(CoordinateParseError::InvalidWkt(
                "MULTILINESTRING must contain at least one linestring with waypoints".to_string(),
            ));
        }

        Ok(all_waypoints)
    }

    /// Parse waypoints from a coordinate string based on the LINESTRING type.
    fn parse_waypoints(
        coords_str: &str,
        line_type: LineStringType,
    ) -> Result<Vec<TrajectoryWaypoint>, CoordinateParseError> {
        let expected_coords = match line_type {
            LineStringType::LineString => 2,
            LineStringType::LineStringZ | LineStringType::LineStringM => 3,
            LineStringType::LineStringZM => 4,
        };

        // Split by comma to get individual waypoints
        coords_str
            .split(',')
            .map(|waypoint_str| {
                let waypoint_str = waypoint_str.trim();
                let parts: Vec<&str> = waypoint_str.split_whitespace().collect();

                if parts.len() != expected_coords {
                    return Err(CoordinateParseError::InvalidWkt(format!(
                        "Expected {} coordinates for {:?}, got {} in '{}'",
                        expected_coords,
                        line_type,
                        parts.len(),
                        waypoint_str
                    )));
                }

                let lon: f64 = parts[0]
                    .parse()
                    .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[0].to_string()))?;
                let lat: f64 = parts[1]
                    .parse()
                    .map_err(|_| CoordinateParseError::InvalidCoordinate(parts[1].to_string()))?;

                // Validate and normalize coordinates
                let (lon, lat) = PositionQuery::validate_and_normalize_coordinates(lon, lat)?;

                let waypoint = match line_type {
                    LineStringType::LineString => TrajectoryWaypoint::new_2d(lon, lat),
                    LineStringType::LineStringZ => {
                        let z = parse_finite(parts[2])?;
                        TrajectoryWaypoint::new_3d_z(lon, lat, z)
                    }
                    LineStringType::LineStringM => {
                        let m: i64 = parts[2].parse().map_err(|_| {
                            CoordinateParseError::InvalidCoordinate(format!(
                                "Invalid Unix epoch time: {}",
                                parts[2]
                            ))
                        })?;
                        TrajectoryWaypoint::new_3d_m(lon, lat, m)
                    }
                    LineStringType::LineStringZM => {
                        let z = parse_finite(parts[2])?;
                        let m: i64 = parts[3].parse().map_err(|_| {
                            CoordinateParseError::InvalidCoordinate(format!(
                                "Invalid Unix epoch time: {}",
                                parts[3]
                            ))
                        })?;
                        TrajectoryWaypoint::new_4d(lon, lat, z, m)
                    }
                };

                Ok(waypoint)
            })
            .collect()
    }

    /// Calculate the bounding box that encloses this trajectory.
    pub fn bounding_box(&self) -> BboxQuery {
        let mut west = f64::MAX;
        let mut south = f64::MAX;
        let mut east = f64::MIN;
        let mut north = f64::MIN;

        for wp in &self.waypoints {
            west = west.min(wp.lon);
            east = east.max(wp.lon);
            south = south.min(wp.lat);
            north = north.max(wp.lat);
        }

        BboxQuery {
            west: west.max(-180.0),
            south: south.max(-90.0),
            east: east.min(180.0),
            north: north.min(90.0),
        }
    }

    /// Get the number of waypoints in the trajectory.
    pub fn len(&self) -> usize {
        self.waypoints.len()
    }

    /// Check if the trajectory is empty.
    pub fn is_empty(&self) -> bool {
        self.waypoints.is_empty()
    }

    /// Calculate approximate total path length in meters using Haversine distance.
    pub fn path_length_meters(&self) -> f64 {
        if self.waypoints.len() < 2 {
            return 0.0;
        }

        let mut total = 0.0;
        for i in 1..self.waypoints.len() {
            let prev = &self.waypoints[i - 1];
            let curr = &self.waypoints[i];
            total += RadiusQuery::haversine_distance(prev.lon, prev.lat, curr.lon, curr.lat);
        }
        total
    }

    /// Get the time range covered by this trajectory (if M coordinates present).
    ///
    /// Returns (min_epoch, max_epoch) in seconds.
    pub fn time_range(&self) -> Option<(i64, i64)> {
        let times: Vec<i64> = self.waypoints.iter().filter_map(|wp| wp.m).collect();

        if times.is_empty() {
            return None;
        }

        let min = *times.iter().min().unwrap();
        let max = *times.iter().max().unwrap();
        Some((min, max))
    }

    /// Get the vertical level range covered by this trajectory (if Z coordinates present).
    ///
    /// Returns (min_z, max_z).
    pub fn z_range(&self) -> Option<(f64, f64)> {
        let z_values: Vec<f64> = self.waypoints.iter().filter_map(|wp| wp.z).collect();

        if z_values.is_empty() {
            return None;
        }

        let min = z_values.iter().cloned().fold(f64::MAX, f64::min);
        let max = z_values.iter().cloned().fold(f64::MIN, f64::max);
        Some((min, max))
    }

    /// Check if the trajectory coordinates include height (Z).
    pub fn has_embedded_z(&self) -> bool {
        self.line_type.map_or(false, |lt| lt.has_z())
    }

    /// Check if the trajectory coordinates include time (M).
    pub fn has_embedded_m(&self) -> bool {
        self.line_type.map_or(false, |lt| lt.has_m())
    }
}

/// Vertical/height units for corridor queries.
///
/// Supports both distance units (meters, kilometers) and pressure units (hPa, mb, Pa)
/// for atmospheric data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerticalUnit {
    /// Meters
    #[default]
    Meters,
    /// Kilometers
    Kilometers,
    /// Feet
    Feet,
    /// Hectopascals (same as millibars)
    Hectopascals,
    /// Millibars (same as hectopascals)
    Millibars,
    /// Pascals
    Pascals,
}

impl VerticalUnit {
    /// Parse a vertical unit string.
    ///
    /// Accepts: "m", "meters", "km", "kilometers", "ft", "feet",
    ///          "hPa", "hectopascals", "mb", "millibars", "Pa", "pascals"
    pub fn parse(unit: &str) -> Result<Self, CoordinateParseError> {
        match unit.to_lowercase().trim() {
            "m" | "meters" | "metre" | "metres" => Ok(VerticalUnit::Meters),
            "km" | "kilometers" | "kilometre" | "kilometres" => Ok(VerticalUnit::Kilometers),
            "ft" | "feet" | "foot" => Ok(VerticalUnit::Feet),
            "hpa" | "hectopascals" | "hectopascal" => Ok(VerticalUnit::Hectopascals),
            "mb" | "millibars" | "millibar" => Ok(VerticalUnit::Millibars),
            "pa" | "pascals" | "pascal" => Ok(VerticalUnit::Pascals),
            _ => Err(CoordinateParseError::InvalidWkt(format!(
                "Unknown vertical unit '{}'. Supported units: m, km, ft, hPa, mb, Pa",
                unit
            ))),
        }
    }

    /// Check if this is a pressure unit.
    pub fn is_pressure(&self) -> bool {
        matches!(
            self,
            VerticalUnit::Hectopascals | VerticalUnit::Millibars | VerticalUnit::Pascals
        )
    }

    /// Check if this is a distance unit.
    pub fn is_distance(&self) -> bool {
        !self.is_pressure()
    }

    /// Convert a value in this unit to meters (only valid for distance units).
    ///
    /// Returns None for pressure units.
    pub fn to_meters(&self, value: f64) -> Option<f64> {
        match self {
            VerticalUnit::Meters => Some(value),
            VerticalUnit::Kilometers => Some(value * 1000.0),
            VerticalUnit::Feet => Some(value * 0.3048),
            _ => None, // Pressure units can't be converted to meters
        }
    }

    /// Get the string representation of this unit.
    pub fn as_str(&self) -> &'static str {
        match self {
            VerticalUnit::Meters => "m",
            VerticalUnit::Kilometers => "km",
            VerticalUnit::Feet => "ft",
            VerticalUnit::Hectopascals => "hPa",
            VerticalUnit::Millibars => "mb",
            VerticalUnit::Pascals => "Pa",
        }
    }

    /// Get a list of all supported vertical unit strings.
    pub fn supported_units() -> Vec<&'static str> {
        vec!["m", "km", "ft", "hPa", "mb", "Pa"]
    }

    /// Get a list of supported distance unit strings (for width).
    pub fn supported_distance_units() -> Vec<&'static str> {
        vec!["m", "km", "ft"]
    }

    /// Get a list of supported pressure unit strings (for height in atmospheric data).
    pub fn supported_pressure_units() -> Vec<&'static str> {
        vec!["hPa", "mb", "Pa"]
    }
}

/// Corridor query parameters.
///
/// A corridor is a volumetric region around a trajectory path with specified
/// width (horizontal) and height (vertical) dimensions. Think of it as a "tube"
/// around a flight path where the trajectory is the centerline.
///
/// Per OGC EDR spec, corridor queries require:
/// - coords: LINESTRING/MULTILINESTRING (path centerline)
/// - corridor-width: Total width of corridor (trajectory is center)
/// - width-units: Units for width (km, mi, m, nm)
/// - corridor-height: Total height of corridor (trajectory is center)
/// - height-units: Units for height (m, km, hPa, mb, Pa)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CorridorQuery {
    /// The waypoints defining the corridor centerline (trajectory path).
    pub waypoints: Vec<TrajectoryWaypoint>,

    /// The type of LINESTRING (indicates what coordinates are embedded).
    #[serde(skip)]
    pub line_type: Option<LineStringType>,

    /// Corridor width value (total width, trajectory is center).
    pub corridor_width: f64,

    /// Units for corridor width.
    #[serde(skip)]
    pub width_units: DistanceUnit,

    /// Corridor height value (total height, trajectory is center).
    pub corridor_height: f64,

    /// Units for corridor height.
    #[serde(skip)]
    pub height_units: VerticalUnit,

    /// Requested vertical level(s) - only valid if coords doesn't include Z.
    pub z: Option<Vec<f64>>,

    /// Requested datetime or range - only valid if coords doesn't include M.
    pub datetime: Option<DateTimeQuery>,

    /// Requested parameter names.
    pub parameter_names: Option<Vec<String>>,

    /// Coordinate reference system.
    pub crs: Option<String>,

    /// Output format.
    pub format: Option<String>,
}

impl CorridorQuery {
    /// Create a new corridor query with required parameters.
    pub fn new(
        waypoints: Vec<TrajectoryWaypoint>,
        corridor_width: f64,
        width_units: DistanceUnit,
        corridor_height: f64,
        height_units: VerticalUnit,
    ) -> Self {
        Self {
            waypoints,
            line_type: None,
            corridor_width,
            width_units,
            corridor_height,
            height_units,
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
            format: None,
        }
    }

    /// Parse corridor coordinates using the same logic as TrajectoryQuery.
    pub fn parse_coords(coords: &str) -> Result<ParsedTrajectory, CoordinateParseError> {
        TrajectoryQuery::parse_coords(coords)
    }

    /// Get the corridor width in meters.
    pub fn width_meters(&self) -> f64 {
        self.width_units.to_meters(self.corridor_width)
    }

    /// Get the corridor width in kilometers.
    pub fn width_km(&self) -> f64 {
        self.width_units.to_kilometers(self.corridor_width)
    }

    /// Get the corridor height in meters (only valid for distance-based height units).
    ///
    /// Returns None for pressure-based height units.
    pub fn height_meters(&self) -> Option<f64> {
        self.height_units.to_meters(self.corridor_height)
    }

    /// Get the half-width of the corridor in meters (distance from centerline to edge).
    pub fn half_width_meters(&self) -> f64 {
        self.width_meters() / 2.0
    }

    /// Get the half-height of the corridor (distance from centerline to top/bottom).
    ///
    /// For pressure units, this is in the original pressure units.
    /// For distance units, this is in meters.
    pub fn half_height(&self) -> f64 {
        self.corridor_height / 2.0
    }

    /// Calculate the bounding box that encloses this corridor (including buffer).
    ///
    /// Expands the trajectory bounding box by the corridor half-width.
    pub fn bounding_box_with_buffer(&self) -> BboxQuery {
        let mut west = f64::MAX;
        let mut south = f64::MAX;
        let mut east = f64::MIN;
        let mut north = f64::MIN;

        for wp in &self.waypoints {
            west = west.min(wp.lon);
            east = east.max(wp.lon);
            south = south.min(wp.lat);
            north = north.max(wp.lat);
        }

        // Calculate buffer in degrees (approximate)
        let half_width_km = self.width_km() / 2.0;
        let center_lat = (north + south) / 2.0;
        let lat_rad = center_lat.to_radians();

        // Degrees per km at this latitude
        let deg_per_km_lat = 1.0 / 111.32;
        let deg_per_km_lon = 1.0 / (111.32 * lat_rad.cos().max(0.01));

        let delta_lat = half_width_km * deg_per_km_lat;
        let delta_lon = half_width_km * deg_per_km_lon;

        BboxQuery {
            west: (west - delta_lon).max(-180.0),
            south: (south - delta_lat).max(-90.0),
            east: (east + delta_lon).min(180.0),
            north: (north + delta_lat).min(90.0),
        }
    }

    /// Get the number of waypoints in the corridor centerline.
    pub fn len(&self) -> usize {
        self.waypoints.len()
    }

    /// Check if the corridor has no waypoints.
    pub fn is_empty(&self) -> bool {
        self.waypoints.is_empty()
    }

    /// Calculate approximate total path length in meters using Haversine distance.
    pub fn path_length_meters(&self) -> f64 {
        if self.waypoints.len() < 2 {
            return 0.0;
        }

        let mut total = 0.0;
        for i in 1..self.waypoints.len() {
            let prev = &self.waypoints[i - 1];
            let curr = &self.waypoints[i];
            total += RadiusQuery::haversine_distance(prev.lon, prev.lat, curr.lon, curr.lat);
        }
        total
    }

    /// Check if the corridor coordinates include height (Z).
    pub fn has_embedded_z(&self) -> bool {
        self.line_type.map_or(false, |lt| lt.has_z())
    }

    /// Check if the corridor coordinates include time (M).
    pub fn has_embedded_m(&self) -> bool {
        self.line_type.map_or(false, |lt| lt.has_m())
    }

    /// Check if a point is within the corridor's horizontal extent.
    ///
    /// Uses Haversine distance to check if the point is within half-width
    /// of any segment of the trajectory centerline.
    pub fn contains_point_horizontal(&self, lon: f64, lat: f64) -> bool {
        let half_width = self.half_width_meters();

        // Check distance to each segment
        for i in 0..self.waypoints.len() {
            let wp = &self.waypoints[i];
            let distance = RadiusQuery::haversine_distance(wp.lon, wp.lat, lon, lat);
            if distance <= half_width {
                return true;
            }
        }

        // TODO: Also check distance to line segments between waypoints
        // For now, we only check distance to waypoints themselves

        false
    }
}

/// Parsed forecast-hour query parameter.
///
/// Supports the same syntax as the datetime parameter:
/// - Single value: `6`
/// - List of values: `0,6,12,24`
/// - Range: `0/24` (all available hours from 0 to 24 inclusive)
/// - Range with step: `0/24/6` (hours 0, 6, 12, 18, 24)
#[derive(Debug, Clone, PartialEq)]
pub enum ForecastHourQuery {
    /// A single forecast hour.
    Single(i32),

    /// Multiple specific forecast hours.
    List(Vec<i32>),

    /// A range of forecast hours with optional step.
    Range {
        /// Start hour (inclusive).
        start: i32,
        /// End hour (inclusive).
        end: i32,
        /// Optional step (defaults to 1 if not specified, but expands against available).
        step: Option<i32>,
    },
}

impl ForecastHourQuery {
    /// Parse a forecast-hour parameter string.
    ///
    /// # Formats
    /// - Single: `6`
    /// - List: `0,6,12,24`
    /// - Range: `0/24`
    /// - Range with step: `0/24/6`
    pub fn parse(s: &str) -> Result<Self, CoordinateParseError> {
        let s = s.trim();

        // Check for range format (contains / but not comma)
        if s.contains('/') && !s.contains(',') {
            let parts: Vec<&str> = s.split('/').collect();
            match parts.len() {
                2 => {
                    let start = Self::parse_hour(parts[0])?;
                    let end = Self::parse_hour(parts[1])?;
                    if start > end {
                        return Err(CoordinateParseError::OutOfRange(format!(
                            "forecast-hour range start ({}) must be <= end ({})",
                            start, end
                        )));
                    }
                    Ok(ForecastHourQuery::Range {
                        start,
                        end,
                        step: None,
                    })
                }
                3 => {
                    let start = Self::parse_hour(parts[0])?;
                    let end = Self::parse_hour(parts[1])?;
                    let step = Self::parse_hour(parts[2])?;
                    if start > end {
                        return Err(CoordinateParseError::OutOfRange(format!(
                            "forecast-hour range start ({}) must be <= end ({})",
                            start, end
                        )));
                    }
                    if step <= 0 {
                        return Err(CoordinateParseError::OutOfRange(
                            "forecast-hour step must be positive".to_string(),
                        ));
                    }
                    Ok(ForecastHourQuery::Range {
                        start,
                        end,
                        step: Some(step),
                    })
                }
                _ => Err(CoordinateParseError::InvalidWkt(format!(
                    "Invalid forecast-hour range format '{}'. Expected start/end or start/end/step",
                    s
                ))),
            }
        } else if s.contains(',') {
            // List format - filter out empty strings from trailing commas
            let hours: Result<Vec<i32>, _> = s
                .split(',')
                .filter(|part| !part.trim().is_empty())
                .map(Self::parse_hour)
                .collect();
            let hours = hours?;
            if hours.is_empty() {
                return Err(CoordinateParseError::InvalidWkt(
                    "forecast-hour list cannot be empty".to_string(),
                ));
            }
            if hours.len() == 1 {
                Ok(ForecastHourQuery::Single(hours[0]))
            } else {
                Ok(ForecastHourQuery::List(hours))
            }
        } else {
            // Single value
            let hour = Self::parse_hour(s)?;
            Ok(ForecastHourQuery::Single(hour))
        }
    }

    /// Parse a single hour value.
    fn parse_hour(s: &str) -> Result<i32, CoordinateParseError> {
        let s = s.trim();
        s.parse::<i32>().map_err(|_| {
            CoordinateParseError::InvalidCoordinate(format!(
                "Invalid forecast hour '{}'. Expected integer.",
                s
            ))
        })
    }

    /// Expand the query against available forecast hours.
    ///
    /// Returns the list of hours that match the query and are available.
    pub fn expand(&self, available: &[i32]) -> Vec<i32> {
        match self {
            ForecastHourQuery::Single(h) => {
                if available.contains(h) {
                    vec![*h]
                } else {
                    vec![]
                }
            }
            ForecastHourQuery::List(hours) => hours
                .iter()
                .copied()
                .filter(|h| available.contains(h))
                .collect(),
            ForecastHourQuery::Range { start, end, step } => {
                if let Some(s) = step {
                    // With explicit step: generate hours and filter
                    let mut hours = Vec::new();
                    let mut h = *start;
                    while h <= *end {
                        if available.contains(&h) {
                            hours.push(h);
                        }
                        h += s;
                    }
                    hours
                } else {
                    // Without step: return all available hours in range
                    available
                        .iter()
                        .copied()
                        .filter(|h| *h >= *start && *h <= *end)
                        .collect()
                }
            }
        }
    }

    /// Get all hours requested (before filtering by available).
    ///
    /// For ranges without step, returns start and end only.
    pub fn to_vec(&self) -> Vec<i32> {
        match self {
            ForecastHourQuery::Single(h) => vec![*h],
            ForecastHourQuery::List(hours) => hours.clone(),
            ForecastHourQuery::Range { start, end, step } => {
                if let Some(s) = step {
                    let mut hours = Vec::new();
                    let mut h = *start;
                    while h <= *end {
                        hours.push(h);
                        h += s;
                    }
                    hours
                } else {
                    // For ranges without step, just return bounds
                    vec![*start, *end]
                }
            }
        }
    }

    /// Check if this is a range query.
    pub fn is_range(&self) -> bool {
        matches!(self, ForecastHourQuery::Range { .. })
    }

    /// Check if this query requests multiple hours.
    pub fn is_multi(&self) -> bool {
        match self {
            ForecastHourQuery::Single(_) => false,
            ForecastHourQuery::List(hours) => hours.len() > 1,
            ForecastHourQuery::Range { start, end, .. } => start != end,
        }
    }
}

impl BboxQuery {
    /// Parse a bbox parameter.
    ///
    /// Format: `west,south,east,north`, or the six-value form
    /// `west,south,min-z,east,north,max-z` (19-086r6 Requirement A.38
    /// /req/core/rc-bbox-definition: "four or six numbers"), whose vertical bounds are dropped
    /// here; use [`BboxQuery::parse_with_z`] to keep them.
    pub fn parse(bbox: &str) -> Result<Self, CoordinateParseError> {
        Self::parse_with_z(bbox).map(|(bbox, _)| bbox)
    }

    /// Parse a bbox parameter, returning the vertical bounds `(min, max)` of the six-value
    /// form as well.
    ///
    /// The two longitudes are normalised as a PAIR, so the box keeps its width: `0,..,360,..`
    /// and anything 360 degrees wide or more is the whole globe (each longitude used to be
    /// wrapped on its own, which made `0..360` a box of zero width and `-190..190` a 20 degree
    /// one). A box written the short way round the antimeridian (`170,..,-170,..`) is still
    /// west > east.
    pub fn parse_with_z(bbox: &str) -> Result<(Self, Option<(f64, f64)>), CoordinateParseError> {
        let parts: Vec<&str> = bbox.split(',').collect();
        if parts.len() != 4 && parts.len() != 6 {
            return Err(CoordinateParseError::InvalidWkt(format!(
                "Expected 4 or 6 values for bbox, got {}",
                parts.len()
            )));
        }
        let numbers = parts
            .iter()
            .map(|part| parse_finite(part))
            .collect::<Result<Vec<f64>, _>>()?;
        let (raw_west, south, raw_east, north, z) = if numbers.len() == 4 {
            (numbers[0], numbers[1], numbers[2], numbers[3], None)
        } else {
            let (z1, z2) = (numbers[2], numbers[5]);
            (
                numbers[0],
                numbers[1],
                numbers[3],
                numbers[4],
                Some((z1.min(z2), z1.max(z2))),
            )
        };

        // Validate the latitudes (and that everything is a number)
        PositionQuery::validate_and_normalize_coordinates(raw_west, south)?;
        PositionQuery::validate_and_normalize_coordinates(raw_east, north)?;

        if south > north {
            return Err(CoordinateParseError::OutOfRange(
                "South must be less than or equal to north".to_string(),
            ));
        }

        let (west, east) = if raw_east >= raw_west {
            let width = raw_east - raw_west;
            if width >= 360.0 {
                (-180.0, 180.0)
            } else {
                let west = PositionQuery::normalize_longitude(raw_west);
                let east = west + width;
                // Note: west > east is valid and indicates antimeridian crossing
                (west, if east > 180.0 { east - 360.0 } else { east })
            }
        } else {
            // written the short way round the antimeridian
            (
                PositionQuery::normalize_longitude(raw_west),
                PositionQuery::normalize_longitude(raw_east),
            )
        };

        Ok((
            BboxQuery {
                west,
                south,
                east,
                north,
            },
            z,
        ))
    }

    /// Calculate the area of the bbox in square degrees.
    pub fn area_sq_degrees(&self) -> f64 {
        let width = if self.east >= self.west {
            self.east - self.west
        } else {
            // Handle antimeridian crossing
            (180.0 - self.west) + (self.east + 180.0)
        };
        let height = self.north - self.south;
        width * height
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_longitude() {
        // Values within range should be unchanged
        assert_eq!(PositionQuery::normalize_longitude(0.0), 0.0);
        assert_eq!(PositionQuery::normalize_longitude(180.0), 180.0);
        assert_eq!(PositionQuery::normalize_longitude(-180.0), -180.0);
        assert_eq!(PositionQuery::normalize_longitude(90.0), 90.0);
        assert_eq!(PositionQuery::normalize_longitude(-90.0), -90.0);

        // Values just outside range should wrap
        assert!((PositionQuery::normalize_longitude(180.5) - (-179.5)).abs() < 0.001);
        assert!((PositionQuery::normalize_longitude(-180.5) - 179.5).abs() < 0.001);
        assert!((PositionQuery::normalize_longitude(200.0) - (-160.0)).abs() < 0.001);
        assert!((PositionQuery::normalize_longitude(-200.0) - 160.0).abs() < 0.001);

        // Large values should wrap correctly
        assert!((PositionQuery::normalize_longitude(360.0) - 0.0).abs() < 0.001);
        assert!((PositionQuery::normalize_longitude(-360.0) - 0.0).abs() < 0.001);
        assert!((PositionQuery::normalize_longitude(540.0) - 180.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_wkt_point() {
        let (lon, lat) = PositionQuery::parse_coords("POINT(-97.5 35.2)").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_wkt_point_with_space() {
        let (lon, lat) = PositionQuery::parse_coords("POINT (-97.5 35.2)").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_wkt_point_lowercase() {
        let (lon, lat) = PositionQuery::parse_coords("point(-97.5 35.2)").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_simple_coords() {
        let (lon, lat) = PositionQuery::parse_coords("-97.5,35.2").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_simple_coords_with_spaces() {
        let (lon, lat) = PositionQuery::parse_coords(" -97.5 , 35.2 ").unwrap();
        assert_eq!(lon, -97.5);
        assert_eq!(lat, 35.2);
    }

    #[test]
    fn test_parse_coords_normalize_lon() {
        // Longitude outside [-180, 180] should be normalized, not rejected
        let (lon, lat) = PositionQuery::parse_coords("POINT(-200 35.2)").unwrap();
        assert!((lon - 160.0).abs() < 0.001); // -200 + 360 = 160
        assert!((lat - 35.2).abs() < 0.001);

        let (lon, lat) = PositionQuery::parse_coords("POINT(200 35.2)").unwrap();
        assert!((lon - (-160.0)).abs() < 0.001); // 200 - 360 = -160
        assert!((lat - 35.2).abs() < 0.001);

        let (lon, lat) = PositionQuery::parse_coords("POINT(180.5 35.2)").unwrap();
        assert!((lon - (-179.5)).abs() < 0.001); // 180.5 - 360 = -179.5
        assert!((lat - 35.2).abs() < 0.001);
    }

    #[test]
    fn test_parse_coords_out_of_range_lat() {
        // Latitude outside [-90, 90] should still be rejected (can't normalize)
        let result = PositionQuery::parse_coords("POINT(-97.5 100)");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));
    }

    #[test]
    fn test_parse_coords_invalid_wkt() {
        let result = PositionQuery::parse_coords("POINT-97.5 35.2");
        assert!(matches!(result, Err(CoordinateParseError::InvalidWkt(_))));
    }

    #[test]
    fn test_parse_coords_invalid_number() {
        let result = PositionQuery::parse_coords("POINT(abc 35.2)");
        assert!(matches!(
            result,
            Err(CoordinateParseError::InvalidCoordinate(_))
        ));
    }

    #[test]
    fn test_parse_z_single() {
        let z = PositionQuery::parse_z("850").unwrap();
        assert_eq!(z, vec![850.0]);
    }

    #[test]
    fn test_parse_z_multiple() {
        let z = PositionQuery::parse_z("850,700,500").unwrap();
        assert_eq!(z, vec![850.0, 700.0, 500.0]);
    }

    #[test]
    fn test_parse_z_range() {
        let z = PositionQuery::parse_z("1000/250").unwrap();
        assert_eq!(z, vec![1000.0, 250.0]);
    }

    #[test]
    fn test_parse_z_recurring() {
        // R5/1000/100 means: 5 levels at 100 unit intervals starting at level 1000
        // (19-086r6 /req/edr/z-definition: the increment is added)
        let z = PositionQuery::parse_z("R5/1000/100").unwrap();
        assert_eq!(z, vec![1000.0, 1100.0, 1200.0, 1300.0, 1400.0]);
        // counting down is a negative increment
        let z = PositionQuery::parse_z("R3/1000/-100").unwrap();
        assert_eq!(z, vec![1000.0, 900.0, 800.0]);
    }

    #[test]
    fn test_parse_z_recurring_lowercase() {
        // Also support lowercase 'r'
        let z = PositionQuery::parse_z("r3/500/50").unwrap();
        assert_eq!(z, vec![500.0, 550.0, 600.0]);
    }

    #[test]
    fn test_parse_parameter_names() {
        let params = PositionQuery::parse_parameter_names("TMP,UGRD,VGRD");
        assert_eq!(params, vec!["TMP", "UGRD", "VGRD"]);
    }

    #[test]
    fn test_parse_parameter_names_with_spaces() {
        let params = PositionQuery::parse_parameter_names(" TMP , UGRD , VGRD ");
        assert_eq!(params, vec!["TMP", "UGRD", "VGRD"]);
    }

    #[test]
    fn test_datetime_instant() {
        let dt = DateTimeQuery::parse("2024-12-29T12:00:00Z").unwrap();
        assert!(matches!(dt, DateTimeQuery::Instant(_)));
        if let DateTimeQuery::Instant(s) = dt {
            assert_eq!(s, "2024-12-29T12:00:00Z");
        }
    }

    #[test]
    fn test_datetime_interval() {
        let dt = DateTimeQuery::parse("2024-12-29T00:00:00Z/2024-12-29T23:59:59Z").unwrap();
        if let DateTimeQuery::Interval { start, end } = dt {
            assert_eq!(start, Some("2024-12-29T00:00:00Z".to_string()));
            assert_eq!(end, Some("2024-12-29T23:59:59Z".to_string()));
        } else {
            panic!("Expected interval");
        }
    }

    #[test]
    fn test_datetime_open_start() {
        let dt = DateTimeQuery::parse("../2024-12-29T23:59:59Z").unwrap();
        if let DateTimeQuery::Interval { start, end } = dt {
            assert!(start.is_none());
            assert_eq!(end, Some("2024-12-29T23:59:59Z".to_string()));
        } else {
            panic!("Expected interval");
        }
    }

    #[test]
    fn test_datetime_open_end() {
        let dt = DateTimeQuery::parse("2024-12-29T00:00:00Z/..").unwrap();
        if let DateTimeQuery::Interval { start, end } = dt {
            assert_eq!(start, Some("2024-12-29T00:00:00Z".to_string()));
            assert!(end.is_none());
        } else {
            panic!("Expected interval");
        }
    }

    #[test]
    fn test_datetime_list() {
        let dt =
            DateTimeQuery::parse("2024-12-29T12:00:00Z,2024-12-29T13:00:00Z,2024-12-29T14:00:00Z")
                .unwrap();
        if let DateTimeQuery::List(times) = dt {
            assert_eq!(times.len(), 3);
            assert_eq!(times[0], "2024-12-29T12:00:00Z");
            assert_eq!(times[1], "2024-12-29T13:00:00Z");
            assert_eq!(times[2], "2024-12-29T14:00:00Z");
        } else {
            panic!("Expected list, got {:?}", dt);
        }
    }

    #[test]
    fn test_datetime_list_with_spaces() {
        let dt = DateTimeQuery::parse(
            "2024-12-29T12:00:00Z , 2024-12-29T13:00:00Z , 2024-12-29T14:00:00Z",
        )
        .unwrap();
        if let DateTimeQuery::List(times) = dt {
            assert_eq!(times.len(), 3);
            assert_eq!(times[0], "2024-12-29T12:00:00Z");
        } else {
            panic!("Expected list");
        }
    }

    #[test]
    fn test_datetime_single_becomes_instant() {
        let dt = DateTimeQuery::parse("2024-12-29T12:00:00Z,").unwrap();
        assert!(matches!(dt, DateTimeQuery::Instant(_)));
    }

    #[test]
    fn test_datetime_to_vec() {
        let instant = DateTimeQuery::Instant("2024-12-29T12:00:00Z".to_string());
        assert_eq!(instant.to_vec(), vec!["2024-12-29T12:00:00Z"]);

        let list = DateTimeQuery::List(vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
        ]);
        assert_eq!(
            list.to_vec(),
            vec!["2024-12-29T12:00:00Z", "2024-12-29T13:00:00Z"]
        );

        let interval = DateTimeQuery::Interval {
            start: Some("2024-12-29T00:00:00Z".to_string()),
            end: Some("2024-12-29T23:59:59Z".to_string()),
        };
        assert_eq!(
            interval.to_vec(),
            vec!["2024-12-29T00:00:00Z", "2024-12-29T23:59:59Z"]
        );
    }

    #[test]
    fn test_datetime_is_multi_time() {
        let instant = DateTimeQuery::Instant("2024-12-29T12:00:00Z".to_string());
        assert!(!instant.is_multi_time());

        let list = DateTimeQuery::List(vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
        ]);
        assert!(list.is_multi_time());

        let interval = DateTimeQuery::Interval {
            start: Some("2024-12-29T00:00:00Z".to_string()),
            end: Some("2024-12-29T23:59:59Z".to_string()),
        };
        assert!(interval.is_multi_time());
    }

    #[test]
    fn test_datetime_expand_open_end() {
        // Test expanding an open-ended interval against available times
        let available = vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
            "2024-12-29T14:00:00Z".to_string(),
            "2024-12-29T15:00:00Z".to_string(),
            "2024-12-29T16:00:00Z".to_string(),
        ];

        // Open-ended: from 13:00 to the end
        let open_end = DateTimeQuery::parse("2024-12-29T13:00:00Z/..").unwrap();
        let expanded = open_end.expand_against_available_times(&available);
        assert_eq!(expanded.len(), 4); // 13:00, 14:00, 15:00, 16:00
        assert_eq!(expanded[0], "2024-12-29T13:00:00Z");
        assert_eq!(expanded[3], "2024-12-29T16:00:00Z");
    }

    #[test]
    fn test_datetime_expand_open_start() {
        let available = vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
            "2024-12-29T14:00:00Z".to_string(),
            "2024-12-29T15:00:00Z".to_string(),
        ];

        // Open-start: from beginning to 14:00
        let open_start = DateTimeQuery::parse("../2024-12-29T14:00:00Z").unwrap();
        let expanded = open_start.expand_against_available_times(&available);
        assert_eq!(expanded.len(), 3); // 12:00, 13:00, 14:00
        assert_eq!(expanded[0], "2024-12-29T12:00:00Z");
        assert_eq!(expanded[2], "2024-12-29T14:00:00Z");
    }

    #[test]
    fn test_datetime_expand_closed_interval() {
        let available = vec![
            "2024-12-29T12:00:00Z".to_string(),
            "2024-12-29T13:00:00Z".to_string(),
            "2024-12-29T14:00:00Z".to_string(),
            "2024-12-29T15:00:00Z".to_string(),
        ];

        // Closed interval: from 13:00 to 14:00
        let closed = DateTimeQuery::parse("2024-12-29T13:00:00Z/2024-12-29T14:00:00Z").unwrap();
        let expanded = closed.expand_against_available_times(&available);
        assert_eq!(expanded.len(), 2); // 13:00, 14:00
        assert_eq!(expanded[0], "2024-12-29T13:00:00Z");
        assert_eq!(expanded[1], "2024-12-29T14:00:00Z");
    }

    #[test]
    fn test_bbox_parse() {
        let bbox = BboxQuery::parse("-125,24,-66,50").unwrap();
        assert_eq!(bbox.west, -125.0);
        assert_eq!(bbox.south, 24.0);
        assert_eq!(bbox.east, -66.0);
        assert_eq!(bbox.north, 50.0);
    }

    #[test]
    fn test_bbox_parse_with_spaces() {
        let bbox = BboxQuery::parse(" -125 , 24 , -66 , 50 ").unwrap();
        assert_eq!(bbox.west, -125.0);
        assert_eq!(bbox.south, 24.0);
    }

    #[test]
    fn test_bbox_invalid_count() {
        let result = BboxQuery::parse("-125,24,-66");
        assert!(matches!(result, Err(CoordinateParseError::InvalidWkt(_))));
    }

    #[test]
    fn test_bbox_south_greater_than_north() {
        let result = BboxQuery::parse("-125,50,-66,24");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));
    }

    #[test]
    fn test_bbox_area() {
        let bbox = BboxQuery::parse("-125,24,-66,50").unwrap();
        let area = bbox.area_sq_degrees();
        // Width: -66 - (-125) = 59 degrees
        // Height: 50 - 24 = 26 degrees
        // Area: 59 * 26 = 1534 sq degrees
        assert!((area - 1534.0).abs() < 0.01);
    }

    #[test]
    fn test_parse_polygon() {
        let polygon =
            AreaQuery::parse_polygon("POLYGON((-100 35, -98 35, -98 37, -100 37, -100 35))")
                .unwrap();
        assert_eq!(polygon.len(), 5);
        assert_eq!(polygon[0], (-100.0, 35.0));
        assert_eq!(polygon[1], (-98.0, 35.0));
        assert_eq!(polygon[2], (-98.0, 37.0));
        assert_eq!(polygon[3], (-100.0, 37.0));
        assert_eq!(polygon[4], (-100.0, 35.0)); // Closed ring
    }

    #[test]
    fn test_parse_polygon_lowercase() {
        let polygon =
            AreaQuery::parse_polygon("polygon((-100 35, -98 35, -98 37, -100 37, -100 35))")
                .unwrap();
        assert_eq!(polygon.len(), 5);
    }

    #[test]
    fn test_parse_polygon_invalid() {
        // Not enough points
        let result = AreaQuery::parse_polygon("POLYGON((-100 35, -98 35, -100 35))");
        assert!(result.is_err());

        // Missing parentheses
        let result = AreaQuery::parse_polygon("POLYGON(-100 35, -98 35, -98 37, -100 37, -100 35)");
        assert!(result.is_err());

        // Not a polygon
        let result = AreaQuery::parse_polygon("POINT(-100 35)");
        assert!(result.is_err());
    }

    #[test]
    fn test_area_query_bbox() {
        let area_query = AreaQuery {
            polygon: vec![
                (-100.0, 35.0),
                (-98.0, 35.0),
                (-98.0, 37.0),
                (-100.0, 37.0),
                (-100.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };

        let bbox = area_query.bbox();
        assert_eq!(bbox.west, -100.0);
        assert_eq!(bbox.east, -98.0);
        assert_eq!(bbox.south, 35.0);
        assert_eq!(bbox.north, 37.0);
    }

    #[test]
    fn test_area_query_contains_point() {
        let area_query = AreaQuery {
            polygon: vec![
                (-100.0, 35.0),
                (-98.0, 35.0),
                (-98.0, 37.0),
                (-100.0, 37.0),
                (-100.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };

        // Point inside
        assert!(area_query.contains_point(-99.0, 36.0));

        // Point outside
        assert!(!area_query.contains_point(-101.0, 36.0));
        assert!(!area_query.contains_point(-99.0, 38.0));

        // Point on edge (behavior may vary)
        // We test a clearly inside point near the edge
        assert!(area_query.contains_point(-99.99, 35.01));
    }

    #[test]
    fn test_area_query_area() {
        let area_query = AreaQuery {
            polygon: vec![
                (-100.0, 35.0),
                (-98.0, 35.0),
                (-98.0, 37.0),
                (-100.0, 37.0),
                (-100.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };

        let area = area_query.area_sq_degrees();
        // 2 degrees x 2 degrees = 4 sq degrees
        assert!((area - 4.0).abs() < 0.01);
    }

    // =========== RadiusQuery tests ===========

    #[test]
    fn test_distance_unit_parse() {
        assert_eq!(DistanceUnit::parse("km").unwrap(), DistanceUnit::Kilometers);
        assert_eq!(DistanceUnit::parse("KM").unwrap(), DistanceUnit::Kilometers);
        assert_eq!(
            DistanceUnit::parse("kilometers").unwrap(),
            DistanceUnit::Kilometers
        );
        assert_eq!(DistanceUnit::parse("mi").unwrap(), DistanceUnit::Miles);
        assert_eq!(DistanceUnit::parse("miles").unwrap(), DistanceUnit::Miles);
        assert_eq!(DistanceUnit::parse("m").unwrap(), DistanceUnit::Meters);
        assert_eq!(DistanceUnit::parse("meters").unwrap(), DistanceUnit::Meters);
        assert_eq!(
            DistanceUnit::parse("nm").unwrap(),
            DistanceUnit::NauticalMiles
        );
        assert_eq!(
            DistanceUnit::parse("nautical_miles").unwrap(),
            DistanceUnit::NauticalMiles
        );

        assert!(DistanceUnit::parse("invalid").is_err());
    }

    #[test]
    fn test_distance_unit_conversions() {
        // 1 km = 1000 m
        assert!((DistanceUnit::Kilometers.to_meters(1.0) - 1000.0).abs() < 0.01);

        // 1 mile = 1609.344 m
        assert!((DistanceUnit::Miles.to_meters(1.0) - 1609.344).abs() < 0.01);

        // 1 m = 1 m
        assert!((DistanceUnit::Meters.to_meters(1.0) - 1.0).abs() < 0.01);

        // 1 nm = 1852 m
        assert!((DistanceUnit::NauticalMiles.to_meters(1.0) - 1852.0).abs() < 0.01);

        // km conversion
        assert!((DistanceUnit::Miles.to_kilometers(1.0) - 1.609344).abs() < 0.001);
    }

    #[test]
    fn test_radius_query_parse_within() {
        assert!((RadiusQuery::parse_within("100").unwrap() - 100.0).abs() < 0.01);
        assert!((RadiusQuery::parse_within("50.5").unwrap() - 50.5).abs() < 0.01);
        assert!((RadiusQuery::parse_within(" 25 ").unwrap() - 25.0).abs() < 0.01);

        // Invalid values
        assert!(RadiusQuery::parse_within("abc").is_err());
        assert!(RadiusQuery::parse_within("-10").is_err());
        assert!(RadiusQuery::parse_within("0").is_err());
    }

    #[test]
    fn test_radius_query_new() {
        let query = RadiusQuery::new(-97.5, 35.2, 100.0, DistanceUnit::Kilometers);
        assert_eq!(query.center_lon, -97.5);
        assert_eq!(query.center_lat, 35.2);
        assert!((query.radius_meters - 100_000.0).abs() < 0.01);
        assert!((query.radius_km() - 100.0).abs() < 0.01);
    }

    #[test]
    fn test_haversine_distance() {
        // Distance from London to Paris is approximately 344 km
        let london = (-0.1276, 51.5074);
        let paris = (2.3522, 48.8566);

        let distance_m = RadiusQuery::haversine_distance(london.0, london.1, paris.0, paris.1);
        let distance_km = distance_m / 1000.0;

        // Should be approximately 344 km (allow some tolerance)
        assert!(
            (distance_km - 344.0).abs() < 5.0,
            "Distance was {} km",
            distance_km
        );
    }

    #[test]
    fn test_haversine_distance_same_point() {
        let distance = RadiusQuery::haversine_distance(-97.5, 35.2, -97.5, 35.2);
        assert!(distance.abs() < 0.001);
    }

    #[test]
    fn test_radius_query_contains_point() {
        // 100 km radius around Oklahoma City (-97.5, 35.5)
        let query = RadiusQuery::new(-97.5, 35.5, 100.0, DistanceUnit::Kilometers);

        // Center point should be inside
        assert!(query.contains_point(-97.5, 35.5));

        // Point 50 km away should be inside (approximately 0.5 degrees at this latitude)
        assert!(query.contains_point(-97.0, 35.5));

        // Point 200 km away should be outside
        assert!(!query.contains_point(-95.0, 35.5));
    }

    #[test]
    fn test_radius_query_bounding_box() {
        // 100 km radius around the equator
        let query = RadiusQuery::new(0.0, 0.0, 100.0, DistanceUnit::Kilometers);
        let bbox = query.bounding_box();

        // At the equator, 100 km ≈ 0.9 degrees
        assert!(bbox.west < -0.8);
        assert!(bbox.east > 0.8);
        assert!(bbox.south < -0.8);
        assert!(bbox.north > 0.8);

        // Should be symmetric around center
        assert!((bbox.west + bbox.east).abs() < 0.01);
        assert!((bbox.south + bbox.north).abs() < 0.01);
    }

    #[test]
    fn test_radius_query_bounding_box_high_latitude() {
        // 100 km radius at 60° latitude - longitude degrees should be wider
        let query = RadiusQuery::new(0.0, 60.0, 100.0, DistanceUnit::Kilometers);
        let bbox = query.bounding_box();

        // At 60°N, 100 km ≈ 1.8 degrees longitude (twice as much as at equator)
        assert!(bbox.west < -1.5);
        assert!(bbox.east > 1.5);

        // Latitude should still be ~0.9 degrees
        assert!((bbox.north - 60.0 - 0.9).abs() < 0.1);
    }

    // =========== TrajectoryQuery tests ===========

    #[test]
    fn test_parse_linestring_2d() {
        let result =
            TrajectoryQuery::parse_coords("LINESTRING(-3.53 50.72, -3.35 50.92, -3.11 51.02)")
                .unwrap();
        assert_eq!(result.line_type, LineStringType::LineString);
        assert_eq!(result.waypoints.len(), 3);
        assert!(!result.is_multi);

        assert_eq!(result.waypoints[0].lon, -3.53);
        assert_eq!(result.waypoints[0].lat, 50.72);
        assert!(result.waypoints[0].z.is_none());
        assert!(result.waypoints[0].m.is_none());
    }

    #[test]
    fn test_parse_linestring_lowercase() {
        let result = TrajectoryQuery::parse_coords("linestring(-3.53 50.72, -3.35 50.92)").unwrap();
        assert_eq!(result.line_type, LineStringType::LineString);
        assert_eq!(result.waypoints.len(), 2);
    }

    #[test]
    fn test_parse_linestringz() {
        let result = TrajectoryQuery::parse_coords(
            "LINESTRINGZ(-3.53 50.72 100, -3.35 50.92 200, -3.11 51.02 300)",
        )
        .unwrap();
        assert_eq!(result.line_type, LineStringType::LineStringZ);
        assert_eq!(result.waypoints.len(), 3);

        assert_eq!(result.waypoints[0].lon, -3.53);
        assert_eq!(result.waypoints[0].lat, 50.72);
        assert_eq!(result.waypoints[0].z, Some(100.0));
        assert!(result.waypoints[0].m.is_none());

        assert_eq!(result.waypoints[2].z, Some(300.0));
    }

    #[test]
    fn test_parse_linestringm() {
        // Unix epoch times (e.g., 1560507000 = 2019-06-14T07:30:00Z)
        let result = TrajectoryQuery::parse_coords(
            "LINESTRINGM(-3.53 50.72 1560507000, -3.35 50.92 1560508800)",
        )
        .unwrap();
        assert_eq!(result.line_type, LineStringType::LineStringM);
        assert_eq!(result.waypoints.len(), 2);

        assert_eq!(result.waypoints[0].lon, -3.53);
        assert_eq!(result.waypoints[0].lat, 50.72);
        assert!(result.waypoints[0].z.is_none());
        assert_eq!(result.waypoints[0].m, Some(1560507000));

        assert_eq!(result.waypoints[1].m, Some(1560508800));
    }

    #[test]
    fn test_parse_linestringzm() {
        let result = TrajectoryQuery::parse_coords(
            "LINESTRINGZM(-3.53 50.72 100 1560507000, -3.35 50.92 200 1560508800)",
        )
        .unwrap();
        assert_eq!(result.line_type, LineStringType::LineStringZM);
        assert_eq!(result.waypoints.len(), 2);

        assert_eq!(result.waypoints[0].lon, -3.53);
        assert_eq!(result.waypoints[0].lat, 50.72);
        assert_eq!(result.waypoints[0].z, Some(100.0));
        assert_eq!(result.waypoints[0].m, Some(1560507000));
    }

    #[test]
    fn test_parse_multilinestring() {
        let result = TrajectoryQuery::parse_coords(
            "MULTILINESTRING((-3.53 50.72, -3.35 50.92), (-3.11 51.02, -2.85 51.42))",
        )
        .unwrap();
        assert_eq!(result.line_type, LineStringType::LineString);
        assert_eq!(result.waypoints.len(), 4); // Concatenated
        assert!(result.is_multi);

        assert_eq!(result.waypoints[0].lon, -3.53);
        assert_eq!(result.waypoints[2].lon, -3.11);
    }

    #[test]
    fn test_parse_multilinestringz() {
        let result = TrajectoryQuery::parse_coords("MULTILINESTRINGZ((-3.53 50.72 100, -3.35 50.92 200), (-3.11 51.02 300, -2.85 51.42 400))").unwrap();
        assert_eq!(result.line_type, LineStringType::LineStringZ);
        assert_eq!(result.waypoints.len(), 4);
        assert!(result.is_multi);

        assert_eq!(result.waypoints[0].z, Some(100.0));
        assert_eq!(result.waypoints[3].z, Some(400.0));
    }

    #[test]
    fn test_parse_linestring_invalid_not_linestring() {
        let result = TrajectoryQuery::parse_coords("POINT(-3.53 50.72)");
        assert!(result.is_err());

        let result = TrajectoryQuery::parse_coords(
            "POLYGON((-3.53 50.72, -3.35 50.92, -3.11 51.02, -3.53 50.72))",
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_linestring_invalid_coords() {
        // Wrong number of coordinates for type
        let result = TrajectoryQuery::parse_coords("LINESTRING(-3.53 50.72 100, -3.35 50.92 200)"); // 3 coords but not Z type
        assert!(result.is_err());

        let result = TrajectoryQuery::parse_coords("LINESTRINGZ(-3.53 50.72, -3.35 50.92)"); // Missing Z
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_linestring_normalize_lon() {
        // Longitude outside [-180, 180] should be normalized, not rejected
        let result = TrajectoryQuery::parse_coords("LINESTRING(-200 50.72, -3.35 50.92)");
        assert!(result.is_ok());
        let trajectory = result.unwrap();
        // -200 should normalize to 160
        assert!((trajectory.waypoints[0].lon - 160.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_linestring_out_of_range_lat() {
        // Latitude outside [-90, 90] should still be rejected (can't normalize)
        let result = TrajectoryQuery::parse_coords("LINESTRING(-3.53 100, -3.35 50.92)");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));
    }

    #[test]
    fn test_trajectory_query_bounding_box() {
        let mut query = TrajectoryQuery::new();
        query.waypoints = vec![
            TrajectoryWaypoint::new_2d(-100.0, 35.0),
            TrajectoryWaypoint::new_2d(-98.0, 37.0),
            TrajectoryWaypoint::new_2d(-96.0, 36.0),
        ];

        let bbox = query.bounding_box();
        assert_eq!(bbox.west, -100.0);
        assert_eq!(bbox.east, -96.0);
        assert_eq!(bbox.south, 35.0);
        assert_eq!(bbox.north, 37.0);
    }

    #[test]
    fn test_trajectory_query_path_length() {
        let mut query = TrajectoryQuery::new();
        // Approximately 100 km apart at mid-latitudes
        query.waypoints = vec![
            TrajectoryWaypoint::new_2d(0.0, 0.0),
            TrajectoryWaypoint::new_2d(1.0, 0.0), // ~111 km at equator
        ];

        let length = query.path_length_meters();
        assert!((length - 111_000.0).abs() < 1000.0); // Within 1 km
    }

    #[test]
    fn test_trajectory_query_time_range() {
        let mut query = TrajectoryQuery::new();
        query.waypoints = vec![
            TrajectoryWaypoint::new_3d_m(-3.53, 50.72, 1560507000),
            TrajectoryWaypoint::new_3d_m(-3.35, 50.92, 1560510600),
            TrajectoryWaypoint::new_3d_m(-3.11, 51.02, 1560508800),
        ];

        let (min, max) = query.time_range().unwrap();
        assert_eq!(min, 1560507000);
        assert_eq!(max, 1560510600);
    }

    #[test]
    fn test_trajectory_query_z_range() {
        let mut query = TrajectoryQuery::new();
        query.waypoints = vec![
            TrajectoryWaypoint::new_3d_z(-3.53, 50.72, 100.0),
            TrajectoryWaypoint::new_3d_z(-3.35, 50.92, 500.0),
            TrajectoryWaypoint::new_3d_z(-3.11, 51.02, 300.0),
        ];

        let (min, max) = query.z_range().unwrap();
        assert_eq!(min, 100.0);
        assert_eq!(max, 500.0);
    }

    #[test]
    fn test_linestring_type_has_z_m() {
        assert!(!LineStringType::LineString.has_z());
        assert!(!LineStringType::LineString.has_m());

        assert!(LineStringType::LineStringZ.has_z());
        assert!(!LineStringType::LineStringZ.has_m());

        assert!(!LineStringType::LineStringM.has_z());
        assert!(LineStringType::LineStringM.has_m());

        assert!(LineStringType::LineStringZM.has_z());
        assert!(LineStringType::LineStringZM.has_m());
    }

    #[test]
    fn test_area_query_uses_crossing_notation() {
        // Polygon with crossing notation (170 to -170, crossing the dateline)
        // This should be detected as crossing notation
        let crossing_polygon = AreaQuery {
            polygon: vec![
                (170.0, 35.0),
                (-170.0, 35.0),
                (-170.0, 45.0),
                (170.0, 45.0),
                (170.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };
        let result = crossing_polygon.uses_crossing_notation();
        assert!(result.is_some());
        let (from, to) = result.unwrap();
        assert!((from - 170.0).abs() < 0.01);
        assert!((to - (-170.0)).abs() < 0.01);

        // Polygon with extended notation (170 to 190, same area but unambiguous)
        // This should NOT be detected as crossing notation
        let extended_polygon = AreaQuery {
            polygon: vec![
                (170.0, 35.0),
                (190.0, 35.0),
                (190.0, 45.0),
                (170.0, 45.0),
                (170.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };
        assert!(extended_polygon.uses_crossing_notation().is_none());

        // Normal polygon (not crossing dateline)
        let normal_polygon = AreaQuery {
            polygon: vec![
                (-100.0, 35.0),
                (-95.0, 35.0),
                (-95.0, 40.0),
                (-100.0, 40.0),
                (-100.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };
        assert!(normal_polygon.uses_crossing_notation().is_none());

        // Wide polygon that doesn't cross (but is large)
        let wide_polygon = AreaQuery {
            polygon: vec![
                (-150.0, 35.0),
                (150.0, 35.0),
                (150.0, 45.0),
                (-150.0, 45.0),
                (-150.0, 35.0),
            ],
            z: None,
            datetime: None,
            parameter_names: None,
            crs: None,
        };
        // This goes from -150 to 150 (300 degrees the "short way")
        // The jump is 300 degrees which is > 180, and crosses sign
        // So this SHOULD be detected as crossing notation
        assert!(wide_polygon.uses_crossing_notation().is_some());
    }

    // =========== ForecastHourQuery tests ===========

    #[test]
    fn test_forecast_hour_query_single() {
        let query = ForecastHourQuery::parse("6").unwrap();
        assert!(matches!(query, ForecastHourQuery::Single(6)));
        assert!(!query.is_multi());
        assert!(!query.is_range());
    }

    #[test]
    fn test_forecast_hour_query_single_with_spaces() {
        let query = ForecastHourQuery::parse(" 12 ").unwrap();
        assert!(matches!(query, ForecastHourQuery::Single(12)));
    }

    #[test]
    fn test_forecast_hour_query_list() {
        let query = ForecastHourQuery::parse("0,6,12,24").unwrap();
        if let ForecastHourQuery::List(hours) = query {
            assert_eq!(hours, vec![0, 6, 12, 24]);
        } else {
            panic!("Expected List");
        }
    }

    #[test]
    fn test_forecast_hour_query_list_with_spaces() {
        let query = ForecastHourQuery::parse(" 0 , 6 , 12 ").unwrap();
        if let ForecastHourQuery::List(hours) = query {
            assert_eq!(hours, vec![0, 6, 12]);
        } else {
            panic!("Expected List");
        }
    }

    #[test]
    fn test_forecast_hour_query_list_single_becomes_single() {
        let query = ForecastHourQuery::parse("6,").unwrap();
        assert!(matches!(query, ForecastHourQuery::Single(6)));
    }

    #[test]
    fn test_forecast_hour_query_range() {
        let query = ForecastHourQuery::parse("0/24").unwrap();
        if let ForecastHourQuery::Range { start, end, step } = query {
            assert_eq!(start, 0);
            assert_eq!(end, 24);
            assert!(step.is_none());
        } else {
            panic!("Expected Range");
        }
        assert!(query.is_range());
        assert!(query.is_multi());
    }

    #[test]
    fn test_forecast_hour_query_range_with_step() {
        let query = ForecastHourQuery::parse("0/24/6").unwrap();
        if let ForecastHourQuery::Range { start, end, step } = query {
            assert_eq!(start, 0);
            assert_eq!(end, 24);
            assert_eq!(step, Some(6));
        } else {
            panic!("Expected Range");
        }
    }

    #[test]
    fn test_forecast_hour_query_range_invalid_order() {
        let result = ForecastHourQuery::parse("24/0");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));
    }

    #[test]
    fn test_forecast_hour_query_range_invalid_step() {
        let result = ForecastHourQuery::parse("0/24/0");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));

        let result = ForecastHourQuery::parse("0/24/-1");
        assert!(matches!(result, Err(CoordinateParseError::OutOfRange(_))));
    }

    #[test]
    fn test_forecast_hour_query_invalid_value() {
        let result = ForecastHourQuery::parse("abc");
        assert!(matches!(
            result,
            Err(CoordinateParseError::InvalidCoordinate(_))
        ));
    }

    #[test]
    fn test_forecast_hour_query_expand_single() {
        let query = ForecastHourQuery::Single(6);
        let available = vec![0, 1, 2, 3, 6, 12, 24];

        let expanded = query.expand(&available);
        assert_eq!(expanded, vec![6]);

        // Not available
        let query = ForecastHourQuery::Single(48);
        let expanded = query.expand(&available);
        assert!(expanded.is_empty());
    }

    #[test]
    fn test_forecast_hour_query_expand_list() {
        let query = ForecastHourQuery::List(vec![0, 6, 12, 48]);
        let available = vec![0, 1, 2, 3, 6, 12, 24];

        let expanded = query.expand(&available);
        assert_eq!(expanded, vec![0, 6, 12]); // 48 not available
    }

    #[test]
    fn test_forecast_hour_query_expand_range_no_step() {
        let query = ForecastHourQuery::Range {
            start: 0,
            end: 12,
            step: None,
        };
        let available = vec![0, 1, 2, 3, 6, 12, 24, 48];

        let expanded = query.expand(&available);
        assert_eq!(expanded, vec![0, 1, 2, 3, 6, 12]); // All available in range
    }

    #[test]
    fn test_forecast_hour_query_expand_range_with_step() {
        let query = ForecastHourQuery::Range {
            start: 0,
            end: 24,
            step: Some(6),
        };
        let available = vec![0, 1, 2, 3, 6, 12, 18, 24, 48];

        let expanded = query.expand(&available);
        assert_eq!(expanded, vec![0, 6, 12, 18, 24]);
    }

    #[test]
    fn test_forecast_hour_query_expand_range_with_step_missing() {
        let query = ForecastHourQuery::Range {
            start: 0,
            end: 24,
            step: Some(6),
        };
        // Missing hour 18
        let available = vec![0, 1, 2, 3, 6, 12, 24, 48];

        let expanded = query.expand(&available);
        assert_eq!(expanded, vec![0, 6, 12, 24]); // 18 skipped
    }

    #[test]
    fn test_forecast_hour_query_to_vec() {
        let single = ForecastHourQuery::Single(6);
        assert_eq!(single.to_vec(), vec![6]);

        let list = ForecastHourQuery::List(vec![0, 6, 12]);
        assert_eq!(list.to_vec(), vec![0, 6, 12]);

        let range_no_step = ForecastHourQuery::Range {
            start: 0,
            end: 24,
            step: None,
        };
        assert_eq!(range_no_step.to_vec(), vec![0, 24]); // Just bounds

        let range_with_step = ForecastHourQuery::Range {
            start: 0,
            end: 12,
            step: Some(3),
        };
        assert_eq!(range_with_step.to_vec(), vec![0, 3, 6, 9, 12]);
    }
}
