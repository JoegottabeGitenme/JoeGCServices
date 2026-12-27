//! HTTP request handlers for the EDR API.

pub mod api;
pub mod area;
pub mod astro;
pub mod catalog_check;
pub mod collections;
pub mod conformance;
pub mod corridor;
pub mod cube;
pub mod forecast_params;
pub mod health;
pub mod instances;
pub mod items;
pub mod landing;
pub mod light_pollution;
pub mod lightning;
pub mod linear_features;
pub mod locations;
pub mod nws_alerts;
pub mod observations;
pub mod position;
pub mod radius;
pub mod storm_events;
pub mod trajectory;

/// The valid times an interval `datetime` expands to, as `YYYY-MM-DDTHH:MM:SSZ`: those any run
/// holds for one of `parameters`, not the whole model's. A collection whose parameters only some
/// instants carry (SBT124 in hrrr-satellite, which HRRR writes for fewer hours than TMP) would
/// otherwise expand to instants it lacks, and each would be answered by the nearest grid, hours
/// away. No parameters keeps the model-wide axis.
pub(crate) async fn interval_time_strings(
    catalog: &storage::Catalog,
    model: &str,
    parameters: &[String],
) -> Vec<String> {
    let mut times: Vec<_> = if parameters.is_empty() {
        catalog
            .get_model_valid_times(model)
            .await
            .unwrap_or_default()
    } else {
        catalog
            .get_model_run_valid_times(model, parameters)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(_, valid)| valid)
            .collect()
    };
    times.dedup();
    times
        .into_iter()
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .collect()
}

/// Where the cells of a [`grid_processor::GridRegion`] are, relative to its `bbox`.
///
/// `GridRegion` does not say, and the two producers the EDR handlers use disagree:
///
/// - a region READ from a regular lat/lon grid (`ZarrGridProcessor::read_region`) starts on its
///   first grid POINT: column `i` is at `bbox.min_lon + i * res` (the bbox is nevertheless
///   `width * res` wide, one spacing more than first point to last point);
/// - a region RESAMPLED onto a box (`resample_to_geographic`, `NativeWindow::resample`,
///   `extract_prime_meridian_region`) has the box as the outer EDGE of its cells: column `i` is
///   centred on `bbox.min_lon + (i + 0.5) * res`.
///
/// Using the second formula for the first kind labelled every GFS / MRMS cell half a cell east
/// and south of its grid point (WX-063).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellRegistration {
    /// `bbox.min_lon` and the first row's latitude are the first grid point
    GridPoint,
    /// `bbox` is the outer edge of the cells
    CellEdge,
}

/// How to place the cells of one [`grid_processor::GridRegion`]: see [`CellRegistration`], and
/// whether row 0 is the northern row or the southern one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionGeometry {
    pub registration: CellRegistration,
    pub row_origin: grid_processor::RowOrigin,
}

impl RegionGeometry {
    /// A region as read from a regular lat/lon grid whose rows are stored in `row_origin` order.
    pub fn grid_points(row_origin: grid_processor::RowOrigin) -> Self {
        Self {
            registration: CellRegistration::GridPoint,
            row_origin,
        }
    }

    /// A region resampled onto its bbox, north row first.
    pub fn resampled() -> Self {
        Self {
            registration: CellRegistration::CellEdge,
            row_origin: grid_processor::RowOrigin::North,
        }
    }

    fn offset(&self) -> f64 {
        match self.registration {
            CellRegistration::GridPoint => 0.0,
            CellRegistration::CellEdge => 0.5,
        }
    }

    /// Longitude of the centre of column `col` of `region`.
    pub fn lon_of(&self, region: &grid_processor::GridRegion, col: usize) -> f64 {
        region.bbox.min_lon + (col as f64 + self.offset()) * region.resolution.0
    }

    /// Latitude of the centre of row `row` of `region`.
    pub fn lat_of(&self, region: &grid_processor::GridRegion, row: usize) -> f64 {
        let steps = (row as f64 + self.offset()) * region.resolution.1;
        match self.row_origin {
            grid_processor::RowOrigin::North => region.bbox.max_lat - steps,
            grid_processor::RowOrigin::South => region.bbox.min_lat + steps,
        }
    }

    /// The x (longitude) and y (latitude) axis values of `region`, in storage order: `x[i]` and
    /// `y[j]` are where the value `region.data[j * width + i]` is.
    pub fn axes(&self, region: &grid_processor::GridRegion) -> (Vec<f64>, Vec<f64>) {
        (
            (0..region.width).map(|i| self.lon_of(region, i)).collect(),
            (0..region.height).map(|j| self.lat_of(region, j)).collect(),
        )
    }

    /// The outer edge of the cells of `region` (west, south, east, north): what an image made of
    /// one pixel per cell covers. For a point-registered region that is half a cell out from the
    /// first and last points, not `region.bbox`.
    pub fn outer_edges(&self, region: &grid_processor::GridRegion) -> [f64; 4] {
        if self.registration == CellRegistration::CellEdge
            || region.width == 0
            || region.height == 0
        {
            return [
                region.bbox.min_lon,
                region.bbox.min_lat,
                region.bbox.max_lon,
                region.bbox.max_lat,
            ];
        }
        let (res_x, res_y) = region.resolution;
        let west = region.bbox.min_lon - res_x / 2.0;
        let first = self.lat_of(region, 0);
        let last = self.lat_of(region, region.height - 1);
        [
            west,
            first.min(last) - res_y / 2.0,
            west + region.width as f64 * res_x,
            first.max(last) + res_y / 2.0,
        ]
    }
}
