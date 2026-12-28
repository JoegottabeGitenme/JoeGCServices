//! Route tables of the two listeners (WX-043).
//!
//! The service binds two sockets:
//!
//! * the **public** listener (`--listen`, default `0.0.0.0:8080`) serves the OGC
//!   endpoints and the read-only JSON API. Nothing on it changes server state,
//!   triggers a render batch or exposes operator data;
//! * the **admin** listener (`ADMIN_BIND_ADDR`, default `127.0.0.1:8090`) serves
//!   everything else: every route that mutates state (cache clear, config
//!   reload, retention / sync / trail runs, ingest proxy), every route that
//!   starts expensive work on demand (validation runs) and the whole
//!   `/api/admin/*` operator surface.
//!
//! The admin routes are not registered on the public router at all, so a
//! request for one of them on the public port is an ordinary 404.

use axum::{
    routing::{get, post},
    Router,
};
use std::net::SocketAddr;

use crate::{admin, handlers};

/// Environment variable naming the socket of the admin listener.
pub const ADMIN_BIND_ADDR_ENV: &str = "ADMIN_BIND_ADDR";

/// Where the admin listener binds when `ADMIN_BIND_ADDR` is not set: loopback
/// only, so an unconfigured instance never exposes the admin surface.
pub const DEFAULT_ADMIN_BIND_ADDR: &str = "127.0.0.1:8090";

/// Environment variable with the comma-separated origins that may call the
/// admin listener cross-origin (local development: the dashboard on
/// `http://localhost:8000`). Empty / unset: no CORS headers are sent.
pub const ADMIN_CORS_ORIGINS_ENV: &str = "ADMIN_CORS_ORIGINS";

/// Every `(method, path)` served by the admin listener only. Kept as data so
/// the tests can prove that none of them is reachable on the public router.
pub const ADMIN_ROUTES: &[(&str, &str)] = &[
    // expensive on demand: self-requests, test renders, cache warming
    ("GET", "/api/validation/status"),
    ("POST", "/api/validation/run"),
    ("GET", "/api/validation/startup"),
    // mutating
    ("POST", "/api/tile-heatmap/clear"),
    ("POST", "/api/cache/clear"),
    ("POST", "/api/config/reload"),
    ("POST", "/api/config/reload/layers"),
    ("POST", "/admin/ingest"),
    ("POST", "/api/admin/cleanup/run"),
    ("POST", "/api/admin/sync/run"),
    ("POST", "/api/admin/trails/refresh"),
    // operator surface (catalog / bucket / config inspection)
    ("GET", "/api/admin/ingestion/status"),
    ("GET", "/api/admin/database/details"),
    ("GET", "/api/admin/database/datasets/gfs/TMP"),
    ("GET", "/api/admin/storage/tree"),
    ("GET", "/api/admin/ingestion/log"),
    ("GET", "/api/admin/config/models"),
    ("GET", "/api/admin/config/models/gfs"),
    ("GET", "/api/admin/config/full"),
    ("GET", "/api/admin/cleanup/status"),
    ("GET", "/api/admin/sync/status"),
    ("GET", "/api/admin/sync/preview"),
    ("GET", "/api/admin/ingestion/active"),
];

/// The socket of the admin listener: `ADMIN_BIND_ADDR` when set and not blank,
/// else [`DEFAULT_ADMIN_BIND_ADDR`]. A value that does not parse is an error
/// (the service must not silently fall back to another address).
pub fn admin_bind_addr(configured: Option<&str>) -> Result<SocketAddr, String> {
    let value = configured
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_ADMIN_BIND_ADDR);
    value.parse::<SocketAddr>().map_err(|e| {
        format!("{ADMIN_BIND_ADDR_ENV}={value:?} is not a socket address (ip:port): {e}")
    })
}

/// Origins allowed to call the admin listener cross-origin, from the value of
/// `ADMIN_CORS_ORIGINS`. Entries that are not valid header values are dropped.
pub fn admin_cors_origins(configured: Option<&str>) -> Vec<axum::http::HeaderValue> {
    configured
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty() && *o != "*")
        .filter_map(|o| axum::http::HeaderValue::from_str(o.trim_end_matches('/')).ok())
        .collect()
}

/// The map and tile routes: every request is bounded in time. (Only these:
/// admin and ingest calls may legitimately run for minutes.)
fn ogc_routes() -> Router {
    Router::new()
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
        ))
}

/// Routes of the public listener: OGC services and read-only API. No layers
/// other than the OGC request timeout; `main` adds state and middleware.
pub fn public_routes() -> Router {
    Router::new()
        .merge(ogc_routes())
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
        // Application metrics API
        .route("/api/metrics", get(handlers::api_metrics_handler))
        // Configuration API - shows optimization settings
        .route("/api/config", get(handlers::config_handler))
        // Cache listing (read-only)
        .route("/api/cache/list", get(handlers::cache_list_handler))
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
}

/// Routes of the admin listener (see [`ADMIN_ROUTES`]), plus `/health` so the
/// listener can be probed on its own.
pub fn admin_routes() -> Router {
    Router::new()
        .route("/health", get(handlers::health_handler))
        // Validation API: self-requests, test renders, cache warming
        .route(
            "/api/validation/status",
            get(handlers::validation_status_handler),
        )
        .route(
            "/api/validation/run",
            post(handlers::validation_run_handler),
        )
        .route(
            "/api/validation/startup",
            get(handlers::startup_validation_run_handler),
        )
        .route(
            "/api/tile-heatmap/clear",
            post(handlers::tile_heatmap_clear_handler),
        )
        .route("/api/cache/clear", post(handlers::cache_clear_handler))
        // Config reload endpoints (hot reload)
        .route("/api/config/reload", post(handlers::config_reload_handler))
        .route(
            "/api/config/reload/layers",
            post(handlers::config_reload_layers_handler),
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
        // Ingest proxy to the ingester service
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, http::StatusCode};
    use tower::ServiceExt;

    async fn status(app: &Router, method: &str, path: &str) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("X-Admin-Request", "1")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    /// WX-043: no admin / mutating route is served by the public router, with
    /// any method.
    #[tokio::test]
    async fn the_public_router_serves_no_admin_route() {
        let app = public_routes();
        for (method, path) in ADMIN_ROUTES {
            assert_eq!(
                status(&app, method, path).await,
                StatusCode::NOT_FOUND,
                "{method} {path} on the public router"
            );
            for other in ["GET", "POST", "PUT", "DELETE"] {
                assert_eq!(
                    status(&app, other, path).await,
                    StatusCode::NOT_FOUND,
                    "{other} {path} on the public router"
                );
            }
        }
        // prefixes, not just the registered paths
        for path in ["/api/admin", "/api/admin/", "/api/admin/x/y", "/admin"] {
            assert_eq!(status(&app, "GET", path).await, StatusCode::NOT_FOUND);
            assert_eq!(status(&app, "POST", path).await, StatusCode::NOT_FOUND);
        }
    }

    /// The public router has read-only methods only: a state-changing method on
    /// one of its paths is 405, never a handler.
    #[tokio::test]
    async fn the_public_router_is_read_only() {
        let app = public_routes();
        for path in [
            "/wms",
            "/wmts",
            "/wmts/rest/x",
            "/tiles/a/b/0/0/0",
            "/health",
            "/ready",
            "/metrics",
            "/api/forecast-times/gfs/TMP",
            "/api/parameters/gfs",
            "/api/ingestion/events",
            "/api/storage/stats",
            "/api/container/stats",
            "/api/grid-processor/stats",
            "/api/tile-heatmap",
            "/api/metrics",
            "/api/config",
            "/api/cache/list",
            "/api/docs",
            "/api/docs/openapi.yaml",
            "/api/docs/openapi.json",
        ] {
            for method in ["POST", "PUT", "PATCH", "DELETE"] {
                assert_eq!(
                    status(&app, method, path).await,
                    StatusCode::METHOD_NOT_ALLOWED,
                    "{method} {path}"
                );
            }
            // ... and the path is registered for GET (no state attached in this
            // test, so a matched handler fails its extractor with 500)
            assert_ne!(status(&app, "GET", path).await, StatusCode::NOT_FOUND);
            assert_ne!(
                status(&app, "GET", path).await,
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
    }

    /// Every admin route is registered on the admin router with its method, and
    /// the admin router serves none of the public OGC / API routes.
    #[tokio::test]
    async fn the_admin_router_serves_the_admin_routes_only() {
        let app = admin_routes();
        for (method, path) in ADMIN_ROUTES {
            let got = status(&app, method, path).await;
            assert_ne!(got, StatusCode::NOT_FOUND, "{method} {path}");
            assert_ne!(got, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        }
        for path in [
            "/wms",
            "/wmts",
            "/metrics",
            "/api/config",
            "/api/cache/list",
        ] {
            assert_eq!(status(&app, "GET", path).await, StatusCode::NOT_FOUND);
        }
    }

    /// The table above is complete: every `.route(` of `admin_routes` appears in
    /// it, and no path is registered on both routers (except `/health`).
    #[test]
    fn the_route_table_matches_the_routers() {
        let source = include_str!("routes.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let admin_at = code.find("pub fn admin_routes()").unwrap();
        let paths = |text: &str| -> Vec<String> {
            let compact: String = text.split_whitespace().collect();
            compact
                .split(".route(\"")
                .skip(1)
                .map(|rest| rest[..rest.find('"').unwrap()].to_string())
                .collect()
        };
        let public = paths(&code[..admin_at]);
        let admin = paths(&code[admin_at..]);
        assert_eq!(
            admin.len(),
            ADMIN_ROUTES.len() + 1,
            "table covers the router"
        );
        for path in &admin {
            if path != "/health" {
                assert!(!public.contains(path), "{path} is on both routers");
                let prefix = path.split("/:").next().unwrap();
                assert!(
                    ADMIN_ROUTES.iter().any(|(_, p)| p.starts_with(prefix)),
                    "{path} missing from ADMIN_ROUTES"
                );
            }
        }
        for path in &public {
            assert!(!path.starts_with("/api/admin") && !path.starts_with("/admin"));
        }
        // the public router registers GET handlers only
        let compact: String = code[..admin_at].split_whitespace().collect();
        assert!(
            !compact.contains("post("),
            "no POST route on the public router"
        );
    }

    #[test]
    fn admin_bind_address_defaults_to_loopback() {
        let default = admin_bind_addr(None).unwrap();
        assert!(default.ip().is_loopback());
        assert_eq!(default.port(), 8090);
        assert_eq!(admin_bind_addr(Some("  ")).unwrap(), default);
        assert_eq!(
            admin_bind_addr(Some("0.0.0.0:9000")).unwrap().to_string(),
            "0.0.0.0:9000"
        );
        assert!(admin_bind_addr(Some("localhost")).is_err());
        assert!(admin_bind_addr(Some("8090")).is_err());
    }

    #[test]
    fn admin_cors_is_closed_unless_origins_are_listed() {
        assert!(admin_cors_origins(None).is_empty());
        assert!(admin_cors_origins(Some(" ")).is_empty());
        // a wildcard would re-open the CSRF hole and is ignored
        assert!(admin_cors_origins(Some("*")).is_empty());
        let origins = admin_cors_origins(Some("http://localhost:8000/, https://ops.example"));
        assert_eq!(origins.len(), 2);
        assert_eq!(origins[0], "http://localhost:8000");
    }
}
