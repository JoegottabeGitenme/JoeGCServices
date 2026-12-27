//! Z coordinate validation utilities for EDR API.
//!
//! This module provides shared validation functions for vertical (Z) coordinates
//! across all EDR query handlers.

use crate::config::{CollectionDefinition, LevelValue};

/// Extract unique numeric vertical levels from all parameters in a collection.
/// Returns None if collection has no vertical extent (e.g., surface-only).
pub fn get_collection_vertical_levels(collection_def: &CollectionDefinition) -> Option<Vec<f64>> {
    let mut levels: Vec<f64> = collection_def
        .parameters
        .iter()
        .flat_map(|p| p.levels.iter())
        .filter_map(|l| match l {
            LevelValue::Numeric(n) => Some(*n),
            LevelValue::Named(_) => None,
        })
        .collect();

    if levels.is_empty() {
        return None;
    }

    // Sort and deduplicate
    levels.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    levels.dedup();
    Some(levels)
}

/// Validate Z coordinate values against the collection's advertised vertical extent.
/// Per OGC EDR spec: "the Z coordinate shall be within the range of vertical levels
/// advertised in the Collection metadata"
///
/// Returns Ok(()) if valid, or Err with descriptive message if invalid.
pub fn validate_z_against_vertical_extent(
    z_values: &[f64],
    collection_def: &CollectionDefinition,
) -> Result<(), String> {
    // If collection has no vertical extent advertised, skip validation
    // (vertical is optional per OGC EDR spec)
    let Some(available_levels) = get_collection_vertical_levels(collection_def) else {
        return Ok(());
    };

    for z in z_values {
        if !available_levels
            .iter()
            .any(|level| (*level - *z).abs() < f64::EPSILON)
        {
            return Err(format!(
                "Z coordinate {} is outside the collection's vertical extent. Must be one of: {:?}",
                z, available_levels
            ));
        }
    }

    Ok(())
}

/// The levels a `z` parameter selects in this collection.
///
/// A list (`850,700`), a single level or a repeating interval (`R3/500/100`) must name levels
/// the collection has. A range (`100/550`) is "all data between levels 100 and 550" (19-086r6
/// /req/edr/z-definition): every level of the collection inside it, bounds included, ascending.
/// It used to be read as the two-level list `100,550`, which then failed unless both bounds
/// happened to be levels. A range with no level in it, or on a collection without numeric
/// levels, is an error rather than a silent "no z".
pub fn resolve_z(z_param: &str, collection_def: &CollectionDefinition) -> Result<Vec<f64>, String> {
    match edr_protocol::PositionQuery::parse_z_query(z_param).map_err(|e| e.to_string())? {
        edr_protocol::ZQuery::Levels(levels) => Ok(levels),
        edr_protocol::ZQuery::Range { min, max } => {
            let Some(available) = get_collection_vertical_levels(collection_def) else {
                return Err(format!(
                    "z range {}/{} given, but the collection has no vertical levels",
                    min, max
                ));
            };
            let inside: Vec<f64> = available
                .iter()
                .copied()
                .filter(|level| *level >= min && *level <= max)
                .collect();
            if inside.is_empty() {
                return Err(format!(
                    "No vertical level of the collection is between {} and {}. Levels: {:?}",
                    min, max, available
                ));
            }
            Ok(inside)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LevelFilter, ParameterDefinition, RunMode};

    fn make_collection_with_levels(levels: Vec<LevelValue>) -> CollectionDefinition {
        CollectionDefinition {
            id: "test".to_string(),
            title: "Test".to_string(),
            description: String::new(),
            level_filter: LevelFilter::default(),
            parameters: vec![ParameterDefinition {
                name: "TMP".to_string(),
                levels,
                valid_range: None,
            }],
            run_mode: RunMode::default(),
            conditions_coverage: None,
        }
    }

    #[test]
    fn test_get_vertical_levels_numeric() {
        let collection = make_collection_with_levels(vec![
            LevelValue::Numeric(500.0),
            LevelValue::Numeric(700.0),
            LevelValue::Numeric(850.0),
        ]);
        let levels = get_collection_vertical_levels(&collection).unwrap();
        assert_eq!(levels, vec![500.0, 700.0, 850.0]);
    }

    #[test]
    fn test_get_vertical_levels_empty() {
        let collection = make_collection_with_levels(vec![]);
        assert!(get_collection_vertical_levels(&collection).is_none());
    }

    #[test]
    fn test_get_vertical_levels_named_only() {
        let collection = make_collection_with_levels(vec![
            LevelValue::Named("surface".to_string()),
            LevelValue::Named("tropopause".to_string()),
        ]);
        assert!(get_collection_vertical_levels(&collection).is_none());
    }

    #[test]
    fn test_validate_z_valid() {
        let collection = make_collection_with_levels(vec![
            LevelValue::Numeric(500.0),
            LevelValue::Numeric(700.0),
            LevelValue::Numeric(850.0),
        ]);
        assert!(validate_z_against_vertical_extent(&[500.0, 700.0], &collection).is_ok());
    }

    #[test]
    fn test_validate_z_invalid() {
        let collection = make_collection_with_levels(vec![
            LevelValue::Numeric(500.0),
            LevelValue::Numeric(700.0),
        ]);
        let result = validate_z_against_vertical_extent(&[600.0], &collection);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("600"));
    }

    #[test]
    fn test_validate_z_no_vertical_extent() {
        let collection = make_collection_with_levels(vec![]);
        // Should pass when collection has no vertical extent
        assert!(validate_z_against_vertical_extent(&[500.0], &collection).is_ok());
    }

    // ---- WX-068 ----

    #[test]
    fn a_z_range_is_every_level_of_the_collection_between_its_bounds() {
        let collection = make_collection_with_levels(vec![
            LevelValue::Numeric(1000.0),
            LevelValue::Numeric(850.0),
            LevelValue::Numeric(700.0),
            LevelValue::Numeric(500.0),
            LevelValue::Numeric(250.0),
        ]);
        // bounds need not be levels; both ends are included
        assert_eq!(
            resolve_z("400/850", &collection).unwrap(),
            vec![500.0, 700.0, 850.0]
        );
        assert_eq!(
            resolve_z("850/400", &collection).unwrap(),
            vec![500.0, 700.0, 850.0]
        );
        // a list stays a list (and is still validated by the caller)
        assert_eq!(
            resolve_z("850,500", &collection).unwrap(),
            vec![850.0, 500.0]
        );
        assert_eq!(
            resolve_z("R3/500/100", &collection).unwrap(),
            vec![500.0, 600.0, 700.0]
        );
        assert!(
            validate_z_against_vertical_extent(
                &resolve_z("R3/500/100", &collection).unwrap(),
                &collection
            )
            .is_err(),
            "600 is not a level"
        );
        // nothing inside, or nothing to expand against: an error, not 'no z'
        assert!(resolve_z("260/400", &collection)
            .unwrap_err()
            .contains("between"));
        let surface = make_collection_with_levels(vec![LevelValue::Named("surface".into())]);
        assert!(resolve_z("100/550", &surface).is_err());
        assert!(resolve_z("abc", &collection).is_err());
    }
}
