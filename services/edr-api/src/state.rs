//! Application state for the EDR API.

use anyhow::Result;
use std::sync::Arc;
use tokio::sync::RwLock;

use grid_processor::{GridDataService, MinioConfig};
use storage::lightning::LightningCatalog;
use storage::linear_features::LinearFeatureCatalog;
use storage::nws_alerts::NwsAlertCatalog;
use storage::observations::ObservationCatalog;
use storage::segment_conditions::SegmentConditionsCatalog;
use storage::storm_events::StormEventCatalog;
use storage::Catalog;

use crate::availability::AvailabilityCache;
use crate::config::EdrConfig;
use crate::location_cache::LocationCache;
use crate::metrics::MetricsCollector;
use crate::snapshot_cache::SnapshotCache;

/// Shared application state.
pub struct AppState {
    /// Database catalog for metadata queries.
    pub catalog: Arc<Catalog>,

    /// High-level grid data service for data access.
    pub grid_data_service: GridDataService,

    /// Observation catalog for point observation data (METAR, etc.).
    pub observation_catalog: Arc<ObservationCatalog>,

    /// Storm event catalog for severe-convective feature collections
    /// (hail/wind/tornado).
    pub storm_event_catalog: Arc<StormEventCatalog>,

    /// Linear feature catalog for the trails feature collection (OSM-sourced
    /// trails/tracks/bridleways; see crates/trail-sync).
    pub linear_feature_catalog: Arc<LinearFeatureCatalog>,

    /// Segment conditions catalog -- per-segment, per-hour physics output
    /// written by the Python `trail-physics` service
    /// (`?conditions=latest` on the trails collection; see
    /// `crates/storage/src/segment_conditions.rs`'s own module docs for why
    /// this was built ahead of being wired in here).
    pub segment_conditions_catalog: Arc<SegmentConditionsCatalog>,

    /// GLM lightning flashes (the `glm-lightning` feature collection). May
    /// legitimately be empty: a quiet sky is normal.
    pub lightning_catalog: Arc<LightningCatalog>,

    /// NWS alerts (the `nws-alerts` feature collection), written by the
    /// ingester from the downloader's polls of api.weather.gov.
    pub nws_alert_catalog: Arc<NwsAlertCatalog>,

    /// Stale-while-revalidate snapshot of the `GET /collections` body (the listing
    /// costs ~575 queries; see `snapshot_cache`).
    pub collections_snapshot: Arc<SnapshotCache>,

    /// EDR configuration (hot-reloadable).
    pub edr_config: Arc<RwLock<EdrConfig>>,

    /// Base URL for building links.
    pub base_url: String,

    /// Cache for location query responses.
    pub location_cache: Arc<LocationCache>,

    /// Cache for data availability information.
    /// Used to filter collections/parameters/levels to only advertise what has data.
    pub availability_cache: Arc<AvailabilityCache>,

    /// Metrics collector for monitoring and observability.
    pub metrics: Arc<MetricsCollector>,
}

impl AppState {
    /// Create a new AppState from environment configuration.
    pub async fn new() -> Result<Self> {
        // Get config directory
        let config_dir = std::env::var("CONFIG_DIR").unwrap_or_else(|_| "config".to_string());

        // Get database URL
        let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgresql://weatherwms:weatherwms@localhost:5432/weatherwms".to_string()
        });

        // Get S3/MinIO configuration
        let s3_endpoint =
            std::env::var("S3_ENDPOINT").unwrap_or_else(|_| "http://localhost:9000".to_string());
        let s3_bucket = std::env::var("S3_BUCKET").unwrap_or_else(|_| "weather-data".to_string());
        let s3_access_key =
            std::env::var("S3_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".to_string());
        let s3_secret_key =
            std::env::var("S3_SECRET_KEY").unwrap_or_else(|_| "minioadmin".to_string());

        // Get base URL for links
        let base_url = std::env::var("EDR_BASE_URL")
            .unwrap_or_else(|_| "http://localhost:8083/edr".to_string());

        // Create catalog
        let catalog = Arc::new(Catalog::connect(&database_url).await?);

        // Create MinIO config
        let minio_config = MinioConfig {
            endpoint: s3_endpoint,
            bucket: s3_bucket,
            access_key_id: s3_access_key,
            secret_access_key: s3_secret_key,
            region: "us-east-1".to_string(),
            allow_http: true,
        };

        // Get chunk cache size from environment
        let chunk_cache_size_mb: usize = std::env::var("EDR_CHUNK_CACHE_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(256);

        // Create high-level grid data service
        let grid_data_service =
            GridDataService::new(Arc::clone(&catalog), minio_config, chunk_cache_size_mb)?;

        // Create observation catalog for point data (METAR, TAF, etc.)
        let observation_catalog = Arc::new(ObservationCatalog::new(catalog.pool_clone()));

        // Create storm event catalog for feature collections (hail/wind/tornado)
        let storm_event_catalog = Arc::new(StormEventCatalog::new(catalog.pool_clone()));

        // Create linear feature catalog for the trails feature collection
        let linear_feature_catalog = Arc::new(LinearFeatureCatalog::new(catalog.pool_clone()));

        // Create segment conditions catalog (trail-physics output --
        // read-only from this service's side; may legitimately be empty if
        // trail-physics hasn't run yet or hasn't reached a given area).
        let segment_conditions_catalog =
            Arc::new(SegmentConditionsCatalog::new(catalog.pool_clone()));

        // GLM lightning flashes (written by the ingester)
        let lightning_catalog = Arc::new(LightningCatalog::new(catalog.pool_clone()));

        // Every alert read gets a server-side time limit, so one expensive request cannot hold a
        // Postgres core and a pool connection for minutes.
        let nws_alert_catalog = Arc::new(
            NwsAlertCatalog::new(catalog.pool_clone()).with_read_timeout(
                crate::handlers::nws_alerts::query_timeout(
                    std::env::var("NWS_ALERTS_QUERY_TIMEOUT_MS").ok().as_deref(),
                ),
            ),
        );

        // Load EDR config
        let edr_dir = format!("{}/edr", config_dir);
        let edr_config = EdrConfig::load_from_dir(&edr_dir)?;

        // Create location cache
        // TODO: Make these configurable via environment variables
        let location_cache_mb: usize = std::env::var("EDR_LOCATION_CACHE_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(64); // 64 MB default

        let location_cache_ttl: u64 = std::env::var("EDR_LOCATION_CACHE_TTL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(300); // 5 minutes default

        let location_cache = Arc::new(LocationCache::new(location_cache_mb, location_cache_ttl));

        // Create availability cache with configurable TTL (default 5 minutes)
        let availability_cache_ttl: u64 = std::env::var("EDR_AVAILABILITY_CACHE_TTL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(300); // 5 minutes default

        let availability_cache = Arc::new(AvailabilityCache::new(availability_cache_ttl));

        // Create metrics collector. It is told which collections exist, so that a request for
        // any other path segment is counted under one label instead of minting a series each
        // (WX-097).
        let metrics = Arc::new(MetricsCollector::new());
        metrics
            .set_known_collections(known_collection_ids(&edr_config))
            .await;

        Ok(Self {
            catalog,
            grid_data_service,
            observation_catalog,
            storm_event_catalog,
            linear_feature_catalog,
            segment_conditions_catalog,
            lightning_catalog,
            nws_alert_catalog,
            collections_snapshot: Arc::new(SnapshotCache::new(std::time::Duration::from_secs(
                std::env::var("EDR_COLLECTIONS_SNAPSHOT_TTL_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|s: &u64| *s > 0)
                    .unwrap_or(60),
            ))),
            edr_config: Arc::new(RwLock::new(edr_config)),
            base_url,
            location_cache,
            availability_cache,
            metrics,
        })
    }

    /// Reload EDR configuration from disk.
    /// Also invalidates the availability cache since config may reference different parameters/levels.
    pub async fn reload_config(&self) -> Result<()> {
        let config_dir = std::env::var("CONFIG_DIR").unwrap_or_else(|_| "config".to_string());
        let edr_dir = format!("{}/edr", config_dir);
        let new_config = EdrConfig::load_from_dir(&edr_dir)?;
        self.metrics
            .set_known_collections(known_collection_ids(&new_config))
            .await;
        let mut config = self.edr_config.write().await;
        *config = new_config;

        // Invalidate availability cache when config changes
        self.availability_cache.invalidate_all().await;
        // The cached /collections body was built from the old config.
        self.collections_snapshot.invalidate().await;
        // Cached /locations responses were rendered from the old config (parameters,
        // levels, units, location definitions) and would be served for up to their TTL.
        self.location_cache.clear().await;

        Ok(())
    }
}

/// Collections served by handlers of their own, with no entry in the EDR config.
pub const BUILT_IN_COLLECTIONS: [&str; 2] = ["astro", "light-pollution"];

/// Every collection id this service answers for: the configured ones and the built-in ones.
/// What the metrics count per collection; anything else is "unknown".
pub fn known_collection_ids(config: &EdrConfig) -> Vec<String> {
    config
        .all_collections()
        .into_iter()
        .map(|collection| collection.id.clone())
        .chain(BUILT_IN_COLLECTIONS.iter().map(|id| id.to_string()))
        .collect()
}
