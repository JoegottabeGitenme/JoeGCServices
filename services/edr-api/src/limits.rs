//! Response size limit calculation.

use crate::config::LimitsConfig;

/// Estimated response size for a query.
#[derive(Debug, Clone)]
pub struct ResponseSizeEstimate {
    /// Number of parameters requested.
    pub num_parameters: usize,

    /// Number of time steps.
    pub num_time_steps: usize,

    /// Number of vertical levels.
    pub num_vertical_levels: usize,

    /// Number of spatial points (1 for position query).
    pub num_points: usize,

    /// Estimated size in bytes.
    pub estimated_bytes: usize,
}

/// Bytes one grid value takes in a CoverageJSON body.
///
/// The bodies are `serde_json::to_string_pretty`: every value is on its own line behind its
/// indentation, e.g. `\n      -3.25,`. Measured on a 200 x 200 reflectivity-like grid: 16.4
/// bytes per cell. The estimate used 4 (the size of an `f32` in memory), which is how a 156 MB
/// body passed a 50 MB limit.
pub const JSON_BYTES_PER_GRID_VALUE: usize = 16;

impl ResponseSizeEstimate {
    /// Estimate the response size of a grid whose size is KNOWN: `width` x `height` cells per
    /// parameter, instant and level, as read from the dataset.
    ///
    /// [`ResponseSizeEstimate::for_area`] / [`ResponseSizeEstimate::for_radius`] have to guess
    /// the cell count from the request's area and an assumed resolution, before anything is
    /// read; a 0.01 degree collection has 25 times the cells a 0.05 degree guess gives. The
    /// handlers check again with this once the first region is in hand, before reading the
    /// other parameters and serialising.
    pub fn for_grid(
        num_parameters: usize,
        num_time_steps: usize,
        num_vertical_levels: usize,
        width: usize,
        height: usize,
    ) -> Self {
        let num_points = (width * height).max(1);
        let data_bytes = num_parameters
            * num_time_steps.max(1)
            * num_vertical_levels.max(1)
            * num_points
            * JSON_BYTES_PER_GRID_VALUE;
        // the x and y axes are written out as well, one coordinate per line (~28 bytes)
        let axis_bytes = (width + height) * 28;
        let json_overhead = num_parameters * 200;
        let base_overhead = 1000;

        Self {
            num_parameters,
            num_time_steps,
            num_vertical_levels,
            num_points,
            estimated_bytes: data_bytes + axis_bytes + json_overhead + base_overhead,
        }
    }

    /// Estimate the response size for a position query.
    pub fn for_position(
        num_parameters: usize,
        num_time_steps: usize,
        num_vertical_levels: usize,
    ) -> Self {
        // Each data point is ~4 bytes (f32)
        // JSON overhead is roughly 100 bytes per value
        let num_points = 1;
        let data_bytes = num_parameters * num_time_steps * num_vertical_levels * num_points * 4;
        let json_overhead = num_parameters * 200 + num_time_steps * 50 + num_vertical_levels * 20;
        let base_overhead = 1000; // Domain, referencing, etc.

        Self {
            num_parameters,
            num_time_steps,
            num_vertical_levels,
            num_points,
            estimated_bytes: data_bytes + json_overhead + base_overhead,
        }
    }

    /// Estimate the response size for an area query.
    pub fn for_area(
        num_parameters: usize,
        num_time_steps: usize,
        num_vertical_levels: usize,
        bbox_area_sq_degrees: f64,
        resolution_degrees: f64,
    ) -> Self {
        // Estimate number of grid points in the area
        let num_points =
            (bbox_area_sq_degrees / (resolution_degrees * resolution_degrees)) as usize;
        let num_points = num_points.max(1);

        // A grid body is JSON text, one value per line (see `JSON_BYTES_PER_GRID_VALUE`)
        let data_bytes = num_parameters
            * num_time_steps
            * num_vertical_levels
            * num_points
            * JSON_BYTES_PER_GRID_VALUE;
        let json_overhead = num_parameters * 200 + num_points * 10;
        let base_overhead = 1000;

        Self {
            num_parameters,
            num_time_steps,
            num_vertical_levels,
            num_points,
            estimated_bytes: data_bytes + json_overhead + base_overhead,
        }
    }

    /// Estimate the response size for a radius query.
    ///
    /// Radius queries are similar to area queries but the area is circular.
    /// The bounding box area is π/4 * (2r)² = πr² (circle inscribed in bbox).
    pub fn for_radius(
        num_parameters: usize,
        num_time_steps: usize,
        num_vertical_levels: usize,
        radius_km: f64,
        resolution_degrees: f64,
    ) -> Self {
        // Convert radius to degrees (approximate)
        // At mid-latitudes, 1 degree ≈ 100 km
        let radius_degrees = radius_km / 100.0;

        // Bounding box is 2r x 2r, but only π/4 of that is actually the circle
        let bbox_side = 2.0 * radius_degrees;
        let bbox_area = bbox_side * bbox_side;
        let circle_area = std::f64::consts::PI / 4.0 * bbox_area;

        // Estimate number of grid points in the circular area
        let num_points = (circle_area / (resolution_degrees * resolution_degrees)) as usize;
        let num_points = num_points.max(1);

        // A grid body is JSON text, one value per line (see `JSON_BYTES_PER_GRID_VALUE`)
        let data_bytes = num_parameters
            * num_time_steps
            * num_vertical_levels
            * num_points
            * JSON_BYTES_PER_GRID_VALUE;
        let json_overhead = num_parameters * 200 + num_points * 10;
        let base_overhead = 1000;

        Self {
            num_parameters,
            num_time_steps,
            num_vertical_levels,
            num_points,
            estimated_bytes: data_bytes + json_overhead + base_overhead,
        }
    }

    /// Estimate the response size for a trajectory query.
    ///
    /// Trajectory queries sample data at each waypoint along the path.
    /// The number of points is simply the number of waypoints.
    pub fn for_trajectory(
        num_parameters: usize,
        num_waypoints: usize,
        num_time_steps: usize,
        num_vertical_levels: usize,
    ) -> Self {
        // For trajectory, num_points = num_waypoints
        // If time is embedded in coords (LINESTRINGM), num_time_steps should be 1
        // since each waypoint has its own time
        let num_points = num_waypoints;

        let data_bytes = num_parameters * num_time_steps * num_vertical_levels * num_points * 4;
        let json_overhead = num_parameters * 200 + num_points * 50; // More overhead per point for trajectory
        let base_overhead = 1500; // Slightly more for trajectory domain

        Self {
            num_parameters,
            num_time_steps,
            num_vertical_levels,
            num_points,
            estimated_bytes: data_bytes + json_overhead + base_overhead,
        }
    }

    /// Get estimated size in megabytes.
    pub fn estimated_mb(&self) -> f64 {
        self.estimated_bytes as f64 / (1024.0 * 1024.0)
    }

    /// Check if this estimate exceeds the limits.
    pub fn check_limits(&self, limits: &LimitsConfig) -> Result<(), LimitExceeded> {
        if self.num_parameters > limits.max_parameters_per_request {
            return Err(LimitExceeded::TooManyParameters {
                requested: self.num_parameters,
                limit: limits.max_parameters_per_request,
            });
        }

        if self.num_time_steps > limits.max_time_steps {
            return Err(LimitExceeded::TooManyTimeSteps {
                requested: self.num_time_steps,
                limit: limits.max_time_steps,
            });
        }

        if self.num_vertical_levels > limits.max_vertical_levels {
            return Err(LimitExceeded::TooManyLevels {
                requested: self.num_vertical_levels,
                limit: limits.max_vertical_levels,
            });
        }

        let max_bytes = limits.max_response_size_mb * 1024 * 1024;
        if self.estimated_bytes > max_bytes {
            return Err(LimitExceeded::ResponseTooLarge {
                estimated_mb: self.estimated_mb(),
                limit_mb: limits.max_response_size_mb,
            });
        }

        Ok(())
    }
}

/// Limit exceeded error.
#[derive(Debug, Clone)]
pub enum LimitExceeded {
    TooManyParameters { requested: usize, limit: usize },
    TooManyTimeSteps { requested: usize, limit: usize },
    TooManyLevels { requested: usize, limit: usize },
    ResponseTooLarge { estimated_mb: f64, limit_mb: usize },
    TooManyTrajectoryPoints { requested: usize, limit: usize },
    CorridorTooLong { length_km: f64, limit_km: f64 },
}

impl std::fmt::Display for LimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LimitExceeded::TooManyParameters { requested, limit } => {
                write!(
                    f,
                    "Too many parameters: {} requested, limit is {}",
                    requested, limit
                )
            }
            LimitExceeded::TooManyTimeSteps { requested, limit } => {
                write!(
                    f,
                    "Too many time steps: {} requested, limit is {}",
                    requested, limit
                )
            }
            LimitExceeded::TooManyLevels { requested, limit } => {
                write!(
                    f,
                    "Too many vertical levels: {} requested, limit is {}",
                    requested, limit
                )
            }
            LimitExceeded::ResponseTooLarge {
                estimated_mb,
                limit_mb,
            } => {
                write!(
                    f,
                    "Response too large: estimated {:.1}MB, limit is {}MB",
                    estimated_mb, limit_mb
                )
            }
            LimitExceeded::TooManyTrajectoryPoints { requested, limit } => {
                write!(
                    f,
                    "Too many trajectory points: {} given, limit is {}. Simplify the path or sample it \
                     at fewer points.",
                    requested, limit
                )
            }
            LimitExceeded::CorridorTooLong {
                length_km,
                limit_km,
            } => {
                write!(
                    f,
                    "Corridor too long: {:.0} km, limit is {:.0} km",
                    length_km, limit_km
                )
            }
        }
    }
}

impl std::error::Error for LimitExceeded {}

/// The number of waypoints of a trajectory against `limits.max_trajectory_points`.
pub fn check_trajectory_points(limits: &LimitsConfig, points: usize) -> Result<(), LimitExceeded> {
    match limits.max_trajectory_points {
        Some(limit) if points > limit => Err(LimitExceeded::TooManyTrajectoryPoints {
            requested: points,
            limit,
        }),
        _ => Ok(()),
    }
}

/// The length of a corridor's centreline against `limits.max_corridor_length_km`.
pub fn check_corridor_length(
    limits: &LimitsConfig,
    waypoints: &[edr_protocol::TrajectoryWaypoint],
) -> Result<(), LimitExceeded> {
    let Some(limit_km) = limits.max_corridor_length_km else {
        return Ok(());
    };
    let length_km = waypoints
        .windows(2)
        .map(|w| {
            edr_protocol::RadiusQuery::haversine_distance(w[0].lon, w[0].lat, w[1].lon, w[1].lat)
        })
        .sum::<f64>()
        / 1000.0;
    if length_km > limit_km {
        return Err(LimitExceeded::CorridorTooLong {
            length_km,
            limit_km,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waypoint(lon: f64, lat: f64) -> edr_protocol::TrajectoryWaypoint {
        edr_protocol::TrajectoryWaypoint::new_2d(lon, lat)
    }

    #[test]
    fn trajectory_points_are_limited_by_the_configured_maximum() {
        let limits = LimitsConfig {
            max_trajectory_points: Some(100),
            ..LimitsConfig::default()
        };
        assert!(check_trajectory_points(&limits, 100).is_ok());
        let err = check_trajectory_points(&limits, 101).unwrap_err();
        assert!(
            err.to_string().contains("101") && err.to_string().contains("100"),
            "{err}"
        );
        let unlimited = LimitsConfig {
            max_trajectory_points: None,
            ..LimitsConfig::default()
        };
        assert!(check_trajectory_points(&unlimited, 100_000).is_ok());
    }

    #[test]
    fn a_corridor_is_limited_by_the_length_of_its_centreline() {
        let limits = LimitsConfig {
            max_corridor_length_km: Some(100.0),
            ..LimitsConfig::default()
        };
        // 0.5 degrees of latitude is about 55.6 km
        let leg = |lat: f64| vec![waypoint(-105.0, 40.0), waypoint(-105.0, lat)];
        assert!(check_corridor_length(&limits, &leg(40.5)).is_ok());
        let three_legs = vec![
            waypoint(-105.0, 40.0),
            waypoint(-105.0, 40.5),
            waypoint(-105.0, 41.0),
        ];
        let err = check_corridor_length(&limits, &three_legs).unwrap_err();
        assert!(err.to_string().contains("111 km"), "{err}");
        assert!(check_corridor_length(&limits, &[]).is_ok());
        assert!(check_corridor_length(&limits, &[waypoint(-105.0, 40.0)]).is_ok());
    }

    #[test]
    fn test_position_estimate() {
        let estimate = ResponseSizeEstimate::for_position(3, 24, 6);

        assert_eq!(estimate.num_parameters, 3);
        assert_eq!(estimate.num_time_steps, 24);
        assert_eq!(estimate.num_vertical_levels, 6);
        assert_eq!(estimate.num_points, 1);
        assert!(estimate.estimated_bytes > 0);
    }

    #[test]
    fn test_area_estimate() {
        // 10x10 degree area at 0.03 degree resolution = ~111k points
        let estimate = ResponseSizeEstimate::for_area(1, 1, 1, 100.0, 0.03);

        assert!(estimate.num_points > 100000);
        assert!(estimate.estimated_mb() > 0.0);
    }

    #[test]
    fn test_check_limits_ok() {
        let estimate = ResponseSizeEstimate::for_position(3, 24, 6);
        let limits = LimitsConfig::default();

        assert!(estimate.check_limits(&limits).is_ok());
    }

    #[test]
    fn test_check_limits_too_many_params() {
        let estimate = ResponseSizeEstimate::for_position(20, 1, 1);
        let limits = LimitsConfig {
            max_parameters_per_request: 10,
            ..Default::default()
        };

        let result = estimate.check_limits(&limits);
        assert!(matches!(
            result,
            Err(LimitExceeded::TooManyParameters { .. })
        ));
    }

    #[test]
    fn test_check_limits_response_too_large() {
        // Very large area query
        let estimate = ResponseSizeEstimate::for_area(10, 48, 20, 10000.0, 0.03);
        let limits = LimitsConfig {
            max_response_size_mb: 50,
            ..Default::default()
        };

        let result = estimate.check_limits(&limits);
        assert!(matches!(
            result,
            Err(LimitExceeded::ResponseTooLarge { .. })
        ));
    }

    #[test]
    fn test_limit_exceeded_display_parameters() {
        let err = LimitExceeded::TooManyParameters {
            requested: 20,
            limit: 10,
        };
        let display = format!("{}", err);
        assert!(display.contains("20"));
        assert!(display.contains("10"));
        assert!(display.contains("parameters"));
    }

    #[test]
    fn test_limit_exceeded_display_time_steps() {
        let err = LimitExceeded::TooManyTimeSteps {
            requested: 100,
            limit: 48,
        };
        let display = format!("{}", err);
        assert!(display.contains("100"));
        assert!(display.contains("48"));
        assert!(display.contains("time steps"));
    }

    #[test]
    fn test_limit_exceeded_display_levels() {
        let err = LimitExceeded::TooManyLevels {
            requested: 50,
            limit: 20,
        };
        let display = format!("{}", err);
        assert!(display.contains("50"));
        assert!(display.contains("20"));
        assert!(display.contains("vertical levels"));
    }

    #[test]
    fn test_limit_exceeded_display_response_size() {
        let err = LimitExceeded::ResponseTooLarge {
            estimated_mb: 150.5,
            limit_mb: 100,
        };
        let display = format!("{}", err);
        assert!(display.contains("150.5"));
        assert!(display.contains("100"));
        assert!(display.contains("Response too large"));
    }

    #[test]
    fn test_limit_exceeded_is_error() {
        // Verify that LimitExceeded implements std::error::Error
        let err: Box<dyn std::error::Error> = Box::new(LimitExceeded::TooManyParameters {
            requested: 5,
            limit: 3,
        });
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn test_check_limits_too_many_time_steps() {
        let estimate = ResponseSizeEstimate::for_position(1, 100, 1);
        let limits = LimitsConfig {
            max_time_steps: 48,
            ..Default::default()
        };

        let result = estimate.check_limits(&limits);
        assert!(matches!(
            result,
            Err(LimitExceeded::TooManyTimeSteps { .. })
        ));
    }

    #[test]
    fn test_check_limits_too_many_levels() {
        let estimate = ResponseSizeEstimate::for_position(1, 1, 50);
        let limits = LimitsConfig {
            max_vertical_levels: 20,
            ..Default::default()
        };

        let result = estimate.check_limits(&limits);
        assert!(matches!(result, Err(LimitExceeded::TooManyLevels { .. })));
    }

    #[test]
    fn test_radius_estimate() {
        // 100 km radius at 0.03 degree resolution
        let estimate = ResponseSizeEstimate::for_radius(1, 1, 1, 100.0, 0.03);

        // 100km ≈ 1 degree, so area ≈ π square degrees
        // At 0.03 degree resolution, that's roughly π / 0.0009 ≈ 3500 points
        assert!(estimate.num_points > 1000);
        assert!(estimate.estimated_mb() > 0.0);
    }

    #[test]
    fn test_trajectory_estimate() {
        // Trajectory with 100 waypoints, 3 parameters
        let estimate = ResponseSizeEstimate::for_trajectory(3, 100, 1, 1);

        assert_eq!(estimate.num_points, 100);
        assert_eq!(estimate.num_parameters, 3);
        assert!(estimate.estimated_bytes > 0);
        assert!(estimate.estimated_mb() > 0.0);
    }

    // ---- WX-075 ----

    #[test]
    fn a_grid_estimate_counts_json_text_not_f32_bytes() {
        // MRMS at its limits: 250 square degrees at 0.01 degree, 4 parameters
        let estimate = ResponseSizeEstimate::for_grid(4, 1, 1, 2500, 1000);
        assert_eq!(estimate.num_points, 2_500_000);
        assert!(
            estimate.estimated_mb() > 150.0,
            "{}",
            estimate.estimated_mb()
        );
        let limits = LimitsConfig {
            max_parameters_per_request: 4,
            max_response_size_mb: 50,
            ..LimitsConfig::default()
        };
        assert!(estimate.check_limits(&limits).is_err());
        // a small grid passes
        assert!(ResponseSizeEstimate::for_grid(1, 1, 1, 200, 200)
            .check_limits(&limits)
            .is_ok());
        // the guess made before the read uses the same bytes per value
        let guess = ResponseSizeEstimate::for_area(1, 1, 1, 4.0, 0.05);
        assert!(guess.estimated_bytes >= guess.num_points * JSON_BYTES_PER_GRID_VALUE);
    }
}
