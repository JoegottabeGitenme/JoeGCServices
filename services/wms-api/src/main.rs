//! WMS/WMTS API service.
//!
//! HTTP server implementing OGC WMS 1.1.1/1.3.0 and WMTS 1.0.0 specifications.

use wms_api::{
    admin, admin_guard, chunk_warming, handlers, memory_pressure, startup_validation, state,
    warming,
};

use anyhow::Result;
use axum::{
    extract::Extension,
    routing::{get, post},
    Router,
};
use clap::Parser;
use std::{env, net::SocketAddr, sync::Arc};
use tower_http::{
    catch_panic::CatchPanicLayer, compression::CompressionLayer, cors::CorsLayer, trace::TraceLayer,
};
use tracing::{info, Level};
use tracing_subscriber::FmtSubscriber;

use state::AppState;

#[derive(Parser, Debug)]
#[command(name = "wms-api")]
#[command(about = "OGC WMS/WMTS API server")]
struct Args {
    /// Listen address
    #[arg(short, long, default_value = "0.0.0.0:8080")]
    listen: String,

    /// Log level
    #[arg(long, default_value = "info")]
    log_level: String,

    /// Number of tokio worker threads (default: number of CPU cores)
    #[arg(long)]
    worker_threads: Option<usize>,
}

fn main() -> Result<()> {
    // Silence HDF5's verbose stderr error messages before any NetCDF operations
    // This must be called early, before any HDF5/NetCDF libraries are initialized
    netcdf_parser::silence_hdf5_errors();

    // Load environment variables from .env file
    dotenvy::dotenv().ok();

    let args = Args::parse();

    // Build tokio runtime with configurable worker threads
    let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
    runtime_builder.enable_all();

    if let Some(threads) = args.worker_threads {
        info!("Configuring tokio runtime with {} worker threads", threads);
        runtime_builder.worker_threads(threads);
    } else {
        // Use environment variable if CLI arg not provided
        if let Ok(threads_str) = env::var("TOKIO_WORKER_THREADS") {
            if let Ok(threads) = threads_str.parse::<usize>() {
                info!(
                    "Configuring tokio runtime with {} worker threads (from env)",
                    threads
                );
                runtime_builder.worker_threads(threads);
            }
        }
    }

    let runtime = runtime_builder.build()?;
    runtime.block_on(async_main(args))?;
    Ok(())
}

async fn async_main(args: Args) -> Result<()> {
    // Initialize tracing
    let level = match args.log_level.to_lowercase().as_str() {
        "trace" => Level::TRACE,
        "debug" => Level::DEBUG,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    };

    let subscriber = FmtSubscriber::builder()
        .with_max_level(level)
        .json()
        .finish();

    tracing::subscriber::set_global_default(subscriber)?;

    // Initialize Prometheus metrics exporter
    // Latency buckets (milliseconds) for every `*_duration_ms` histogram, and seconds for
    // any `*_seconds` histogram; other histograms keep the default summary rendering.
    const DURATION_MS_BUCKETS: &[f64] = &[
        1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
    ];
    const DURATION_SECONDS_BUCKETS: &[f64] = &[
        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
    ];
    let prometheus_handle = metrics_exporter_prometheus::PrometheusBuilder::new()
        .set_buckets_for_metric(
            metrics_exporter_prometheus::Matcher::Suffix("_duration_ms".to_string()),
            DURATION_MS_BUCKETS,
        )
        .expect("valid duration_ms buckets")
        .set_buckets_for_metric(
            metrics_exporter_prometheus::Matcher::Suffix("_seconds".to_string()),
            DURATION_SECONDS_BUCKETS,
        )
        .expect("valid seconds buckets")
        .install_recorder()
        .expect("Failed to install Prometheus recorder");

    info!("Prometheus metrics exporter initialized");
    info!("Starting WMS/WMTS API server");

    // Initialize application state
    let state = Arc::new(AppState::new().await?);

    // Run database migrations
    info!("Running database migrations...");
    state.catalog.migrate().await?;
    info!("Database migrations completed successfully");

    // Validate layer configs against catalog
    // This ensures all parameters in the catalog have proper layer configs
    {
        let models = state.catalog.list_models().await.unwrap_or_default();
        let mut model_params = std::collections::HashMap::new();
        for model in &models {
            let params = state
                .catalog
                .list_parameters(model)
                .await
                .unwrap_or_default();
            model_params.insert(model.clone(), params);
        }

        if let Err(e) = state
            .layer_configs
            .read()
            .await
            .validate_catalog_coverage(&models, &model_params)
        {
            // Check if we should fail on missing configs (default: warn only)
            let strict_validation = env::var("STRICT_LAYER_VALIDATION")
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(false);

            if strict_validation {
                return Err(anyhow::anyhow!(
                    "Layer configuration validation failed:\n{}",
                    e
                ));
            } else {
                tracing::warn!("Layer configuration validation warning:\n{}", e);
            }
        } else {
            info!("Layer configuration validation passed");
        }
    }

    // Cache warming (Phase 7.D) is only CONFIGURED here. It is started after
    // the listener is bound (end of this function): warming renders hundreds
    // of tiles (341 per layer and hour at max_zoom 4), and while it ran before
    // `bind` the service answered nothing, /health included, so a slow warm-up
    // looked like a dead container to the orchestrator's health check.
    let startup_warmer = {
        let warming_config = warming::WarmingConfig {
            enabled: state.optimization_config.cache_warming_enabled,
            max_zoom: env::var("CACHE_WARMING_MAX_ZOOM")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(4),
            forecast_hours: env::var("CACHE_WARMING_HOURS")
                .ok()
                .and_then(|v| {
                    v.split(',')
                        .filter_map(|s| s.trim().parse::<u32>().ok())
                        .collect::<Vec<u32>>()
                        .into()
                })
                .unwrap_or_else(|| vec![0]),
            layers: env::var("CACHE_WARMING_LAYERS")
                .ok()
                .and_then(|v| {
                    v.split(';')
                        .filter_map(|pair| {
                            let parts: Vec<&str> = pair.split(':').collect();
                            if parts.len() == 2 {
                                Some(warming::WarmingLayer {
                                    name: parts[0].trim().to_string(),
                                    style: parts[1].trim().to_string(),
                                })
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<warming::WarmingLayer>>()
                        .into()
                })
                .unwrap_or_else(|| {
                    vec![warming::WarmingLayer {
                        name: "gfs_TMP".to_string(),
                        style: "temperature".to_string(),
                    }]
                }),
            concurrency: env::var("CACHE_WARMING_CONCURRENCY")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(10),
        };

        if warming_config.enabled {
            info!("Cache warming enabled - will start in the background once the listener is up");
            Some(warming::CacheWarmer::new(state.clone(), warming_config))
        } else {
            info!("Cache warming disabled (set ENABLE_CACHE_WARMING=true to enable)");
            None
        }
    };

    // Run startup validation to verify data ingestion and warm caches
    {
        let validation_config = startup_validation::StartupValidationConfig::from_env();

        if validation_config.enabled {
            info!("Running startup validation...");
            let validator =
                startup_validation::StartupValidator::new(state.clone(), validation_config.clone());
            let summary = validator.validate().await;

            // Log available models prominently
            if !summary.models_available.is_empty() {
                info!(
                    models = ?summary.models_available,
                    "Data available for models"
                );
            }

            if !summary.models_missing.is_empty() {
                info!(
                    models = ?summary.models_missing,
                    "No data for models (run ingestion scripts to populate)"
                );
            }

            // Check if we should fail on validation errors
            if validation_config.fail_on_error && summary.failed > 0 {
                return Err(anyhow::anyhow!(
                    "Startup validation failed: {} tests failed out of {}",
                    summary.failed,
                    summary.total_tests
                ));
            }
        } else {
            info!("Startup validation disabled (set ENABLE_STARTUP_VALIDATION=true to enable)");
        }
    }

    // NOTE: the data-retention and storage-sync background tasks used to be
    // spawned here. They now run in the **ingester** (see crates/retention).
    //
    // Keeping them here made retention depend on wms-api staying up. In Aug
    // 2026 a Redis outage stopped wms-api from starting, silently halting
    // retention for ~3 weeks until the disk filled and Postgres died. wms-api
    // still links the `retention` crate to serve its admin endpoints, but must
    // NOT run the background loops - doing so would double-delete.
    // See docs/incident-2026-08-disk-exhaustion.md.

    // Start chunk warming background task (proactive cache warming for GOES/observation data)
    {
        let config_dir = env::var("CONFIG_DIR").unwrap_or_else(|_| "/app/config".to_string());
        let chunk_warmer = Arc::new(chunk_warming::ChunkWarmer::new(state.clone(), &config_dir));

        // Store warmer in state for use by ingestion handler
        {
            let mut warmer_lock = state.chunk_warmer.write().await;
            *warmer_lock = Some(chunk_warmer.clone());
        }

        // Spawn background task
        let warmer_clone = chunk_warmer.clone();
        tokio::spawn(async move {
            warmer_clone.run_forever().await;
        });

        info!("Chunk warming background task started");
    }

    // Start memory pressure monitor background task
    if state.optimization_config.memory_pressure_enabled {
        let monitor = memory_pressure::MemoryPressureMonitor::new(state.clone());
        tokio::spawn(async move {
            monitor.run_forever().await;
        });
        info!("Memory pressure monitor started");
    } else {
        info!("Memory pressure monitoring disabled (set ENABLE_MEMORY_PRESSURE=true to enable)");
    }

    // Limits of the render pool, logged once at startup (RENDER_MAX_CONCURRENCY,
    // RENDER_MAX_QUEUE, OGC_REQUEST_TIMEOUT_SECS).
    wms_api::rendering::pool::RenderPool::global();
    info!(
        request_timeout = ?wms_api::rendering::pool::request_timeout(),
        "OGC request time limit"
    );

    // The map and tile routes: every request is bounded in time. (Only these:
    // admin and ingest calls may legitimately run for minutes.)
    let ogc_routes = Router::new()
        // WMS endpoints
        .route("/wms", get(handlers::wms_handler))
        .route("/wms/", get(handlers::wms_handler))
        // WMTS endpoints (KVP)
        .route("/wmts", get(handlers::wmts_kvp_handler))
        .route("/wmts/", get(handlers::wmts_kvp_handler))
        // WMTS RESTful endpoints
        .route("/wmts/rest/*path", get(handlers::wmts_rest_handler))
        // Simple tile endpoints (XYZ/TMS style for easy integration)
        .route(
            "/tiles/:layer/:style/:z/:x/:y",
            get(handlers::xyz_tile_handler),
        )
        .layer(axum::middleware::from_fn(
            handlers::common::ogc_request_timeout,
        ));

    // Build router
    let app = Router::new()
        .merge(ogc_routes)
        // Health check
        .route("/health", get(handlers::health_handler))
        .route("/ready", get(handlers::ready_handler))
        // Metrics
        .route("/metrics", get(handlers::metrics_handler))
        // API endpoints
        .route(
            "/api/forecast-times/:model/:parameter",
            get(handlers::forecast_times_handler),
        )
        .route("/api/parameters/:model", get(handlers::parameters_handler))
        // Ingestion events API
        .route(
            "/api/ingestion/events",
            get(handlers::ingestion_events_handler),
        )
        // Validation API
        .route(
            "/api/validation/status",
            get(handlers::validation_status_handler),
        )
        .route(
            "/api/validation/run",
            post(handlers::validation_run_handler),
        )
        // Startup validation API (test renders + cache warming)
        .route(
            "/api/validation/startup",
            get(handlers::startup_validation_run_handler),
        )
        // Storage stats API
        .route("/api/storage/stats", get(handlers::storage_stats_handler))
        // Container/pod resource stats API
        .route(
            "/api/container/stats",
            get(handlers::container_stats_handler),
        )
        // Grid processor stats API (Zarr chunk cache and processing)
        .route(
            "/api/grid-processor/stats",
            get(handlers::grid_processor_stats_handler),
        )
        // Tile request heatmap API (for geographic visualization)
        .route("/api/tile-heatmap", get(handlers::tile_heatmap_handler))
        .route(
            "/api/tile-heatmap/clear",
            post(handlers::tile_heatmap_clear_handler),
        )
        // Application metrics API
        .route("/api/metrics", get(handlers::api_metrics_handler))
        // Configuration API - shows optimization settings
        .route("/api/config", get(handlers::config_handler))
        // Cache API endpoints
        .route("/api/cache/list", get(handlers::cache_list_handler))
        .route("/api/cache/clear", post(handlers::cache_clear_handler))
        // Config reload endpoints (hot reload)
        .route("/api/config/reload", post(handlers::config_reload_handler))
        .route(
            "/api/config/reload/layers",
            post(handlers::config_reload_layers_handler),
        )
        // API Documentation (Swagger UI)
        .route("/api/docs", get(handlers::swagger_ui_handler))
        .route(
            "/api/docs/openapi.yaml",
            get(handlers::openapi_yaml_handler),
        )
        .route(
            "/api/docs/openapi.json",
            get(handlers::openapi_json_handler),
        )
        // Admin dashboard
        .route(
            "/api/admin/ingestion/status",
            get(admin::ingestion_status_handler),
        )
        .route(
            "/api/admin/database/details",
            get(admin::database_details_handler),
        )
        .route(
            "/api/admin/database/datasets/:model/:parameter",
            get(admin::database_datasets_handler),
        )
        .route("/api/admin/storage/tree", get(admin::storage_tree_handler))
        .route(
            "/api/admin/ingestion/log",
            get(admin::ingestion_log_handler),
        )
        .route("/api/admin/config/models", get(admin::list_models_handler))
        .route(
            "/api/admin/config/models/:id",
            get(admin::get_model_config_handler),
        )
        .route("/api/admin/config/full", get(admin::full_config_handler))
        // Ingest endpoint (called by downloader service)
        .route("/admin/ingest", post(admin::ingest_handler))
        // Cleanup/retention endpoints
        .route(
            "/api/admin/cleanup/status",
            get(admin::cleanup_status_handler),
        )
        .route("/api/admin/cleanup/run", post(admin::cleanup_run_handler))
        // Database/storage sync endpoints
        .route("/api/admin/sync/status", get(admin::sync_status_handler))
        .route("/api/admin/sync/preview", get(admin::sync_preview_handler))
        .route("/api/admin/sync/run", post(admin::sync_run_handler))
        // Trail sync (OSM/Overpass) manual trigger
        .route(
            "/api/admin/trails/refresh",
            post(admin::trails_refresh_handler),
        )
        // Ingestion tracking endpoint
        .route(
            "/api/admin/ingestion/active",
            get(admin::ingestion_active_handler),
        )
        // Layer extensions
        .layer(Extension(state))
        .layer(Extension(prometheus_handle))
        // A panic in a handler is a 500 response for that request (it used to
        // drop the connection without one). Inside the trace / CORS layers so
        // the 500 is logged and carries CORS headers.
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        // CSRF guard: inside CORS so preflights are answered first and 403s carry CORS headers
        .layer(axum::middleware::from_fn(admin_guard::require_admin_header))
        .layer(CorsLayer::permissive());

    // Parse listen address
    let addr: SocketAddr = args.listen.parse()?;
    info!(address = %addr, "Listening");

    // Start server
    let listener = tokio::net::TcpListener::bind(addr).await?;

    // The port is bound: connections (health checks first of all) are accepted
    // from here on. Warm the tile caches in the background now, not before.
    if let Some(warmer) = startup_warmer {
        tokio::spawn(async move {
            warmer.warm_startup().await;
        });
    }

    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    /// WX-058: a handler panic is answered with 500 by the layer `main` puts
    /// around the routes, and the next request is served normally.
    #[tokio::test]
    async fn a_handler_panic_is_a_500_response() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;
        use tower_http::catch_panic::CatchPanicLayer;

        async fn boom() -> &'static str {
            panic!("handler bug")
        }
        let app = Router::new()
            .route("/boom", get(boom))
            .route("/ok", get(|| async { "ok" }))
            .layer(CatchPanicLayer::new());
        let request = |path: &str| Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request("/boom")).await.unwrap();
        assert_eq!(response.status(), 500);
        let response = app.oneshot(request("/ok")).await.unwrap();
        assert_eq!(response.status(), 200);

        // ... and `main` installs it, inside the trace layer
        let source = include_str!("main.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let panic_layer = code
            .find(".layer(CatchPanicLayer::new())")
            .expect("installed");
        let trace_layer = code.find(".layer(TraceLayer::new_for_http())").unwrap();
        assert!(panic_layer < trace_layer);
        assert!(code.contains("handlers::common::ogc_request_timeout"));
    }

    /// WX-054: startup cache warming must not hold up the listener. It is
    /// spawned after `TcpListener::bind`, never awaited on the way there.
    #[test]
    fn cache_warming_starts_after_the_listener_is_bound() {
        let source = include_str!("main.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let bind = code.find("TcpListener::bind(addr)").expect("bind");
        let serve = code.find("axum::serve(listener").expect("serve");
        let warm_calls: Vec<usize> = code
            .match_indices(".warm_startup()")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(warm_calls.len(), 1, "one place starts warming");
        let warm = warm_calls[0];
        assert!(
            bind < warm && warm < serve,
            "warming starts between bind and serve"
        );
        // ... inside a spawned task, so `serve` is reached immediately
        let spawn = code[bind..warm].rfind("tokio::spawn(").expect("spawned");
        assert!(!code[bind + spawn..warm].contains("});"));
    }
}
