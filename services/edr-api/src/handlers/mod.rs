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
pub mod run_selection;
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

/// How far before the first / after the last instant a collection holds a requested instant
/// may be and still be answered by that end instant, when the collection's own step there is
/// shorter than this.
const END_SLACK: chrono::Duration = chrono::Duration::hours(1);

/// The instant of `available` (sorted ascending) that answers a request for `requested`, or
/// `None` when the collection has nothing to say about that instant.
///
/// A requested instant resolves to the NEAREST instant the collection holds, which is what
/// clients that step a time slider between model steps rely on. That is only an answer when
/// the request is inside the data: between two held instants, or beyond the first / last one by
/// no more than the step there (at least [`END_SLACK`], so "now" still finds a radar scan a
/// few minutes old). `datetime=1999-01-01T00:00:00Z` used to be answered with the oldest grid
/// on disk, labelled 1999 (WX-066). Whatever comes back, the response must carry THIS instant
/// as its `t`, not the requested one.
pub fn nearest_valid_time(
    requested: chrono::DateTime<chrono::Utc>,
    available: &[chrono::DateTime<chrono::Utc>],
) -> Option<chrono::DateTime<chrono::Utc>> {
    let (first, last) = (*available.first()?, *available.last()?);
    let step_at = |a: usize, b: usize| match (available.get(a), available.get(b)) {
        (Some(a), Some(b)) => (*b - *a).abs().max(END_SLACK),
        _ => END_SLACK,
    };
    if requested < first {
        return (first - requested <= step_at(0, 1)).then_some(first);
    }
    if requested > last {
        let n = available.len();
        let step = if n >= 2 {
            step_at(n - 2, n - 1)
        } else {
            END_SLACK
        };
        return (requested - last <= step).then_some(last);
    }
    // inside: the nearer neighbour, the earlier one on a tie
    let after = available.partition_point(|t| *t < requested);
    let later = available[after];
    if later == requested || after == 0 {
        return Some(later);
    }
    let earlier = available[after - 1];
    Some(if requested - earlier <= later - requested {
        earlier
    } else {
        later
    })
}

/// Whether a dataset valid at `matched` is an answer to a request for `requested`.
///
/// The grid service resolves a time to the NEAREST dataset with no bound. Within
/// `MATCH_TOLERANCE` it is the instant asked for; otherwise it is an answer only if
/// [`nearest_valid_time`] says the request is inside what the collection's parameters hold
/// (one catalog query, made only in this mismatch case). A catalog failure does not turn data
/// into a 404: the answer stands, labelled with its real time.
pub(crate) async fn datetime_is_answerable(
    catalog: &storage::Catalog,
    model: &str,
    parameters: &[String],
    requested: chrono::DateTime<chrono::Utc>,
    matched: chrono::DateTime<chrono::Utc>,
) -> bool {
    if (matched - requested).abs() <= grid_processor::service::MATCH_TOLERANCE {
        return true;
    }
    let Ok(run_times) = catalog.get_model_run_valid_times(model, parameters).await else {
        return true;
    };
    let mut times: Vec<_> = run_times.into_iter().map(|(_, valid)| valid).collect();
    times.sort_unstable();
    times.dedup();
    nearest_valid_time(requested, &times).is_some()
}

/// The 404 for a `datetime` that selects nothing the collection holds.
pub(crate) fn no_data_for_datetime(
    collection_id: &str,
    datetime: &str,
) -> axum::response::Response {
    let body = edr_protocol::responses::ExceptionResponse::not_found(format!(
        "Collection {} holds no data for datetime {}",
        collection_id, datetime
    ));
    axum::response::Response::builder()
        .status(axum::http::StatusCode::NOT_FOUND)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_string(&body).unwrap_or_default().into())
        .unwrap()
}

/// An instant as the EDR responses write it: RFC 3339, UTC, to the second.
pub(crate) fn rfc3339_z(time: chrono::DateTime<chrono::Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Check the `crs` parameter of a query that answers in longitude / latitude only.
///
/// Only /area reprojects its output. The other queries ignored `crs` altogether: `crs=EPSG:3857`
/// and `crs=nonsense` both got lon/lat coordinates under HTTP 200. Now: no `crs`, CRS:84 and
/// EPSG:4326 are accepted (the coordinates are the same degrees; the document says which axis
/// is which), a projected CRS is refused for this query, and an unknown value is refused.
pub fn lon_lat_crs_only(query: &str, crs: Option<&str>) -> Result<(), String> {
    let Some(crs) = crs.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    match edr_protocol::OutputCrs::from_str(crs) {
        Ok(parsed) if parsed.is_geographic() => Ok(()),
        Ok(parsed) => Err(format!(
            "crs={} is not supported by the {query} query, which answers in longitude/latitude \
             (CRS:84). Only the area query reprojects its output.",
            parsed.code()
        )),
        Err(e) => Err(e.to_string()),
    }
}

/// Why a grid query (/area, /radius, /cube) cannot answer `instants` instants and `levels`
/// levels in one response, or `None` when it can.
///
/// These handlers read ONE dataset per parameter and return a `[y, x]` array. A `datetime`
/// list or interval, or several `z` levels, used to be put on the domain's `t` / `z` axis in
/// full while only the first was read: invalid CoverageJSON (a multi-valued axis that is not
/// an NdArray axis) that told the client N slices exist. Until the full `[t, z, y, x]` array
/// is implemented the combination is refused (400), as /trajectory already refuses several
/// instants, rather than silently reduced to the first.
pub fn single_slice_only(query: &str, instants: usize, levels: usize) -> Option<String> {
    if instants > 1 {
        return Some(format!(
            "A {query} query returns one instant per request, but datetime selects {instants}. \
             Give a single instant (one request per instant), or use the position query for a \
             time series at a point."
        ));
    }
    if levels > 1 {
        return Some(format!(
            "A {query} query returns one vertical level per request, but z selects {levels}. \
             Give a single level, or use the cube query for several levels."
        ));
    }
    None
}

/// The response headers a cross-origin script may read (CORS `Access-Control-Expose-Headers`).
/// Lower case, as `HeaderName::from_static` requires. Every `X-EDR-*` header a handler sets
/// must be here, or a browser client's `headers.get` returns null for it (`X-EDR-CRS` was
/// sent and not exposed, so the SPA always fell back to CRS:84: WX-150).
pub const CORS_EXPOSED_HEADERS: &[&str] = &[
    // Standard headers
    "cache-control",
    "content-type",
    "etag",
    "x-cache",
    // The seconds a CDN has held the answer. (Not the time it sat in the browser's own
    // cache, so clients age data from the body's timestamps.)
    "age",
    // Custom EDR headers for frontend consumption
    "x-edr-parameter",
    "x-edr-units",
    "x-edr-min",
    "x-edr-max",
    "x-edr-encoding",
    "x-edr-bbox",
    "x-edr-crs",
    "x-edr-width",
    "x-edr-height",
    "x-edr-valid-time",
    "x-edr-reference-time",
    // the level(s) a /corridor answer holds (the corridor is not sampled vertically)
    "x-edr-corridor-level",
];

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    /// WX-150 (server half): the headers the SPA reads are exposed, and every name is one
    /// `HeaderName::from_static` accepts (it panics at start-up otherwise).
    #[test]
    fn the_edr_headers_clients_read_are_exposed_over_cors() {
        for wanted in [
            "x-edr-crs",
            "x-edr-valid-time",
            "x-edr-reference-time",
            "x-edr-bbox",
            "x-edr-units",
        ] {
            assert!(CORS_EXPOSED_HEADERS.contains(&wanted), "{wanted}");
        }
        for name in CORS_EXPOSED_HEADERS {
            assert_eq!(*name, name.to_ascii_lowercase(), "{name}");
            assert!(
                axum::http::header::HeaderName::from_bytes(name.as_bytes()).is_ok(),
                "{name}"
            );
        }
    }

    /// Every `X-EDR-*` header a handler sets is in the expose list.
    #[test]
    fn every_x_edr_header_a_handler_sets_is_exposed() {
        let sources = [
            include_str!("area.rs"),
            include_str!("corridor.rs"),
            include_str!("cube.rs"),
            include_str!("position.rs"),
            include_str!("radius.rs"),
            include_str!("trajectory.rs"),
            include_str!("locations.rs"),
            include_str!("mod.rs"),
        ];
        let mut missing = Vec::new();
        for source in sources {
            for (at, _) in source
                .match_indices("\"X-EDR-")
                .chain(source.match_indices("\"x-edr-"))
            {
                let name: String = source[at + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect::<String>()
                    .to_ascii_lowercase();
                // a prefix in a comparison or a doc string, not a header name
                if name.ends_with('-') {
                    continue;
                }
                if !CORS_EXPOSED_HEADERS.contains(&name.as_str()) && !missing.contains(&name) {
                    missing.push(name);
                }
            }
        }
        assert!(missing.is_empty(), "set but not exposed: {missing:?}");
    }

    fn at(d: u32, h: u32, m: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap()
    }

    // ---- WX-069 ----

    #[test]
    fn crs_is_checked_by_the_queries_that_cannot_reproject() {
        assert!(lon_lat_crs_only("position", None).is_ok());
        assert!(lon_lat_crs_only("position", Some("")).is_ok());
        assert!(lon_lat_crs_only("position", Some("CRS:84")).is_ok());
        assert!(lon_lat_crs_only("position", Some("EPSG:4326")).is_ok());
        let why = lon_lat_crs_only("cube", Some("EPSG:3857")).unwrap_err();
        assert!(why.contains("EPSG:3857") && why.contains("cube"), "{why}");
        assert!(lon_lat_crs_only("radius", Some("EPSG:9999")).is_err());
    }

    // ---- WX-065 ----

    #[test]
    fn grid_queries_refuse_several_instants_or_levels_instead_of_reading_the_first() {
        assert_eq!(single_slice_only("area", 0, 1), None); // no datetime: latest
        assert_eq!(single_slice_only("area", 1, 1), None);
        let why = single_slice_only("area", 3, 1).unwrap();
        assert!(why.contains("datetime selects 3"), "{why}");
        let why = single_slice_only("radius", 1, 2).unwrap();
        assert!(why.contains("z selects 2") && why.contains("cube"), "{why}");
        // a cube is several levels by design: its handler passes 1 for levels
        assert_eq!(single_slice_only("cube", 1, 1), None);
        assert!(single_slice_only("cube", 2, 1).is_some());
    }

    // ---- WX-066 ----

    #[test]
    fn a_requested_instant_resolves_to_the_nearest_held_one_inside_the_data() {
        // 3-hourly steps
        let held = [at(1, 0, 0), at(1, 3, 0), at(1, 6, 0), at(1, 9, 0)];
        assert_eq!(nearest_valid_time(at(1, 3, 0), &held), Some(at(1, 3, 0)));
        assert_eq!(nearest_valid_time(at(1, 4, 0), &held), Some(at(1, 3, 0)));
        assert_eq!(nearest_valid_time(at(1, 5, 0), &held), Some(at(1, 6, 0)));
        // a tie goes to the earlier step
        assert_eq!(nearest_valid_time(at(1, 4, 30), &held), Some(at(1, 3, 0)));
        // one step beyond either end is still the end instant ...
        assert_eq!(nearest_valid_time(at(1, 12, 0), &held), Some(at(1, 9, 0)));
        assert_eq!(nearest_valid_time(at(1, 11, 0), &held), Some(at(1, 9, 0)));
        assert_eq!(
            nearest_valid_time(Utc.with_ymd_and_hms(2026, 11, 30, 21, 0, 0).unwrap(), &held),
            Some(at(1, 0, 0))
        );
        // ... further out there is no data for that instant
        assert_eq!(nearest_valid_time(at(1, 12, 1), &held), None);
        assert_eq!(nearest_valid_time(at(9, 0, 0), &held), None);
        assert_eq!(
            nearest_valid_time(Utc.with_ymd_and_hms(1999, 1, 1, 0, 0, 0).unwrap(), &held),
            None
        );
        assert_eq!(nearest_valid_time(at(1, 0, 0), &[]), None);
    }

    #[test]
    fn a_fast_cadence_collection_still_answers_now() {
        // radar scans every 2 minutes, the newest 7 minutes old: "now" is that scan
        let scans = [at(1, 11, 50), at(1, 11, 52), at(1, 11, 54)];
        assert_eq!(
            nearest_valid_time(at(1, 12, 1), &scans),
            Some(at(1, 11, 54))
        );
        // an hour is the limit; last week is not answered with the oldest scan
        assert_eq!(nearest_valid_time(at(1, 12, 55), &scans), None);
        assert_eq!(nearest_valid_time(at(1, 10, 49), &scans), None);
        // a single instant
        assert_eq!(
            nearest_valid_time(at(1, 12, 0), &[at(1, 11, 30)]),
            Some(at(1, 11, 30))
        );
        assert_eq!(nearest_valid_time(at(1, 13, 0), &[at(1, 11, 30)]), None);
    }
}
