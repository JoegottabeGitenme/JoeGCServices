//! GRIB2 section parsing.
//!
//! This module handles parsing of individual GRIB2 message sections.
//! Each GRIB2 message consists of multiple sections containing
//! metadata, grid information, and compressed data.

use crate::tables::Grib2Tables;
use crate::Grib2Error;
use bytes::Bytes;
use chrono::{DateTime, NaiveDate, Utc};

/// GRIB2 coordinates are microdegrees; `GridDefinition` keeps millidegrees. Round to the
/// nearest, never truncate: MRMS's last longitude 299.994997 truncated to 299.994, putting a
/// 0.01-degree grid's east edge a tenth of a cell short and point reads that far off.
fn micro_to_milli(micro: i32) -> i32 {
    (micro as f64 / 1000.0).round() as i32
}

/// [`micro_to_milli`] for the unsigned increments.
fn micro_to_milli_u(micro: u32) -> u32 {
    (micro as f64 / 1000.0).round() as u32
}

/// Decode a GRIB2 signed integer using sign-magnitude encoding.
///
/// GRIB2 uses sign-magnitude representation for signed values (like coordinates),
/// NOT two's complement. The MSB (most significant bit) indicates the sign:
/// - MSB = 0: positive value
/// - MSB = 1: negative value (magnitude is the value with MSB cleared)
pub fn decode_grib2_signed(bytes: &[u8]) -> i32 {
    if bytes.len() != 4 {
        return 0;
    }

    let raw = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);

    if raw & 0x80000000 != 0 {
        // Sign bit is set - value is negative
        // Clear the sign bit to get magnitude, then negate
        let magnitude = raw & 0x7FFFFFFF;
        -(magnitude as i32)
    } else {
        // Positive value
        raw as i32
    }
}

/// Section 0: Indicator Section (16 bytes)
#[derive(Debug, Clone)]
pub struct Indicator {
    pub magic: [u8; 4],
    pub reserved: u16,
    pub edition: u8,
    pub discipline: u8,
    pub message_length: u32,
}

/// Section 1: Identification Section
#[derive(Debug, Clone)]
pub struct Identification {
    pub center: u16,
    pub sub_center: u16,
    pub table_version: u8,
    pub local_table_version: u8,
    pub significance_of_reference_time: u8,
    pub reference_time: DateTime<Utc>,
    pub production_status: u8,
    pub data_type: u8,
}

/// Section 3: Grid Definition Section
#[derive(Debug, Clone)]
pub struct GridDefinition {
    pub grid_shape: u8,
    pub num_points_latitude: u32,
    pub num_points_longitude: u32,
    pub first_latitude_millidegrees: i32,
    pub first_longitude_millidegrees: i32,
    pub last_latitude_millidegrees: i32,
    pub last_longitude_millidegrees: i32,
    pub latitude_increment_millidegrees: u32,
    pub longitude_increment_millidegrees: u32,
    pub scanning_mode: u8,
    /// Grid definition template number (octets 13-14, Code Table 3.1): 0 latitude/longitude,
    /// 10 Mercator, 20 polar stereographic, 30 Lambert conformal, ...
    pub grid_template: u16,
    /// Resolution and component flags (Flag Table 3.3; octet 55 of template 3.0, octet 47 of
    /// templates 3.10, 3.20 and 3.30). Bit 5 (mask 0x08) set means the U and V components of
    /// vector quantities are relative to the GRID's x and y directions, not to east and
    /// north (wgrib2: `winds(grid)`). 0 for a template this parser does not decode.
    pub resolution_and_component_flags: u8,
    /// Parameters of a projected grid (templates 3.20 and 3.30), exactly as the message
    /// encodes them; `None` for every other template.
    pub projection: Option<GridProjection>,
}

/// Projection parameters of a polar stereographic (3.20) or Lambert conformal (3.30) grid.
/// Angles in degrees (longitudes as encoded, 0..360), lengths in metres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridProjection {
    PolarStereographic {
        lat1_deg: f64,
        lon1_deg: f64,
        /// LaD: latitude where Dx and Dy are specified.
        lad_deg: f64,
        /// LoV: orientation of the grid.
        lov_deg: f64,
        dx_m: f64,
        dy_m: f64,
        /// Projection centre flag (bit 1 / mask 0x80 set = SOUTH pole on the plane).
        projection_centre_flag: u8,
    },
    LambertConformal {
        lat1_deg: f64,
        lon1_deg: f64,
        lad_deg: f64,
        lov_deg: f64,
        dx_m: f64,
        dy_m: f64,
        projection_centre_flag: u8,
        latin1_deg: f64,
        latin2_deg: f64,
    },
}

impl GridDefinition {
    /// U/V of vector quantities follow the grid's x/y axes rather than east/north
    /// (Flag Table 3.3 bit 5).
    pub fn uv_is_grid_relative(&self) -> bool {
        self.resolution_and_component_flags & 0x08 != 0
    }
}

/// What kind of product a field is, from its product definition template (Code Table 4.0).
///
/// A probability of exceeding 0.254 mm, the 10th percentile, the ensemble standard deviation
/// and the forecast amount itself all carry the SAME discipline/category/number and level;
/// only this tells them apart.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ProductKind {
    /// Analysis or forecast of the quantity itself (templates 4.0, 4.8 and their kin).
    #[default]
    Deterministic,
    /// One member of an ensemble (templates 4.1, 4.11). `member_type` is Code Table 4.6
    /// (0/1 control, 2 negatively and 3 positively perturbed).
    EnsembleMember { member_type: u8, number: u8 },
    /// A statistic over an ensemble (templates 4.2, 4.12). `derived_type` is Code Table 4.7:
    /// 0 unweighted mean, 1 weighted mean, 2 standard deviation w.r.t. the cluster mean,
    /// 3 normalised standard deviation, 4 spread, ...
    DerivedEnsemble { derived_type: u8 },
    /// A probability (templates 4.5, 4.9), usually in percent. `probability_type` is Code
    /// Table 4.9: 0 below the lower limit, 1 above the upper limit, 2 between the limits,
    /// 3 above the lower limit, 4 below the upper limit. A limit that is not given is NaN.
    Probability {
        probability_type: u8,
        lower_limit: f64,
        upper_limit: f64,
    },
    /// A percentile of the forecast distribution (templates 4.6, 4.10).
    Percentile { percentile: u8 },
    /// A template this parser does not classify.
    Other { template: u16 },
}

impl ProductKind {
    /// The quantity itself: neither a probability, a percentile, an ensemble statistic nor a
    /// single ensemble member.
    pub fn is_deterministic(&self) -> bool {
        matches!(self, ProductKind::Deterministic)
    }

    /// An ensemble mean (Code Table 4.7 values 0 and 1): the same quantity and units as the
    /// deterministic field.
    pub fn is_ensemble_mean(&self) -> bool {
        matches!(
            self,
            ProductKind::DerivedEnsemble {
                derived_type: 0 | 1
            }
        )
    }
}

/// The time range of a statistically processed field (templates 4.8 to 4.12): an
/// accumulation, average, maximum or minimum over `start_minutes..end_minutes` after the
/// reference time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatisticalRange {
    /// Code Table 4.10: 0 average, 1 accumulation, 2 maximum, 3 minimum, 4 difference, ...
    pub process: u8,
    /// Start of the overall interval, minutes after the reference time.
    pub start_minutes: u32,
    /// End of the overall interval, minutes after the reference time.
    pub end_minutes: u32,
    /// Number of time range specifications (octet 42 of 4.8); more than one for e.g. an
    /// average of accumulations.
    pub time_ranges: u8,
}

impl StatisticalRange {
    /// Length of the interval in minutes.
    pub fn length_minutes(&self) -> u32 {
        self.end_minutes.saturating_sub(self.start_minutes)
    }
}

/// A fixed surface of Section 4 (Code Table 4.5 type, scale factor, scaled value).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedSurface {
    pub level_type: u8,
    pub scale_factor: i8,
    /// Scaled value as encoded.
    pub raw_value: u32,
    /// Physical value, `raw_value / 10^scale_factor`; NaN when missing.
    pub value: f64,
}

/// Section 4: Product Definition Section
#[derive(Debug, Clone, Default)]
pub struct ProductDefinition {
    /// Product definition template number (octets 8-9, Code Table 4.0).
    pub template: u16,
    /// Deterministic, probability, percentile, ensemble member or ensemble statistic.
    pub product: ProductKind,
    /// Accumulation / average / max / min interval, `None` for an instantaneous field.
    pub time_range: Option<StatisticalRange>,
    pub parameter_category: u8,
    pub parameter_number: u8,
    pub parameter_short_name: String,
    pub level_type: u8,
    /// Scaled value of the first fixed surface AS ENCODED (octets 25-28), without the scale
    /// factor applied. This integer is what model configs and level descriptions are keyed
    /// by; it equals the physical value whenever the scale factor is 0 (pressure in Pa,
    /// height in m). GFS/HRRR soil depths are encoded with scale factor 2, so 0.1 m is 10.
    pub level_value: u32,
    /// Scale factor of the first fixed surface (octet 24).
    pub level_scale_factor: i8,
    /// Physical value of the first fixed surface: `level_value / 10^level_scale_factor`
    /// (0.995 for sigma level (3, 995), 0.1 for a soil depth (2, 10)). NaN when missing.
    pub level_value_scaled: f64,
    /// Second fixed surface: `Some` for a LAYER between two surfaces, `None` for a level.
    /// "3000-0 m above ground" and "3000 m above ground" differ only here.
    pub second_level: Option<FixedSurface>,
    pub level_description: String,
    /// Whole hours of the forecast lead time (`lead_minutes / 60`).
    pub forecast_hour: u32,
    /// Forecast lead time in minutes, honouring the message's time unit (octet 18, Code
    /// Table 4.4). Sub-hourly products such as HRRR's `wrfsubhf` files are labelled in minutes
    /// (15, 30, 45, 60, 75 ...): reading that value as hours is wrong by a factor of 60.
    ///
    /// For a statistically processed field (`time_range` is `Some`) this is the END of the
    /// interval, the time the field is valid at (wgrib2's verification time): 360 for
    /// "0-6 hour acc" and for "5-6 hour acc". The start is `time_range.start_minutes`.
    pub lead_minutes: u32,
}

/// Section 5: Data Representation Section
#[derive(Debug, Clone)]
pub struct DataRepresentation {
    pub num_data_points: u32,
    pub packing_method: u8,
    pub original_data_type: u8,
    pub reference_value: f32,
    pub binary_scale_factor: i16,
    pub decimal_scale_factor: i16,
    pub bits_per_value: u8,
}

/// Section 6: Bitmap Section
#[derive(Debug, Clone)]
pub struct Bitmap {
    pub indicator: u8,
    pub data: Bytes,
}

/// Section 7: Data Section
#[derive(Debug, Clone)]
pub struct DataSection {
    pub data: Bytes,
}

// ===== Parsing Functions =====

/// Parse Section 0 (Indicator) from start of message
pub fn parse_indicator(data: &[u8]) -> Result<Indicator, Grib2Error> {
    if data.len() < 16 {
        return Err(Grib2Error::InvalidFormat(
            "Not enough data for indicator section".to_string(),
        ));
    }

    if &data[0..4] != b"GRIB" {
        return Err(Grib2Error::InvalidFormat(
            "Invalid GRIB magic bytes".to_string(),
        ));
    }

    // Section 0 (Indicator) layout per GRIB2 spec:
    // Octets 1-4: "GRIB" (indices 0-3)
    // Octets 5-6: Reserved (indices 4-5)
    // Octet 7: Discipline (index 6)
    // Octet 8: GRIB Edition Number (index 7)
    // Octets 9-16: Total length of GRIB message (indices 8-15, 8-byte big-endian)
    let discipline = data[6];
    let edition = data[7];

    // Message length is 8 bytes at indices 8-15
    // Most GRIB2 files fit in u32, so we read the lower 4 bytes
    let message_length = u32::from_be_bytes([data[12], data[13], data[14], data[15]]);

    if edition != 2 {
        return Err(Grib2Error::InvalidFormat(format!(
            "Expected GRIB edition 2, got {}",
            edition
        )));
    }

    Ok(Indicator {
        magic: [data[0], data[1], data[2], data[3]],
        reserved: u16::from_be_bytes([data[4], data[5]]),
        discipline,
        edition,
        message_length,
    })
}

/// Parse Section 1 (Identification)
/// Located at offset 16 in the message
pub fn parse_identification(data: &[u8]) -> Result<Identification, Grib2Error> {
    const OFFSET: usize = 16;

    if data.len() < OFFSET + 22 {
        return Err(Grib2Error::InvalidSection {
            section: 1,
            reason: "Not enough data".to_string(),
        });
    }

    // Skip section header (4 bytes) and section number (1 byte)
    let sec_data = &data[OFFSET + 5..];

    let center = u16::from_be_bytes([sec_data[0], sec_data[1]]);
    let sub_center = u16::from_be_bytes([sec_data[2], sec_data[3]]);
    let table_version = sec_data[4];
    let local_table_version = sec_data[5];
    let significance_of_reference_time = sec_data[6];

    // Reference time
    let year = u16::from_be_bytes([sec_data[7], sec_data[8]]);
    let month = sec_data[9];
    let day = sec_data[10];
    let hour = sec_data[11];
    let minute = sec_data[12];
    let second = sec_data[13];

    let reference_time = NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32)
        .and_then(|date| date.and_hms_opt(hour as u32, minute as u32, second as u32))
        .ok_or_else(|| Grib2Error::InvalidSection {
            section: 1,
            reason: format!(
                "Invalid date: {}-{:02}-{:02} {:02}:{:02}:{:02}",
                year, month, day, hour, minute, second
            ),
        })?;

    let reference_time = DateTime::<Utc>::from_naive_utc_and_offset(reference_time, Utc);

    let production_status = sec_data.get(14).copied().unwrap_or(0);
    let data_type = sec_data.get(15).copied().unwrap_or(0);

    Ok(Identification {
        center,
        sub_center,
        table_version,
        local_table_version,
        significance_of_reference_time,
        reference_time,
        production_status,
        data_type,
    })
}

/// Parse Section 3 (Grid Definition)
pub fn parse_grid_definition(data: &[u8]) -> Result<GridDefinition, Grib2Error> {
    // Section 3 typically follows Section 1, but can skip if Section 2 present
    // For now, find Section 3 by looking for section number 3
    let section_offset = find_section(data, 3)?;

    let section_data = &data[section_offset..];
    if section_data.len() < 72 {
        return Err(Grib2Error::InvalidSection {
            section: 3,
            reason: "Not enough data".to_string(),
        });
    }

    // Section 3 structure:
    // Bytes 0-3: Section length
    // Byte 4: Section number (3)
    // Byte 5: Source of grid definition
    // Bytes 6-9: Number of data points (u32)
    // Byte 10: Number of optional list
    // Byte 11: Interpretation of optional list
    // Bytes 12-13: Grid definition template number (u16)
    // Bytes 14+: Template-specific data

    let grid_template = u16::from_be_bytes([section_data[12], section_data[13]]);

    // Template data starts at byte 14
    let gd = &section_data[14..];

    if grid_template == 0 {
        // Template 0: Latitude/longitude (or equidistant cylindrical or Plate Carree)
        // GRIB2 Code Table 3.1 - Template 3.0
        //
        // Byte 0: Shape of the Earth (Table 3.2)
        // Byte 1: Scale factor of radius of spherical Earth
        // Bytes 2-5: Scaled value of radius of spherical Earth
        // Byte 6: Scale factor of major axis of oblate spheroid Earth
        // Bytes 7-10: Scaled value of major axis
        // Byte 11: Scale factor of minor axis
        // Bytes 12-15: Scaled value of minor axis
        // Bytes 16-19: Ni - number of points along a parallel (u32)
        // Bytes 20-23: Nj - number of points along a meridian (u32)
        // Bytes 24-27: Basic angle of the initial production domain
        // Bytes 28-31: Subdivisions of basic angle
        // Bytes 32-35: La1 - latitude of first grid point (i32, microdegrees)
        // Bytes 36-39: Lo1 - longitude of first grid point (i32, microdegrees)
        // Byte 40: Resolution and component flags
        // Bytes 41-44: La2 - latitude of last grid point (i32, microdegrees)
        // Bytes 45-48: Lo2 - longitude of last grid point (i32, microdegrees)
        // Bytes 49-52: Di - i direction increment (u32, microdegrees)
        // Bytes 53-56: Dj - j direction increment (u32, microdegrees)
        // Byte 57: Scanning mode (flags)

        if gd.len() < 58 {
            return Err(Grib2Error::InvalidSection {
                section: 3,
                reason: format!("Template 0 needs at least 58 bytes, got {}", gd.len()),
            });
        }

        let grid_shape = gd[0];
        let ni = u32::from_be_bytes([gd[16], gd[17], gd[18], gd[19]]);
        let nj = u32::from_be_bytes([gd[20], gd[21], gd[22], gd[23]]);

        // Latitudes and longitudes are in microdegrees (10^-6 degrees)
        // GRIB2 uses sign-magnitude encoding: MSB indicates sign, remaining bits are magnitude
        // This is NOT two's complement!
        let la1 = decode_grib2_signed(&gd[32..36]);
        let lo1 = decode_grib2_signed(&gd[36..40]);
        let la2 = decode_grib2_signed(&gd[41..45]);
        let lo2 = decode_grib2_signed(&gd[45..49]);
        let di = u32::from_be_bytes([gd[49], gd[50], gd[51], gd[52]]);
        let dj = u32::from_be_bytes([gd[53], gd[54], gd[55], gd[56]]);
        let scanning_mode = gd[57];

        // Convert from microdegrees to millidegrees (divide by 1000)
        // Note: Our struct uses millidegrees for historical reasons
        Ok(GridDefinition {
            grid_shape,
            num_points_longitude: ni,
            num_points_latitude: nj,
            first_latitude_millidegrees: micro_to_milli(la1),
            first_longitude_millidegrees: micro_to_milli(lo1),
            last_latitude_millidegrees: micro_to_milli(la2),
            last_longitude_millidegrees: micro_to_milli(lo2),
            // Di is the i-direction (along a parallel: longitude) increment, Dj the
            // j-direction (along a meridian: latitude) one
            latitude_increment_millidegrees: micro_to_milli_u(dj),
            longitude_increment_millidegrees: micro_to_milli_u(di),
            scanning_mode,
            grid_template,
            resolution_and_component_flags: gd[40],
            projection: None,
        })
    } else if grid_template == 10 {
        // Template 10: Mercator Projection
        // GRIB2 Code Table 3.1 - Template 3.10
        //
        // Byte 0: Shape of the Earth (Table 3.2)
        // Byte 1: Scale factor of radius of spherical Earth
        // Bytes 2-5: Scaled value of radius of spherical Earth
        // Byte 6: Scale factor of major axis of oblate spheroid Earth
        // Bytes 7-10: Scaled value of major axis
        // Byte 11: Scale factor of minor axis
        // Bytes 12-15: Scaled value of minor axis
        // Bytes 16-19: Ni - number of points along a parallel (u32)
        // Bytes 20-23: Nj - number of points along a meridian (u32)
        // Bytes 24-27: La1 - latitude of first grid point (i32, microdegrees)
        // Bytes 28-31: Lo1 - longitude of first grid point (i32, microdegrees)
        // Byte 32: Resolution and component flags
        // Bytes 33-36: LaD - latitude where Dx and Dy are specified
        // Bytes 37-40: La2 - latitude of last grid point (i32, microdegrees)
        // Bytes 41-44: Lo2 - longitude of last grid point (i32, microdegrees)
        // Byte 45: Scanning mode
        // Bytes 46-49: Orientation of the grid (angle between i direction and equator)
        // Bytes 50-53: Di - longitudinal direction grid length in meters (u32)
        // Bytes 54-57: Dj - latitudinal direction grid length in meters (u32)

        if gd.len() < 58 {
            return Err(Grib2Error::InvalidSection {
                section: 3,
                reason: format!(
                    "Template 10 (Mercator) needs at least 58 bytes, got {}",
                    gd.len()
                ),
            });
        }

        let grid_shape = gd[0];
        let ni = u32::from_be_bytes([gd[16], gd[17], gd[18], gd[19]]);
        let nj = u32::from_be_bytes([gd[20], gd[21], gd[22], gd[23]]);
        let la1 = decode_grib2_signed(&gd[24..28]);
        let lo1 = decode_grib2_signed(&gd[28..32]);
        let la2 = decode_grib2_signed(&gd[37..41]);
        let lo2 = decode_grib2_signed(&gd[41..45]);
        let scanning_mode = gd[45];

        Ok(GridDefinition {
            grid_shape,
            num_points_longitude: ni,
            num_points_latitude: nj,
            first_latitude_millidegrees: micro_to_milli(la1),
            first_longitude_millidegrees: micro_to_milli(lo1),
            last_latitude_millidegrees: micro_to_milli(la2),
            last_longitude_millidegrees: micro_to_milli(lo2),
            latitude_increment_millidegrees: 0, // Dx/Dy are in meters for Mercator
            longitude_increment_millidegrees: 0,
            scanning_mode,
            grid_template,
            resolution_and_component_flags: gd[32],
            projection: None,
        })
    } else if grid_template == 20 {
        // Template 20: Polar Stereographic Projection
        // GRIB2 Code Table 3.1 - Template 3.20
        //
        // Byte 0: Shape of the Earth (Table 3.2)
        // Byte 1: Scale factor of radius of spherical Earth
        // Bytes 2-5: Scaled value of radius of spherical Earth
        // Byte 6: Scale factor of major axis of oblate spheroid Earth
        // Bytes 7-10: Scaled value of major axis
        // Byte 11: Scale factor of minor axis
        // Bytes 12-15: Scaled value of minor axis
        // Bytes 16-19: Nx - number of points along X-axis (u32)
        // Bytes 20-23: Ny - number of points along Y-axis (u32)
        // Bytes 24-27: La1 - latitude of first grid point (i32, microdegrees)
        // Bytes 28-31: Lo1 - longitude of first grid point (i32, microdegrees)
        // Byte 32: Resolution and component flags
        // Bytes 33-36: LaD - latitude where Dx and Dy are specified
        // Bytes 37-40: LoV - orientation of the grid (longitude of vertical meridian)
        // Bytes 41-44: Dx - X-direction grid length in meters (u32)
        // Bytes 45-48: Dy - Y-direction grid length in meters (u32)
        // Byte 49: Projection centre flag (0 = North Pole on projection plane)
        // Byte 50: Scanning mode

        if gd.len() < 51 {
            return Err(Grib2Error::InvalidSection {
                section: 3,
                reason: format!(
                    "Template 20 (Polar Stereographic) needs at least 51 bytes, got {}",
                    gd.len()
                ),
            });
        }

        let grid_shape = gd[0];
        let ni = u32::from_be_bytes([gd[16], gd[17], gd[18], gd[19]]);
        let nj = u32::from_be_bytes([gd[20], gd[21], gd[22], gd[23]]);
        let la1 = decode_grib2_signed(&gd[24..28]);
        let lo1 = decode_grib2_signed(&gd[28..32]);
        let scanning_mode = gd[50];

        Ok(GridDefinition {
            grid_shape,
            num_points_longitude: ni,
            num_points_latitude: nj,
            first_latitude_millidegrees: micro_to_milli(la1),
            first_longitude_millidegrees: micro_to_milli(lo1),
            last_latitude_millidegrees: 0, // Not defined for Polar Stereographic
            last_longitude_millidegrees: 0,
            latitude_increment_millidegrees: 0, // Dx/Dy are in meters
            longitude_increment_millidegrees: 0,
            scanning_mode,
            grid_template,
            resolution_and_component_flags: gd[32],
            projection: Some(GridProjection::PolarStereographic {
                lat1_deg: la1 as f64 / 1e6,
                lon1_deg: lo1 as f64 / 1e6,
                lad_deg: decode_grib2_signed(&gd[33..37]) as f64 / 1e6,
                lov_deg: decode_grib2_signed(&gd[37..41]) as f64 / 1e6,
                dx_m: u32::from_be_bytes([gd[41], gd[42], gd[43], gd[44]]) as f64 / 1e3,
                dy_m: u32::from_be_bytes([gd[45], gd[46], gd[47], gd[48]]) as f64 / 1e3,
                projection_centre_flag: gd[49],
            }),
        })
    } else if grid_template == 30 {
        // Template 30: Lambert Conformal
        // GRIB2 Code Table 3.1 - Template 3.30
        //
        // Byte 0: Shape of the Earth
        // Bytes 16-19: Nx - number of points along X-axis
        // Bytes 20-23: Ny - number of points along Y-axis
        // Bytes 24-27: La1 - latitude of first grid point
        // Bytes 28-31: Lo1 - longitude of first grid point
        // Byte 32: Resolution and component flags
        // Bytes 33-36: LaD - latitude where Dx and Dy are specified
        // Bytes 37-40: LoV - longitude of meridian parallel to Y-axis
        // Bytes 41-44: Dx - X-direction grid length
        // Bytes 45-48: Dy - Y-direction grid length
        // Byte 49: Projection centre flag
        // Bytes 50-53: Latin1 - first standard parallel
        // Bytes 54-57: Latin2 - second standard parallel
        // Bytes 58-61: Latitude of southern pole
        // Bytes 62-65: Longitude of southern pole (actually bytes 58-61 is lat, 62-65 is lon)
        // Byte 64: Scanning mode (note: this is at a different position than template 0!)
        //
        // According to GRIB2 spec, for template 30, scanning mode is at octet 65 (byte 64, 0-indexed)

        if gd.len() < 65 {
            return Err(Grib2Error::InvalidSection {
                section: 3,
                reason: format!("Template 30 needs at least 65 bytes, got {}", gd.len()),
            });
        }

        let grid_shape = gd[0];
        let ni = u32::from_be_bytes([gd[16], gd[17], gd[18], gd[19]]);
        let nj = u32::from_be_bytes([gd[20], gd[21], gd[22], gd[23]]);
        let la1 = decode_grib2_signed(&gd[24..28]);
        let lo1 = decode_grib2_signed(&gd[28..32]);
        // Scanning mode for Lambert is at octet 65 of section 3 (1-based) = byte 64 (0-based)
        // Since gd starts at byte 14 of the section, scanning mode is at gd[50]
        // Octet 65 = byte 64 from section start, byte 64 - 14 = byte 50 in gd
        let scanning_mode = gd[50];

        Ok(GridDefinition {
            grid_shape,
            num_points_longitude: ni,
            num_points_latitude: nj,
            first_latitude_millidegrees: micro_to_milli(la1),
            first_longitude_millidegrees: micro_to_milli(lo1),
            last_latitude_millidegrees: 0, // Not defined for Lambert
            last_longitude_millidegrees: 0,
            latitude_increment_millidegrees: 0, // Dx/Dy are in meters, not degrees
            longitude_increment_millidegrees: 0,
            scanning_mode,
            grid_template,
            resolution_and_component_flags: gd[32],
            // octets 48-51 LaD, 52-55 LoV, 56-59 Dx, 60-63 Dy (10^-3 m), 64 projection
            // centre flag, 66-69 Latin1, 70-73 Latin2
            projection: Some(GridProjection::LambertConformal {
                lat1_deg: la1 as f64 / 1e6,
                lon1_deg: lo1 as f64 / 1e6,
                lad_deg: decode_grib2_signed(&gd[33..37]) as f64 / 1e6,
                lov_deg: decode_grib2_signed(&gd[37..41]) as f64 / 1e6,
                dx_m: u32::from_be_bytes([gd[41], gd[42], gd[43], gd[44]]) as f64 / 1e3,
                dy_m: u32::from_be_bytes([gd[45], gd[46], gd[47], gd[48]]) as f64 / 1e3,
                projection_centre_flag: gd[49],
                latin1_deg: decode_grib2_signed(&gd[51..55]) as f64 / 1e6,
                latin2_deg: decode_grib2_signed(&gd[55..59]) as f64 / 1e6,
            }),
        })
    } else {
        // Fallback for other templates - just get dimensions
        // Try to extract Ni/Nj from common positions
        let ni = if gd.len() >= 20 {
            u32::from_be_bytes([gd[16], gd[17], gd[18], gd[19]])
        } else {
            0
        };
        let nj = if gd.len() >= 24 {
            u32::from_be_bytes([gd[20], gd[21], gd[22], gd[23]])
        } else {
            0
        };

        // Try to get scanning mode from byte 64 (Lambert) or byte 57 (lat/lon)
        let scanning_mode = if gd.len() >= 65 {
            gd[64]
        } else if gd.len() >= 58 {
            gd[57]
        } else {
            0
        };

        Ok(GridDefinition {
            grid_shape: gd.first().copied().unwrap_or(0),
            num_points_latitude: nj,
            num_points_longitude: ni,
            first_latitude_millidegrees: 0,
            first_longitude_millidegrees: 0,
            last_latitude_millidegrees: 0,
            last_longitude_millidegrees: 0,
            latitude_increment_millidegrees: 0,
            longitude_increment_millidegrees: 0,
            scanning_mode,
            grid_template,
            resolution_and_component_flags: 0,
            projection: None,
        })
    }
}

/// Parse Section 4 (Product Definition)
pub fn parse_product_definition(
    data: &[u8],
    discipline: u8,
    tables: &Grib2Tables,
) -> Result<ProductDefinition, Grib2Error> {
    parse_product_definition_at(data, discipline, tables, None)
}

/// [`parse_product_definition`] with the message's reference time, which turns the absolute
/// end of a statistical interval (octets 35-41 of template 4.8) into minutes of lead time.
/// Without it the end is the start plus the length of the first time range.
pub fn parse_product_definition_at(
    data: &[u8],
    discipline: u8,
    tables: &Grib2Tables,
    reference: Option<DateTime<Utc>>,
) -> Result<ProductDefinition, Grib2Error> {
    let section_offset = find_section(data, 4)?;
    // `find_section` has checked that the declared length lies inside the message
    let section_length = u32::from_be_bytes([
        data[section_offset],
        data[section_offset + 1],
        data[section_offset + 2],
        data[section_offset + 3],
    ]) as usize;
    let section_data = &data[section_offset..section_offset + section_length];

    if section_data.len() < 34 {
        return Err(Grib2Error::InvalidSection {
            section: 4,
            reason: "Not enough data".to_string(),
        });
    }

    // GRIB2 Section 4 structure:
    // Bytes 0-3: Section length
    // Byte 4: Section number (4)
    // Bytes 5-6: Number of coordinate values
    // Bytes 7-8: Product definition template number
    // Byte 9: Parameter category
    // Byte 10: Parameter number
    // ... (rest depends on template)

    let parameter_category = section_data[9];
    let parameter_number = section_data[10];
    let template = u16::from_be_bytes([section_data[7], section_data[8]]);

    // Where the "horizontal level at a point in time" block (generating process ... second
    // fixed surface) sits depends on the template: the chemical and aerosol templates put
    // their constituent description before it. A template this parser has no layout for
    // gets NO level and NO lead time rather than ones made of unrelated octets.
    let Some((base_template, shift)) = horizontal_layout(template) else {
        return Ok(ProductDefinition {
            template,
            product: ProductKind::Other { template },
            time_range: None,
            parameter_category,
            parameter_number,
            parameter_short_name: tables.get_parameter_name(
                discipline,
                parameter_category,
                parameter_number,
            ),
            level_type: 255,
            level_value: 0,
            level_scale_factor: 0,
            level_value_scaled: f64::NAN,
            second_level: None,
            level_description: format!("unknown (product template 4.{template})"),
            forecast_hour: 0,
            lead_minutes: 0,
        });
    };
    // From here on octet numbers are those of template 4.0; `section_data` is re-based so
    // that they hold for this template too.
    let section_full = section_data;
    let section_data = &section_full[shift.min(section_full.len())..];
    let (product, time_range) = product_kind_and_time_range(section_data, base_template, reference);
    // A constituent (4.40-4.49) is part of the field's identity and is not parsed: such a
    // field is never "the" deterministic field of its parameter code.
    let product = if shift > 0 {
        ProductKind::Other { template }
    } else {
        product
    };

    // For template 0 (analysis/forecast at horizontal level):
    // Byte 17: Indicator of unit of time range (Code Table 4.4: 0 minute, 1 hour, ...)
    // Byte 18-21: Forecast time, in that unit (4 bytes)
    // Byte 22: Type of first fixed surface
    // Byte 23: Scale factor of first fixed surface
    // Byte 24-27: Scaled value of first fixed surface (4 bytes)
    let lead_minutes = if section_data.len() >= 22 {
        let unit = section_data[17];
        let value = u32::from_be_bytes([
            section_data[18],
            section_data[19],
            section_data[20],
            section_data[21],
        ]);
        match lead_minutes_from(unit, value, reference) {
            Some(minutes) => minutes,
            // A lead time in a unit that cannot be turned into minutes (missing, reserved,
            // or a calendar unit without a reference time) used to be read as hours. Zero
            // is zero in any unit; anything else is an error, not a wrong valid time.
            None if value == 0 => 0,
            None => {
                return Err(Grib2Error::InvalidSection {
                    section: 4,
                    reason: format!(
                        "Forecast time {value} in unit {unit} (Code Table 4.4) cannot be \
                         converted to minutes"
                    ),
                })
            }
        }
    } else {
        0
    };
    // A statistically processed field (accumulation, average, maximum, minimum) is valid at
    // the END of its interval; octets 19-22 hold the start. "0-6 hour acc" has lead 6 h.
    let lead_minutes = time_range.map_or(lead_minutes, |r| r.end_minutes);
    let forecast_hour = lead_minutes / 60;

    let level_type = section_data.get(22).copied().unwrap_or(1);
    let level_scale_byte = section_data.get(23).copied().unwrap_or(0);
    let level_bytes: [u8; 4] = section_data
        .get(24..28)
        .and_then(|b| b.try_into().ok())
        .unwrap_or([0; 4]);
    // The scaled value AS ENCODED. Model configs name levels by this integer (GFS soil
    // depths are scale 2 / value 10 = 0.1 m and configured as `value: 10`), so it stays the
    // identity of the level; the physical value is `level_value_scaled`.
    let level_value = u32::from_be_bytes(level_bytes);
    let level_scale_factor = sign_magnitude_i8(level_scale_byte);
    let level_value_scaled = scaled_value(level_scale_byte, level_bytes);

    // Second fixed surface (octets 29-34): present for a LAYER ("3000-0 m above ground",
    // "0-0.1 m below ground", "surface - 610 m above ground"); type 255 = none.
    let second_level = section_data.get(28..34).and_then(|b| {
        (b[0] != 255).then(|| FixedSurface {
            level_type: b[0],
            scale_factor: sign_magnitude_i8(b[1]),
            raw_value: u32::from_be_bytes([b[2], b[3], b[4], b[5]]),
            value: scaled_value(b[1], [b[2], b[3], b[4], b[5]]),
        })
    });

    let parameter_short_name =
        tables.get_parameter_name(discipline, parameter_category, parameter_number);
    let level_description = tables.get_level_description(level_type, level_value);

    Ok(ProductDefinition {
        template,
        product,
        time_range,
        parameter_category,
        parameter_number,
        parameter_short_name,
        level_type,
        level_value,
        level_scale_factor,
        level_value_scaled,
        second_level,
        level_description,
        forecast_hour,
        lead_minutes,
    })
}

/// Layout of a product definition template: `(equivalent plain template, octets inserted
/// before the generating-process block)`, or `None` for a template without that block or
/// one this parser does not know.
///
/// Templates 4.0-4.15 share the layout of 4.0 up to the second fixed surface. 4.40-4.43 put
/// the atmospheric chemical constituent type (2 octets) first; 4.45-4.47 the aerosol type
/// and size interval (13 octets); 4.48 and 4.49 aerosol type, size and wavelength intervals
/// (24 octets). What follows is laid out as in 4.0 / 4.1 / 4.8 / 4.11. (4.44 is left out:
/// its forecast time is 2 octets in files written to the original specification.)
fn horizontal_layout(template: u16) -> Option<(u16, usize)> {
    match template {
        0..=15 => Some((template, 0)),
        40 => Some((0, 2)),
        41 => Some((1, 2)),
        42 => Some((8, 2)),
        43 => Some((11, 2)),
        45 => Some((1, 13)),
        46 => Some((8, 13)),
        47 => Some((11, 13)),
        48 => Some((0, 24)),
        49 => Some((1, 24)),
        _ => None,
    }
}

/// A GRIB2 one-octet sign-magnitude integer (scale factors).
fn sign_magnitude_i8(byte: u8) -> i8 {
    let magnitude = (byte & 0x7F) as i8;
    if byte & 0x80 != 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// A GRIB2 scaled value (1-octet scale factor, 4-octet value, both sign-magnitude): value /
/// 10^factor. All bits set in either means "missing" and gives NaN.
fn scaled_value(factor: u8, value: [u8; 4]) -> f64 {
    if factor == 0xFF || value == [0xFF; 4] {
        return f64::NAN;
    }
    let factor = if factor & 0x80 != 0 {
        -((factor & 0x7F) as i32)
    } else {
        factor as i32
    };
    decode_grib2_signed(&value) as f64 / 10f64.powi(factor)
}

/// Product kind and statistical time range of a product definition section.
///
/// Templates 4.0 to 4.12 share their layout up to the second fixed surface (octet 34); what
/// follows is the ensemble / probability / percentile block, then for 4.8 to 4.12 the end
/// of the overall interval and the time range specifications.
fn product_kind_and_time_range(
    s: &[u8],
    template: u16,
    reference: Option<DateTime<Utc>>,
) -> (ProductKind, Option<StatisticalRange>) {
    const TAIL: usize = 34;
    let at = |i: usize| s.get(i).copied();
    let four = |i: usize| -> Option<[u8; 4]> { s.get(i..i + 4)?.try_into().ok() };

    // (kind, offset of the statistical block if the template has one)
    let (kind, stat) = match template {
        0 => (Some(ProductKind::Deterministic), None),
        8 => (Some(ProductKind::Deterministic), Some(TAIL)),
        1 | 11 => (
            at(TAIL)
                .zip(at(TAIL + 1))
                .map(|(member_type, number)| ProductKind::EnsembleMember {
                    member_type,
                    number,
                }),
            (template == 11).then_some(TAIL + 3),
        ),
        2 | 12 => (
            at(TAIL).map(|derived_type| ProductKind::DerivedEnsemble { derived_type }),
            (template == 12).then_some(TAIL + 2),
        ),
        5 | 9 => (
            (|| {
                Some(ProductKind::Probability {
                    probability_type: at(TAIL + 2)?,
                    lower_limit: scaled_value(at(TAIL + 3)?, four(TAIL + 4)?),
                    upper_limit: scaled_value(at(TAIL + 8)?, four(TAIL + 9)?),
                })
            })(),
            (template == 9).then_some(TAIL + 13),
        ),
        6 | 10 => (
            at(TAIL).map(|percentile| ProductKind::Percentile { percentile }),
            (template == 10).then_some(TAIL + 1),
        ),
        _ => (None, None),
    };
    let kind = kind.unwrap_or(ProductKind::Other { template });

    // Statistical block: end time (7 octets), number of ranges (1), missing (4), then per
    // range: process (1), type of increment (1), unit (1), length (4), unit (1), increment (4)
    let time_range = stat.and_then(|o| {
        let start_minutes = lead_minutes(at(17)?, u32::from_be_bytes(four(18)?));
        let time_ranges = at(o + 7)?;
        let process = at(o + 12)?;
        let length = lead_minutes(at(o + 14)?, u32::from_be_bytes(four(o + 15)?));
        let end_from_date = reference.and_then(|reference| {
            let year = u16::from_be_bytes([at(o)?, at(o + 1)?]) as i32;
            let end = NaiveDate::from_ymd_opt(year, at(o + 2)? as u32, at(o + 3)? as u32)?
                .and_hms_opt(at(o + 4)? as u32, at(o + 5)? as u32, at(o + 6)? as u32)?;
            let minutes = (end - reference.naive_utc()).num_minutes();
            u32::try_from(minutes).ok()
        });
        let end_minutes = end_from_date
            .filter(|end| *end >= start_minutes)
            .unwrap_or_else(|| start_minutes.saturating_add(length));
        Some(StatisticalRange {
            process,
            start_minutes,
            end_minutes,
            time_ranges,
        })
    });
    (kind, time_range)
}

/// Length in minutes of one unit of GRIB2 Code Table 4.4 (indicator of unit of time range), or
/// `None` for a unit that is not a fixed number of minutes (month, year, ...) or is unknown.
/// Seconds (13) are handled separately because they are shorter than a minute.
fn time_unit_minutes(unit: u8) -> Option<u32> {
    match unit {
        0 => Some(1),
        1 => Some(60),
        2 => Some(24 * 60),
        10 => Some(3 * 60),
        11 => Some(6 * 60),
        12 => Some(12 * 60),
        _ => None,
    }
}

/// A forecast time of `value` units of `unit` (Code Table 4.4) in minutes after `reference`.
///
/// Fixed-length units (minute, hour, day, 3/6/12 hours, second) need no reference time.
/// Calendar units (month 3, year 4, decade 5, normal 6, century 7) are added to the
/// reference time on the calendar, as wgrib2 does: 1 month after 25 October is 25 November,
/// 31 days later. `None` for those without a reference time, for an unknown unit, and when
/// the result does not fit.
pub fn lead_minutes_from(unit: u8, value: u32, reference: Option<DateTime<Utc>>) -> Option<u32> {
    if unit == 13 {
        return Some(value / 60);
    }
    if let Some(per_unit) = time_unit_minutes(unit) {
        return value.checked_mul(per_unit);
    }
    let months_per_unit: u32 = match unit {
        3 => 1,
        4 => 12,
        5 => 120,
        6 => 360,
        7 => 1200,
        _ => return None,
    };
    let reference = reference?;
    let valid =
        reference.checked_add_months(chrono::Months::new(value.checked_mul(months_per_unit)?))?;
    u32::try_from((valid - reference).num_minutes()).ok()
}

/// A forecast time given as `value` units of `unit` (Code Table 4.4), in minutes.
///
/// A unit this function cannot convert without a reference time (months, years, reserved
/// codes) is taken as hours, which is what it always did; the message parser does not use it
/// for the lead time any more (see [`lead_minutes_from`]). Saturating arithmetic stops a
/// corrupt value overflowing.
pub fn lead_minutes(unit: u8, value: u32) -> u32 {
    if unit == 13 {
        return value / 60;
    }
    value.saturating_mul(time_unit_minutes(unit).unwrap_or(60))
}

/// Parse Section 5 (Data Representation)
pub fn parse_data_representation(data: &[u8]) -> Result<DataRepresentation, Grib2Error> {
    let section_offset = find_section(data, 5)?;
    let section_data = &data[section_offset..];

    if section_data.len() < 21 {
        return Err(Grib2Error::InvalidSection {
            section: 5,
            reason: "Not enough data".to_string(),
        });
    }

    // Section 5 structure (GRIB2 spec):
    // Octets 1-4 [0-3]: Section length
    // Octet 5 [4]: Section number (5)
    // Octets 6-9 [5-8]: Number of data points (N)
    // Octets 10-11 [9-10]: Data representation template number
    // Octets 12+ [11+]: Template-specific data
    //
    // For Template 5.0 (simple packing):
    // Octets 12-15 [11-14]: Reference value (R) - IEEE 32-bit float
    // Octets 16-17 [15-16]: Binary scale factor (E) - signed 16-bit
    // Octets 18-19 [17-18]: Decimal scale factor (D) - signed 16-bit
    // Octet 20 [19]: Number of bits per packed value
    // Octet 21 [20]: Type of original field values

    let num_data_points = u32::from_be_bytes([
        section_data[5],
        section_data[6],
        section_data[7],
        section_data[8],
    ]);

    let template_number = u16::from_be_bytes([section_data[9], section_data[10]]);
    let packing_method = template_number as u8;

    // Template-specific data starts at offset 11
    let template_data = &section_data[11..];

    // Parse Template 5.0 fields
    let reference_value = if template_data.len() >= 4 {
        f32::from_be_bytes([
            template_data[0],
            template_data[1],
            template_data[2],
            template_data[3],
        ])
    } else {
        0.0
    };
    // E and D are sign-magnitude like every GRIB2 integer (regulation 92.1.5): the top bit
    // is the sign. Read as two's complement, E = -2 (0x8002) became -32766.
    let sign_magnitude_i16 = |hi: u8, lo: u8| -> i16 {
        let magnitude = (u16::from_be_bytes([hi, lo]) & 0x7FFF) as i16;
        if hi & 0x80 != 0 {
            -magnitude
        } else {
            magnitude
        }
    };
    let binary_scale_factor = if template_data.len() >= 6 {
        sign_magnitude_i16(template_data[4], template_data[5])
    } else {
        0
    };
    let decimal_scale_factor = if template_data.len() >= 8 {
        sign_magnitude_i16(template_data[6], template_data[7])
    } else {
        0
    };
    let bits_per_value = template_data.get(8).copied().unwrap_or(0);
    let original_data_type = template_data.get(9).copied().unwrap_or(0);

    Ok(DataRepresentation {
        num_data_points,
        packing_method,
        original_data_type,
        reference_value,
        binary_scale_factor,
        decimal_scale_factor,
        bits_per_value,
    })
}

/// Parse Section 6 (Bitmap)
pub fn parse_bitmap(data: &[u8]) -> Result<Bitmap, Grib2Error> {
    let section_offset = find_section(data, 6)?;
    let section_data = &data[section_offset..];

    if section_data.len() < 6 {
        return Err(Grib2Error::InvalidSection {
            section: 6,
            reason: "Not enough data".to_string(),
        });
    }

    let section_length = u32::from_be_bytes([
        section_data[0],
        section_data[1],
        section_data[2],
        section_data[3],
    ]) as usize;
    let indicator = section_data[5];

    if indicator == 255 {
        return Err(Grib2Error::InvalidSection {
            section: 6,
            reason: "No bitmap present".to_string(),
        });
    }

    let bitmap_data = if section_length > 6 {
        Bytes::copy_from_slice(&section_data[6..section_length])
    } else {
        Bytes::new()
    };

    Ok(Bitmap {
        indicator,
        data: bitmap_data,
    })
}

/// Parse Section 7 (Data)
pub fn parse_data_section(data: &[u8]) -> Result<DataSection, Grib2Error> {
    let section_offset = find_section(data, 7)?;
    let section_data = &data[section_offset..];

    if section_data.len() < 5 {
        return Err(Grib2Error::InvalidSection {
            section: 7,
            reason: "Not enough data".to_string(),
        });
    }

    let section_length = u32::from_be_bytes([
        section_data[0],
        section_data[1],
        section_data[2],
        section_data[3],
    ]) as usize;

    if section_length > section_data.len() {
        return Err(Grib2Error::InvalidSection {
            section: 7,
            reason: "Section length exceeds available data".to_string(),
        });
    }

    let data_bytes = if section_length > 5 {
        Bytes::copy_from_slice(&section_data[5..section_length])
    } else {
        Bytes::new()
    };

    Ok(DataSection { data: data_bytes })
}

// ===== Helper Functions =====

/// One section of a message: its number, offset and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionSpan {
    pub number: u8,
    pub offset: usize,
    pub length: usize,
}

/// The sections 1-7 of a message (`data` = `GRIB` ... `7777`), in file order. Every span lies
/// inside the message; a section length that does not is an error.
pub fn section_spans(data: &[u8]) -> Result<Vec<SectionSpan>, Grib2Error> {
    let end = data.len().saturating_sub(4); // "7777"
    let mut spans = Vec::new();
    let mut offset = 16;
    while offset < end {
        let invalid = |reason: &str| Grib2Error::InvalidSection {
            section: data.get(offset + 4).copied().unwrap_or(0),
            reason: format!("{reason} at offset {offset}"),
        };
        if offset + 5 > end {
            return Err(invalid("Section header cut short"));
        }
        let length = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        if length < 5 || length > end - offset {
            return Err(invalid("Invalid section length"));
        }
        let number = data[offset + 4];
        if !(1..=7).contains(&number) {
            return Err(invalid("Invalid section number"));
        }
        spans.push(SectionSpan {
            number,
            offset,
            length,
        });
        offset += length;
    }
    Ok(spans)
}

/// Split a message holding several fields (repeated sections 2-7, 3-7 or 4-7) into one
/// complete single-field message per field: section 0 (with the new length), section 1, and
/// the sections 2, 3, 4, 5, 6 in force when each section 7 is reached.
///
/// A bitmap section with indicator 254 ("use the bitmap previously defined in this message")
/// is replaced by that earlier bitmap, so each result stands alone.
pub fn split_fields(data: &[u8]) -> Result<Vec<Vec<u8>>, Grib2Error> {
    let spans = section_spans(data)?;
    let bytes = |s: &SectionSpan| &data[s.offset..s.offset + s.length];
    let mut current: [Option<SectionSpan>; 8] = [None; 8];
    let mut last_real_bitmap: Option<SectionSpan> = None;
    let mut fields = Vec::new();
    for span in &spans {
        match span.number {
            // a new local-use / grid / product section replaces everything after it
            2 => current[3..].fill(None),
            3 => current[4..].fill(None),
            4 => current[5..].fill(None),
            6 => {
                if span.length > 5 && data[span.offset + 5] == 254 {
                    if last_real_bitmap.is_none() {
                        return Err(Grib2Error::InvalidSection {
                            section: 6,
                            reason: "Bitmap indicator 254 without an earlier bitmap".to_string(),
                        });
                    }
                    current[6] = last_real_bitmap;
                    continue;
                }
                if span.length > 5 && data[span.offset + 5] == 0 {
                    last_real_bitmap = Some(*span);
                }
            }
            _ => {}
        }
        current[span.number as usize] = Some(*span);
        if span.number != 7 {
            continue;
        }
        let (Some(s1), Some(s3), Some(s4), Some(s5)) =
            (current[1], current[3], current[4], current[5])
        else {
            return Err(Grib2Error::InvalidSection {
                section: 7,
                reason: "Data section without sections 1, 3, 4 and 5 before it".to_string(),
            });
        };
        let mut out = Vec::with_capacity(20 + data.len() / 2);
        out.extend_from_slice(&data[..16]);
        for s in [
            Some(s1),
            current[2],
            Some(s3),
            Some(s4),
            Some(s5),
            current[6],
        ]
        .iter()
        .flatten()
        {
            out.extend_from_slice(bytes(s));
        }
        out.extend_from_slice(bytes(span));
        out.extend_from_slice(b"7777");
        let total = out.len() as u64;
        out[8..16].copy_from_slice(&total.to_be_bytes());
        fields.push(out);
    }
    Ok(fields)
}

/// Find a section by number within a message
fn find_section(data: &[u8], section_num: u8) -> Result<usize, Grib2Error> {
    let mut offset = 16; // After Section 0

    loop {
        if offset + 5 > data.len() {
            return Err(Grib2Error::InvalidSection {
                section: section_num,
                reason: "Section not found".to_string(),
            });
        }

        let section_length = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;

        if section_length < 5 || offset + section_length > data.len() {
            return Err(Grib2Error::InvalidSection {
                section: section_num,
                reason: "Invalid section length".to_string(),
            });
        }

        let current_section = data[offset + 4];

        if current_section == section_num {
            return Ok(offset);
        }

        offset += section_length;

        if offset >= data.len() || current_section == 8 {
            return Err(Grib2Error::InvalidSection {
                section: section_num,
                reason: "Reached end of message without finding section".to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_coordinates_round_to_the_nearest_millidegree() {
        // MRMS (wgrib2: lon 230.004999 to 299.994997) and the same values west of Greenwich.
        assert_eq!(micro_to_milli(299_994_997), 299_995);
        assert_eq!(micro_to_milli(230_004_999), 230_005);
        assert_eq!(micro_to_milli(-129_995_001), -129_995);
        assert_eq!(micro_to_milli(-60_005_003), -60_005);
        // Exact values are unchanged.
        assert_eq!(micro_to_milli(359_750_000), 359_750);
        assert_eq!(micro_to_milli_u(9_999), 10);
        assert_eq!(micro_to_milli_u(250_000), 250);
    }

    #[test]
    fn test_decode_grib2_signed_positive() {
        // Positive value: 0x00000001 = 1
        let bytes = [0x00, 0x00, 0x00, 0x01];
        assert_eq!(decode_grib2_signed(&bytes), 1);

        // Positive value: 0x7FFFFFFF = 2147483647
        let bytes = [0x7F, 0xFF, 0xFF, 0xFF];
        assert_eq!(decode_grib2_signed(&bytes), 2147483647);

        // Zero
        let bytes = [0x00, 0x00, 0x00, 0x00];
        assert_eq!(decode_grib2_signed(&bytes), 0);
    }

    #[test]
    fn test_decode_grib2_signed_negative() {
        // Negative value: 0x80000001 = -1 (sign bit set, magnitude = 1)
        let bytes = [0x80, 0x00, 0x00, 0x01];
        assert_eq!(decode_grib2_signed(&bytes), -1);

        // Negative zero (sign bit set, magnitude = 0)
        let bytes = [0x80, 0x00, 0x00, 0x00];
        assert_eq!(decode_grib2_signed(&bytes), 0);

        // Large negative: 0x80000064 = -100
        let bytes = [0x80, 0x00, 0x00, 0x64];
        assert_eq!(decode_grib2_signed(&bytes), -100);
    }

    #[test]
    fn test_decode_grib2_signed_wrong_size() {
        // Wrong size should return 0
        let bytes = [0x00, 0x00, 0x01]; // 3 bytes
        assert_eq!(decode_grib2_signed(&bytes), 0);

        let bytes: [u8; 0] = []; // 0 bytes
        assert_eq!(decode_grib2_signed(&bytes), 0);
    }

    #[test]
    fn test_parse_indicator_valid() {
        // Create a valid Section 0 (Indicator)
        let mut data = vec![0u8; 20];
        data[0..4].copy_from_slice(b"GRIB");
        data[4] = 0; // reserved
        data[5] = 0; // reserved
        data[6] = 0; // discipline (meteorological)
        data[7] = 2; // edition (GRIB2)
                     // Message length = 20 at bytes 8-15 (8-byte big-endian)
        data[12..16].copy_from_slice(&20u32.to_be_bytes());

        let result = parse_indicator(&data);
        assert!(result.is_ok());
        let indicator = result.unwrap();
        assert_eq!(&indicator.magic, b"GRIB");
        assert_eq!(indicator.edition, 2);
        assert_eq!(indicator.discipline, 0);
        assert_eq!(indicator.message_length, 20);
    }

    #[test]
    fn test_parse_indicator_too_short() {
        let data = vec![0u8; 10]; // Less than 16 bytes
        let result = parse_indicator(&data);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_indicator_bad_magic() {
        let mut data = vec![0u8; 20];
        data[0..4].copy_from_slice(b"XRIB"); // Wrong magic
        let result = parse_indicator(&data);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_indicator_wrong_edition() {
        let mut data = vec![0u8; 20];
        data[0..4].copy_from_slice(b"GRIB");
        data[7] = 1; // GRIB1, not GRIB2
        let result = parse_indicator(&data);
        assert!(result.is_err());
    }

    #[test]
    fn test_grid_definition_struct() {
        let gd = GridDefinition {
            grid_shape: 6, // spherical Earth
            num_points_latitude: 721,
            num_points_longitude: 1440,
            first_latitude_millidegrees: -90000,
            first_longitude_millidegrees: 0,
            last_latitude_millidegrees: 90000,
            last_longitude_millidegrees: 359750,
            latitude_increment_millidegrees: 250,
            longitude_increment_millidegrees: 250,
            scanning_mode: 0,
            grid_template: 0,
            resolution_and_component_flags: 0,
            projection: None,
        };

        assert_eq!(gd.num_points_latitude, 721);
        assert_eq!(gd.num_points_longitude, 1440);
    }

    #[test]
    fn lead_minutes_honours_the_time_unit() {
        // Code Table 4.4
        assert_eq!(lead_minutes(0, 15), 15, "minute");
        assert_eq!(lead_minutes(0, 75), 75);
        assert_eq!(lead_minutes(1, 2), 120, "hour");
        assert_eq!(lead_minutes(2, 1), 1440, "day");
        assert_eq!(lead_minutes(10, 2), 360, "3 hours");
        assert_eq!(lead_minutes(11, 2), 720, "6 hours");
        assert_eq!(lead_minutes(12, 1), 720, "12 hours");
        assert_eq!(lead_minutes(13, 900), 15, "seconds");
        assert_eq!(lead_minutes(13, 59), 0, "under a minute rounds down");
    }

    #[test]
    fn an_unknown_unit_keeps_the_old_reading_as_hours() {
        // month (3), year (4) and reserved codes have no fixed length in minutes
        for unit in [3, 4, 5, 6, 7, 9, 14, 100, 255] {
            assert_eq!(lead_minutes(unit, 3), 180, "unit {unit}");
        }
    }

    #[test]
    fn a_corrupt_lead_time_saturates_instead_of_overflowing() {
        assert_eq!(lead_minutes(2, u32::MAX), u32::MAX);
        assert_eq!(lead_minutes(1, u32::MAX), u32::MAX);
    }

    #[test]
    fn test_product_definition_struct() {
        let pd = ProductDefinition {
            parameter_category: 0,
            parameter_number: 0,
            parameter_short_name: "TMP".to_string(),
            level_type: 103,
            level_value: 2,
            level_description: "2 m above ground".to_string(),
            forecast_hour: 6,
            lead_minutes: 360,
            ..Default::default()
        };

        assert_eq!(pd.parameter_short_name, "TMP");
        assert_eq!(pd.forecast_hour, 6);
    }

    #[test]
    fn test_data_representation_struct() {
        let dr = DataRepresentation {
            num_data_points: 1038240,
            packing_method: 0, // simple packing
            original_data_type: 0,
            reference_value: 250.0,
            binary_scale_factor: -2,
            decimal_scale_factor: 0,
            bits_per_value: 16,
        };

        assert_eq!(dr.num_data_points, 1038240);
        assert_eq!(dr.bits_per_value, 16);
    }

    #[test]
    fn test_identification_struct() {
        use chrono::{Datelike, TimeZone};
        let id = Identification {
            center: 7, // NCEP
            sub_center: 0,
            table_version: 2,
            local_table_version: 1,
            significance_of_reference_time: 1, // Start of forecast
            reference_time: Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap(),
            production_status: 0, // Operational
            data_type: 1,         // Forecast
        };

        assert_eq!(id.center, 7);
        assert_eq!(id.reference_time.year(), 2024);
    }
}
