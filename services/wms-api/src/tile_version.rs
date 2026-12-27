//! Version token, cache-key and cache-lifetime rules for WMTS tiles that depend
//! on a time the server picks ("latest").
//!
//! # Why
//!
//! A tile requested without a time resolves to the newest dataset the catalog
//! holds: the newest radar scan or satellite image, or for a model layer
//! without `RUN` the newest run that has the requested FORECAST hour. (A tile
//! WITH `RUN` is drawn from that run; its dataset is resolved the same way, so
//! its key names the run too.) The tile cache key used to carry no trace of that choice, so
//! a request without a time was keyed with the literal `current` and the entry
//! lived for the full L1 (5 min) / L2 Redis (1 h) TTL. After new data arrived,
//! the server kept answering with the old tile ("x-cache: L2-HIT") for up to
//! an hour, however short the HTTP `max-age` was.
//!
//! The fix is to resolve the choice to a concrete *version token* (run and
//! forecast hour of the dataset that would be rendered) BEFORE building the
//! key. New data then means a new key, and old entries are simply never read
//! again; they age out through the normal TTL / LRU.
//!
//! [`TileRequestDims::cache_plan`] is the one place that turns "what the
//! request said + what the catalog resolved" into the three things every
//! caller needs: the `Cache-Control` selection, the key suffix and the cache
//! entry lifetime. GetTile, prefetch and cache warming all go through it, so
//! the rule cannot drift between them.
//!
//! # Geometry revision
//!
//! The same key also has to change when a deploy changes WHERE a tile draws its data without
//! changing the request or the dataset. Redis outlives a deploy (it is not restarted with the
//! API, and old and new pods share it during a rollout), so tiles rendered before the change
//! would otherwise be answered for the rest of their L2 lifetime, an hour. [`TILE_GEOMETRY`] is
//! part of every key [`TileRequestDims::cache_plan`] returns; bump it with any such change.
//!
//! # Cost, and what happens when the catalog is slow or down
//!
//! The lookup is one indexed catalog query (the same one the renderer makes on
//! a miss). Doing it for every request would add a database round trip to
//! every L1 hit, so [`LatestVersionMemo`] holds each answer for
//! [`VERSION_MEMO_TTL`]. That bounds how long a new dataset can go unnoticed
//! by the tile cache to that TTL.
//!
//! The memo is deliberately not a plain TTL map, because the tile caches sit in
//! front of Postgres and must keep working while Postgres does not:
//!
//! - **Single flight.** When an answer expires, one task re-queries; the rest
//!   do not each run their own query (a map shows 20-40 tiles at once).
//! - **Serve stale.** The others get the last good answer immediately instead
//!   of queueing behind the refresh, and a failed or slow refresh (it is cut
//!   off after [`LOOKUP_TIMEOUT`]) keeps the last good answer. Cached latest
//!   tiles therefore stay reachable through a database blip.
//! - **Unversioned only as a last resort.** The key falls back to
//!   [`UNRESOLVED_VERSION`] with a short TTL only for a layer that has never
//!   been resolved (no dataset, or the catalog was never reachable).
//!
//! # Wind barbs
//!
//! `WIND_BARBS` is a composite layer: it has no dataset of its own, the
//! renderer draws it from U/V (or speed/direction) components. Its version is
//! built from the components the renderer actually reads, see
//! [`wind_barb_components`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use storage::{CacheKey, Catalog, CatalogEntry, ParameterAvailability};
use tokio::sync::Mutex as AsyncMutex;
use tracing::debug;
use wms_common::cache_control::{TimeSelection, LATEST_MAX_AGE_SECS};
use wms_common::{BoundingBox, CrsCode, WmsResult};

/// How long a resolved version is reused before the catalog is asked again.
///
/// Short enough that new data reaches the tile cache within seconds, long
/// enough that a burst of tile requests for one layer costs one query.
pub const VERSION_MEMO_TTL: Duration = Duration::from_secs(10);

/// Longest a request waits for the catalog when refreshing a version.
///
/// A version lookup is an indexed point query (milliseconds). If it takes
/// longer than this the database is struggling, and the request is better
/// served from the last known version (or the short-lived unversioned key)
/// than held up for the pool's 30 s acquire timeout.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_millis(250);

/// How long after a failed or timed-out refresh the memo leaves the catalog
/// alone before trying again, so an outage costs one query per layer every few
/// seconds instead of one per request.
pub const FAILURE_RETRY: Duration = Duration::from_secs(2);

/// Upper bound on memoised lookups. Keys are bounded by configured
/// layers x forecast hours x levels in practice; the cap only guards against a
/// client sweeping arbitrary `elevation=` values.
const VERSION_MEMO_MAX_ENTRIES: usize = 4096;

/// Key suffix for a latest tile whose version could not be resolved.
///
/// It is not `current` on purpose. Entries under `current` were written by
/// older pods (and by startup validation in older builds) with the full 1 h
/// TTL, and old and new pods share one Redis during a rolling deploy. A
/// separate marker means the only entries under it are the ones written here,
/// with [`unresolved_ttl`], so "an unversioned latest entry never outlives its
/// `max-age`" holds by construction.
pub const UNRESOLVED_VERSION: &str = "unresolved";

/// Revision of where tiles draw their data, the last part of every tile cache key.
///
/// 1 (never written into a key) drew the low-zoom tiles of lat/lon layers (MRMS, GFS, ...) from
/// pyramid levels described with the wrong extent, so their data was off by up to half a level
/// cell: about 1.5 km at MRMS level 2. 2 draws it where it is. 2 still drew the low-zoom tiles of
/// projected layers (HRRR, NBM, ...) from their pyramid levels by scaling indices by the width
/// ratio, which ignores that a level cell is centred on its block: up to 1.5 native cells (about
/// 4.5 km) off at HRRR level 2. 3 places them by the level's factor and downsampling method. 3
/// still rendered `WorldCRS84Quad` tiles with Web Mercator row spacing (and their wind barbs for
/// the area of the Web Mercator tile with the same index); 4 renders them linear in latitude
/// over their own bbox. 4 also places wind barbs of Web Mercator tiles in Mercator rows (3 added
/// the render margin in degrees of latitude and sampled U/V linearly in latitude: barbs up to
/// 97 px off at z3), and resamples NBM/NDFD/hrrr-subh through their own projection everywhere. A
/// tile cached by an older revision has a key of its own that nothing reads, and ages out through
/// the normal TTL.
///
/// Bump it with any change that moves where a tile draws its data. Like the other parts of the
/// key it contains no `:` or glob characters.
pub const TILE_GEOMETRY: &str = "g4";

/// The parameter name of the composite wind barb layers.
pub const WIND_BARBS_PARAMETER: &str = "WIND_BARBS";

/// The catalog parameters the wind barb renderer reads for `model`.
///
/// Mirrors `render_wind_barbs_from_speed_direction_tile` (NBM models carry
/// speed as `WIND`, NDFD as `WSPD`, both with `WDIR`) and
/// `render_wind_barbs_tile_with_level` (U/V components for everything else).
/// Keep it in step with them: the version token must name the datasets that
/// are actually drawn.
pub fn wind_barb_components(model: &str) -> [&'static str; 2] {
    if model.starts_with("nbm") {
        ["WIND", "WDIR"]
    } else if model == "ndfd" {
        ["WSPD", "WDIR"]
    } else {
        ["UGRD", "VGRD"]
    }
}

/// The catalog parameter(s) a layer's tile is drawn from: the parameter itself,
/// or both components for wind barbs.
fn drawn_parameters<'a>(model: &str, parameter: &'a str) -> (&'a str, Option<&'a str>) {
    if parameter == WIND_BARBS_PARAMETER {
        let [first, second] = wind_barb_components(model);
        (first, Some(second))
    } else {
        (parameter, None)
    }
}

/// The dataset a latest request resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestVersion {
    /// Identifies the dataset (run, forecast hour, minute); goes into the key.
    pub token: String,
    /// The model run (`reference_time`) the dataset belongs to, when every
    /// dataset behind the token is from the same run. `None` for a composite
    /// whose components disagree, which can then never satisfy a RUN pin.
    pub run: Option<DateTime<Utc>>,
}

impl LatestVersion {
    fn from_entry(entry: &CatalogEntry) -> Self {
        Self {
            token: version_token(entry),
            run: Some(entry.reference_time),
        }
    }

    /// Two datasets drawn together into one tile (wind U and V). Either one
    /// missing means the tile cannot be versioned.
    fn combine(first: Option<Self>, second: Option<Self>) -> Option<Self> {
        let (first, second) = (first?, second?);
        if first == second {
            return Some(first);
        }
        // Normally U and V arrive together and agree. When one lags, the key
        // must still change when either does.
        Some(Self {
            token: format!("{}-{}", first.token, second.token),
            run: if first.run == second.run {
                first.run
            } else {
                None
            },
        })
    }
}

/// Identifies the dataset a latest request resolves to: run, forecast hour,
/// minute and (WX-141) the ingest that produced it, so re-ingesting the same
/// run and hour - corrected or re-downloaded data upserts the same catalog
/// row - is a new token and the tiles of the replaced data are not read again.
/// Contains no `:` or glob characters, so it is safe inside both the
/// `:`-separated L1 key and a Redis key.
pub fn version_token(entry: &CatalogEntry) -> String {
    entry.version_token()
}

/// The dimension part of a tile cache key.
///
/// Keys for explicit requests keep their original shape (`t6`, `obs1700000000`,
/// `t6_2_m_above_ground`, an elevation alone, or none) here. The cache plan appends the
/// geometry revision ([`TILE_GEOMETRY`]) afterwards, so tiles cached under the old level geometry are
/// never read. A latest request that
/// resolved to a `version` gets `@<version>` appended, which is what makes new
/// data a new key.
pub fn tile_dimension_suffix(
    forecast_hour: Option<u32>,
    observation_time: Option<DateTime<Utc>>,
    elevation: Option<&str>,
    version: Option<&str>,
) -> Option<String> {
    let time_key = forecast_hour
        .map(|h| format!("t{}", h))
        .or_else(|| observation_time.map(|t| format!("obs{}", t.timestamp())));
    let elevation_key = elevation.map(|e| e.replace(' ', "_"));
    let base = match (time_key, elevation_key) {
        (Some(t), Some(e)) => Some(format!("{}_{}", t, e)),
        (Some(t), None) => Some(t),
        (None, Some(e)) => Some(e),
        (None, None) => None,
    };
    match version {
        Some(v) => Some(format!("{}@{}", base.unwrap_or_default(), v)),
        None => base,
    }
}

/// The L1 (in-memory) key. Includes the TileMatrixSet so the two projections
/// never collide; the L2 key gets that from its CRS code instead.
pub fn l1_cache_key(
    tile_matrix_set: &str,
    layer: &str,
    style: &str,
    z: u32,
    x: u32,
    y: u32,
    dimension_suffix: Option<&str>,
) -> String {
    format!(
        "{}:{}:{}:{}_{}_{}:{}",
        tile_matrix_set,
        layer,
        style,
        z,
        x,
        y,
        dimension_suffix.unwrap_or("current")
    )
}

/// Lifetime of a tile stored under [`UNRESOLVED_VERSION`]: the latest
/// `max-age`, so such an entry never outlives what the response told the CDN.
pub fn unresolved_ttl() -> Duration {
    Duration::from_secs(LATEST_MAX_AGE_SECS as u64)
}

/// What a tile request said about its time and dimensions.
#[derive(Debug, Clone, Copy)]
pub struct TileRequestDims<'a> {
    /// The layer's model is an observation model (radar, satellite) whose
    /// "time" is a scan time, as opposed to a forecast model's run + hour.
    pub is_observation: bool,
    /// Explicit `TIME`, observation models only.
    pub observation_time: Option<DateTime<Utc>>,
    /// Explicit `RUN`, forecast models only.
    pub run: Option<DateTime<Utc>>,
    pub forecast_hour: Option<u32>,
    pub elevation: Option<&'a str>,
}

/// How a tile is cached, from the request plus what the catalog resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileCachePlan {
    /// Drives `Cache-Control`: explicit keeps its TTL, latest is short.
    pub selection: TimeSelection,
    /// Dimension part of the L1 and L2 keys.
    pub dimension_suffix: Option<String>,
    /// Lifetime override for the L1 and L2 entries; `None` is the cache's own.
    pub entry_ttl: Option<Duration>,
}

/// How an explicit observation `TIME` relates to the times the layer holds.
///
/// A scan time that does not exist (yet) used to be answered with the nearest
/// scan and cached, at the CDN and in Redis, as if the URL named it: for an
/// hour the URL of a minute whose scan had not been ingested kept returning
/// the previous scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeMatch {
    /// The requested time is one the layer advertises (or no time was
    /// requested): the URL names what it returns.
    #[default]
    Exact,
    /// The request was answered with the nearest advertised time (within the
    /// tolerance). The dimensions, and so the key, carry THAT time; only the
    /// response for the requested URL must stay short-lived, because a scan
    /// nearer to the requested time may still arrive.
    Snapped,
    /// The layer's times could not be read, so the request was passed through
    /// and the catalog picks the nearest scan, whichever that is. Neither the
    /// response nor the cache entry may live long.
    Unverified,
}

impl TileCachePlan {
    /// The plan for a request whose explicit observation `TIME` matched the
    /// layer's times as `time_match`.
    pub fn for_time_match(mut self, time_match: TimeMatch) -> Self {
        match time_match {
            TimeMatch::Exact => {}
            TimeMatch::Snapped => self.selection = TimeSelection::Latest,
            TimeMatch::Unverified => {
                self.selection = TimeSelection::Latest;
                self.entry_ttl = Some(unresolved_ttl());
            }
        }
        self
    }
}

impl TileRequestDims<'_> {
    /// Whether the dataset must be looked up to build the key: the request left
    /// it to the server (no `TIME` on an observation layer), or it is a
    /// forecast-model layer, whose key always carries the resolved run and
    /// hour (the newest run without `RUN`, the named run with it).
    pub fn needs_latest_lookup(&self) -> bool {
        if self.is_observation {
            self.observation_time.is_none()
        } else {
            true
        }
    }

    /// Cache selection, key suffix and entry lifetime for this request.
    ///
    /// `latest` is what [`resolve_latest_version`] returned; it is ignored when
    /// [`Self::needs_latest_lookup`] is false.
    ///
    /// - Observation layer: explicit exactly when `TIME` was given. (Whether
    ///   that time is one the layer has is applied on top by
    ///   [`ResolvedTileDims::cache_plan`], see [`TimeMatch`].)
    /// - Forecast layer: without RUN the catalog picks the newest run that has
    ///   the hour, so the tile is latest. With RUN the renderer draws that run
    ///   (`rendering::find_run_dataset`) and `latest` must be the version of
    ///   that run's dataset ([`resolve_latest_version`] with the same `run`):
    ///   the tile is explicit when the resolved dataset is from the requested
    ///   run, i.e. the URL names what it returns, and a long CDN lifetime is
    ///   as correct as for a pinned scan. A RUN whose dataset could not be
    ///   resolved (not in the catalog, or the catalog is unreachable) is
    ///   short-lived.
    ///
    /// The version token is appended to the key whenever a lookup was made,
    /// even for an explicit RUN, so a RUN-pinned request and the plain latest
    /// request share one entry exactly while they are the same dataset. An
    /// unresolved RUN-pinned request still names its run in the key, so its
    /// short-lived entry is never read for another run.
    /// [`TILE_GEOMETRY`] ends every key.
    pub fn cache_plan(&self, latest: Option<&LatestVersion>) -> TileCachePlan {
        let looked_up = self.needs_latest_lookup();

        let selection = if self.is_observation {
            TimeSelection::from_explicit(self.observation_time.is_some())
        } else {
            let run_matches = match (self.run, latest.and_then(|v| v.run)) {
                (Some(requested), Some(resolved)) => requested == resolved,
                _ => false,
            };
            TimeSelection::from_explicit(run_matches)
        };

        let version: Option<String> = looked_up.then(|| match (latest, self.run) {
            (Some(resolved), _) => resolved.token.clone(),
            (None, Some(run)) if !self.is_observation => {
                format!("{UNRESOLVED_VERSION}-r{}", run.timestamp())
            }
            (None, _) => UNRESOLVED_VERSION.to_string(),
        });
        let unresolved = looked_up && latest.is_none();

        let dimensions = tile_dimension_suffix(
            self.forecast_hour,
            self.observation_time,
            self.elevation,
            version.as_deref(),
        );
        TileCachePlan {
            selection,
            dimension_suffix: Some(match dimensions {
                Some(dimensions) => format!("{dimensions}.{TILE_GEOMETRY}"),
                None => TILE_GEOMETRY.to_string(),
            }),
            entry_ttl: unresolved.then(unresolved_ttl),
        }
    }
}

/// The dimensions of a tile request as GetTile resolves them, owned so they can
/// travel to the tasks that render the same tile set later (neighbour prefetch)
/// or without a request (startup warming).
///
/// The one rule it exists for: a request without `ELEVATION` is a request for
/// the layer's default level, and that level is part of the key. GetTile
/// substitutes it before building the key, so every other writer of the tile
/// caches has to as well. Prefetch and warming used to build their keys with
/// `elevation: None` and wrote entries no request could read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTileDims {
    pub is_observation: bool,
    pub observation_time: Option<DateTime<Utc>>,
    pub run: Option<DateTime<Utc>>,
    pub forecast_hour: Option<u32>,
    /// The requested `ELEVATION`, or the layer's default level without one.
    pub elevation: Option<String>,
    /// How `observation_time` relates to the request's `TIME`.
    pub time_match: TimeMatch,
}

impl ResolvedTileDims {
    /// Dimensions of a request for a layer whose configured default level is
    /// `default_level`. `elevation` is the request's `ELEVATION`, verbatim.
    pub fn for_request(
        is_observation: bool,
        observation_time: Option<DateTime<Utc>>,
        run: Option<DateTime<Utc>>,
        forecast_hour: Option<u32>,
        elevation: Option<&str>,
        default_level: Option<&str>,
    ) -> Self {
        Self {
            is_observation,
            observation_time,
            run,
            forecast_hour,
            elevation: elevation.or(default_level).map(str::to_string),
            time_match: TimeMatch::Exact,
        }
    }

    /// Record how the request's `TIME` was matched against the layer's times.
    /// Request handlers must call this; [`Self::for_request`] alone assumes
    /// `observation_time` is a time the layer has.
    pub fn with_time_match(mut self, time_match: TimeMatch) -> Self {
        self.time_match = time_match;
        self
    }

    /// [`TileRequestDims::cache_plan`] for these dimensions, with the
    /// [`TimeMatch`] rule applied. GetTile and neighbour prefetch use this.
    pub fn cache_plan(&self, latest: Option<&LatestVersion>) -> TileCachePlan {
        let plan = self.dims().cache_plan(latest);
        if self.observation_time.is_some() {
            plan.for_time_match(self.time_match)
        } else {
            plan
        }
    }

    /// The borrowed form [`TileRequestDims::cache_plan`] is defined on.
    pub fn dims(&self) -> TileRequestDims<'_> {
        TileRequestDims {
            is_observation: self.is_observation,
            observation_time: self.observation_time,
            run: self.run,
            forecast_hour: self.forecast_hour,
            elevation: self.elevation.as_deref(),
        }
    }
}

/// The two cache keys of one tile.
#[derive(Debug, Clone)]
pub struct TileCacheKeys {
    /// In-memory (L1) key.
    pub l1: String,
    /// Redis (L2) key.
    pub l2: CacheKey,
}

/// The CRS a TileMatrixSet's tiles are keyed under in L2.
pub fn tile_matrix_set_crs(tile_matrix_set: &str) -> CrsCode {
    if tile_matrix_set == "WorldCRS84Quad" {
        CrsCode::Epsg4326
    } else {
        CrsCode::Epsg3857
    }
}

// ============================================================================
// Style revision
// ============================================================================

/// How long a style file's revision is remembered before the file is read
/// again. An edited style reaches the cache keys within this time, on every
/// pod, without a reload call.
pub const STYLE_REVISION_TTL: Duration = Duration::from_secs(5);

/// FNV-1a, 64 bit: the revision must be the same in every process and build
/// that shares the Redis cache, which `std`'s hasher does not promise.
fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Revision of a style file with the given contents (`None`: unreadable).
/// Names the file too, so pointing a layer at another file is a new revision
/// even when the two files are byte-identical copies today.
pub fn style_revision_of(style_file: &str, contents: Option<&[u8]>) -> String {
    let hash = fnv1a(0xcbf2_9ce4_8422_2325, style_file.as_bytes());
    let hash = fnv1a(hash, &[0]);
    let hash = match contents {
        Some(bytes) => fnv1a(hash, bytes),
        None => hash,
    };
    format!("s{:08x}", (hash >> 32) as u32 ^ hash as u32)
}

/// The current revision of `style_file`: a short hash of its path and
/// contents, re-read at most every [`STYLE_REVISION_TTL`].
///
/// It is part of every tile cache key ([`tile_cache_keys`]) and of the palette
/// cache key. `TILE_GEOMETRY` covers where a tile draws its data; nothing
/// covered HOW it is drawn: after a style edit (or a deploy that changes a
/// style JSON) Redis kept serving tiles in the old colours for its whole TTL,
/// `/api/config/reload` did not touch Redis, and the in-process palette cache
/// was never invalidated at all. With the revision in the key those entries
/// are simply never read again.
pub fn style_revision(style_file: &str) -> String {
    static MEMO: std::sync::OnceLock<Mutex<HashMap<String, (Instant, String)>>> =
        std::sync::OnceLock::new();
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();
    {
        let memo = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((read_at, revision)) = memo.get(style_file) {
            if now.saturating_duration_since(*read_at) < STYLE_REVISION_TTL {
                return revision.clone();
            }
        }
    }
    // A few kB of JSON every few seconds per style file; not worth a task.
    let contents = std::fs::read(style_file).ok();
    let revision = style_revision_of(style_file, contents.as_deref());
    let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
    if memo.len() >= 1024 {
        memo.clear();
    }
    memo.insert(style_file.to_string(), (now, revision.clone()));
    revision
}

/// L1 and L2 keys of a tile, for every reader and writer of the tile caches
/// (GetTile, neighbour prefetch, startup warming). `dimension_suffix` is
/// [`TileCachePlan::dimension_suffix`]; `style_file` is the layer's style file,
/// whose [`style_revision`] is appended to it, followed by `config_revision`:
/// `LayerConfigRegistry::config_revision` of the layer's model (nothing is
/// appended when it is empty).
#[allow(clippy::too_many_arguments)]
pub fn tile_cache_keys(
    tile_matrix_set: &str,
    layer: &str,
    style: &str,
    z: u32,
    x: u32,
    y: u32,
    dimension_suffix: Option<&str>,
    style_file: &str,
    config_revision: &str,
) -> TileCacheKeys {
    let mut revision = style_revision(style_file);
    if !config_revision.is_empty() {
        revision.push('.');
        revision.push_str(config_revision);
    }
    let suffix = match dimension_suffix {
        Some(dimensions) => format!("{dimensions}.{revision}"),
        None => revision,
    };
    let dimension_suffix = Some(suffix.as_str());
    TileCacheKeys {
        l1: l1_cache_key(tile_matrix_set, layer, style, z, x, y, dimension_suffix),
        l2: CacheKey::new(
            layer,
            style,
            tile_matrix_set_crs(tile_matrix_set),
            BoundingBox::new(x as f64, y as f64, z as f64, 0.0),
            256,
            256,
            dimension_suffix.map(str::to_string),
            "png",
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemoKey {
    model: String,
    parameter: String,
    forecast_hour: Option<u32>,
    level: Option<String>,
    /// Explicit `RUN`; `None` is "the newest run".
    run: Option<DateTime<Utc>>,
}

/// One memoised lookup.
struct Slot {
    /// The last answer the catalog gave. Kept when a refresh fails, so a
    /// database blip does not take the key back to the unversioned fallback.
    /// `None` is also a real answer ("no dataset"), once `fresh_until` is set.
    answer: Option<LatestVersion>,
    /// When `answer` stops being fresh; `None` before the first attempt.
    fresh_until: Option<Instant>,
    /// Held by the one task refreshing this slot.
    refresh: Arc<AsyncMutex<()>>,
}

impl Slot {
    fn new() -> Self {
        Self {
            answer: None,
            fresh_until: None,
            refresh: Arc::new(AsyncMutex::new(())),
        }
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.fresh_until.is_some_and(|until| now < until)
    }
}

/// A look at a slot: what it holds and whether that is still fresh.
struct Peek {
    answer: Option<LatestVersion>,
    fresh: bool,
    refresh: Arc<AsyncMutex<()>>,
}

/// Short-lived memo of "which dataset is latest" per layer, so the catalog is
/// not queried on every tile request. See the module docs for the single-flight
/// and stale-answer behaviour.
pub struct LatestVersionMemo {
    ttl: Duration,
    lookup_timeout: Duration,
    failure_retry: Duration,
    slots: Mutex<HashMap<MemoKey, Slot>>,
}

impl LatestVersionMemo {
    pub fn new(ttl: Duration) -> Self {
        Self::with_timing(ttl, LOOKUP_TIMEOUT, FAILURE_RETRY)
    }

    /// Like [`Self::new`] with the lookup timeout and failure back-off spelled
    /// out, so tests do not have to wait for the real ones.
    pub fn with_timing(ttl: Duration, lookup_timeout: Duration, failure_retry: Duration) -> Self {
        Self {
            ttl,
            lookup_timeout,
            failure_retry,
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<MemoKey, Slot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn peek(&self, key: &MemoKey, now: Instant) -> Peek {
        let mut slots = self.lock_slots();
        if let Some(slot) = slots.get(key) {
            return Peek {
                answer: slot.answer.clone(),
                fresh: slot.is_fresh(now),
                refresh: slot.refresh.clone(),
            };
        }
        if slots.len() >= VERSION_MEMO_MAX_ENTRIES {
            // Drop stale answers first; if the map is still full the keys are
            // not repeating (a sweep), so remembering them buys nothing.
            slots.retain(|_, slot| slot.is_fresh(now));
            if slots.len() >= VERSION_MEMO_MAX_ENTRIES {
                slots.clear();
            }
        }
        let slot = slots.entry(key.clone()).or_insert_with(Slot::new);
        Peek {
            answer: None,
            fresh: false,
            refresh: slot.refresh.clone(),
        }
    }

    /// Record the catalog's answer (including "no dataset").
    fn record_answer(&self, key: &MemoKey, answer: Option<LatestVersion>, now: Instant) {
        let mut slots = self.lock_slots();
        let slot = slots.entry(key.clone()).or_insert_with(Slot::new);
        slot.answer = answer;
        slot.fresh_until = Some(now + self.ttl);
    }

    /// A refresh failed or timed out: keep the last answer, retry shortly.
    fn record_failure(&self, key: &MemoKey, now: Instant) {
        let mut slots = self.lock_slots();
        let slot = slots.entry(key.clone()).or_insert_with(Slot::new);
        slot.fresh_until = Some(now + self.failure_retry);
    }

    /// The dataset `lookup` resolves `key` to, from the memo while fresh.
    ///
    /// `lookup` runs for at most one caller at a time per key and is cut off
    /// after the lookup timeout. Every other caller gets the last good answer
    /// (or waits for the in-flight refresh when there is none yet).
    async fn resolve<F, Fut>(&self, key: &MemoKey, lookup: F) -> Option<LatestVersion>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = WmsResult<Option<CatalogEntry>>>,
    {
        let seen = self.peek(key, Instant::now());
        if seen.fresh {
            return seen.answer;
        }

        let _refreshing = match seen.refresh.clone().try_lock_owned() {
            Ok(guard) => guard,
            // Someone else is already asking the catalog.
            Err(_) if seen.answer.is_some() => return seen.answer,
            Err(_) => {
                // Nothing to serve yet: wait for that refresh rather than
                // starting a second identical query.
                let _wait = seen.refresh.lock().await;
                return self.peek(key, Instant::now()).answer;
            }
        };

        // The refresh we raced with may have finished between peek and lock.
        let seen = self.peek(key, Instant::now());
        if seen.fresh {
            return seen.answer;
        }

        match tokio::time::timeout(self.lookup_timeout, lookup()).await {
            Ok(Ok(entry)) => {
                let answer = entry.as_ref().map(LatestVersion::from_entry);
                self.record_answer(key, answer.clone(), Instant::now());
                answer
            }
            Ok(Err(e)) => {
                // Not fatal: the tile is still served, from the last known
                // version if there is one.
                debug!(error = %e, model = %key.model, parameter = %key.parameter, "latest-version lookup failed");
                self.record_failure(key, Instant::now());
                seen.answer
            }
            Err(_) => {
                debug!(model = %key.model, parameter = %key.parameter, timeout_ms = self.lookup_timeout.as_millis() as u64, "latest-version lookup timed out");
                self.record_failure(key, Instant::now());
                seen.answer
            }
        }
    }
}

// ============================================================================
// Dimension availability memo
// ============================================================================

/// How long the dimension values of a layer (its runs / times, forecast hours
/// and levels) are served from memory before the catalog is asked again.
pub const AVAILABILITY_MEMO_TTL: Duration = Duration::from_secs(10);

/// Longest a tile request waits for the availability aggregate. It scans all
/// rows of a model/parameter, so it gets more room than the version point
/// query, but nowhere near the pool's 30 s acquire timeout.
pub const AVAILABILITY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// When a request names a value the memoised answer does not contain (a scan
/// that arrived a second ago), the catalog is asked again, but at most this
/// often per layer, so a client sending bogus values cannot turn every request
/// into a query.
pub const AVAILABILITY_RECHECK: Duration = Duration::from_secs(1);

/// Keys are (model, parameter) as they appear in the request's layer name,
/// before the layer is known to exist; the cap guards against a name sweep.
const AVAILABILITY_MEMO_MAX_ENTRIES: usize = 2048;

struct AvailabilitySlot {
    /// Last answer of the catalog; kept when a refresh fails.
    answer: Option<Arc<ParameterAvailability>>,
    /// When the catalog was last asked (successfully or not).
    checked_at: Option<Instant>,
    fresh_until: Option<Instant>,
    refresh: Arc<AsyncMutex<()>>,
}

/// Short-lived memo of [`Catalog::get_parameter_availability`] per layer, for
/// the dimension validation of tile requests.
///
/// That aggregate used to run for every KVP and REST GetTile before the tile
/// cache was looked at: a map view of 30 cached tiles cost 30 aggregates, and
/// with the database slow every cached tile waited for it. Like
/// [`LatestVersionMemo`]: one caller per layer asks the catalog, bounded by a
/// timeout; everyone else, and every caller while the catalog is failing, gets
/// the last good answer.
pub struct AvailabilityMemo {
    ttl: Duration,
    lookup_timeout: Duration,
    failure_retry: Duration,
    recheck: Duration,
    slots: Mutex<HashMap<(String, String), AvailabilitySlot>>,
}

impl Default for AvailabilityMemo {
    fn default() -> Self {
        Self::with_timing(
            AVAILABILITY_MEMO_TTL,
            AVAILABILITY_LOOKUP_TIMEOUT,
            FAILURE_RETRY,
            AVAILABILITY_RECHECK,
        )
    }
}

impl AvailabilityMemo {
    pub fn with_timing(
        ttl: Duration,
        lookup_timeout: Duration,
        failure_retry: Duration,
        recheck: Duration,
    ) -> Self {
        Self {
            ttl,
            lookup_timeout,
            failure_retry,
            recheck,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// The memo shared by the tile handlers of this process.
    pub fn global() -> &'static AvailabilityMemo {
        static MEMO: std::sync::OnceLock<AvailabilityMemo> = std::sync::OnceLock::new();
        MEMO.get_or_init(AvailabilityMemo::default)
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), AvailabilitySlot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// (answer, usable without asking the catalog, refresh lock)
    fn peek(
        &self,
        key: &(String, String),
        now: Instant,
        satisfies: &dyn Fn(&ParameterAvailability) -> bool,
    ) -> (
        Option<Arc<ParameterAvailability>>,
        bool,
        Arc<AsyncMutex<()>>,
    ) {
        let mut slots = self.lock_slots();
        if !slots.contains_key(key) && slots.len() >= AVAILABILITY_MEMO_MAX_ENTRIES {
            slots.clear();
        }
        let slot = slots
            .entry(key.clone())
            .or_insert_with(|| AvailabilitySlot {
                answer: None,
                checked_at: None,
                fresh_until: None,
                refresh: Arc::new(AsyncMutex::new(())),
            });
        let fresh = slot.fresh_until.is_some_and(|until| now < until);
        let just_checked = slot
            .checked_at
            .is_some_and(|at| now.saturating_duration_since(at) < self.recheck);
        let usable = fresh
            && match &slot.answer {
                Some(answer) => just_checked || satisfies(answer),
                None => true,
            };
        (slot.answer.clone(), usable, slot.refresh.clone())
    }

    /// The availability of `model`/`parameter`, from memory while fresh.
    ///
    /// `satisfies` says whether an answer contains the values the request
    /// names; a memoised answer that does not is re-checked against the
    /// catalog (rate-limited, see [`AVAILABILITY_RECHECK`]) before the request
    /// is rejected with it. `None` when the catalog has no data for the layer
    /// or could never be asked; the caller then skips validation, as it always
    /// did on a catalog error.
    pub async fn get<F, Fut, E>(
        &self,
        model: &str,
        parameter: &str,
        satisfies: impl Fn(&ParameterAvailability) -> bool,
        lookup: F,
    ) -> Option<Arc<ParameterAvailability>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<ParameterAvailability>, E>>,
        E: std::fmt::Display,
    {
        let key = (model.to_string(), parameter.to_string());
        let (answer, usable, refresh) = self.peek(&key, Instant::now(), &satisfies);
        if usable {
            return answer;
        }

        let _refreshing = match refresh.clone().try_lock_owned() {
            Ok(guard) => guard,
            // Someone else is already asking the catalog.
            Err(_) if answer.is_some() => return answer,
            Err(_) => {
                let _wait = refresh.lock().await;
                return self.peek(&key, Instant::now(), &satisfies).0;
            }
        };
        let (answer, usable, _) = self.peek(&key, Instant::now(), &satisfies);
        if usable {
            return answer;
        }

        let outcome = tokio::time::timeout(self.lookup_timeout, lookup()).await;
        let now = Instant::now();
        let mut slots = self.lock_slots();
        let slot = slots.get_mut(&key)?;
        slot.checked_at = Some(now);
        match outcome {
            Ok(Ok(found)) => {
                slot.answer = found.map(Arc::new);
                slot.fresh_until = Some(now + self.ttl);
            }
            Ok(Err(e)) => {
                debug!(error = %e, model = %model, parameter = %parameter, "availability lookup failed");
                slot.fresh_until = Some(now + self.failure_retry);
            }
            Err(_) => {
                debug!(model = %model, parameter = %parameter, "availability lookup timed out");
                slot.fresh_until = Some(now + self.failure_retry);
            }
        }
        slot.answer.clone()
    }
}

/// Resolve the dataset a tile request without an observation time will be
/// rendered from into a version, or `None` when it cannot be resolved (see
/// module docs).
///
/// `forecast_hour`, `level` and `run` (an explicit `RUN`; `None` = the newest
/// run) are the values GetTile passes to the renderer,
/// and the lookup mirrors the renderer's no-observation-time branch
/// (`rendering::render_weather_data`, `rendering::wind::get_wind_entry`) so the
/// token names the dataset that will actually be drawn. Keep them in step.
pub async fn resolve_latest_version(
    catalog: &Catalog,
    memo: &LatestVersionMemo,
    model: &str,
    parameter: &str,
    forecast_hour: Option<u32>,
    level: Option<&str>,
    run: Option<DateTime<Utc>>,
) -> Option<LatestVersion> {
    resolve_with(
        memo,
        model,
        parameter,
        forecast_hour,
        level,
        run,
        |parameter| lookup_default_entry(catalog, model, parameter, forecast_hour, level, run),
    )
    .await
}

/// [`resolve_latest_version`] with the catalog query passed in, so the choice of
/// WHICH datasets to ask about (a composite layer asks about its components,
/// never about its own name) can be tested without a database.
async fn resolve_with<'a, F, Fut>(
    memo: &LatestVersionMemo,
    model: &str,
    parameter: &'a str,
    forecast_hour: Option<u32>,
    level: Option<&str>,
    run: Option<DateTime<Utc>>,
    lookup: F,
) -> Option<LatestVersion>
where
    F: Fn(&'a str) -> Fut,
    Fut: Future<Output = WmsResult<Option<CatalogEntry>>>,
{
    let one = |parameter: &'a str| {
        let key = MemoKey {
            model: model.to_string(),
            parameter: parameter.to_string(),
            forecast_hour,
            level: level.map(str::to_string),
            run,
        };
        let lookup = &lookup;
        async move { memo.resolve(&key, || lookup(parameter)).await }
    };

    match drawn_parameters(model, parameter) {
        (only, None) => one(only).await,
        (first, Some(second)) => {
            let (first, second) = tokio::join!(one(first), one(second));
            LatestVersion::combine(first, second)
        }
    }
}

/// The catalog's dataset for a request with no observation time: of the named
/// `run`, or the default (newest run) without one.
async fn lookup_default_entry(
    catalog: &Catalog,
    model: &str,
    parameter: &str,
    forecast_hour: Option<u32>,
    level: Option<&str>,
    run: Option<DateTime<Utc>>,
) -> WmsResult<Option<CatalogEntry>> {
    if let Some(run) = run {
        return crate::rendering::find_run_dataset(
            catalog,
            model,
            parameter,
            run,
            forecast_hour,
            level,
        )
        .await;
    }
    match (forecast_hour, level) {
        (Some(hour), Some(lev)) => {
            catalog
                .find_by_forecast_hour_and_level(model, parameter, hour, lev)
                .await
        }
        (Some(hour), None) => catalog.find_by_forecast_hour(model, parameter, hour).await,
        (None, Some(lev)) => {
            catalog
                .get_latest_run_earliest_forecast_at_level(model, parameter, lev)
                .await
        }
        (None, None) => {
            catalog
                .get_latest_run_earliest_forecast(model, parameter)
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use storage::CacheKey;
    use wms_common::{BoundingBox, CrsCode, WmsError};

    fn entry(reference: DateTime<Utc>, hour: u32, minute: u32) -> CatalogEntry {
        CatalogEntry {
            model: "mrms".to_string(),
            parameter: "REFL".to_string(),
            level: "0".to_string(),
            reference_time: reference,
            forecast_hour: hour,
            forecast_minute: minute,
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            storage_path: "mrms/REFL/x.zarr".to_string(),
            file_size: 1,
            zarr_metadata: None,
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    /// WX-141: the same run / hour / minute ingested again is another token,
    /// and with it another tile key.
    #[test]
    fn re_ingesting_a_dataset_changes_the_token_and_the_tile_keys() {
        let ingested = |at_secs: i64| {
            let mut e = entry(at(1_700_000_000), 6, 0);
            e.zarr_metadata = Some(serde_json::json!({ "ingested_at": at_secs }));
            e
        };
        let first = ingested(1_700_003_600);
        let again = ingested(1_700_090_000);
        assert_eq!(first.ingest_revision(), Some(1_700_003_600));
        assert_ne!(version_token(&first), version_token(&again));
        assert_eq!(
            version_token(&first),
            version_token(&ingested(1_700_003_600))
        );
        // rows from before the stamp keep the old token shape
        assert_eq!(
            version_token(&entry(at(1_700_000_000), 6, 0)),
            "r1700000000f6m0"
        );
        assert!(version_token(&first).starts_with("r1700000000f6m0i"));
        assert!(!version_token(&first).contains([':', '*', '?', '[']));

        let plan = |e: &CatalogEntry| {
            dims(false)
                .cache_plan(Some(&LatestVersion::from_entry(e)))
                .dimension_suffix
        };
        assert_ne!(plan(&first), plan(&again));
    }

    fn version(secs: i64, hour: u32) -> LatestVersion {
        LatestVersion::from_entry(&entry(at(secs), hour, 0))
    }

    fn dims<'a>(is_observation: bool) -> TileRequestDims<'a> {
        TileRequestDims {
            is_observation,
            observation_time: None,
            run: None,
            forecast_hour: None,
            elevation: None,
        }
    }

    // ---- the cache plan: one case per kind of request ----

    #[test]
    fn explicit_observation_time_is_explicit_with_its_original_key_and_ttl() {
        let d = TileRequestDims {
            observation_time: Some(at(1_700_000_000)),
            ..dims(true)
        };
        assert!(!d.needs_latest_lookup());
        // No lookup was made, so whatever `latest` holds must not leak in.
        for latest in [None, Some(&version(1_700_000_000, 0))] {
            assert_eq!(
                d.cache_plan(latest),
                TileCachePlan {
                    selection: TimeSelection::Explicit,
                    dimension_suffix: Some(format!("obs1700000000.{TILE_GEOMETRY}")),
                    entry_ttl: None,
                }
            );
        }
    }

    #[test]
    fn latest_observation_with_a_version_is_latest_keyed_by_the_scan() {
        let d = dims(true);
        assert!(d.needs_latest_lookup());
        let v = version(1_700_000_000, 0);
        assert_eq!(
            d.cache_plan(Some(&v)),
            TileCachePlan {
                selection: TimeSelection::Latest,
                dimension_suffix: Some(format!("@{}.{TILE_GEOMETRY}", v.token)),
                // The version in the key is what keeps it from going stale,
                // so the cache's normal lifetime is fine.
                entry_ttl: None,
            }
        );
    }

    #[test]
    fn latest_observation_without_a_version_gets_the_unresolved_key_and_a_short_ttl() {
        let plan = dims(true).cache_plan(None);
        assert_eq!(plan.selection, TimeSelection::Latest);
        assert_eq!(
            plan.dimension_suffix.as_deref(),
            Some(format!("@unresolved.{TILE_GEOMETRY}").as_str()),
            "must not be the legacy `current` key"
        );
        let ttl = plan.entry_ttl.expect("an unversioned entry needs a TTL");
        assert_eq!(ttl, Duration::from_secs(LATEST_MAX_AGE_SECS as u64));
        // Never longer than what the response tells the CDN.
        assert!(ttl.as_secs() as u32 <= plan.selection.max_age_secs(3600));
    }

    #[test]
    fn model_tile_keeps_its_hour_and_level_and_is_keyed_by_the_run() {
        let d = TileRequestDims {
            forecast_hour: Some(6),
            elevation: Some("2 m above ground"),
            ..dims(false)
        };
        let v = version(1_700_000_000, 6);
        let plan = d.cache_plan(Some(&v));
        assert_eq!(plan.selection, TimeSelection::Latest);
        assert_eq!(
            plan.dimension_suffix,
            Some(format!("t6_2_m_above_ground@{}.{TILE_GEOMETRY}", v.token))
        );
        assert_eq!(plan.entry_ttl, None);
    }

    #[test]
    fn model_tile_without_a_version_is_unresolved_and_short_lived() {
        let d = TileRequestDims {
            forecast_hour: Some(6),
            ..dims(false)
        };
        let plan = d.cache_plan(None);
        assert_eq!(
            plan.dimension_suffix.as_deref(),
            Some(format!("t6@unresolved.{TILE_GEOMETRY}").as_str())
        );
        assert_eq!(plan.entry_ttl, Some(unresolved_ttl()));
        assert_eq!(plan.selection, TimeSelection::Latest);
    }

    #[test]
    fn model_tile_with_a_run_is_explicit_only_when_that_run_is_what_resolved() {
        let run = at(1_700_000_000);
        let d = TileRequestDims {
            run: Some(run),
            forecast_hour: Some(6),
            ..dims(false)
        };

        // The newest run is the requested one: the URL names the tile.
        let same = version(1_700_000_000, 6);
        let plan = d.cache_plan(Some(&same));
        assert_eq!(plan.selection, TimeSelection::Explicit);
        // ...and it still shares the entry with the plain latest request.
        assert_eq!(
            plan.dimension_suffix,
            Some(format!("t6@{}.{TILE_GEOMETRY}", same.token))
        );

        // A newer run has landed: GetTile renders that one, so it is latest.
        let newer = version(1_700_021_600, 6);
        assert_eq!(d.cache_plan(Some(&newer)).selection, TimeSelection::Latest);
        // Nothing resolved: cannot claim the run.
        assert_eq!(d.cache_plan(None).selection, TimeSelection::Latest);
    }

    #[test]
    fn a_pinned_run_never_shares_a_key_with_a_different_run() {
        // Regression for keying an explicit RUN without the version: `t6` would
        // then hold whichever run was newest when it was first written.
        let d = TileRequestDims {
            run: Some(at(1_700_000_000)),
            forecast_hour: Some(6),
            ..dims(false)
        };
        let old = d.cache_plan(Some(&version(1_700_000_000, 6)));
        let new_run = TileRequestDims {
            run: Some(at(1_700_021_600)),
            ..d
        };
        let new = new_run.cache_plan(Some(&version(1_700_021_600, 6)));
        assert_ne!(old.dimension_suffix, new.dimension_suffix);
    }

    /// WX-028: an explicit RUN is part of the request. Resolved, its key is the
    /// key of that run's dataset (shared with the latest request exactly while
    /// that run IS the latest) and the tile is explicit; unresolved, the key
    /// still names the run and the entry is short-lived.
    #[test]
    fn an_explicit_run_is_keyed_by_the_run_it_names() {
        let older = TileRequestDims {
            run: Some(at(1_700_000_000)),
            forecast_hour: Some(6),
            ..dims(false)
        };
        let latest = TileRequestDims {
            forecast_hour: Some(6),
            ..dims(false)
        };
        let older_plan = older.cache_plan(Some(&version(1_700_000_000, 6)));
        assert_eq!(older_plan.selection, TimeSelection::Explicit);
        assert_eq!(older_plan.entry_ttl, None);
        assert!(older_plan
            .dimension_suffix
            .as_deref()
            .unwrap()
            .contains("@r1700000000f6m0"));
        // the latest request, while a newer run is the newest: another key
        let newest = latest.cache_plan(Some(&version(1_700_021_600, 6)));
        assert_ne!(older_plan.dimension_suffix, newest.dimension_suffix);
        assert_eq!(newest.selection, TimeSelection::Latest);
        // ... and the same entry while the named run is the newest
        assert_eq!(
            older_plan.dimension_suffix,
            latest
                .cache_plan(Some(&version(1_700_000_000, 6)))
                .dimension_suffix
        );

        // nothing resolved: short-lived, and never shared between runs or
        // with the unresolved latest request
        let unresolved = older.cache_plan(None);
        assert_eq!(unresolved.selection, TimeSelection::Latest);
        assert_eq!(unresolved.entry_ttl, Some(unresolved_ttl()));
        let suffix = unresolved.dimension_suffix.unwrap();
        assert!(suffix.contains("@unresolved-r1700000000"), "{suffix}");
        let other_run = TileRequestDims {
            run: Some(at(1_700_021_600)),
            ..older
        };
        assert_ne!(
            Some(&suffix),
            other_run.cache_plan(None).dimension_suffix.as_ref()
        );
        assert_ne!(
            Some(&suffix),
            latest.cache_plan(None).dimension_suffix.as_ref()
        );
    }

    /// WX-028: the version of a named run is looked up (and memoised) for that
    /// run, not answered from the memo of the newest run.
    #[tokio::test]
    async fn a_named_run_is_resolved_separately_from_the_newest_run() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let memo = fast_memo(Duration::from_secs(60));
        let calls = AtomicUsize::new(0);
        let (older, newest) = (at(1_700_000_000), at(1_700_021_600));
        let lookup_for = |run: DateTime<Utc>| {
            let calls = &calls;
            move |_parameter: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(Some(entry(run, 6, 0))) }
            }
        };
        let latest = resolve_with(&memo, "gfs", "TMP", Some(6), None, None, lookup_for(newest))
            .await
            .unwrap();
        let pinned = resolve_with(
            &memo,
            "gfs",
            "TMP",
            Some(6),
            None,
            Some(older),
            lookup_for(older),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(latest.run, Some(newest));
        assert_eq!(pinned.run, Some(older));
        assert_ne!(latest.token, pinned.token);
        // memoised under its own key
        let again = resolve_with(
            &memo,
            "gfs",
            "TMP",
            Some(6),
            None,
            Some(older),
            lookup_for(newest),
        )
        .await
        .unwrap();
        assert_eq!(again, pinned);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// WX-035: an explicit TIME is long-lived only when it is a time the layer
    /// has. A snapped request keeps a normal entry under the snapped time but
    /// a short Cache-Control; an unverified one is short everywhere.
    #[test]
    fn an_explicit_time_is_long_lived_only_when_the_layer_has_that_time() {
        let scan = at(1_700_000_000);
        let request = |m: TimeMatch| {
            ResolvedTileDims::for_request(true, Some(scan), None, None, None, None)
                .with_time_match(m)
        };
        let exact = request(TimeMatch::Exact).cache_plan(None);
        assert_eq!(exact.selection, TimeSelection::Explicit);
        assert_eq!(exact.entry_ttl, None);

        let snapped = request(TimeMatch::Snapped).cache_plan(None);
        assert_eq!(snapped.selection, TimeSelection::Latest);
        assert_eq!(snapped.entry_ttl, None);
        // same entry as the request that names the scan exactly
        assert_eq!(snapped.dimension_suffix, exact.dimension_suffix);

        let unverified = request(TimeMatch::Unverified).cache_plan(None);
        assert_eq!(unverified.selection, TimeSelection::Latest);
        assert_eq!(unverified.entry_ttl, Some(unresolved_ttl()));

        // no TIME: the latest rules, whatever the flag says
        let latest = ResolvedTileDims::for_request(true, None, None, None, None, None)
            .with_time_match(TimeMatch::Unverified);
        assert_eq!(
            latest.cache_plan(Some(&version(1_700_000_000, 0))),
            latest.dims().cache_plan(Some(&version(1_700_000_000, 0)))
        );
    }

    #[test]
    fn composite_with_disagreeing_runs_never_satisfies_a_run_pin() {
        let u = version(1_700_000_000, 6);
        let v = version(1_700_021_600, 6);
        let combined = LatestVersion::combine(Some(u), Some(v)).unwrap();
        assert_eq!(combined.run, None);
        let d = TileRequestDims {
            run: Some(at(1_700_000_000)),
            forecast_hour: Some(6),
            ..dims(false)
        };
        assert_eq!(
            d.cache_plan(Some(&combined)).selection,
            TimeSelection::Latest
        );
    }

    // ---- wind barbs ----

    #[test]
    fn wind_barbs_are_versioned_from_the_components_the_renderer_reads() {
        assert_eq!(wind_barb_components("hrrr"), ["UGRD", "VGRD"]);
        assert_eq!(wind_barb_components("gfs"), ["UGRD", "VGRD"]);
        assert_eq!(wind_barb_components("gfswave"), ["UGRD", "VGRD"]);
        assert_eq!(wind_barb_components("aigfs"), ["UGRD", "VGRD"]);
        assert_eq!(wind_barb_components("nbm_conus"), ["WIND", "WDIR"]);
        assert_eq!(wind_barb_components("nbm"), ["WIND", "WDIR"]);
        assert_eq!(wind_barb_components("ndfd"), ["WSPD", "WDIR"]);

        assert_eq!(
            drawn_parameters("hrrr", "WIND_BARBS"),
            ("UGRD", Some("VGRD"))
        );
        assert_eq!(drawn_parameters("hrrr", "TMP"), ("TMP", None));
    }

    #[test]
    fn wind_barb_version_changes_when_either_component_changes() {
        let u = version(1_700_000_000, 6);
        let v = version(1_700_000_000, 6);
        let same = LatestVersion::combine(Some(u.clone()), Some(v)).unwrap();
        assert_eq!(same, u, "agreeing components keep the plain token");

        let v_newer = version(1_700_021_600, 6);
        let lagging = LatestVersion::combine(Some(u.clone()), Some(v_newer.clone())).unwrap();
        assert_ne!(lagging.token, u.token);
        assert!(lagging.token.contains(&u.token) && lagging.token.contains(&v_newer.token));
        assert!(!lagging.token.contains(':') && !lagging.token.contains('*'));

        // A component with no dataset means no version at all.
        assert_eq!(LatestVersion::combine(Some(u), None), None);
    }

    // ---- cache key shape ----

    #[test]
    fn explicit_keys_keep_their_original_shape() {
        assert_eq!(tile_dimension_suffix(None, None, None, None), None);
        assert_eq!(
            tile_dimension_suffix(Some(6), None, None, None).as_deref(),
            Some("t6")
        );
        assert_eq!(
            tile_dimension_suffix(None, Some(at(1_700_000_000)), None, None).as_deref(),
            Some("obs1700000000")
        );
        assert_eq!(
            tile_dimension_suffix(Some(6), None, Some("2 m above ground"), None).as_deref(),
            Some("t6_2_m_above_ground")
        );
        assert_eq!(
            tile_dimension_suffix(None, None, Some("500 mb"), None).as_deref(),
            Some("500_mb")
        );
    }

    #[test]
    fn version_is_appended_after_the_other_dimensions() {
        assert_eq!(
            tile_dimension_suffix(None, None, None, Some("r1f0m0")).as_deref(),
            Some("@r1f0m0")
        );
        assert_eq!(
            tile_dimension_suffix(Some(3), None, Some("500 mb"), Some("r1f3m0")).as_deref(),
            Some("t3_500_mb@r1f3m0")
        );
    }

    #[test]
    fn version_token_changes_with_run_hour_and_minute() {
        let base = version_token(&entry(at(1_700_000_000), 0, 0));
        assert_ne!(base, version_token(&entry(at(1_700_000_120), 0, 0)));
        assert_ne!(base, version_token(&entry(at(1_700_000_000), 1, 0)));
        assert_ne!(base, version_token(&entry(at(1_700_000_000), 0, 15)));
        assert!(!base.contains(':') && !base.contains('*'));
    }

    /// The bug being fixed: a no-time request used to be keyed "current"
    /// whatever data it resolved to. Both the L1 and the L2 key must now
    /// differ once the latest dataset changes.
    #[test]
    fn cache_keys_differ_once_the_latest_time_changes() {
        let suffix = |secs| {
            dims(true)
                .cache_plan(Some(&version(secs, 0)))
                .dimension_suffix
        };
        let suffix_old = suffix(1_700_000_000);
        let suffix_new = suffix(1_700_000_120);
        assert_ne!(suffix_old, suffix_new);

        let l1 = |s: &Option<String>| {
            l1_cache_key(
                "WebMercatorQuad",
                "mrms_REFL",
                "default",
                5,
                8,
                12,
                s.as_deref(),
            )
        };
        assert_ne!(l1(&suffix_old), l1(&suffix_new));

        let l2 = |s: &Option<String>| {
            CacheKey::new(
                "mrms_REFL",
                "default",
                CrsCode::Epsg3857,
                BoundingBox::new(8.0, 12.0, 5.0, 0.0),
                256,
                256,
                s.clone(),
                "png",
            )
            .to_string()
        };
        assert_ne!(l2(&suffix_old), l2(&suffix_new));
        // ...and neither is the legacy unversioned key any more.
        let legacy = l2(&None);
        assert!(legacy.contains(":current:"));
        assert_ne!(l2(&suffix_new), legacy);
        assert_ne!(l2(&dims(true).cache_plan(None).dimension_suffix), legacy);
    }

    /// The geometry fix: tiles drawn with the old level geometry sit in Redis for up to an hour
    /// under keys that did not say which geometry drew them. No key the plan returns may be one
    /// of those, for any kind of request, in L1 or L2.
    #[test]
    fn every_key_names_the_geometry_so_tiles_drawn_before_the_fix_are_never_read() {
        let token = version(1_700_000_000, 6).token;
        let requests = [
            // (the plan, the key suffix before the geometry revision existed)
            (
                TileRequestDims {
                    observation_time: Some(at(1_700_000_000)),
                    ..dims(true)
                },
                None,
                Some("obs1700000000".to_string()),
            ),
            (
                dims(true),
                Some(version(1_700_000_000, 6)),
                Some(format!("@{token}")),
            ),
            (dims(true), None, Some("@unresolved".to_string())),
            (
                TileRequestDims {
                    forecast_hour: Some(6),
                    elevation: Some("500 mb"),
                    ..dims(false)
                },
                Some(version(1_700_000_000, 6)),
                Some(format!("t6_500_mb@{token}")),
            ),
        ];
        for (request, latest, before) in requests {
            let suffix = request.cache_plan(latest.as_ref()).dimension_suffix;
            let suffix_str = suffix.as_deref().unwrap();
            assert_eq!(
                suffix_str,
                format!("{}.{TILE_GEOMETRY}", before.as_deref().unwrap()),
                "{request:?}"
            );
            assert!(!suffix_str.contains(':') && !suffix_str.contains('*'));

            let l1 = |s: Option<&str>| {
                l1_cache_key("WebMercatorQuad", "mrms_REFL", "default", 5, 8, 12, s)
            };
            assert_ne!(l1(suffix.as_deref()), l1(before.as_deref()), "{request:?}");
            let l2 = |s: Option<String>| {
                CacheKey::new(
                    "mrms_REFL",
                    "default",
                    CrsCode::Epsg3857,
                    BoundingBox::new(8.0, 12.0, 5.0, 0.0),
                    256,
                    256,
                    s,
                    "png",
                )
                .to_string()
            };
            assert_ne!(l2(suffix), l2(before), "{request:?}");
        }
    }

    #[test]
    fn same_data_keeps_the_same_key() {
        let plan = |secs| dims(true).cache_plan(Some(&version(secs, 0)));
        assert_eq!(plan(1_700_000_000), plan(1_700_000_000));
    }

    // ---- memo ----

    fn memo_key(model: &str, hour: Option<u32>) -> MemoKey {
        MemoKey {
            model: model.to_string(),
            parameter: "REFL".to_string(),
            forecast_hour: hour,
            level: None,
            run: None,
        }
    }

    fn fast_memo(ttl: Duration) -> LatestVersionMemo {
        LatestVersionMemo::with_timing(ttl, Duration::from_millis(50), Duration::from_secs(60))
    }

    /// A lookup that counts its calls and answers with `reference` seconds.
    fn counting_lookup(
        calls: &Arc<AtomicUsize>,
        reference: i64,
    ) -> impl FnOnce() -> std::future::Ready<WmsResult<Option<CatalogEntry>>> {
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(Some(entry(at(reference), 0, 0))))
        }
    }

    #[tokio::test]
    async fn memo_serves_a_fresh_answer_without_asking_the_catalog_again() {
        let memo = fast_memo(Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);

        let first = memo.resolve(&key, counting_lookup(&calls, 100)).await;
        let second = memo.resolve(&key, counting_lookup(&calls, 200)).await;

        assert_eq!(first, second);
        assert_eq!(first.unwrap().token, version(100, 0).token);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn memo_notices_new_data_once_the_ttl_has_passed() {
        let memo = fast_memo(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);

        let old = memo.resolve(&key, counting_lookup(&calls, 100)).await;
        let new = memo.resolve(&key, counting_lookup(&calls, 220)).await;

        assert_ne!(old, new, "a new scan must yield a new version");
        assert_eq!(new.unwrap().token, version(220, 0).token);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn memo_remembers_an_unresolvable_layer_too() {
        let memo = fast_memo(Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);
        let none_lookup = |calls: &Arc<AtomicUsize>| {
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(None))
            }
        };

        assert_eq!(memo.resolve(&key, none_lookup(&calls)).await, None);
        assert_eq!(memo.resolve(&key, none_lookup(&calls)).await, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn memo_keys_are_independent() {
        let memo = fast_memo(Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        memo.resolve(&memo_key("mrms", None), counting_lookup(&calls, 100))
            .await;
        memo.resolve(&memo_key("mrms", Some(3)), counting_lookup(&calls, 100))
            .await;
        memo.resolve(&memo_key("goes19", None), counting_lookup(&calls, 100))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// The finding being fixed: 20-40 tiles arriving just after expiry each ran
    /// their own catalog query.
    #[tokio::test]
    async fn concurrent_requests_on_a_cold_key_share_one_query() {
        let memo = Arc::new(fast_memo(Duration::from_secs(60)));
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);

        let slow_lookup = |calls: &Arc<AtomicUsize>| {
            let calls = calls.clone();
            move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(Some(entry(at(100), 0, 0)))
            }
        };

        let mut tasks = Vec::new();
        for _ in 0..30 {
            let (memo, key, lookup) = (memo.clone(), key.clone(), slow_lookup(&calls));
            tasks.push(tokio::spawn(
                async move { memo.resolve(&key, lookup).await },
            ));
        }
        for task in tasks {
            let answer = task.await.unwrap();
            assert_eq!(answer.unwrap().token, version(100, 0).token);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one query for 30 requests");
    }

    #[tokio::test]
    async fn while_one_task_refreshes_the_others_get_the_last_good_answer() {
        let memo = fast_memo(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);
        let old = memo
            .resolve(&key, counting_lookup(&calls, 100))
            .await
            .unwrap();

        let slow_refresh = {
            let calls = calls.clone();
            move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(Some(entry(at(220), 0, 0)))
            }
        };
        let second_caller = {
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(Some(entry(at(999), 0, 0))))
            }
        };

        // `join!` polls in order: the first caller takes the refresh and
        // suspends in its slow query, the second then finds it taken.
        let (refreshed, served_stale) = tokio::join!(
            memo.resolve(&key, slow_refresh),
            memo.resolve(&key, second_caller)
        );

        assert_eq!(refreshed.unwrap().token, version(220, 0).token);
        assert_eq!(
            served_stale.unwrap(),
            old,
            "must not queue behind the refresh, nor start a second query"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "initial + one refresh");
    }

    /// The finding being fixed: a lookup error cached `None` and moved the
    /// request onto the unversioned key, making cached latest tiles
    /// unreachable for the whole outage.
    #[tokio::test]
    async fn a_failed_refresh_keeps_the_last_good_version() {
        let memo = fast_memo(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);
        let good = memo
            .resolve(&key, counting_lookup(&calls, 100))
            .await
            .unwrap();

        let failing = {
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Err(WmsError::DatabaseError("db down".to_string())))
            }
        };
        let answer = memo.resolve(&key, failing).await;
        assert_eq!(answer, Some(good.clone()));

        // ...and within the back-off the catalog is left alone.
        let again = memo.resolve(&key, counting_lookup(&calls, 300)).await;
        assert_eq!(again, Some(good));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "initial + the failed one");
    }

    #[tokio::test]
    async fn a_slow_refresh_is_cut_off_and_keeps_the_last_good_version() {
        let memo = fast_memo(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);
        let good = memo
            .resolve(&key, counting_lookup(&calls, 100))
            .await
            .unwrap();

        let hanging = || async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(Some(entry(at(220), 0, 0)))
        };
        let started = Instant::now();
        let answer = memo.resolve(&key, hanging).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must not wait for a hanging catalog"
        );
        assert_eq!(answer, Some(good));
    }

    // ---- Style revision (WX-057) ----

    #[test]
    fn a_style_edit_changes_every_tile_key_of_layers_using_that_file() {
        let before = style_revision_of("config/styles/temperature.json", Some(b"{\"a\":1}"));
        let after = style_revision_of("config/styles/temperature.json", Some(b"{\"a\":2}"));
        assert_ne!(before, after);
        // deterministic (shared Redis: every pod must compute the same revision)
        assert_eq!(
            before,
            style_revision_of("config/styles/temperature.json", Some(b"{\"a\":1}"))
        );
        assert_eq!(before.len(), 9);
        assert!(before.starts_with('s'));
        // the same bytes under another file name, and an unreadable file
        assert_ne!(
            before,
            style_revision_of("config/styles/wind.json", Some(b"{\"a\":1}"))
        );
        assert_ne!(
            before,
            style_revision_of("config/styles/temperature.json", None)
        );

        // On disk: two files, same dims, different contents -> different L1 and L2 keys.
        let dir = std::env::temp_dir().join(format!("wx057-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("old.json"), dir.join("new.json"));
        std::fs::write(&old, b"{\"ramp\":\"blue\"}").unwrap();
        std::fs::write(&new, b"{\"ramp\":\"red\"}").unwrap();
        let suffix = format!("t0@r1f0m0.{TILE_GEOMETRY}");
        let key = |file: &std::path::Path| {
            tile_cache_keys(
                "WebMercatorQuad",
                "gfs_TMP",
                "temperature",
                3,
                1,
                2,
                Some(&suffix),
                file.to_str().unwrap(),
                "",
            )
        };
        let (a, b) = (key(&old), key(&new));
        assert_ne!(a.l1, b.l1);
        assert_ne!(a.l2.to_string(), b.l2.to_string());
        assert_eq!(a.l1, key(&old).l1);
        let revision = style_revision(old.to_str().unwrap());
        assert!(
            a.l1.ends_with(&format!(".{TILE_GEOMETRY}.{revision}")),
            "{}",
            a.l1
        );
        assert!(a.l2.to_string().contains(&revision));
        // a tile without dimension suffix still carries the revision
        let bare = tile_cache_keys(
            "WebMercatorQuad",
            "l",
            "s",
            0,
            0,
            0,
            None,
            old.to_str().unwrap(),
            "",
        );
        assert!(bare.l1.ends_with(&revision));

        // WX-057: the layer file's revision is part of the key as well
        let with_config = |config_revision: &str| {
            tile_cache_keys(
                "WebMercatorQuad",
                "gfs_TMP",
                "temperature",
                3,
                1,
                2,
                Some("t3"),
                old.to_str().unwrap(),
                config_revision,
            )
        };
        let (before, after) = (with_config("c00000001"), with_config("c00000002"));
        assert_ne!(before.l1, after.l1);
        assert_ne!(before.l2.to_string(), after.l2.to_string());
        assert!(before.l1.ends_with(&format!("{revision}.c00000001")));
        assert_eq!(before.l1, with_config("c00000001").l1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Dimension availability memo (WX-055) ----

    fn availability(times: &[&str]) -> ParameterAvailability {
        ParameterAvailability {
            times: times.iter().map(|t| t.to_string()).collect(),
            forecast_hours: vec![0, 3],
            levels: vec!["2 m above ground".to_string()],
            bbox: BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
        }
    }

    fn availability_memo(ttl: Duration, recheck: Duration) -> AvailabilityMemo {
        AvailabilityMemo::with_timing(
            ttl,
            Duration::from_millis(50),
            Duration::from_secs(60),
            recheck,
        )
    }

    type AvailabilityResult = Result<Option<ParameterAvailability>, String>;

    fn counted(
        calls: &Arc<AtomicUsize>,
        answer: AvailabilityResult,
    ) -> impl FnOnce() -> std::future::Ready<AvailabilityResult> {
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(answer)
        }
    }

    #[tokio::test]
    async fn a_view_full_of_tiles_costs_one_availability_query() {
        let memo = availability_memo(Duration::from_secs(60), Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..40 {
            let got = memo
                .get(
                    "gfs",
                    "TMP",
                    |a| a.forecast_hours.contains(&3),
                    counted(&calls, Ok(Some(availability(&["t1"])))),
                )
                .await;
            assert_eq!(got.unwrap().times, ["t1"]);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // another layer is another key
        memo.get("gfs", "RH", |_| true, counted(&calls, Ok(None)))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_value_newer_than_the_memo_is_rechecked_before_it_is_rejected() {
        // recheck interval 0: every miss may ask again
        let memo = availability_memo(Duration::from_secs(60), Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let has = |t: &'static str| move |a: &ParameterAvailability| a.times.iter().any(|x| x == t);

        memo.get(
            "mrms",
            "REFL",
            has("t1"),
            counted(&calls, Ok(Some(availability(&["t1"])))),
        )
        .await;
        // a scan that arrived after the memo was filled
        let got = memo
            .get(
                "mrms",
                "REFL",
                has("t2"),
                counted(&calls, Ok(Some(availability(&["t1", "t2"])))),
            )
            .await;
        assert_eq!(got.unwrap().times, ["t1", "t2"]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // ... but bogus values do not buy a query per request
        let memo = availability_memo(Duration::from_secs(60), Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..20 {
            let got = memo
                .get(
                    "mrms",
                    "REFL",
                    has("bogus"),
                    counted(&calls, Ok(Some(availability(&["t1"])))),
                )
                .await;
            assert_eq!(got.unwrap().times, ["t1"]);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_slow_or_failing_catalog_does_not_hold_up_tile_requests() {
        let memo = availability_memo(Duration::ZERO, Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        memo.get(
            "gfs",
            "TMP",
            |_| true,
            counted(&calls, Ok(Some(availability(&["t1"])))),
        )
        .await;

        // ttl 0: the next request refreshes. The catalog hangs: cut off after
        // the 50 ms lookup timeout, last good answer served.
        let started = Instant::now();
        let got = memo
            .get(
                "gfs",
                "TMP",
                |_| true,
                || std::future::pending::<AvailabilityResult>(),
            )
            .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(got.unwrap().times, ["t1"]);

        // and during the failure back-off (60 s here) it is not asked again
        let got = memo
            .get(
                "gfs",
                "TMP",
                |_| true,
                counted(&calls, Err("down".to_string())),
            )
            .await;
        assert_eq!(got.unwrap().times, ["t1"]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // a layer never resolved and a failing catalog: nothing to validate with
        let got = memo
            .get(
                "gfs",
                "RH",
                |_| true,
                counted(&calls, Err("down".to_string())),
            )
            .await;
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn a_never_resolved_key_falls_back_to_none_on_failure() {
        let memo = fast_memo(Duration::from_secs(60));
        let key = memo_key("mrms", None);
        let failing = || std::future::ready(Err(WmsError::DatabaseError("db down".to_string())));
        assert_eq!(memo.resolve(&key, failing).await, None);
    }

    #[tokio::test]
    async fn an_authoritative_no_dataset_replaces_an_earlier_version() {
        // Retention removed the data: the answer is "none", not "keep the old".
        let memo = fast_memo(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let key = memo_key("mrms", None);
        memo.resolve(&key, counting_lookup(&calls, 100)).await;
        let gone = memo.resolve(&key, || std::future::ready(Ok(None))).await;
        assert_eq!(gone, None);
    }

    /// The finding being fixed: WIND_BARBS was looked up under its own name,
    /// which has no dataset, so every wind barb tile fell back to the
    /// short-lived unversioned key and was re-rendered every minute.
    #[tokio::test]
    async fn wind_barbs_are_resolved_from_their_components_never_by_their_own_name() {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let memo = fast_memo(Duration::from_secs(60));

        let lookup = |asked: &Arc<Mutex<Vec<String>>>| {
            let asked = asked.clone();
            move |parameter: &str| {
                asked.lock().unwrap().push(parameter.to_string());
                // Only the components exist in the catalog.
                let found = parameter != WIND_BARBS_PARAMETER;
                std::future::ready(Ok(found.then(|| entry(at(1_700_000_000), 6, 0))))
            }
        };

        let version = resolve_with(
            &memo,
            "hrrr",
            "WIND_BARBS",
            Some(6),
            None,
            None,
            lookup(&asked),
        )
        .await
        .expect("wind barbs must get a version from U/V");
        let mut queried = asked.lock().unwrap().clone();
        queried.sort();
        assert_eq!(queried, ["UGRD", "VGRD"]);
        assert_eq!(
            version.token,
            version_token(&entry(at(1_700_000_000), 6, 0))
        );

        // NBM and NDFD are drawn from speed/direction.
        asked.lock().unwrap().clear();
        let memo = fast_memo(Duration::from_secs(60));
        resolve_with(
            &memo,
            "nbm_conus",
            "WIND_BARBS",
            None,
            None,
            None,
            lookup(&asked),
        )
        .await;
        resolve_with(
            &memo,
            "ndfd",
            "WIND_BARBS",
            None,
            None,
            None,
            lookup(&asked),
        )
        .await;
        let mut queried = asked.lock().unwrap().clone();
        queried.sort();
        assert_eq!(queried, ["WDIR", "WDIR", "WIND", "WSPD"]);
    }

    #[tokio::test]
    async fn wind_barb_version_follows_whichever_component_moves() {
        let memo = fast_memo(Duration::ZERO);
        // U is already on the new run, V still on the old one.
        let lookup = |parameter: &str| {
            let run = if parameter == "UGRD" {
                1_700_021_600
            } else {
                1_700_000_000
            };
            std::future::ready(Ok(Some(entry(at(run), 6, 0))))
        };
        let lagging = resolve_with(&memo, "hrrr", "WIND_BARBS", Some(6), None, None, lookup)
            .await
            .unwrap();

        // V catches up: the key must change even though U did not.
        let caught_up = |_: &str| std::future::ready(Ok(Some(entry(at(1_700_021_600), 6, 0))));
        let current = resolve_with(&memo, "hrrr", "WIND_BARBS", Some(6), None, None, caught_up)
            .await
            .unwrap();
        assert_ne!(lagging.token, current.token);
        assert_eq!(current.run, Some(at(1_700_021_600)));
        assert_eq!(
            lagging.run, None,
            "components on different runs pin nothing"
        );
    }

    #[tokio::test]
    async fn an_ordinary_layer_is_resolved_under_its_own_name_once() {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let memo = fast_memo(Duration::from_secs(60));
        let lookup = {
            let asked = asked.clone();
            move |parameter: &str| {
                asked.lock().unwrap().push(parameter.to_string());
                std::future::ready(Ok(Some(entry(at(1_700_000_000), 0, 0))))
            }
        };
        resolve_with(&memo, "mrms", "REFL", None, Some("0"), None, &lookup).await;
        resolve_with(&memo, "mrms", "REFL", None, Some("0"), None, &lookup).await;
        assert_eq!(*asked.lock().unwrap(), ["REFL"]);
    }

    #[test]
    fn memo_is_bounded() {
        let memo = fast_memo(Duration::from_secs(10));
        let now = Instant::now();
        for i in 0..(VERSION_MEMO_MAX_ENTRIES as u32 + 10) {
            memo.peek(&memo_key("m", Some(i)), now);
        }
        let len = memo.slots.lock().unwrap().len();
        assert!(len <= VERSION_MEMO_MAX_ENTRIES, "memo grew to {len}");
    }
}
