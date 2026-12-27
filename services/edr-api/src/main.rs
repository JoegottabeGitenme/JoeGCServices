//! EDR API Server
//!
//! OGC API - Environmental Data Retrieval implementation for weather data.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::header::HeaderName;
use axum::{routing::get, Extension, Router};
use clap::Parser;
use metrics_exporter_prometheus::PrometheusBuilder;
use tower_http::{
    catch_panic::CatchPanicLayer,
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};

use edr_api::handlers;
use edr_api::state::AppState;

/// EDR API Server
#[derive(Parser, Debug)]
#[command(name = "edr-api")]
#[command(about = "OGC API - Environmental Data Retrieval server for weather data")]
struct Args {
    /// Listen address
    #[arg(short, long, default_value = "0.0.0.0:8083", env = "EDR_LISTEN_ADDR")]
    listen: String,

    /// Log level
    #[arg(long, default_value = "info", env = "RUST_LOG")]
    log_level: String,

    /// Number of worker threads
    #[arg(long, env = "EDR_WORKER_THREADS")]
    worker_threads: Option<usize>,
}

fn main() {
    // Load .env file if present
    dotenvy::dotenv().ok();

    let args = Args::parse();

    // Build runtime with configured threads
    let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
    runtime_builder.enable_all();

    if let Some(threads) = args.worker_threads {
        runtime_builder.worker_threads(threads);
    }

    let runtime = runtime_builder
        .build()
        .expect("Failed to create Tokio runtime");

    runtime.block_on(async move {
        run_server(args).await;
    });
}

async fn run_server(args: Args) {
    // Initialize tracing
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level));

    fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_level(true)
        .json()
        .init();

    // the OpenAPI document as JSON is built once; fail here, not on the first request
    handlers::api::init();

    info!("Starting EDR API server");

    // Initialize Prometheus metrics recorder
    let prometheus_handle = PrometheusBuilder::new()
        .install_recorder()
        .expect("Failed to install Prometheus recorder");

    info!("Prometheus metrics recorder initialized");

    // Initialize application state
    let state = match AppState::new().await {
        Ok(state) => Arc::new(state),
        Err(e) => {
            tracing::error!("Failed to initialize application state: {}", e);
            std::process::exit(1);
        }
    };

    // Warm the /collections snapshot in the background so the first real request
    // is already fast. The listing is slow (~575 queries); it must not delay startup.
    {
        let warm_state = Arc::clone(&state);
        tokio::spawn(async move {
            let builder_state = Arc::clone(&warm_state);
            let ok = warm_state
                .collections_snapshot
                .refresh(move || async move {
                    handlers::collections::build_collections_list_json(&builder_state).await
                })
                .await;
            if !ok {
                tracing::warn!(
                    "Initial /collections snapshot failed; the first request will build it"
                );
            }
        });
    }

    // Export trail-conditions freshness (see freshness.rs for why these are
    // timestamps, not ages) so a silently-stalled worker is visible.
    edr_api::freshness::spawn(state.clone());

    // Build router
    let app = Router::new()
        // Landing page
        .route("/edr", get(handlers::landing::landing_handler))
        .route("/edr/", get(handlers::landing::landing_handler))
        // JSON metrics endpoint (for admin dashboard)
        .route("/api/metrics", get(handlers::health::json_metrics_handler))
        // Query heatmap endpoint (for geographic visualization)
        .route(
            "/api/metrics/heatmap",
            get(handlers::health::heatmap_handler),
        )
        // API definition (OpenAPI) - with trailing slash support
        .route("/edr/api", get(handlers::api::api_handler))
        .route("/edr/api/", get(handlers::api::api_handler))
        .route("/edr/api.html", get(handlers::api::api_html_handler))
        // Conformance (with and without trailing slash for OGC compliance)
        .route(
            "/edr/conformance",
            get(handlers::conformance::conformance_handler),
        )
        .route(
            "/edr/conformance/",
            get(handlers::conformance::conformance_handler),
        )
        // Global locations (merged view of all known locations)
        .route(
            "/edr/locations",
            get(handlers::locations::global_locations_list_handler),
        )
        .route(
            "/edr/locations/",
            get(handlers::locations::global_locations_list_handler),
        )
        .route(
            "/edr/locations/:location_id",
            get(handlers::locations::global_location_data_handler),
        )
        // Collections (with trailing slash support)
        .route(
            "/edr/collections",
            get(handlers::collections::list_collections_handler),
        )
        .route(
            "/edr/collections/",
            get(handlers::collections::list_collections_handler),
        )
        .route(
            "/edr/collections/:collection_id",
            get(handlers::collections::get_collection_handler),
        )
        // Instances
        .route(
            "/edr/collections/:collection_id/instances",
            get(handlers::instances::list_instances_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id",
            get(handlers::instances::get_instance_handler),
        )
        // Position query
        .route(
            "/edr/collections/:collection_id/position",
            get(handlers::nws_alerts::position_route),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/position",
            get(handlers::position::instance_position_handler),
        )
        // Area query
        .route(
            "/edr/collections/:collection_id/area",
            get(handlers::nws_alerts::area_route),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/area",
            get(handlers::area::instance_area_handler),
        )
        // Radius query
        .route(
            "/edr/collections/:collection_id/radius",
            get(handlers::nws_alerts::radius_route),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/radius",
            get(handlers::radius::instance_radius_handler),
        )
        // Items query (OGC-Features-style GeoJSON; feature collections --
        // storm events or linear features, dispatched by observation_source)
        .route(
            "/edr/collections/:collection_id/items",
            get(handlers::nws_alerts::items_route),
        )
        // One item by id (nws-alerts: ids are URNs like urn:oid:2.49.0.1.840.0.<hash>;
        // raw or %3A-encoded both work). `/items/:id/conditions` below is longer, so no clash.
        .route(
            "/edr/collections/:collection_id/items/:feature_id",
            get(handlers::nws_alerts::item_route_handler),
        )
        // Per-trail forecast conditions timeseries (linear_features only;
        // Session 14). Distinct from `?conditions=latest` on /items, which
        // only ever returns one row -- this returns the full analysis +
        // forecast-hour series from trail-physics' most recent run.
        .route(
            "/edr/collections/:collection_id/items/:feature_id/conditions",
            get(handlers::linear_features::trail_conditions_timeseries_handler),
        )
        // Batch form of the above: the series for many trails in one request
        // (`?ids=a,b,c`, at most 500), instead of one call per segment.
        .route(
            "/edr/collections/:collection_id/conditions",
            get(handlers::linear_features::trail_conditions_batch_handler),
        )
        // County aggregate (custom EDR-adjacent endpoint; storm-event feature collections)
        .route(
            "/edr/collections/:collection_id/counties",
            get(handlers::storm_events::storm_counties_handler),
        )
        // Per-county individual events (cache-optimised; ETag'd; year filter optional)
        .route(
            "/edr/collections/:collection_id/counties/:fips",
            get(handlers::storm_events::storm_county_events_handler),
        )
        // Trajectory query
        .route(
            "/edr/collections/:collection_id/trajectory",
            get(handlers::trajectory::trajectory_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/trajectory",
            get(handlers::trajectory::instance_trajectory_handler),
        )
        // Corridor query
        .route(
            "/edr/collections/:collection_id/corridor",
            get(handlers::corridor::corridor_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/corridor",
            get(handlers::corridor::instance_corridor_handler),
        )
        // Cube query
        .route(
            "/edr/collections/:collection_id/cube",
            get(handlers::cube::cube_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/cube",
            get(handlers::cube::instance_cube_handler),
        )
        // Astro collection (computed data - no instances)
        .route(
            "/edr/collections/astro/position",
            get(handlers::astro::position_handler),
        )
        // Light pollution collection (VIIRS data with Bortle scale)
        // Note: Collection ID is viirs-light-pollution (matches config/edr/viirs.yaml)
        // The /edr/light-pollution route is a convenience shortcut
        .route(
            "/edr/light-pollution",
            get(handlers::light_pollution::position_handler),
        )
        .route(
            "/edr/collections/viirs-light-pollution/position",
            get(handlers::light_pollution::position_handler),
        )
        .route(
            "/edr/collections/viirs-light-pollution/area",
            get(handlers::light_pollution::area_handler),
        )
        // Locations query
        .route(
            "/edr/collections/:collection_id/locations",
            get(handlers::locations::locations_list_handler),
        )
        .route(
            "/edr/collections/:collection_id/locations/:location_id",
            get(handlers::locations::location_query_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/locations",
            get(handlers::locations::instance_locations_list_handler),
        )
        .route(
            "/edr/collections/:collection_id/instances/:instance_id/locations/:location_id",
            get(handlers::locations::instance_location_query_handler),
        )
        // Health and metrics
        .route("/health", get(handlers::health::health_handler))
        .route("/ready", get(handlers::health::ready_handler))
        .route("/metrics", get(handlers::health::metrics_handler))
        // Catalog check (for coverage validation)
        .route(
            "/edr/catalog-check",
            get(handlers::catalog_check::catalog_check_handler),
        )
        // Every error is a JSON exception with `code` and `description`: extractor rejections
        // (text/plain), unknown routes and wrong methods (empty) included (WX-081) ...
        .layer(axum::middleware::map_response(
            edr_api::error_json::json_errors,
        ))
        // ... and a handler that panics is a JSON 500, not a dropped connection (WX-082).
        .layer(CatchPanicLayer::custom(edr_api::error_json::panic_response))
        // Middleware
        .layer(Extension(state))
        .layer(Extension(prometheus_handle))
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any)
                .expose_headers([
                    // Standard headers
                    HeaderName::from_static("cache-control"),
                    HeaderName::from_static("content-type"),
                    HeaderName::from_static("etag"),
                    HeaderName::from_static("x-cache"),
                    // The seconds a CDN has held the answer. (Not the time it sat in the
                    // browser's own cache, so clients age data from the body's timestamps.)
                    HeaderName::from_static("age"),
                    // Custom EDR PNG headers for frontend consumption
                    HeaderName::from_static("x-edr-parameter"),
                    HeaderName::from_static("x-edr-units"),
                    HeaderName::from_static("x-edr-min"),
                    HeaderName::from_static("x-edr-max"),
                    HeaderName::from_static("x-edr-encoding"),
                    HeaderName::from_static("x-edr-bbox"),
                    HeaderName::from_static("x-edr-width"),
                    HeaderName::from_static("x-edr-height"),
                    HeaderName::from_static("x-edr-valid-time"),
                    HeaderName::from_static("x-edr-reference-time"),
                ]),
        );

    // Parse listen address
    let addr: SocketAddr = args.listen.parse().expect("Invalid listen address");

    info!("EDR API listening on {}", addr);

    // Start server
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to bind");
    axum::serve(listener, app).await.expect("Server failed");
}
