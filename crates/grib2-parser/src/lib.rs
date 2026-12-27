//! GRIB2 parser implementation (WMO FM 92 GRIB Edition 2).
//!
//! This crate provides a pure Rust implementation for parsing GRIB2 files,
//! the standard format for meteorological data exchange.
//!
//! # Overview
//!
//! GRIB2 files contain one or more messages, each representing a weather field.
//! Each message consists of 8 sections:
//!
//! - Section 0: Indicator (16 bytes) - File identifier and message length
//! - Section 1: Identification (21+ bytes) - Model, reference time, etc.
//! - Section 2: Local Use (optional) - Implementation-specific data
//! - Section 3: Grid Definition (72+ bytes) - Lat/lon grid, dimensions
//! - Section 4: Product Definition (34+ bytes) - Parameter, level, forecast hour
//! - Section 5: Data Representation (21+ bytes) - Packing method, scale factors
//! - Section 6: Bitmap (optional) - Missing value indicators
//! - Section 7: Data (~1.2 MB for GFS) - Compressed grid values
//! - Section 8: End (4 bytes) - "7777" terminator
//!
//! # NDFD Support
//!
//! This crate also supports NDFD (National Digital Forecast Database) files,
//! which wrap GRIB2 messages with WMO bulletin headers. Use `strip_wmo_headers`
//! to extract clean GRIB2 messages from NDFD files, or use `NdfdReader` for
//! convenient iteration over NDFD bulletins.
//!
//! # Example
//!
//! ```no_run
//! use grib2_parser::{Grib2Reader, Grib2Tables};
//! use bytes::Bytes;
//! use std::sync::Arc;
//!
//! // Build tables from your configuration
//! let mut tables = Grib2Tables::new();
//! tables.add_parameter(0, 0, 0, "TMP".to_string());
//! tables.add_parameter(0, 2, 2, "UGRD".to_string());
//! let tables = Arc::new(tables);
//!
//! let data = std::fs::read("gfs.grib2").unwrap();
//! let mut reader = Grib2Reader::new(Bytes::from(data), tables);
//!
//! for result in reader.iter_messages() {
//!     let message = result.unwrap();
//!     println!("Parameter: {}", message.product_definition.parameter_short_name);
//!     println!("Level: {}", message.product_definition.level_description);
//!     println!("Forecast hour: {}", message.product_definition.forecast_hour);
//! }
//! ```

pub mod ndfd;
pub mod sections;
pub mod tables;
pub mod unpacking;

pub use ndfd::{strip_wmo_headers, NdfdReader};
pub use sections::{ProductKind, StatisticalRange};
pub use tables::{Grib2Tables, LevelDescription};
pub use unpacking::unpack_simple;

use bytes::Bytes;
use std::sync::Arc;
use thiserror::Error;

/// Result type for GRIB2 parser operations.
pub type Grib2Result<T> = Result<T, Grib2Error>;

/// Error types for GRIB2 parsing.
#[derive(Error, Debug)]
pub enum Grib2Error {
    /// Invalid GRIB2 message format
    #[error("Invalid GRIB2 format: {0}")]
    InvalidFormat(String),

    /// Unexpected end of file
    #[error("Unexpected end of data")]
    UnexpectedEnd,

    /// Invalid section number or format
    #[error("Invalid section {section}: {reason}")]
    InvalidSection { section: u8, reason: String },

    /// Unsupported template
    #[error("Unsupported template {template_number}: {reason}")]
    UnsupportedTemplate {
        template_number: u16,
        reason: String,
    },

    /// Data unpacking error
    #[error("Data unpacking failed: {0}")]
    UnpackingError(String),

    /// Parsing error with position
    #[error("Parse error at offset {offset}: {reason}")]
    ParseError { offset: usize, reason: String },

    /// Invalid coordinate or grid definition
    #[error("Invalid grid: {0}")]
    InvalidGrid(String),

    /// Other errors
    #[error("{0}")]
    Other(String),
}

/// A single GRIB2 message containing weather data.
#[derive(Debug, Clone)]
pub struct Grib2Message {
    /// Message offset in file (bytes)
    pub offset: usize,

    /// Indicator section (Section 0)
    pub indicator: sections::Indicator,

    /// Identification section (Section 1)
    pub identification: sections::Identification,

    /// Grid definition section (Section 3)
    pub grid_definition: sections::GridDefinition,

    /// Product definition section (Section 4)
    pub product_definition: sections::ProductDefinition,

    /// Data representation section (Section 5)
    pub data_representation: sections::DataRepresentation,

    /// Bitmap section (Section 6) - None if not present
    pub bitmap: Option<sections::Bitmap>,

    /// Raw data section (Section 7)
    pub data_section: sections::DataSection,

    /// The complete message data (for full reconstruction if needed)
    pub raw_data: Bytes,
}

impl Grib2Message {
    /// Get the valid time (reference time + forecast hour)
    pub fn valid_time(&self) -> chrono::DateTime<chrono::Utc> {
        let offset = chrono::Duration::minutes(self.product_definition.lead_minutes as i64);
        self.identification.reference_time + offset
    }

    /// Get parameter short name
    pub fn parameter(&self) -> &str {
        &self.product_definition.parameter_short_name
    }

    /// Get level description
    pub fn level(&self) -> &str {
        &self.product_definition.level_description
    }

    /// Get grid dimensions
    pub fn grid_dims(&self) -> (u32, u32) {
        (
            self.grid_definition.num_points_latitude,
            self.grid_definition.num_points_longitude,
        )
    }

    /// Unpack the grid data values using the external `grib` crate.
    ///
    /// This method now uses the mature `grib` crate which supports:
    /// - Template 5.0: Simple packing
    /// - Template 5.2: Complex packing
    /// - Template 5.3: Complex packing with spatial differencing
    /// - Template 5.40/5.41: JPEG 2000 compression (if enabled)
    /// - Template 5.15: PNG compression (enabled by default)
    ///
    /// The output is normalized to standard WE:SN order (west-to-east rows,
    /// south-to-north columns), handling any scanning mode transformations.
    pub fn unpack_data(&self) -> Grib2Result<Vec<f32>> {
        use std::io::Cursor;

        // Use the grib crate to parse and decode the message
        let cursor = Cursor::new(self.raw_data.as_ref());
        let grib_file = grib::from_reader(cursor).map_err(|e| {
            Grib2Error::UnpackingError(format!("Failed to parse with grib crate: {}", e))
        })?;

        // Get the first (and should be only) submessage and decode immediately
        if let Some((_index, submessage)) = grib_file.iter().next() {
            // Create decoder and dispatch
            let decoder = grib::Grib2SubmessageDecoder::from(submessage).map_err(|e| {
                Grib2Error::UnpackingError(format!("Failed to create decoder: {}", e))
            })?;

            let mut values: Vec<f32> = decoder
                .dispatch()
                .map_err(|e| Grib2Error::UnpackingError(format!("Failed to decode values: {}", e)))?
                .collect();

            // Sections 6 and 7 are whole octets, and the grib crate yields one value for
            // everything it finds in them, so up to 7 surplus "values" are padding:
            // - with a bitmap, one per padding bit, as trailing NaNs: HRRR's simulated
            //   brightness temperature (1799 x 1059 = 1905141 points, 3 bits of padding)
            //   decoded to 1905144 values;
            // - without one, simple packing with fewer than 8 bits per value leaves room for
            //   whole values in the last octet of Section 7; they decode to the reference
            //   value, not NaN (35 points x 6 bits = 210 bits, padded to 216 = 36 values).
            // Either way the ingester then refused the field as a grid of the wrong size.
            // The grid has exactly Ni x Nj points; fewer than 8 extra are never data.
            let expected = self.grid_definition.num_points_longitude as usize
                * self.grid_definition.num_points_latitude as usize;
            if expected > 0
                && values.len() > expected
                && (values.len() - expected < 8 || values[expected..].iter().all(|v| v.is_nan()))
            {
                values.truncate(expected);
            }

            // Normalize scanning mode to standard WE:SN order
            // The grib crate decodes values in storage order, which may be:
            // - Boustrophedon (alternating row directions) - scanning mode bit 4 = 1
            // - East-to-West (i decreasing) - scanning mode bit 1 = 1
            // - North-to-South (j decreasing) - scanning mode bit 2 = 0
            //
            // Our convention: row 0 = southernmost, columns go west-to-east
            let scanning_mode = self.grid_definition.scanning_mode;
            let width = self.grid_definition.num_points_longitude as usize;
            let height = self.grid_definition.num_points_latitude as usize;

            // Check for boustrophedon scanning (bit 4 = 0x10)
            // In this mode, adjacent rows scan in opposite directions.
            // According to GRIB2 spec, row 0 is in the primary direction (as specified
            // by scanning mode bits 7 and 6), and subsequent rows alternate.
            // So odd rows (1, 3, 5, ...) need to be reversed to normalize to consistent direction.
            let is_boustrophedon = scanning_mode & 0x10 != 0;

            if is_boustrophedon && width > 0 && height > 0 {
                // Reverse odd rows (1, 3, 5, ...) to normalize to consistent direction
                // Row 0 is primary direction, row 1 is reversed, row 2 is primary, etc.
                for row in (1..height).step_by(2) {
                    let start = row * width;
                    let end = start + width;
                    if end <= values.len() {
                        values[start..end].reverse();
                    }
                }
            }

            return Ok(values);
        }

        Err(Grib2Error::UnpackingError(
            "No submessage found in GRIB data".to_string(),
        ))
    }
}

/// GRIB2 file reader that iterates over the fields of a file.
///
/// One [`Grib2Message`] is returned per FIELD. A GRIB2 message may repeat sections 2-7, 3-7
/// or 4-7 and so carry several fields (NCEP ships U and V wind that way in many products);
/// each of them comes back as its own `Grib2Message`, whose `raw_data` is a complete
/// single-field message.
pub struct Grib2Reader {
    data: Bytes,
    current_offset: usize,
    tables: Arc<Grib2Tables>,
    /// Fields of a multi-field message not handed out yet.
    pending: std::collections::VecDeque<Grib2Message>,
}

impl Grib2Reader {
    /// Create a new GRIB2 reader from raw bytes with parameter/level tables.
    ///
    /// # Arguments
    /// * `data` - Raw GRIB2 file bytes
    /// * `tables` - Lookup tables for parameter names and level descriptions
    pub fn new(data: Bytes, tables: Arc<Grib2Tables>) -> Self {
        Self {
            data,
            current_offset: 0,
            tables,
            pending: std::collections::VecDeque::new(),
        }
    }

    /// Get the total file size in bytes.
    pub fn size(&self) -> usize {
        self.data.len()
    }

    /// Get current reading position.
    pub fn position(&self) -> usize {
        self.current_offset
    }

    /// Check if there's more data to read.
    pub fn has_more(&self) -> bool {
        !self.pending.is_empty() || self.current_offset < self.data.len()
    }

    /// Read and parse the next field (see the type's documentation for multi-field messages).
    ///
    /// `Ok(None)` is the end of the data. Bytes that are not part of a GRIB2 message
    /// (padding, a WMO bulletin header) are passed over to the next `GRIB`, as wgrib2 does.
    /// `Err` describes ONE unreadable stretch (a damaged or foreign message, trailing
    /// garbage); the reader has already moved past it, so calling `next_message` again
    /// continues with the next message and a loop over it always terminates.
    pub fn next_message(&mut self) -> Grib2Result<Option<Grib2Message>> {
        if let Some(field) = self.pending.pop_front() {
            return Ok(Some(field));
        }
        // Check if we're at the end
        if self.current_offset >= self.data.len() {
            return Ok(None);
        }

        // Resynchronise: the next message starts at the next "GRIB"
        let from = self.current_offset;
        let rest = &self.data[from..];
        let Some(skip) = rest.windows(4).position(|w| w == b"GRIB") else {
            self.current_offset = self.data.len();
            if rest.iter().all(|b| *b == 0) {
                return Ok(None); // trailing zero padding
            }
            return Err(Grib2Error::ParseError {
                offset: from,
                reason: format!("{} bytes that are not a GRIB message", rest.len()),
            });
        };
        let message_offset = from + skip;

        match self.read_message_at(message_offset) {
            Ok((mut fields, message_length)) => {
                self.current_offset = message_offset + message_length;
                let first = fields.remove(0);
                self.pending.extend(fields);
                Ok(Some(first))
            }
            Err(e) => {
                // Step past this "GRIB" only (its declared length cannot be trusted) and
                // look for the next one on the following call
                self.current_offset = message_offset + 4;
                Err(e)
            }
        }
    }

    /// Parse the message starting at `message_offset` into its fields (at least one), and
    /// return them with the message's length.
    fn read_message_at(&self, message_offset: usize) -> Grib2Result<(Vec<Grib2Message>, usize)> {
        let remaining = &self.data[message_offset..];

        // Parse Section 0 (Indicator)
        if remaining.len() < 16 {
            return Err(Grib2Error::InvalidFormat(
                "Not enough data for Section 0".to_string(),
            ));
        }

        let indicator =
            sections::parse_indicator(remaining).map_err(|e| Grib2Error::ParseError {
                offset: message_offset,
                reason: format!("Failed to parse indicator: {}", e),
            })?;

        let message_length = usize::try_from(indicator.message_length).unwrap_or(usize::MAX);
        if message_length < 20 {
            return Err(Grib2Error::InvalidFormat(
                "Message length too short".to_string(),
            ));
        }

        if message_length > remaining.len() {
            return Err(Grib2Error::UnexpectedEnd);
        }

        let message_data = &remaining[..message_length];

        // Verify end section
        if &message_data[message_data.len() - 4..] != b"7777" {
            return Err(Grib2Error::InvalidFormat(
                "Message does not end with '7777'".to_string(),
            ));
        }

        // One section 7 per field. (A message whose sections cannot be walked is left to the
        // single-field path, which reports what is wrong with it.)
        let data_sections = sections::section_spans(message_data)
            .map(|spans| spans.iter().filter(|s| s.number == 7).count())
            .unwrap_or(1);
        if data_sections <= 1 {
            let field = self.parse_field(message_data, message_offset)?;
            return Ok((vec![field], message_length));
        }

        // Several fields in one message: rebuild each as a message of its own
        let mut fields = Vec::with_capacity(data_sections);
        for single in sections::split_fields(message_data)? {
            fields.push(self.parse_field(&single, message_offset)?);
        }
        Ok((fields, message_length))
    }

    /// Parse a single-field message (sections 0, 1, [2], 3, 4, 5, [6], 7, 8).
    fn parse_field(&self, message_data: &[u8], message_offset: usize) -> Grib2Result<Grib2Message> {
        let indicator =
            sections::parse_indicator(message_data).map_err(|e| Grib2Error::ParseError {
                offset: message_offset,
                reason: format!("Failed to parse indicator: {}", e),
            })?;

        // Parse all sections - use the full message data for the parsers
        let identification =
            sections::parse_identification(message_data).map_err(|e| Grib2Error::ParseError {
                offset: message_offset + 16,
                reason: format!("Failed to parse identification: {}", e),
            })?;

        let grid_definition =
            sections::parse_grid_definition(message_data).map_err(|e| Grib2Error::ParseError {
                offset: message_offset + 16,
                reason: format!("Failed to parse grid definition: {}", e),
            })?;

        let product_definition = sections::parse_product_definition_at(
            message_data,
            indicator.discipline,
            &self.tables,
            Some(identification.reference_time),
        )
        .map_err(|e| Grib2Error::ParseError {
            offset: message_offset + 16,
            reason: format!("Failed to parse product definition: {}", e),
        })?;

        let data_representation =
            sections::parse_data_representation(message_data).map_err(|e| {
                Grib2Error::ParseError {
                    offset: message_offset + 16,
                    reason: format!("Failed to parse data representation: {}", e),
                }
            })?;

        let bitmap = sections::parse_bitmap(message_data).ok();

        let data_section =
            sections::parse_data_section(message_data).map_err(|e| Grib2Error::ParseError {
                offset: message_offset + 16,
                reason: format!("Failed to parse data section: {}", e),
            })?;

        Ok(Grib2Message {
            offset: message_offset,
            indicator,
            identification,
            grid_definition,
            product_definition,
            data_representation,
            bitmap,
            data_section,
            raw_data: Bytes::copy_from_slice(message_data),
        })
    }

    /// Create an iterator over all messages in the file.
    pub fn iter_messages(&mut self) -> MessageIterator<'_> {
        MessageIterator { reader: self }
    }
}

/// Iterator over GRIB2 messages.
pub struct MessageIterator<'a> {
    reader: &'a mut Grib2Reader,
}

impl<'a> Iterator for MessageIterator<'a> {
    type Item = Grib2Result<Grib2Message>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.reader.next_message() {
            Ok(Some(msg)) => Some(Ok(msg)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, TimeZone, Timelike};

    fn create_test_tables() -> Arc<Grib2Tables> {
        let mut tables = Grib2Tables::new();
        tables.add_parameter(0, 0, 0, "TMP".to_string());
        tables.add_parameter(0, 2, 2, "UGRD".to_string());
        Arc::new(tables)
    }

    #[test]
    fn test_grib2_magic() {
        let tables = create_test_tables();
        let data = Bytes::from(&b"GRIB\x00\x00\x00\x02hello7777"[..]);
        let reader = Grib2Reader::new(data, tables);
        assert_eq!(reader.size(), 17);
    }

    #[test]
    fn test_reader_position() {
        let tables = create_test_tables();
        let data = Bytes::from(vec![0u8; 100]);
        let reader = Grib2Reader::new(data, tables);
        assert_eq!(reader.position(), 0);
        assert!(reader.has_more());
    }

    #[test]
    fn test_reader_empty_data() {
        let tables = create_test_tables();
        let data = Bytes::new();
        let reader = Grib2Reader::new(data, tables);
        assert_eq!(reader.size(), 0);
        assert_eq!(reader.position(), 0);
        assert!(!reader.has_more());
    }

    #[test]
    fn test_grib2_error_display() {
        let err = Grib2Error::InvalidFormat("test error".to_string());
        assert!(err.to_string().contains("test error"));

        let err = Grib2Error::UnexpectedEnd;
        assert!(err.to_string().contains("Unexpected end"));

        let err = Grib2Error::InvalidSection {
            section: 3,
            reason: "bad data".to_string(),
        };
        assert!(err.to_string().contains("section 3"));

        let err = Grib2Error::UnsupportedTemplate {
            template_number: 99,
            reason: "unknown".to_string(),
        };
        assert!(err.to_string().contains("99"));

        let err = Grib2Error::UnpackingError("decode failed".to_string());
        assert!(err.to_string().contains("decode failed"));

        let err = Grib2Error::ParseError {
            offset: 100,
            reason: "bad byte".to_string(),
        };
        assert!(err.to_string().contains("100"));

        let err = Grib2Error::InvalidGrid("grid error".to_string());
        assert!(err.to_string().contains("grid error"));

        let err = Grib2Error::Other("misc".to_string());
        assert!(err.to_string().contains("misc"));
    }

    #[test]
    fn test_grib2_message_methods() {
        // Create a mock Grib2Message
        let msg = Grib2Message {
            offset: 0,
            indicator: sections::Indicator {
                magic: *b"GRIB",
                reserved: 0,
                edition: 2,
                discipline: 0,
                message_length: 100,
            },
            identification: sections::Identification {
                center: 7,
                sub_center: 0,
                table_version: 2,
                local_table_version: 1,
                significance_of_reference_time: 1,
                reference_time: chrono::Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap(),
                production_status: 0,
                data_type: 1,
            },
            grid_definition: sections::GridDefinition {
                grid_shape: 6,
                num_points_latitude: 721,
                num_points_longitude: 1440,
                first_latitude_millidegrees: -90000,
                first_longitude_millidegrees: 0,
                last_latitude_millidegrees: 90000,
                last_longitude_millidegrees: 359750,
                latitude_increment_millidegrees: 250,
                longitude_increment_millidegrees: 250,
                scanning_mode: 0,
            },
            product_definition: sections::ProductDefinition {
                parameter_category: 0,
                parameter_number: 0,
                parameter_short_name: "TMP".to_string(),
                level_type: 103,
                level_value: 2,
                level_description: "2 m above ground".to_string(),
                forecast_hour: 6,
                lead_minutes: 360,
                ..Default::default()
            },
            data_representation: sections::DataRepresentation {
                num_data_points: 1038240,
                packing_method: 0,
                original_data_type: 0,
                reference_value: 250.0,
                binary_scale_factor: -2,
                decimal_scale_factor: 0,
                bits_per_value: 16,
            },
            bitmap: None,
            data_section: sections::DataSection { data: Bytes::new() },
            raw_data: Bytes::new(),
        };

        // Test valid_time()
        let valid_time = msg.valid_time();
        assert_eq!(valid_time.hour(), 18); // 12 UTC + 6h forecast

        // Test parameter()
        assert_eq!(msg.parameter(), "TMP");

        // Test level()
        assert_eq!(msg.level(), "2 m above ground");

        // Test grid_dims()
        let (lat, lon) = msg.grid_dims();
        assert_eq!(lat, 721);
        assert_eq!(lon, 1440);
    }

    #[test]
    fn test_next_message_empty() {
        let tables = create_test_tables();
        let data = Bytes::new();
        let mut reader = Grib2Reader::new(data, tables);
        let result = reader.next_message();
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn test_next_message_too_short() {
        let tables = create_test_tables();
        let data = Bytes::from(vec![1u8; 10]); // not GRIB
        let mut reader = Grib2Reader::new(data, tables);
        let result = reader.next_message();
        assert!(result.is_err());
        // the unreadable bytes are reported once, then the data is at its end
        assert!(!reader.has_more());
        assert!(reader.next_message().unwrap().is_none());
    }

    #[test]
    fn a_loop_over_garbage_terminates_and_reports_each_bad_stretch() {
        let tables = create_test_tables();
        // three things that look like the start of a message, none of them one
        let mut data = b"GRIB\0\0\0\x02".to_vec();
        data.extend_from_slice(b"junkGRIB\0\0\0\x01GRIBGRIB");
        data.extend_from_slice(&[0u8; 5]);
        let mut reader = Grib2Reader::new(Bytes::from(data), tables.clone());
        let (mut errors, mut calls) = (0, 0);
        while reader.has_more() {
            calls += 1;
            assert!(calls < 20, "the reader does not advance");
            match reader.next_message() {
                Ok(None) => break,
                Ok(Some(_)) => panic!("there is no message in this data"),
                Err(_) => errors += 1,
            }
        }
        assert_eq!(errors, 4, "one error per 'GRIB' that is not a message");
        // all-zero data is padding, not an error
        let mut zeros = Grib2Reader::new(Bytes::from(vec![0u8; 64]), tables);
        assert!(zeros.next_message().unwrap().is_none());
    }
}
