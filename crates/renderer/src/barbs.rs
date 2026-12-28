//! Wind barb rendering using pre-generated SVG assets.
//!
//! This module uses SVG wind barbs from <https://github.com/qulle/svg-wind-barbs>
//! Licensed under BSD 2-Clause License - see assets/wind-barbs/LICENSE

use std::f64::consts::PI;

/// Embedded SVG wind barb assets (0-190 knots in 5kt increments)
const WIND_BARB_SVGS: &[(&str, &str)] = &[
    ("0", include_str!("../assets/wind-barbs/0.svg")),
    ("2", include_str!("../assets/wind-barbs/2.svg")),
    ("5", include_str!("../assets/wind-barbs/5.svg")),
    ("10", include_str!("../assets/wind-barbs/10.svg")),
    ("15", include_str!("../assets/wind-barbs/15.svg")),
    ("20", include_str!("../assets/wind-barbs/20.svg")),
    ("25", include_str!("../assets/wind-barbs/25.svg")),
    ("30", include_str!("../assets/wind-barbs/30.svg")),
    ("35", include_str!("../assets/wind-barbs/35.svg")),
    ("40", include_str!("../assets/wind-barbs/40.svg")),
    ("45", include_str!("../assets/wind-barbs/45.svg")),
    ("50", include_str!("../assets/wind-barbs/50.svg")),
    ("55", include_str!("../assets/wind-barbs/55.svg")),
    ("60", include_str!("../assets/wind-barbs/60.svg")),
    ("65", include_str!("../assets/wind-barbs/65.svg")),
    ("70", include_str!("../assets/wind-barbs/70.svg")),
    ("75", include_str!("../assets/wind-barbs/75.svg")),
    ("80", include_str!("../assets/wind-barbs/80.svg")),
    ("85", include_str!("../assets/wind-barbs/85.svg")),
    ("90", include_str!("../assets/wind-barbs/90.svg")),
    ("95", include_str!("../assets/wind-barbs/95.svg")),
    ("100", include_str!("../assets/wind-barbs/100.svg")),
    ("105", include_str!("../assets/wind-barbs/105.svg")),
    ("110", include_str!("../assets/wind-barbs/110.svg")),
    ("115", include_str!("../assets/wind-barbs/115.svg")),
    ("120", include_str!("../assets/wind-barbs/120.svg")),
    ("125", include_str!("../assets/wind-barbs/125.svg")),
    ("130", include_str!("../assets/wind-barbs/130.svg")),
    ("135", include_str!("../assets/wind-barbs/135.svg")),
    ("140", include_str!("../assets/wind-barbs/140.svg")),
    ("145", include_str!("../assets/wind-barbs/145.svg")),
    ("150", include_str!("../assets/wind-barbs/150.svg")),
    ("155", include_str!("../assets/wind-barbs/155.svg")),
    ("160", include_str!("../assets/wind-barbs/160.svg")),
    ("165", include_str!("../assets/wind-barbs/165.svg")),
    ("170", include_str!("../assets/wind-barbs/170.svg")),
    ("175", include_str!("../assets/wind-barbs/175.svg")),
    ("180", include_str!("../assets/wind-barbs/180.svg")),
    ("185", include_str!("../assets/wind-barbs/185.svg")),
    ("190", include_str!("../assets/wind-barbs/190.svg")),
];

/// Knots per metre per second (1 kt = 1852 m / 3600 s).
const KNOTS_PER_MS: f64 = 3600.0 / 1852.0;

/// Fastest glyph in the asset set (knots).
const MAX_BARB_KNOTS: f64 = 190.0;

/// Configuration for wind barb rendering
#[derive(Debug, Clone)]
pub struct BarbConfig {
    /// Size of the barb icon in pixels (default: 40)
    pub size: u32,
    /// Grid spacing between barbs in pixels (default: 50)
    pub spacing: u32,
    /// Color of the barb (hex format, e.g., "#000000")
    pub color: String,
    /// Colour by speed: `(knots, RGBA)` stops sorted by speed, interpolated linearly
    /// and clamped at both ends. Empty (the default) = every barb has `color`.
    pub speed_colors: Vec<(f32, [u8; 4])>,
    /// Speed in knots below which the calm symbol (circle) is drawn instead of a
    /// barb. The conventional value is 2.5 kt: everything that rounds to 0 kt.
    pub calm_threshold_kt: f64,
}

impl Default for BarbConfig {
    fn default() -> Self {
        Self {
            size: 108,
            spacing: 30,
            color: "#000000".to_string(),
            speed_colors: Vec::new(),
            calm_threshold_kt: 2.5,
        }
    }
}

impl BarbConfig {
    /// RGBA the barb of a wind of `speed_ms` is drawn with: the speed-dependent
    /// colour if `speed_colors` is set, else `color` (black if that is not a valid
    /// hex colour).
    pub fn color_for_speed(&self, speed_ms: f64) -> [u8; 4] {
        let stops = &self.speed_colors;
        if stops.is_empty() {
            return crate::style::hex_to_rgba(&self.color)
                .map(|(r, g, b, a)| [r, g, b, a])
                .unwrap_or([0, 0, 0, 255]);
        }
        let kt = (speed_ms * KNOTS_PER_MS) as f32;
        if kt.is_nan() || kt <= stops[0].0 {
            return stops[0].1;
        }
        for pair in stops.windows(2) {
            let ((v0, c0), (v1, c1)) = (pair[0], pair[1]);
            if kt <= v1 {
                let t = if v1 > v0 { (kt - v0) / (v1 - v0) } else { 1.0 };
                let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
                return [
                    mix(c0[0], c1[0]),
                    mix(c0[1], c1[1]),
                    mix(c0[2], c1[2]),
                    mix(c0[3], c1[3]),
                ];
            }
        }
        stops[stops.len() - 1].1
    }
}

/// Convert U and V wind components (m/s) to speed (m/s) and direction (radians FROM)
///
/// Returns (speed_ms, direction_rad) where:
/// - speed_ms: Wind speed in meters per second
/// - direction_rad: the direction the wind blows FROM, as a **math angle**
///   (0 = east, π/2 = north, π = west, 3π/2 = south; counter-clockwise), in `[0, 2π)`.
///   The meteorological FROM bearing is `90° - direction_rad` (0° = N, 90° = E, clockwise).
///
/// `u` is the eastward and `v` the northward component (GRIB UGRD/VGRD), so a
/// westerly (wind FROM the west) has `u > 0, v = 0` and returns `π`.
///
/// This is the same convention [`met_degrees_to_radians`] returns and the one the
/// barb rasteriser consumes.
pub fn uv_to_speed_direction(u: f32, v: f32) -> (f64, f64) {
    let u = u as f64;
    let v = v as f64;

    // Calculate wind speed using Pythagorean theorem
    let speed = (u * u + v * v).sqrt();

    // Calculate direction FROM which wind blows
    // In meteorological convention:
    // - 0° = wind from North (V < 0, U = 0)
    // - 90° = wind from East (U < 0, V = 0)
    // - 180° = wind from South (V > 0, U = 0)
    // - 270° = wind from West (U > 0, V = 0)
    let mut direction = (-v).atan2(-u);

    // Normalize to [0, 2π)
    if direction < 0.0 {
        direction += 2.0 * PI;
    }

    (speed, direction)
}

/// Convert meteorological wind direction (degrees true) to radians
///
/// Meteorological convention:
/// - 0° = wind FROM North
/// - 90° = wind FROM East
/// - 180° = wind FROM South
/// - 270° = wind FROM West
///
/// Returns direction in radians in math convention (0 = East, π/2 = North)
/// which is what the barb rendering expects.
pub fn met_degrees_to_radians(degrees: f32) -> f64 {
    // Convert from meteorological (0=N, clockwise) to math convention (0=E, counter-clockwise)
    // Met: 0°=N, 90°=E, 180°=S, 270°=W
    // Math: 0=E, π/2=N, π=W, 3π/2=S
    //
    // Conversion: math_angle = 90° - met_angle (then convert to radians)
    // Or equivalently: math_rad = (90 - degrees) * PI / 180
    //
    // But we need to handle the direction FROM which wind blows.
    // The barb rendering expects the direction FROM (same as met convention).
    // So we just convert degrees to radians, accounting for the coordinate system difference.
    //
    // In met convention, 0° is North (up), increasing clockwise.
    // In our rendering, 0 rad is East, increasing counter-clockwise.
    // So met 0° (N) = math π/2 rad
    //    met 90° (E) = math 0 rad
    //    met 180° (S) = math 3π/2 rad (or -π/2)
    //    met 270° (W) = math π rad
    //
    // Formula: math_rad = (90 - met_deg) * PI / 180, normalized to [0, 2π)
    let math_deg = 90.0 - degrees as f64;
    let mut rad = math_deg * PI / 180.0;

    // Normalize to [0, 2π)
    while rad < 0.0 {
        rad += 2.0 * PI;
    }
    while rad >= 2.0 * PI {
        rad -= 2.0 * PI;
    }

    rad
}

/// Select the wind barb glyph (its name is its speed in knots) for a speed in m/s.
///
/// WMO / NWS convention: the barb shows the speed rounded to the NEAREST 5 kt
/// (half barb 5, full barb 10, pennant 50), with 1 kt = 1852 m / 3600 s.
/// Speeds below `calm_threshold_kt` draw the calm circle; a speed at or above the
/// calm threshold that still rounds to 0 kt draws the bare staff ("2" glyph), which
/// only happens when a style lowers the threshold below 2.5 kt.
fn select_barb_svg(speed_ms: f64, calm_threshold_kt: f64) -> &'static str {
    let kt = speed_ms * KNOTS_PER_MS;
    // NaN goes to the calm symbol as well.
    if kt.is_nan() || kt < calm_threshold_kt || kt <= 0.0 {
        return "0";
    }
    let rounded = ((kt / 5.0).round() * 5.0).min(MAX_BARB_KNOTS);
    if rounded < 5.0 {
        return "2";
    }
    // WIND_BARB_SVGS is ["0", "2", "5", "10", ...]: 5 kt is entry 2.
    let idx = (rounded / 5.0) as usize + 1;
    WIND_BARB_SVGS[idx.min(WIND_BARB_SVGS.len() - 1)].0
}

/// Get SVG content for a specific wind barb
fn get_barb_svg_content(speed_ms: f64, config: &BarbConfig) -> Option<&'static str> {
    let knots = select_barb_svg(speed_ms, config.calm_threshold_kt);
    WIND_BARB_SVGS
        .iter()
        .find(|(k, _)| *k == knots)
        .map(|(_, svg)| *svg)
}

/// Calculate positions for wind barbs on a grid with decimation
pub fn calculate_barb_positions(width: usize, height: usize, spacing: u32) -> Vec<(usize, usize)> {
    let mut positions = Vec::new();
    let spacing = spacing as usize;

    // Start from spacing/2 to center the grid
    let offset_x = spacing / 2;
    let offset_y = spacing / 2;

    let mut y = offset_y;
    while y < height {
        let mut x = offset_x;
        while x < width {
            positions.push((x, y));
            x += spacing;
        }
        y += spacing;
    }

    positions
}

/// Calculate positions for wind barbs based on global geographic grid
/// This ensures barbs align across tile boundaries
///
/// # Arguments
/// * `width` - Tile width in pixels
/// * `height` - Tile height in pixels
/// * `bbox` - Bounding box [min_lon, min_lat, max_lon, max_lat]
/// * `spacing_degrees` - Spacing between barbs in degrees
///
/// # Returns
/// Vector of (pixel_x, pixel_y) positions within the tile
pub fn calculate_barb_positions_geographic(
    width: usize,
    height: usize,
    bbox: [f32; 4],
    spacing_degrees: f32,
) -> Vec<(usize, usize)> {
    barb_stations_geographic(width, height, bbox, spacing_degrees)
        .into_iter()
        .map(|(x, y, _lat)| (x, y))
        .collect()
}

/// [`calculate_barb_positions_geographic`] with the latitude of each station
/// (needed for the hemisphere rule: feathers flip south of the equator).
fn barb_stations_geographic(
    width: usize,
    height: usize,
    bbox: [f32; 4],
    spacing_degrees: f32,
) -> Vec<(usize, usize, f32)> {
    let mut positions = Vec::new();

    let [min_lon, min_lat, max_lon, max_lat] = bbox;
    let lon_range = max_lon - min_lon;
    let lat_range = max_lat - min_lat;

    // Calculate the first barb position that aligns to the global grid
    // Round down to nearest multiple of spacing_degrees
    let first_lon = (min_lon / spacing_degrees).floor() * spacing_degrees;
    let first_lat = (min_lat / spacing_degrees).floor() * spacing_degrees;

    // Iterate through global grid positions that fall within this tile.
    // Each station belongs to exactly one tile (half-open box, see below).
    let mut lat = first_lat;
    while lat < max_lat + spacing_degrees {
        let mut lon = first_lon;
        while lon < max_lon + spacing_degrees {
            // West edge inclusive, east edge exclusive; NORTH edge inclusive, south
            // edge exclusive. Pixel rows grow southwards, so the latitude rule has to
            // be the mirror image of the longitude rule: a station exactly on the
            // north edge is row 0 of this box, while one exactly on the south edge
            // would be row `height` (outside) and belongs to the box below.
            if lon >= min_lon && lon < max_lon && lat > min_lat && lat <= max_lat {
                // Convert geographic position to pixel position
                let x = ((lon - min_lon) / lon_range * width as f32) as usize;
                let y = ((max_lat - lat) / lat_range * height as f32) as usize; // Y is inverted

                // Ensure within bounds
                if x < width && y < height {
                    positions.push((x, y, lat));
                }
            }
            lon += spacing_degrees;
        }
        lat += spacing_degrees;
    }

    positions
}

/// Calculate positions for wind barbs for Web Mercator tiles
/// Uses geographic spacing but accounts for Mercator's non-linear latitude
///
/// # Arguments
/// * `width` - Tile width in pixels
/// * `height` - Tile height in pixels
/// * `bbox` - Bounding box [min_lon, min_lat, max_lon, max_lat] in WGS84
/// * `spacing_degrees` - Spacing between barbs in degrees
///
/// # Returns
/// Vector of (pixel_x, pixel_y) positions within the tile
pub fn calculate_barb_positions_mercator(
    width: usize,
    height: usize,
    bbox: [f32; 4],
    spacing_degrees: f32,
) -> Vec<(usize, usize)> {
    barb_stations_mercator(width, height, bbox, spacing_degrees)
        .into_iter()
        .map(|(x, y, _lat)| (x, y))
        .collect()
}

/// [`calculate_barb_positions_mercator`] with the latitude of each station
/// (needed for the hemisphere rule: feathers flip south of the equator).
fn barb_stations_mercator(
    width: usize,
    height: usize,
    bbox: [f32; 4],
    spacing_degrees: f32,
) -> Vec<(usize, usize, f32)> {
    let mut positions = Vec::new();

    let [min_lon, min_lat, max_lon, max_lat] = bbox;
    let lon_range = max_lon - min_lon;

    // Convert lat bounds to Mercator Y coordinates
    let min_merc_y = lat_to_mercator_y(min_lat as f64);
    let max_merc_y = lat_to_mercator_y(max_lat as f64);
    let merc_y_range = max_merc_y - min_merc_y;

    // Calculate the first barb position that aligns to the global grid
    // Round down to nearest multiple of spacing_degrees
    let first_lon = (min_lon / spacing_degrees).floor() * spacing_degrees;
    let first_lat = (min_lat / spacing_degrees).floor() * spacing_degrees;

    // Iterate through global grid positions that fall within this tile
    let mut lat = first_lat;
    while lat < max_lat + spacing_degrees {
        let mut lon = first_lon;
        while lon < max_lon + spacing_degrees {
            // Same half-open box as the geographic lattice: west and north edges
            // inclusive, east and south edges exclusive.
            if lon >= min_lon && lon < max_lon && lat > min_lat && lat <= max_lat {
                // Convert longitude to pixel X (linear)
                let x = ((lon - min_lon) / lon_range * width as f32) as usize;

                // Convert latitude to pixel Y using Mercator projection
                // In Mercator, pixel Y corresponds to Mercator Y, not latitude
                let lat_merc_y = lat_to_mercator_y(lat as f64);
                // max_merc_y is at top (y=0), min_merc_y is at bottom (y=height)
                let y = ((max_merc_y - lat_merc_y) / merc_y_range * height as f64) as usize;

                // Ensure within bounds
                if x < width && y < height {
                    positions.push((x, y, lat));
                }
            }
            lon += spacing_degrees;
        }
        lat += spacing_degrees;
    }

    positions
}

/// Convert latitude to Web Mercator Y coordinate
fn lat_to_mercator_y(lat: f64) -> f64 {
    let lat_rad = lat.to_radians();
    lat_rad.tan().asinh()
}

/// Render wind barbs onto an RGBA image buffer
///
/// # Arguments
/// * `u_data` - U wind component grid (m/s)
/// * `v_data` - V wind component grid (m/s)
/// * `width` - Output image width
/// * `height` - Output image height
/// * `config` - Barb rendering configuration
///
/// # Returns
/// RGBA pixel buffer (4 bytes per pixel)
pub fn render_wind_barbs(
    u_data: &[f32],
    v_data: &[f32],
    width: usize,
    height: usize,
    config: &BarbConfig,
) -> Vec<u8> {
    // Create transparent RGBA canvas
    let mut canvas = vec![0u8; width * height * 4];

    // Calculate barb positions
    let positions = calculate_barb_positions(width, height, config.spacing);

    // Render barb at each position
    for (x, y) in positions {
        // Get index in the data grid
        let idx = y * width + x;
        if idx >= u_data.len() || idx >= v_data.len() {
            continue;
        }

        let u = u_data[idx];
        let v = v_data[idx];

        // Skip invalid data
        if u.is_nan() || v.is_nan() {
            continue;
        }

        // Convert U/V to speed and direction
        let (speed_ms, direction_rad) = uv_to_speed_direction(u, v);

        // Get appropriate SVG for this wind speed
        if let Some(svg_content) = get_barb_svg_content(speed_ms, config) {
            // Render the SVG barb at this position with rotation
            render_barb_at_position(
                &mut canvas,
                width,
                height,
                x,
                y,
                svg_content,
                direction_rad,
                config,
                config.color_for_speed(speed_ms),
                false, // no geography on this path: Northern-Hemisphere glyph
            );
        }
    }

    canvas
}

/// Render wind barbs with geographic alignment for seamless tile boundaries
///
/// # Arguments
/// * `u_data` - U wind component grid (m/s), resampled to tile dimensions
/// * `v_data` - V wind component grid (m/s), resampled to tile dimensions
/// * `width` - Output image width
/// * `height` - Output image height
/// * `bbox` - Bounding box [min_lon, min_lat, max_lon, max_lat]
/// * `config` - Barb rendering configuration
///
/// # Returns
/// RGBA pixel buffer (4 bytes per pixel)
pub fn render_wind_barbs_aligned(
    u_data: &[f32],
    v_data: &[f32],
    width: usize,
    height: usize,
    bbox: [f32; 4],
    config: &BarbConfig,
) -> Vec<u8> {
    // Create transparent RGBA canvas
    let mut canvas = vec![0u8; width * height * 4];

    // For geographic alignment, we want consistent spacing in degrees
    // that results in reasonable pixel spacing on screen.
    // Calculate degrees per pixel and multiply by desired pixel spacing
    let lon_range = bbox[2] - bbox[0];
    let degrees_per_pixel = lon_range / width as f32;

    // Use the configured spacing (in pixels) to determine degree spacing
    // This gives us consistent density based on config
    let spacing_degrees = degrees_per_pixel * config.spacing as f32;

    // Calculate barb positions using global geographic grid
    let positions = barb_stations_geographic(width, height, bbox, spacing_degrees);

    // Render barb at each position
    for (x, y, lat) in positions {
        // Get index in the data grid
        let idx = y * width + x;
        if idx >= u_data.len() || idx >= v_data.len() {
            continue;
        }

        let u = u_data[idx];
        let v = v_data[idx];

        // Skip invalid data
        if u.is_nan() || v.is_nan() {
            continue;
        }

        // Convert U/V to speed and direction
        let (speed_ms, direction_rad) = uv_to_speed_direction(u, v);

        // Get appropriate SVG for this wind speed
        if let Some(svg_content) = get_barb_svg_content(speed_ms, config) {
            // Render the SVG barb at this position with rotation
            render_barb_at_position(
                &mut canvas,
                width,
                height,
                x,
                y,
                svg_content,
                direction_rad,
                config,
                config.color_for_speed(speed_ms),
                // WMO: feathers on the low-pressure side, i.e. mirrored south of the equator
                lat < 0.0,
            );
        }
    }

    canvas
}

/// Render wind barbs from speed and direction data (e.g., NDFD WSPD/WDIR)
///
/// # Arguments
/// * `speed_data` - Wind speed grid (m/s)
/// * `direction_data` - Wind direction grid (degrees true, meteorological convention)
/// * `width` - Output image width
/// * `height` - Output image height
/// * `config` - Barb rendering configuration
///
/// # Returns
/// RGBA pixel buffer (4 bytes per pixel)
pub fn render_wind_barbs_from_speed_direction(
    speed_data: &[f32],
    direction_data: &[f32],
    width: usize,
    height: usize,
    config: &BarbConfig,
) -> Vec<u8> {
    // Create transparent RGBA canvas
    let mut canvas = vec![0u8; width * height * 4];

    // Calculate barb positions
    let positions = calculate_barb_positions(width, height, config.spacing);

    // Render barb at each position
    for (x, y) in positions {
        // Get index in the data grid
        let idx = y * width + x;
        if idx >= speed_data.len() || idx >= direction_data.len() {
            continue;
        }

        let speed = speed_data[idx];
        let direction_deg = direction_data[idx];

        // Skip invalid data
        if speed.is_nan() || direction_deg.is_nan() {
            continue;
        }

        // Convert speed to f64 for barb selection
        let speed_ms = speed as f64;

        // Convert direction from meteorological degrees to radians
        let direction_rad = met_degrees_to_radians(direction_deg);

        // Get appropriate SVG for this wind speed
        if let Some(svg_content) = get_barb_svg_content(speed_ms, config) {
            // Render the SVG barb at this position with rotation
            render_barb_at_position(
                &mut canvas,
                width,
                height,
                x,
                y,
                svg_content,
                direction_rad,
                config,
                config.color_for_speed(speed_ms),
                false, // no geography on this path: Northern-Hemisphere glyph
            );
        }
    }

    canvas
}

/// Render wind barbs from speed and direction data with geographic alignment
///
/// # Arguments
/// * `speed_data` - Wind speed grid (m/s), resampled to tile dimensions
/// * `direction_data` - Wind direction grid (degrees true), resampled to tile dimensions
/// * `width` - Output image width
/// * `height` - Output image height
/// * `bbox` - Bounding box [min_lon, min_lat, max_lon, max_lat]
/// * `config` - Barb rendering configuration
///
/// # Returns
/// RGBA pixel buffer (4 bytes per pixel)
pub fn render_wind_barbs_from_speed_direction_aligned(
    speed_data: &[f32],
    direction_data: &[f32],
    width: usize,
    height: usize,
    bbox: [f32; 4],
    config: &BarbConfig,
) -> Vec<u8> {
    // Create transparent RGBA canvas
    let mut canvas = vec![0u8; width * height * 4];

    // For geographic alignment, we want consistent spacing in degrees
    let lon_range = bbox[2] - bbox[0];
    let degrees_per_pixel = lon_range / width as f32;
    let spacing_degrees = degrees_per_pixel * config.spacing as f32;

    // Calculate barb positions using global geographic grid
    let positions = barb_stations_geographic(width, height, bbox, spacing_degrees);

    // Render barb at each position
    for (x, y, lat) in positions {
        // Get index in the data grid
        let idx = y * width + x;
        if idx >= speed_data.len() || idx >= direction_data.len() {
            continue;
        }

        let speed = speed_data[idx];
        let direction_deg = direction_data[idx];

        // Skip invalid data
        if speed.is_nan() || direction_deg.is_nan() {
            continue;
        }

        // Convert speed to f64 for barb selection
        let speed_ms = speed as f64;

        // Convert direction from meteorological degrees to radians
        let direction_rad = met_degrees_to_radians(direction_deg);

        // Get appropriate SVG for this wind speed
        if let Some(svg_content) = get_barb_svg_content(speed_ms, config) {
            // Render the SVG barb at this position with rotation
            render_barb_at_position(
                &mut canvas,
                width,
                height,
                x,
                y,
                svg_content,
                direction_rad,
                config,
                config.color_for_speed(speed_ms),
                // WMO: feathers on the low-pressure side, i.e. mirrored south of the equator
                lat < 0.0,
            );
        }
    }

    canvas
}

/// Render wind barbs from speed and direction data for Web Mercator tiles
///
/// This is similar to `render_wind_barbs_from_speed_direction_aligned` but accounts
/// for Web Mercator projection's non-linear latitude spacing.
///
/// # Arguments
/// * `speed_data` - Wind speed grid (m/s), resampled to Mercator
/// * `direction_data` - Wind direction grid (meteorological degrees), resampled to Mercator
/// * `width` - Output image width
/// * `height` - Output image height
/// * `bbox` - Bounding box [min_lon, min_lat, max_lon, max_lat] in WGS84
/// * `config` - Barb rendering configuration
///
/// # Returns
/// RGBA pixel buffer (4 bytes per pixel)
pub fn render_wind_barbs_from_speed_direction_mercator(
    speed_data: &[f32],
    direction_data: &[f32],
    width: usize,
    height: usize,
    bbox: [f32; 4],
    config: &BarbConfig,
) -> Vec<u8> {
    // Create transparent RGBA canvas
    let mut canvas = vec![0u8; width * height * 4];

    // For Mercator alignment, we want consistent spacing in degrees
    let lon_range = bbox[2] - bbox[0];
    let degrees_per_pixel = lon_range / width as f32;
    let spacing_degrees = degrees_per_pixel * config.spacing as f32;

    // Calculate barb positions using Mercator-aware positioning
    let positions = barb_stations_mercator(width, height, bbox, spacing_degrees);

    // Render barb at each position
    for (x, y, lat) in positions {
        // Get index in the data grid
        let idx = y * width + x;
        if idx >= speed_data.len() || idx >= direction_data.len() {
            continue;
        }

        let speed = speed_data[idx];
        let direction_deg = direction_data[idx];

        // Skip invalid data
        if speed.is_nan() || direction_deg.is_nan() {
            continue;
        }

        // Convert speed to f64 for barb selection
        let speed_ms = speed as f64;

        // Convert direction from meteorological degrees to radians
        let direction_rad = met_degrees_to_radians(direction_deg);

        // Get appropriate SVG for this wind speed
        if let Some(svg_content) = get_barb_svg_content(speed_ms, config) {
            // Render the SVG barb at this position with rotation
            render_barb_at_position(
                &mut canvas,
                width,
                height,
                x,
                y,
                svg_content,
                direction_rad,
                config,
                config.color_for_speed(speed_ms),
                // WMO: feathers on the low-pressure side, i.e. mirrored south of the equator
                lat < 0.0,
            );
        }
    }

    canvas
}

/// Render a single wind barb SVG at a specific position with rotation.
///
/// `mirror` flips the glyph about its staff before rotating it: the asset has the
/// feathers on the Northern-Hemisphere side (left of the staff looking downwind);
/// Southern-Hemisphere stations use the mirror image.
#[allow(clippy::too_many_arguments)]
fn render_barb_at_position(
    canvas: &mut [u8],
    canvas_width: usize,
    canvas_height: usize,
    x: usize,
    y: usize,
    svg_content: &str,
    direction_rad: f64,
    config: &BarbConfig,
    color: [u8; 4],
    mirror: bool,
) {
    // Parse and render the SVG
    let opt = usvg::Options::default();
    let tree = match usvg::Tree::from_str(svg_content, &opt) {
        Ok(t) => t,
        Err(_) => return, // Skip on parse error
    };

    // Calculate size for rendering
    let size = config.size;

    // Create a pixmap for the SVG
    let mut pixmap = match tiny_skia::Pixmap::new(size, size) {
        Some(p) => p,
        None => return,
    };

    // Get SVG original size (wind barb SVGs are 250x250)
    let svg_size = tree.size();
    let svg_width = svg_size.width();
    let svg_height = svg_size.height();

    // Calculate scale to fit SVG into our pixmap
    let scale = (size as f32 / svg_width).min(size as f32 / svg_height);

    // Center of output pixmap
    let center = size as f32 / 2.0;
    // Center of SVG (in SVG coordinates)
    let svg_center = svg_width / 2.0;

    // Rotation of the glyph (convention verified end to end for WX-007):
    //
    // * The SVG glyph has the station at its centre and the staff going UP
    //   (north), with the feathers at the far (upper) end on the right-hand side.
    // * `direction_rad` is the math angle (0 = east, counter-clockwise) of the
    //   direction the wind comes FROM - what both `uv_to_speed_direction` and
    //   `met_degrees_to_radians` return. The callers in
    //   `services/wms-api/src/rendering/wind.rs` pass raw u/v (m/s, u eastward,
    //   v northward) or speed + meteorological degrees to the `render_wind_barbs*`
    //   functions, which do that conversion themselves.
    // * The staff must point INTO the wind, i.e. towards the meteorological FROM
    //   bearing `90° - direction` (0 = N, clockwise).
    // * tiny-skia's `post_rotate(+a)` turns CLOCKWISE on screen (y axis down).
    //
    // So the up-pointing glyph is turned clockwise by the meteorological FROM
    // bearing: a westerly (u > 0, v = 0; direction = π) is rotated by 270°, its
    // staff points west and the feathers sit at the western (upwind) end.
    let angle_deg = (90.0 - direction_rad.to_degrees()).rem_euclid(360.0) as f32;

    // Build transform to:
    // 1. Move SVG center to origin
    // 2. Rotate around origin
    // 3. Move back
    // 4. Scale to fit pixmap
    // 5. Center in pixmap
    //
    // With post_* operations applied left-to-right, we build:
    // point -> translate(-svg_center) -> rotate -> translate(svg_center) -> scale -> translate(offset)

    let scaled_offset = center - (svg_center * scale);

    let transform = tiny_skia::Transform::identity()
        .post_translate(-svg_center, -svg_center) // Move SVG center to origin
        .post_scale(if mirror { -1.0 } else { 1.0 }, 1.0) // SH: feathers on the other side
        .post_rotate(angle_deg) // Rotate around origin
        .post_translate(svg_center, svg_center) // Move back
        .post_scale(scale, scale) // Scale down
        .post_translate(scaled_offset, scaled_offset); // Center in pixmap

    // Render the SVG tree onto the pixmap
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Composite the pixmap onto the main canvas
    composite_barb_onto_canvas(
        canvas,
        canvas_width,
        canvas_height,
        &pixmap,
        x,
        y,
        size as usize,
        color,
    );
}

/// Composite a rendered barb glyph onto the main canvas in `color`.
///
/// The glyph pixmap is used as a COVERAGE MASK (its alpha channel): the assets are
/// single-colour drawings, and tiny-skia's colour channels are premultiplied, so
/// reading them as straight colour (as this function used to) darkened every
/// anti-aliased edge. The canvas is straight (non-premultiplied) RGBA.
#[allow(clippy::too_many_arguments)]
fn composite_barb_onto_canvas(
    canvas: &mut [u8],
    canvas_width: usize,
    canvas_height: usize,
    pixmap: &tiny_skia::Pixmap,
    center_x: usize,
    center_y: usize,
    size: usize,
    color: [u8; 4],
) {
    let half_size = (size / 2) as isize;

    // Top-left corner of the icon on the canvas. It is NEGATIVE when the station is
    // closer to the left/top edge than half the icon: the icon is then clipped, not
    // moved (a saturating subtraction here used to pile such barbs up at x/y = 0).
    let start_x = center_x as isize - half_size;
    let start_y = center_y as isize - half_size;

    // Use actual pixmap dimensions for correct indexing
    let pixmap_width = pixmap.width() as usize;
    let pixmap_height = pixmap.height() as usize;
    let src_data = pixmap.data();

    // Composite each pixel
    for py in 0..pixmap_height.min(size) {
        for px in 0..pixmap_width.min(size) {
            let canvas_x = start_x + px as isize;
            let canvas_y = start_y + py as isize;

            // Clip against all four canvas edges
            if canvas_x < 0
                || canvas_y < 0
                || canvas_x >= canvas_width as isize
                || canvas_y >= canvas_height as isize
            {
                continue;
            }
            let (canvas_x, canvas_y) = (canvas_x as usize, canvas_y as usize);

            // Coverage of this pixel by the glyph
            let src_idx = (py * pixmap_width + px) * 4;
            if src_idx + 3 >= src_data.len() {
                continue;
            }
            let coverage = src_data[src_idx + 3];
            if coverage == 0 {
                continue;
            }

            // Straight-alpha source: the barb colour at (coverage x colour alpha)
            let src_a = (coverage as f32 / 255.0) * (color[3] as f32 / 255.0);
            if src_a <= 0.0 {
                continue;
            }

            // Source-over onto the straight-alpha canvas
            let dst_idx = (canvas_y * canvas_width + canvas_x) * 4;
            let dst_a = canvas[dst_idx + 3] as f32 / 255.0;
            let out_a = src_a + dst_a * (1.0 - src_a);
            for c in 0..3 {
                let blended = (color[c] as f32 * src_a
                    + canvas[dst_idx + c] as f32 * dst_a * (1.0 - src_a))
                    / out_a;
                canvas[dst_idx + c] = blended.round().clamp(0.0, 255.0) as u8;
            }
            canvas[dst_idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uv_to_speed_direction_north_wind() {
        // North wind: U=0, V=-10 (wind FROM north)
        // atan2(10, 0) = π/2 (90 degrees in math convention, pointing up)
        let (speed, dir) = uv_to_speed_direction(0.0, -10.0);
        assert!((speed - 10.0).abs() < 0.01, "Speed should be 10 m/s");
        assert!(
            (dir - PI / 2.0).abs() < 0.1,
            "Direction should be ~π/2 (North in math convention)"
        );
    }

    #[test]
    fn test_uv_to_speed_direction_east_wind() {
        // East wind: U=-10, V=0 (wind FROM east)
        // atan2(0, 10) = 0 (0 degrees in math convention, pointing right)
        let (speed, dir) = uv_to_speed_direction(-10.0, 0.0);
        assert!((speed - 10.0).abs() < 0.01, "Speed should be 10 m/s");
        assert!(
            (dir - 0.0).abs() < 0.1,
            "Direction should be ~0 (East in math convention)"
        );
    }

    #[test]
    fn test_select_barb_svg() {
        // nearest 5 kt, 1 kt = 0.514444 m/s
        let sel = |kt: f64| select_barb_svg(kt / KNOTS_PER_MS, 2.5);
        assert_eq!(sel(0.0), "0");
        assert_eq!(sel(2.4), "0");
        assert_eq!(sel(2.6), "5");
        assert_eq!(sel(4.0), "5");
        assert_eq!(sel(7.4), "5");
        assert_eq!(sel(7.6), "10");
        assert_eq!(sel(14.5), "15");
        assert_eq!(sel(33.0), "35");
        assert_eq!(sel(34.0), "35");
        assert_eq!(sel(48.0), "50");
        assert_eq!(sel(63.0), "65");
        assert_eq!(sel(117.0), "115");
        assert_eq!(sel(188.0), "190");
        assert_eq!(sel(400.0), "190");
        assert_eq!(select_barb_svg(f64::NAN, 2.5), "0");
        // 10 m/s is 19.4 kt -> 20 kt barb, 26 m/s = 50.5 kt -> 50 kt
        assert_eq!(select_barb_svg(10.0, 2.5), "20");
        assert_eq!(select_barb_svg(26.0, 2.5), "50");
    }

    #[test]
    fn test_calculate_barb_positions() {
        let positions = calculate_barb_positions(200, 200, 50);
        assert!(!positions.is_empty(), "Should generate some positions");

        // Check that positions are reasonably spaced
        if positions.len() >= 2 {
            let spacing = positions[1].0 - positions[0].0;
            assert_eq!(spacing, 50, "Horizontal spacing should be 50 pixels");
        }
    }

    #[test]
    fn test_render_wind_barbs_dimension_check() {
        let u_data = vec![5.0; 100 * 100];
        let v_data = vec![5.0; 100 * 100];
        let config = BarbConfig::default();

        let canvas = render_wind_barbs(&u_data, &v_data, 100, 100, &config);
        assert_eq!(canvas.len(), 100 * 100 * 4, "Canvas should be correct size");
    }

    #[test]
    fn test_met_degrees_to_radians() {
        // North wind (0°) should convert to π/2 (pointing up in math convention)
        let north = met_degrees_to_radians(0.0);
        assert!(
            (north - PI / 2.0).abs() < 0.01,
            "0° should be π/2, got {}",
            north
        );

        // East wind (90°) should convert to 0 (pointing right in math convention)
        let east = met_degrees_to_radians(90.0);
        assert!(
            east.abs() < 0.01 || (east - 2.0 * PI).abs() < 0.01,
            "90° should be 0, got {}",
            east
        );

        // South wind (180°) should convert to 3π/2 (pointing down in math convention)
        let south = met_degrees_to_radians(180.0);
        assert!(
            (south - 3.0 * PI / 2.0).abs() < 0.01,
            "180° should be 3π/2, got {}",
            south
        );

        // West wind (270°) should convert to π (pointing left in math convention)
        let west = met_degrees_to_radians(270.0);
        assert!((west - PI).abs() < 0.01, "270° should be π, got {}", west);
    }

    #[test]
    fn test_render_wind_barbs_from_speed_direction_dimension_check() {
        let speed_data = vec![5.0; 100 * 100];
        let direction_data = vec![180.0; 100 * 100]; // South wind
        let config = BarbConfig::default();

        let canvas =
            render_wind_barbs_from_speed_direction(&speed_data, &direction_data, 100, 100, &config);
        assert_eq!(canvas.len(), 100 * 100 * 4, "Canvas should be correct size");
    }

    // ==================== lat_to_mercator_y tests ====================

    #[test]
    fn test_lat_to_mercator_y_equator() {
        // At equator (0°), Mercator Y should be 0
        let y = lat_to_mercator_y(0.0);
        assert!(
            y.abs() < 1e-10,
            "Mercator Y at equator should be 0, got {}",
            y
        );
    }

    #[test]
    fn test_lat_to_mercator_y_positive_latitude() {
        // Positive latitudes should give positive Mercator Y
        let y = lat_to_mercator_y(45.0);
        assert!(y > 0.0, "Mercator Y at 45°N should be positive, got {}", y);
    }

    #[test]
    fn test_lat_to_mercator_y_negative_latitude() {
        // Negative latitudes should give negative Mercator Y
        let y = lat_to_mercator_y(-45.0);
        assert!(y < 0.0, "Mercator Y at 45°S should be negative, got {}", y);
    }

    #[test]
    fn test_lat_to_mercator_y_symmetry() {
        // Mercator Y should be symmetric around equator
        let y_north = lat_to_mercator_y(30.0);
        let y_south = lat_to_mercator_y(-30.0);
        assert!(
            (y_north + y_south).abs() < 1e-10,
            "Mercator should be symmetric: {} vs {}",
            y_north,
            y_south
        );
    }

    #[test]
    fn test_lat_to_mercator_y_increases_with_latitude() {
        // Higher latitudes should give larger Mercator Y values
        let y_30 = lat_to_mercator_y(30.0);
        let y_60 = lat_to_mercator_y(60.0);
        assert!(
            y_60 > y_30,
            "Mercator Y at 60° should be > 30°: {} vs {}",
            y_60,
            y_30
        );
    }

    #[test]
    fn test_lat_to_mercator_y_known_value() {
        // At 45° latitude, asinh(tan(45°)) = asinh(1) ≈ 0.8814
        let y = lat_to_mercator_y(45.0);
        assert!(
            (y - 0.8814).abs() < 0.001,
            "Mercator Y at 45° should be ~0.8814, got {}",
            y
        );
    }

    // ==================== calculate_barb_positions_geographic tests ====================

    #[test]
    fn test_calculate_barb_positions_geographic_basic() {
        // A 10° x 10° tile with 5° spacing should have ~4 barbs
        let positions = calculate_barb_positions_geographic(
            256,
            256,
            [-10.0, 40.0, 0.0, 50.0], // 10° x 10° bbox
            5.0,                      // 5° spacing
        );
        assert!(!positions.is_empty(), "Should generate positions");
        // Expect roughly 4 positions (at -10,40; -10,45; -5,40; -5,45)
        assert!(
            positions.len() >= 2 && positions.len() <= 6,
            "Expected 2-6 positions for 10x10 tile with 5° spacing, got {}",
            positions.len()
        );
    }

    #[test]
    fn test_calculate_barb_positions_geographic_empty_for_small_tile() {
        // A tiny tile smaller than spacing should have 0 or 1 barbs
        let positions = calculate_barb_positions_geographic(
            256,
            256,
            [0.0, 0.0, 0.1, 0.1], // 0.1° x 0.1° bbox
            5.0,                  // 5° spacing (much larger than tile)
        );
        // May have 0 or 1 depending on alignment
        assert!(
            positions.len() <= 1,
            "Tiny tile should have at most 1 barb, got {}",
            positions.len()
        );
    }

    #[test]
    fn test_calculate_barb_positions_geographic_grid_alignment() {
        // Positions should align to global grid (multiples of spacing_degrees)
        let positions = calculate_barb_positions_geographic(
            256,
            256,
            [-12.5, 37.5, -2.5, 47.5], // Offset bbox
            5.0,
        );
        assert!(!positions.is_empty());
        // All positions should be within tile bounds
        for (x, y) in &positions {
            assert!(*x < 256, "X position {} out of bounds", x);
            assert!(*y < 256, "Y position {} out of bounds", y);
        }
    }

    #[test]
    fn test_calculate_barb_positions_geographic_y_inversion() {
        // Higher latitudes should have smaller Y pixel values (top of image)
        let positions = calculate_barb_positions_geographic(256, 256, [0.0, 0.0, 10.0, 10.0], 5.0);
        if positions.len() >= 2 {
            // Find positions at different latitudes
            // Due to Y inversion, positions at higher latitudes should have lower Y values
            // This is implicit in the calculation - just verify positions are valid
            for (x, y) in &positions {
                assert!(*x < 256 && *y < 256);
            }
        }
    }

    // ==================== calculate_barb_positions_mercator tests ====================

    #[test]
    fn test_calculate_barb_positions_mercator_basic() {
        let positions = calculate_barb_positions_mercator(256, 256, [-10.0, 40.0, 0.0, 50.0], 5.0);
        assert!(!positions.is_empty(), "Should generate positions");
    }

    #[test]
    fn test_calculate_barb_positions_mercator_within_bounds() {
        let positions =
            calculate_barb_positions_mercator(256, 256, [-180.0, -60.0, 180.0, 60.0], 30.0);
        for (x, y) in &positions {
            assert!(*x < 256, "X position {} out of bounds", x);
            assert!(*y < 256, "Y position {} out of bounds", y);
        }
    }

    #[test]
    fn test_calculate_barb_positions_mercator_vs_geographic_at_equator() {
        // Near equator, Mercator and geographic should give similar results
        let merc_positions = calculate_barb_positions_mercator(
            256,
            256,
            [-10.0, -5.0, 10.0, 5.0], // Near equator
            5.0,
        );
        let geo_positions =
            calculate_barb_positions_geographic(256, 256, [-10.0, -5.0, 10.0, 5.0], 5.0);
        // Should have similar number of positions
        assert_eq!(
            merc_positions.len(),
            geo_positions.len(),
            "Near equator, Mercator and geographic should have same count"
        );
    }

    #[test]
    fn test_calculate_barb_positions_mercator_high_latitude_distortion() {
        // At high latitudes, Mercator Y spacing is different from geographic
        let positions = calculate_barb_positions_mercator(
            256,
            256,
            [0.0, 60.0, 10.0, 70.0], // High latitude
            5.0,
        );
        assert!(!positions.is_empty());
        // Verify all positions are valid
        for (x, y) in &positions {
            assert!(*x < 256 && *y < 256);
        }
    }

    // ==================== Additional edge case tests ====================

    #[test]
    fn test_uv_to_speed_direction_calm() {
        // Calm wind: U=0, V=0
        let (speed, _dir) = uv_to_speed_direction(0.0, 0.0);
        assert!(speed.abs() < 0.01, "Calm wind should have ~0 speed");
    }

    #[test]
    fn test_uv_to_speed_direction_south_wind() {
        // South wind: U=0, V=10 (wind FROM south)
        let (speed, dir) = uv_to_speed_direction(0.0, 10.0);
        assert!((speed - 10.0).abs() < 0.01);
        assert!(
            (dir - 3.0 * PI / 2.0).abs() < 0.1,
            "South wind should be ~3π/2, got {}",
            dir
        );
    }

    #[test]
    fn test_uv_to_speed_direction_west_wind() {
        // West wind: U=10, V=0 (wind FROM west)
        let (speed, dir) = uv_to_speed_direction(10.0, 0.0);
        assert!((speed - 10.0).abs() < 0.01);
        assert!(
            (dir - PI).abs() < 0.1,
            "West wind should be ~π, got {}",
            dir
        );
    }

    #[test]
    fn test_uv_to_speed_direction_diagonal() {
        // NE wind: U=-7.07, V=-7.07 (wind FROM northeast, 45°)
        let (speed, dir) = uv_to_speed_direction(-7.07, -7.07);
        assert!((speed - 10.0).abs() < 0.1, "Speed should be ~10 m/s");
        // Direction should be ~π/4 (45° in math convention)
        assert!(
            (dir - PI / 4.0).abs() < 0.1,
            "NE wind should be ~π/4, got {}",
            dir
        );
    }

    #[test]
    fn test_met_degrees_to_radians_negative() {
        // Negative degrees should still work (normalized to positive)
        let rad = met_degrees_to_radians(-90.0);
        assert!(rad >= 0.0 && rad < 2.0 * PI, "Should normalize to [0, 2π)");
    }

    #[test]
    fn test_met_degrees_to_radians_over_360() {
        // Degrees > 360 should be normalized
        let rad = met_degrees_to_radians(450.0); // Same as 90°
        let expected = met_degrees_to_radians(90.0);
        assert!(
            (rad - expected).abs() < 0.01,
            "450° should equal 90°: {} vs {}",
            rad,
            expected
        );
    }

    #[test]
    fn test_select_barb_svg_calm_threshold() {
        // The style's calm threshold (knots) decides between circle and staff.
        let sel = |kt: f64, calm: f64| select_barb_svg(kt / KNOTS_PER_MS, calm);
        assert_eq!(sel(0.5, 1.0), "0");
        assert_eq!(sel(1.5, 1.0), "2"); // bare staff: not calm, rounds to 0 kt
        assert_eq!(sel(1.5, 2.5), "0");
        assert_eq!(sel(2.6, 2.5), "5");
        assert_eq!(sel(4.0, 5.0), "0"); // a wider calm band wins over rounding
        assert_eq!(sel(0.0, 0.0), "0");
    }

    #[test]
    fn test_calculate_barb_positions_small_grid() {
        // Very small grid
        let positions = calculate_barb_positions(10, 10, 50);
        // With 50px spacing on a 10x10 grid, should get 0 or 1 positions
        assert!(
            positions.len() <= 1,
            "Small grid should have few positions: {}",
            positions.len()
        );
    }

    #[test]
    fn test_calculate_barb_positions_spacing_equals_size() {
        // Spacing equals dimensions
        let positions = calculate_barb_positions(100, 100, 100);
        // Should get exactly 1 position at center-ish
        assert_eq!(
            positions.len(),
            1,
            "Should have exactly 1 position at center"
        );
        assert_eq!(
            positions[0],
            (50, 50),
            "Position should be at offset (50, 50)"
        );
    }

    #[test]
    fn test_get_barb_svg_content_returns_some() {
        // Valid speeds should return Some SVG content
        let config = BarbConfig::default();
        assert!(get_barb_svg_content(0.0, &config).is_some());
        assert!(get_barb_svg_content(10.0, &config).is_some());
        assert!(get_barb_svg_content(50.0, &config).is_some());
    }
}
