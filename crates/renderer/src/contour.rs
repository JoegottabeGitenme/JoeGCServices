//! Contour line (isoline) rendering using marching squares algorithm.
//!
//! This module implements contour generation for gridded data, producing
//! smooth anti-aliased lines that can be rendered across tile boundaries.

/// A point in 2D space (pixel coordinates)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// A line segment between two points
#[derive(Debug, Clone)]
pub struct Segment {
    pub start: Point,
    pub end: Point,
}

/// A complete contour line (polyline)
#[derive(Debug, Clone)]
pub struct Contour {
    pub level: f32,
    pub points: Vec<Point>,
    pub closed: bool,
}

/// Configuration for contour rendering
#[derive(Debug, Clone)]
pub struct ContourConfig {
    /// Contour levels to draw
    pub levels: Vec<f32>,
    /// Line width in pixels
    pub line_width: f32,
    /// Line color [R, G, B, A]
    pub line_color: [u8; 4],
    /// Number of smoothing passes (0 = no smoothing)
    pub smoothing_passes: u32,
    /// Whether to draw labels on contour lines
    pub labels_enabled: bool,
    /// Font size for labels
    pub label_font_size: f32,
    /// Minimum spacing between labels (in pixels)
    pub label_spacing: f32,
    /// Unit conversion offset for label display (e.g., -273.15 to show Celsius)
    pub label_unit_offset: f32,
    /// Special level styling overrides
    pub special_levels: Vec<SpecialLevelConfig>,
}

/// Special styling for a specific contour level
#[derive(Debug, Clone)]
pub struct SpecialLevelConfig {
    /// The level value (in data units)
    pub level: f32,
    /// Custom line color for this level
    pub line_color: Option<[u8; 4]>,
    /// Custom line width for this level
    pub line_width: Option<f32>,
    /// Custom label text (overrides numeric value)
    pub label: Option<String>,
}

impl Default for ContourConfig {
    fn default() -> Self {
        Self {
            levels: vec![],
            line_width: 2.0,
            line_color: [0, 0, 0, 255],
            smoothing_passes: 1,
            labels_enabled: false,
            label_font_size: 10.0,
            label_spacing: 150.0,
            label_unit_offset: 0.0,
            special_levels: vec![],
        }
    }
}

impl ContourConfig {
    /// Get the color for a specific level, checking special levels first
    pub fn get_level_color(&self, level: f32) -> [u8; 4] {
        for special in &self.special_levels {
            if (special.level - level).abs() < 0.01 {
                if let Some(color) = special.line_color {
                    return color;
                }
            }
        }
        self.line_color
    }

    /// Get the line width for a specific level, checking special levels first
    pub fn get_level_width(&self, level: f32) -> f32 {
        for special in &self.special_levels {
            if (special.level - level).abs() < 0.01 {
                if let Some(width) = special.line_width {
                    return width;
                }
            }
        }
        self.line_width
    }

    /// Get the label text for a level
    pub fn get_level_label(&self, level: f32) -> String {
        for special in &self.special_levels {
            if (special.level - level).abs() < 0.01 {
                if let Some(ref label) = special.label {
                    return label.clone();
                }
            }
        }
        // Default: show numeric value with unit offset applied
        let display_value = level + self.label_unit_offset;
        if display_value.fract().abs() < 0.01 {
            format!("{:.0}", display_value)
        } else {
            format!("{:.1}", display_value)
        }
    }
}

/// Upper bound on the number of contour levels generated from an interval. A map
/// with more isolines than this is unreadable; the bound mainly stops a huge data
/// range (or a tiny interval) from generating levels without end.
pub const MAX_CONTOUR_LEVELS: usize = 2000;

/// Levels `base + k * interval` (k integer) inside `[min_value, max_value]`, ascending.
///
/// Levels are computed from an integer index, never by repeated addition: with f32
/// `level += interval` stops advancing once `level` exceeds 2^24 x interval and the
/// loop never ends. Returns no levels for a non-finite bound, a non-positive or
/// non-finite interval, or an inverted range, and at most [`MAX_CONTOUR_LEVELS`]
/// levels (the lowest ones) otherwise.
pub fn levels_on_lattice(min_value: f32, max_value: f32, base: f32, interval: f32) -> Vec<f32> {
    if !min_value.is_finite()
        || !max_value.is_finite()
        || !base.is_finite()
        || !interval.is_finite()
        || interval <= 0.0
        || max_value < min_value
    {
        return vec![];
    }
    let (min, max, base, step) = (
        min_value as f64,
        max_value as f64,
        base as f64,
        interval as f64,
    );
    // small tolerance so that a bound sitting on the lattice is not lost to rounding
    let eps = 1e-6;
    let k_first = ((min - base) / step - eps).ceil();
    let k_last = ((max - base) / step + eps).floor();
    if k_last < k_first {
        return vec![];
    }
    let count = ((k_last - k_first) + 1.0).min(MAX_CONTOUR_LEVELS as f64) as usize;
    if (k_last - k_first) + 1.0 > MAX_CONTOUR_LEVELS as f64 {
        tracing::warn!(
            min_value,
            max_value,
            interval,
            "contour interval yields more than {} levels; keeping the lowest {}",
            MAX_CONTOUR_LEVELS,
            MAX_CONTOUR_LEVELS
        );
    }
    (0..count)
        .map(|i| (base + (k_first + i as f64) * step) as f32)
        .filter(|l| *l >= min_value && *l <= max_value)
        .collect()
}

/// Generate contour levels automatically based on data range and interval
pub fn generate_contour_levels(min_value: f32, max_value: f32, interval: f32) -> Vec<f32> {
    if max_value <= min_value {
        return vec![];
    }
    // Multiples of the interval, starting from the first one at or above min_value
    levels_on_lattice(min_value, max_value, 0.0, interval)
}

/// Marching squares algorithm to generate contour lines
///
/// # Arguments
/// * `data` - Grid data in row-major order
/// * `width` - Grid width
/// * `height` - Grid height
/// * `level` - Contour level to extract
///
/// # Returns
/// Vector of line segments representing the contour
pub fn march_squares(data: &[f32], width: usize, height: usize, level: f32) -> Vec<Segment> {
    if width < 2 || height < 2 || data.len() != width * height {
        return vec![];
    }

    let mut segments = Vec::new();

    // Iterate over each cell in the grid
    for y in 0..(height - 1) {
        for x in 0..(width - 1) {
            // Get the four corners of the cell
            let tl = data[y * width + x]; // top-left
            let tr = data[y * width + x + 1]; // top-right
            let bl = data[(y + 1) * width + x]; // bottom-left
            let br = data[(y + 1) * width + x + 1]; // bottom-right

            // Skip cells with NaN values
            if tl.is_nan() || tr.is_nan() || bl.is_nan() || br.is_nan() {
                continue;
            }

            // Calculate cell index (0-15) based on which corners are above the threshold
            let mut cell_index = 0;
            if tl >= level {
                cell_index |= 1;
            }
            if tr >= level {
                cell_index |= 2;
            }
            if br >= level {
                cell_index |= 4;
            }
            if bl >= level {
                cell_index |= 8;
            }

            // Get segments for this cell based on marching squares lookup
            let cell_segments =
                get_cell_segments(cell_index, x as f32, y as f32, tl, tr, br, bl, level);

            segments.extend(cell_segments);
        }
    }

    segments
}

/// Get line segments for a marching squares cell
///
/// Uses linear interpolation to find where the contour crosses cell edges
fn get_cell_segments(
    cell_index: u8,
    x: f32,
    y: f32,
    tl: f32,
    tr: f32,
    br: f32,
    bl: f32,
    level: f32,
) -> Vec<Segment> {
    // Edge midpoints (will be interpolated)
    // Top edge: between tl and tr
    // Right edge: between tr and br
    // Bottom edge: between bl and br
    // Left edge: between tl and bl

    let top = interpolate_edge(x, y, x + 1.0, y, tl, tr, level);
    let right = interpolate_edge(x + 1.0, y, x + 1.0, y + 1.0, tr, br, level);
    let bottom = interpolate_edge(x, y + 1.0, x + 1.0, y + 1.0, bl, br, level);
    let left = interpolate_edge(x, y, x, y + 1.0, tl, bl, level);

    // Marching squares lookup table
    // Each case defines which edges to connect
    match cell_index {
        0 | 15 => vec![], // All same side - no contour
        1 | 14 => vec![Segment {
            start: left,
            end: top,
        }],
        2 | 13 => vec![Segment {
            start: top,
            end: right,
        }],
        3 | 12 => vec![Segment {
            start: left,
            end: right,
        }],
        4 | 11 => vec![Segment {
            start: right,
            end: bottom,
        }],
        5 => vec![
            // Saddle case - two separate segments
            Segment {
                start: left,
                end: top,
            },
            Segment {
                start: right,
                end: bottom,
            },
        ],
        6 | 9 => vec![Segment {
            start: top,
            end: bottom,
        }],
        7 | 8 => vec![Segment {
            start: left,
            end: bottom,
        }],
        10 => vec![
            // Saddle case - two separate segments
            Segment {
                start: top,
                end: right,
            },
            Segment {
                start: left,
                end: bottom,
            },
        ],
        _ => vec![],
    }
}

/// Linearly interpolate between two edge points based on data values
fn interpolate_edge(x1: f32, y1: f32, x2: f32, y2: f32, val1: f32, val2: f32, level: f32) -> Point {
    if (val2 - val1).abs() < 1e-6 {
        // Values are essentially equal, use midpoint
        return Point::new((x1 + x2) / 2.0, (y1 + y2) / 2.0);
    }

    // Linear interpolation: find where level crosses between val1 and val2
    let t = (level - val1) / (val2 - val1);
    let t = t.clamp(0.0, 1.0);

    Point::new(x1 + t * (x2 - x1), y1 + t * (y2 - y1))
}

/// Connect line segments into continuous polylines
///
/// Takes a collection of unordered segments and connects them into continuous
/// contour lines. A chain is grown from BOTH ends of its seed segment, so an open
/// isoline whose first-scanned segment lies in its middle still comes back as one
/// polyline (it used to be returned in two pieces, which pinned a kink at the split
/// when smoothing and spaced labels per piece). Endpoints are matched through a hash
/// of their quantised coordinates, so the work is linear in the number of segments.
pub fn connect_segments(segments: Vec<Segment>) -> Vec<Contour> {
    use std::collections::{HashMap, VecDeque};

    if segments.is_empty() {
        return vec![];
    }

    // Marching squares computes a crossing shared by two cells from identical
    // inputs, so shared endpoints are bit-identical; 1/1024 px buckets are ample.
    let key = |p: Point| -> (i64, i64) {
        (
            (p.x as f64 * 1024.0).round() as i64,
            (p.y as f64 * 1024.0).round() as i64,
        )
    };

    let mut by_endpoint: HashMap<(i64, i64), Vec<usize>> = HashMap::with_capacity(segments.len());
    for (i, seg) in segments.iter().enumerate() {
        by_endpoint.entry(key(seg.start)).or_default().push(i);
        let (ks, ke) = (key(seg.start), key(seg.end));
        if ke != ks {
            by_endpoint.entry(ke).or_default().push(i);
        }
    }

    let mut used = vec![false; segments.len()];

    // The far end of an unused segment touching `at`, if any.
    let next_from = |at: Point, used: &mut [bool]| -> Option<Point> {
        let k = key(at);
        let candidates = by_endpoint.get(&k)?;
        for &i in candidates {
            if used[i] {
                continue;
            }
            used[i] = true;
            let seg = &segments[i];
            return Some(if key(seg.start) == k {
                seg.end
            } else {
                seg.start
            });
        }
        None
    };

    let mut contours = Vec::new();

    for start_idx in 0..segments.len() {
        if used[start_idx] {
            continue;
        }
        used[start_idx] = true;

        let mut points: VecDeque<Point> = VecDeque::new();
        points.push_back(segments[start_idx].start);
        points.push_back(segments[start_idx].end);

        // Grow from the tail ...
        while let Some(p) = next_from(*points.back().unwrap(), &mut used) {
            points.push_back(p);
        }
        // ... and from the head (nothing left to find there if the chain closed).
        while let Some(p) = next_from(*points.front().unwrap(), &mut used) {
            points.push_front(p);
        }

        let points: Vec<Point> = points.into();
        let closed = points.len() > 2 && key(points[0]) == key(*points.last().unwrap());

        contours.push(Contour {
            level: 0.0, // Level will be set by caller
            points,
            closed,
        });
    }

    contours
}

/// Apply Chaikin's corner cutting algorithm for smoothing
pub fn smooth_contour(contour: &Contour, iterations: u32) -> Contour {
    if iterations == 0 || contour.points.len() < 3 {
        return contour.clone();
    }

    let mut points = contour.points.clone();

    for _ in 0..iterations {
        let mut new_points = Vec::with_capacity(points.len() * 2);

        for i in 0..points.len() {
            let p1 = points[i];
            let p2 = if contour.closed {
                points[(i + 1) % points.len()]
            } else if i + 1 < points.len() {
                points[i + 1]
            } else {
                break;
            };

            // Create two new points: 25% and 75% along the segment
            let q = Point::new(0.75 * p1.x + 0.25 * p2.x, 0.75 * p1.y + 0.25 * p2.y);
            let r = Point::new(0.25 * p1.x + 0.75 * p2.x, 0.25 * p1.y + 0.75 * p2.y);

            new_points.push(q);
            new_points.push(r);
        }

        // If not closed, keep the endpoints
        if !contour.closed && !points.is_empty() {
            new_points.insert(0, points[0]);
            if let Some(&last) = points.last() {
                new_points.push(last);
            }
        }

        points = new_points;
    }

    Contour {
        level: contour.level,
        points,
        closed: contour.closed,
    }
}

/// Offset from a sample index to the pixel coordinate of that sample: the contoured
/// grid has one sample per pixel centre.
const SAMPLE_TO_PIXEL_OFFSET: f32 = 0.5;

/// Render contours to an RGBA canvas using tiny-skia
///
/// `contours` are in sample-index coordinates of a `width` x `height` grid whose
/// sample `(i, j)` is the centre of pixel `(i, j)`; they are drawn at `+0.5` px..
///
/// Returns straight (non-premultiplied) RGBA, 4 bytes per pixel.
pub fn render_contours_to_canvas(
    contours: &[Contour],
    width: usize,
    height: usize,
    config: &ContourConfig,
) -> Vec<u8> {
    use tiny_skia::*;

    // Create pixmap. `Pixmap::new` is None for a zero (or absurdly large) dimension:
    // that is an empty / fully transparent image, not a reason to panic in a handler.
    let Some(mut pixmap) = u32::try_from(width)
        .ok()
        .zip(u32::try_from(height).ok())
        .and_then(|(w, h)| Pixmap::new(w, h))
    else {
        return vec![0u8; width.saturating_mul(height).saturating_mul(4)];
    };

    // Fill with transparent
    pixmap.fill(Color::TRANSPARENT);

    // Contour coordinates are SAMPLE INDICES of the grid that was contoured, and the
    // callers hand over one sample per pixel CENTRE (sample i sits at i + 0.5 px).
    // Drawing sample coordinates as pixel coordinates put every isoline half a pixel
    // up/left of the gradient layer of the same field.
    let sample_to_pixel = Transform::from_translate(SAMPLE_TO_PIXEL_OFFSET, SAMPLE_TO_PIXEL_OFFSET);

    // Collect label positions to avoid overlaps
    let mut label_positions: Vec<LabelPosition> = Vec::new();

    // Draw each contour with per-level styling
    for contour in contours {
        if contour.points.len() < 2 {
            continue;
        }

        // Get level-specific styling
        let line_color = config.get_level_color(contour.level);
        let line_width = config.get_level_width(contour.level);

        let mut paint = Paint::default();
        paint.set_color_rgba8(line_color[0], line_color[1], line_color[2], line_color[3]);
        paint.anti_alias = true;

        let mut stroke = Stroke::default();
        stroke.width = line_width;
        stroke.line_cap = LineCap::Round;
        stroke.line_join = LineJoin::Round;

        let mut pb = PathBuilder::new();

        // Start path
        pb.move_to(contour.points[0].x, contour.points[0].y);

        // Add remaining points
        for point in &contour.points[1..] {
            pb.line_to(point.x, point.y);
        }

        // Close if needed
        if contour.closed {
            pb.close();
        }

        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &paint, &stroke, sample_to_pixel, None);
        }

        // Collect label positions along this contour
        if config.labels_enabled {
            collect_label_positions(contour, config, &mut label_positions, width, height);
        }
    }

    // Draw labels after all contours are drawn
    if config.labels_enabled && !label_positions.is_empty() {
        draw_labels(&mut pixmap, &label_positions, config);
    }

    // tiny-skia stores PREMULTIPLIED colour. Everything downstream (PNG, the WMS
    // layer compositor) is straight alpha, so demultiply on export; otherwise every
    // coloured, semi-transparent or anti-aliased pixel is darkened a second time.
    let mut out = Vec::with_capacity(width * height * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        out.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    out
}

/// Position and metadata for a contour label
#[derive(Debug, Clone)]
struct LabelPosition {
    x: f32,
    y: f32,
    angle: f32, // Rotation angle in radians
    text: String,
    level: f32,
    /// Half the width of the label box (pixels), for overlap tests
    half_width: f32,
}

/// Label font: DejaVu Sans Mono, shipped with the crate.
fn label_font() -> Option<&'static rusttype::Font<'static>> {
    static FONT: std::sync::OnceLock<Option<rusttype::Font<'static>>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        rusttype::Font::try_from_bytes(include_bytes!("../assets/DejaVuSansMono.ttf") as &[u8])
    })
    .as_ref()
}

/// rusttype scale for a label "font size". The scale is the ascent-to-descent height
/// (1.164 em for DejaVu); 1.4 x font size gives an em of 1.2 x font size, i.e.
/// capitals and digits about 0.875 x font size tall and 0.72 x font size wide.
fn label_scale(font_size: f32) -> rusttype::Scale {
    rusttype::Scale::uniform(font_size * 1.4)
}

/// Distance from the vertical centre of the label box down to the text baseline
/// (half the cap height of the label font at `label_scale`).
fn label_baseline_offset(font_size: f32) -> f32 {
    font_size * 0.44
}

/// Advance width of `text` in pixels: the sum of the glyph advances, counted per
/// character (not per UTF-8 byte: "26°C" is four glyphs).
fn label_text_width(text: &str, font_size: f32) -> f32 {
    match label_font() {
        Some(font) => {
            let scale = label_scale(font_size);
            text.chars()
                .map(|ch| font.glyph(ch).scaled(scale).h_metrics().advance_width)
                .sum()
        }
        None => text.chars().count() as f32 * font_size * 0.72,
    }
}

/// Half extents (along the text, across the text) of the label box for `text`.
fn label_half_extents(text: &str, font_size: f32) -> (f32, f32) {
    let padding = font_size * 0.2;
    (
        label_text_width(text, font_size) / 2.0 + padding,
        font_size / 2.0 + padding,
    )
}

/// Short form of a special-level label: the part before an explanatory parenthesis
/// ("26°C (Tropical cyclone threshold)" -> "26°C"). Used where the full text does
/// not fit on the canvas (a 256 px tile cannot hold a 280 px label).
fn short_label(text: &str) -> Option<&str> {
    let short = text.split('(').next()?.trim_end();
    (!short.is_empty() && short.len() < text.len()).then_some(short)
}

/// Calculate the total length of a contour
fn contour_length(contour: &Contour) -> f32 {
    let mut length = 0.0;
    for i in 1..contour.points.len() {
        let dx = contour.points[i].x - contour.points[i - 1].x;
        let dy = contour.points[i].y - contour.points[i - 1].y;
        length += (dx * dx + dy * dy).sqrt();
    }
    length
}

/// Collect label positions along a contour line
fn collect_label_positions(
    contour: &Contour,
    config: &ContourConfig,
    positions: &mut Vec<LabelPosition>,
    width: usize,
    height: usize,
) {
    let total_length = contour_length(contour);
    if total_length < config.label_spacing * 0.5 {
        return; // Contour too short for labels
    }

    // Candidate texts, longest first: the full label, then its short form.
    let full_text = config.get_level_label(contour.level);
    let mut candidates: Vec<(&str, f32, f32)> = Vec::with_capacity(2);
    for text in std::iter::once(full_text.as_str()).chain(short_label(&full_text)) {
        let (half_w, half_h) = label_half_extents(text, config.label_font_size);
        candidates.push((text, half_w, half_h));
    }

    // Calculate how many labels to place
    let num_labels = ((total_length / config.label_spacing).floor() as usize).max(1);

    // Space labels evenly along the contour
    let spacing = total_length / (num_labels as f32 + 1.0);

    let mut accumulated_length = 0.0;
    let mut next_label_at = spacing;
    let mut label_count = 0;

    for i in 1..contour.points.len() {
        if label_count >= num_labels {
            break;
        }

        let p1 = contour.points[i - 1];
        let p2 = contour.points[i];
        let dx = p2.x - p1.x;
        let dy = p2.y - p1.y;
        let segment_length = (dx * dx + dy * dy).sqrt();

        // Check if this segment contains our next label position
        while accumulated_length + segment_length >= next_label_at && label_count < num_labels {
            let t = (next_label_at - accumulated_length) / segment_length;
            // sample-index -> pixel coordinates (see `render_contours_to_canvas`)
            let x = p1.x + t * dx + SAMPLE_TO_PIXEL_OFFSET;
            let y = p1.y + t * dy + SAMPLE_TO_PIXEL_OFFSET;

            // Calculate angle from segment direction
            let angle = dy.atan2(dx);

            // Flip angle if text would be upside down
            let angle = if angle.abs() > std::f32::consts::FRAC_PI_2 {
                angle + std::f32::consts::PI
            } else {
                angle
            };

            // The whole (rotated) label box must lie on the canvas, so that a label
            // is never cut by the image edge. Take the longest text that fits.
            // A text that has a shorter form is also limited to half the longer
            // image side, so that an explanatory label does not span a whole tile.
            let (cos_a, sin_a) = (angle.cos().abs(), angle.sin().abs());
            let max_long_width = width.max(height) as f32 * 0.5;
            let last = candidates.len() - 1;
            let fitting = candidates
                .iter()
                .enumerate()
                .find(|(i, (_, half_w, half_h))| {
                    let ext_x = cos_a * half_w + sin_a * half_h + 1.0;
                    let ext_y = sin_a * half_w + cos_a * half_h + 1.0;
                    (*i == last || 2.0 * half_w <= max_long_width)
                        && x - ext_x >= 0.0
                        && x + ext_x <= width as f32
                        && y - ext_y >= 0.0
                        && y + ext_y <= height as f32
                });

            if let Some((_, &(text, half_w, _))) = fitting {
                // Check for overlap with existing labels
                let min_distance = config.label_font_size * 4.0;
                let has_overlap = positions.iter().any(|pos| {
                    let dist_sq = (pos.x - x).powi(2) + (pos.y - y).powi(2);
                    let limit = min_distance.max(half_w + pos.half_width);
                    dist_sq < limit * limit
                });

                if !has_overlap {
                    positions.push(LabelPosition {
                        x,
                        y,
                        angle,
                        text: text.to_string(),
                        level: contour.level,
                        half_width: half_w,
                    });
                }
            }

            next_label_at += spacing;
            label_count += 1;
        }

        accumulated_length += segment_length;
    }
}

/// Draw labels on the pixmap
fn draw_labels(
    pixmap: &mut tiny_skia::Pixmap,
    positions: &[LabelPosition],
    config: &ContourConfig,
) {
    for pos in positions {
        let color = config.get_level_color(pos.level);
        draw_text_label(
            pixmap,
            pos.x,
            pos.y,
            pos.angle,
            &pos.text,
            config.label_font_size,
            color,
        );
    }
}

/// Feeds a glyph outline (pixels, y down, relative to the glyph origin) into a
/// tiny-skia path at a pen position.
struct GlyphPath<'a> {
    path: &'a mut tiny_skia::PathBuilder,
    dx: f32,
    dy: f32,
}

impl rusttype::OutlineBuilder for GlyphPath<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(x + self.dx, y + self.dy);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(x + self.dx, y + self.dy);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path
            .quad_to(x1 + self.dx, y1 + self.dy, x + self.dx, y + self.dy);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path.cubic_to(
            x1 + self.dx,
            y1 + self.dy,
            x2 + self.dx,
            y2 + self.dy,
            x + self.dx,
            y + self.dy,
        );
    }
    fn close(&mut self) {
        self.path.close();
    }
}

/// Draw a text label centred on the given position, rotated by `angle`.
///
/// The text is set in the shipped TrueType font, so every character of a label is
/// drawn (units, degree sign, words), and the background box is sized from the
/// advance widths of the glyphs that are actually drawn.
fn draw_text_label(
    pixmap: &mut tiny_skia::Pixmap,
    x: f32,
    y: f32,
    angle: f32,
    text: &str,
    font_size: f32,
    color: [u8; 4],
) {
    use tiny_skia::*;

    let text_width = label_text_width(text, font_size);
    let (half_w, half_h) = label_half_extents(text, font_size);

    // Label-local coordinates (origin at the label centre, x along the text) ->
    // canvas. Positive angles turn clockwise on screen (y down), like atan2(dy, dx).
    let to_canvas = Transform::from_rotate(angle.to_degrees()).post_translate(x, y);

    // Background (white with some transparency) for readability
    let mut bg_paint = Paint::default();
    bg_paint.set_color_rgba8(255, 255, 255, 220);
    bg_paint.anti_alias = true;

    let mut pb = PathBuilder::new();
    pb.move_to(-half_w, -half_h);
    pb.line_to(half_w, -half_h);
    pb.line_to(half_w, half_h);
    pb.line_to(-half_w, half_h);
    pb.close();
    if let Some(path) = pb.finish() {
        pixmap.fill_path(&path, &bg_paint, FillRule::Winding, to_canvas, None);
    }

    let Some(font) = label_font() else {
        return;
    };

    // Glyph outlines along the baseline
    let scale = label_scale(font_size);
    let baseline = label_baseline_offset(font_size);
    let mut glyphs = PathBuilder::new();
    let mut pen_x = -text_width / 2.0;
    for ch in text.chars() {
        let glyph = font.glyph(ch).scaled(scale);
        let advance = glyph.h_metrics().advance_width;
        glyph.build_outline(&mut GlyphPath {
            path: &mut glyphs,
            dx: pen_x,
            dy: baseline,
        });
        pen_x += advance;
    }

    let mut text_paint = Paint::default();
    text_paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
    text_paint.anti_alias = true;

    if let Some(path) = glyphs.finish() {
        pixmap.fill_path(&path, &text_paint, FillRule::Winding, to_canvas, None);
        // A hairline outline keeps the thin stems of small text legible on a map.
        let stroke = Stroke {
            width: font_size * 0.04,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &text_paint, &stroke, to_canvas, None);
    }
}

/// Generate all contours for multiple levels
pub fn generate_all_contours(
    data: &[f32],
    width: usize,
    height: usize,
    config: &ContourConfig,
) -> Vec<Contour> {
    let mut all_contours = Vec::new();

    for &level in &config.levels {
        // Generate segments for this level
        let segments = march_squares(data, width, height, level);

        // Connect segments into contours
        let mut contours = connect_segments(segments);

        // Set level and smooth
        for contour in &mut contours {
            contour.level = level;
            if config.smoothing_passes > 0 {
                *contour = smooth_contour(contour, config.smoothing_passes);
            }
        }

        all_contours.extend(contours);
    }

    all_contours
}

/// High-level function to render contours from data
///
/// This is the main entry point for contour rendering from the service layer
pub fn render_contours(
    data: &[f32],
    width: usize,
    height: usize,
    config: &ContourConfig,
) -> Vec<u8> {
    // Log data stats for debugging
    let valid_data: Vec<f32> = data.iter().filter(|v| !v.is_nan()).copied().collect();
    let data_min = valid_data.iter().fold(f32::INFINITY, |a, &b| a.min(b));
    let data_max = valid_data.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b));

    tracing::debug!(
        data_len = data.len(),
        valid_count = valid_data.len(),
        data_min = data_min,
        data_max = data_max,
        num_levels = config.levels.len(),
        first_level = config.levels.first().copied().unwrap_or(0.0),
        last_level = config.levels.last().copied().unwrap_or(0.0),
        "render_contours input"
    );

    // Generate all contours
    let contours = generate_all_contours(data, width, height, config);

    tracing::debug!(
        num_contours = contours.len(),
        total_points = contours.iter().map(|c| c.points.len()).sum::<usize>(),
        "Generated contours"
    );

    // Render to canvas
    render_contours_to_canvas(&contours, width, height, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_contour_levels() {
        let levels = generate_contour_levels(0.0, 20.0, 5.0);
        assert_eq!(levels, vec![0.0, 5.0, 10.0, 15.0, 20.0]);

        let levels = generate_contour_levels(2.0, 18.0, 5.0);
        assert_eq!(levels, vec![5.0, 10.0, 15.0]);
    }

    #[test]
    fn test_interpolate_edge() {
        let p = interpolate_edge(0.0, 0.0, 1.0, 0.0, 0.0, 10.0, 5.0);
        assert!((p.x - 0.5).abs() < 0.01);
        assert!((p.y - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_march_squares_flat() {
        let data = vec![5.0; 9];
        let segments = march_squares(&data, 3, 3, 5.0);
        assert_eq!(segments.len(), 0); // No contour for flat field
    }

    #[test]
    fn test_march_squares_simple() {
        // Simple 3x3 grid with peak in center
        let data = vec![0.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.0];
        let segments = march_squares(&data, 3, 3, 5.0);
        assert!(!segments.is_empty()); // Should generate contour around peak
    }

    // ==================== contour_length tests ====================

    #[test]
    fn test_contour_length_single_point() {
        let contour = Contour {
            level: 0.0,
            points: vec![Point::new(0.0, 0.0)],
            closed: false,
        };
        assert_eq!(contour_length(&contour), 0.0);
    }

    #[test]
    fn test_contour_length_two_points() {
        let contour = Contour {
            level: 0.0,
            points: vec![Point::new(0.0, 0.0), Point::new(3.0, 4.0)],
            closed: false,
        };
        // 3-4-5 triangle, so length should be 5
        assert!((contour_length(&contour) - 5.0).abs() < 0.01);
    }

    #[test]
    fn test_contour_length_horizontal_line() {
        let contour = Contour {
            level: 0.0,
            points: vec![Point::new(0.0, 0.0), Point::new(10.0, 0.0)],
            closed: false,
        };
        assert!((contour_length(&contour) - 10.0).abs() < 0.01);
    }

    #[test]
    fn test_contour_length_vertical_line() {
        let contour = Contour {
            level: 0.0,
            points: vec![Point::new(0.0, 0.0), Point::new(0.0, 10.0)],
            closed: false,
        };
        assert!((contour_length(&contour) - 10.0).abs() < 0.01);
    }

    #[test]
    fn test_contour_length_multi_segment() {
        // Square path: (0,0) -> (10,0) -> (10,10) -> (0,10) = 30 total
        let contour = Contour {
            level: 0.0,
            points: vec![
                Point::new(0.0, 0.0),
                Point::new(10.0, 0.0),
                Point::new(10.0, 10.0),
                Point::new(0.0, 10.0),
            ],
            closed: false,
        };
        assert!((contour_length(&contour) - 30.0).abs() < 0.01);
    }

    #[test]
    fn test_contour_length_empty() {
        let contour = Contour {
            level: 0.0,
            points: vec![],
            closed: false,
        };
        assert_eq!(contour_length(&contour), 0.0);
    }

    // ==================== interpolate_edge additional tests ====================

    #[test]
    fn test_interpolate_edge_at_start() {
        // Level equals val1, should return start point
        let p = interpolate_edge(0.0, 0.0, 10.0, 0.0, 5.0, 15.0, 5.0);
        assert!((p.x - 0.0).abs() < 0.01);
        assert!((p.y - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_at_end() {
        // Level equals val2, should return end point
        let p = interpolate_edge(0.0, 0.0, 10.0, 0.0, 5.0, 15.0, 15.0);
        assert!((p.x - 10.0).abs() < 0.01);
        assert!((p.y - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_quarter() {
        // Level is 25% between val1 and val2
        let p = interpolate_edge(0.0, 0.0, 10.0, 0.0, 0.0, 100.0, 25.0);
        assert!((p.x - 2.5).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_equal_values() {
        // When val1 == val2, should return midpoint
        let p = interpolate_edge(0.0, 0.0, 10.0, 10.0, 5.0, 5.0, 5.0);
        assert!((p.x - 5.0).abs() < 0.01);
        assert!((p.y - 5.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_vertical() {
        // Vertical edge
        let p = interpolate_edge(5.0, 0.0, 5.0, 10.0, 0.0, 10.0, 5.0);
        assert!((p.x - 5.0).abs() < 0.01);
        assert!((p.y - 5.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_diagonal() {
        // Diagonal edge
        let p = interpolate_edge(0.0, 0.0, 10.0, 10.0, 0.0, 10.0, 5.0);
        assert!((p.x - 5.0).abs() < 0.01);
        assert!((p.y - 5.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_clamped_below() {
        // Level below val1 should clamp to start
        let p = interpolate_edge(0.0, 0.0, 10.0, 0.0, 10.0, 20.0, 5.0);
        assert!((p.x - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_interpolate_edge_clamped_above() {
        // Level above val2 should clamp to end
        let p = interpolate_edge(0.0, 0.0, 10.0, 0.0, 10.0, 20.0, 25.0);
        assert!((p.x - 10.0).abs() < 0.01);
    }

    // ==================== Point tests ====================

    #[test]
    fn test_point_new() {
        let p = Point::new(3.5, 7.2);
        assert!((p.x - 3.5).abs() < 0.001);
        assert!((p.y - 7.2).abs() < 0.001);
    }

    #[test]
    fn test_point_copy() {
        let p1 = Point::new(1.0, 2.0);
        let p2 = p1; // Copy
        assert!((p2.x - 1.0).abs() < 0.001);
        assert!((p2.y - 2.0).abs() < 0.001);
    }
}
