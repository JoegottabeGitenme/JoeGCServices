//! Admin dashboard API endpoints.
//!
//! Provides endpoints for monitoring and managing the WMS/ingestion system.
//!
//! Note: Ingestion is handled by the separate `ingester` service. The `/admin/ingest`
//! endpoint proxies requests to the ingester service.

use axum::{
    extract::{Extension, Path, Query},
    http::StatusCode,
    response::{IntoResponse, Json},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::state::AppState;

// ============================================================================
// Response Types
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct IngestionStatusResponse {
    pub models: Vec<ModelStatus>,
    pub catalog_summary: CatalogSummary,
    pub system_info: SystemInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub id: String,
    pub name: String,
    pub status: String,
    pub enabled: bool,
    pub last_ingest: Option<String>,
    pub total_files: u64,
    pub parameters: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogSummary {
    pub total_datasets: u64,
    pub total_parameters: u64,
    /// Total size across all storage (raw + shredded)
    pub total_size_bytes: u64,
    /// Size of raw ingested files (raw/ prefix in MinIO)
    pub raw_size_bytes: u64,
    /// Size of shredded/processed files (shredded/ prefix in MinIO)
    pub shredded_size_bytes: u64,
    /// Number of raw files
    pub raw_object_count: u64,
    /// Number of shredded files
    pub shredded_object_count: u64,
    pub models: Vec<ModelCatalogInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelCatalogInfo {
    pub model: String,
    pub parameter_count: u64,
    pub dataset_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemInfo {
    pub cache_enabled: bool,
    pub rendering_workers: usize,
    pub uptime_seconds: u64,
    pub cpu_cores: usize,
    pub worker_threads: usize,
}

// Database details response types
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseDetailsResponse {
    pub models: Vec<ModelDetail>,
    pub total_datasets: u64,
    pub total_parameters: u64,
    pub total_size_bytes: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelDetail {
    pub model: String,
    pub parameter_count: u64,
    pub dataset_count: u64,
    pub total_size_bytes: u64,
    pub parameters: Vec<ParameterDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParameterDetail {
    pub parameter: String,
    pub count: u64,
    pub oldest: Option<String>,
    pub newest: Option<String>,
    pub total_size_bytes: u64,
}

// Dataset info response for drill-down
#[derive(Debug, Clone, Serialize)]
pub struct DatasetInfoResponse {
    pub model: String,
    pub parameter: String,
    pub level: String,
    pub reference_time: String,
    pub forecast_hour: u32,
    pub valid_time: String,
    pub storage_path: String,
    pub file_size: u64,
}

// Storage tree response types
#[derive(Debug, Clone, Serialize)]
pub struct StorageTreeResponse {
    pub nodes: Vec<StorageTreeNode>,
    pub total_size: u64,
    pub total_objects: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageTreeNode {
    pub name: String,
    pub path: String,
    pub node_type: String, // "file" or "directory"
    pub size: u64,
    pub children: Option<Vec<StorageTreeNode>>,
    pub file_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelConfigResponse {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: SourceInfo,
    pub grid: GridInfo,
    pub schedule: ScheduleInfo,
    pub parameters: Vec<ParameterInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    pub source_type: String,
    pub bucket: Option<String>,
    pub region: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GridInfo {
    pub projection: String,
    pub resolution: Option<String>,
    pub bbox: Option<BBoxInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BBoxInfo {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleInfo {
    pub cycles: Vec<u8>,
    pub poll_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParameterInfo {
    pub name: String,
    pub description: String,
    pub levels: Vec<String>,
    pub style: String,
    pub units: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelsListResponse {
    pub models: Vec<ModelSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelSummary {
    pub id: String,
    pub name: String,
    pub model_type: String,
    pub source_type: String,
    pub projection: String,
    pub parameter_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelConfigYamlResponse {
    pub id: String,
    pub yaml: String,
}

// ============================================================================
// Ingestion Log Types
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct IngestionLogResponse {
    pub entries: Vec<IngestionLogEntry>,
    pub total_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct IngestionLogEntry {
    pub timestamp: String,
    pub model: String,
    pub parameter: String,
    pub level: String,
    pub reference_time: String,
    pub forecast_hour: u32,
    pub file_size: u64,
    pub storage_path: String,
}

#[derive(Debug, Deserialize)]
pub struct IngestionLogQuery {
    pub limit: Option<usize>,
    pub model: Option<String>,
}

// ============================================================================
// Ingest Request/Response Types
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct IngestRequest {
    /// Path to the file to ingest (local filesystem path accessible to wms-api)
    pub file_path: String,
    /// Original source URL (for tracking)
    #[serde(default)]
    pub source_url: Option<String>,
    /// Model name override (if not auto-detected from filename)
    #[serde(default)]
    pub model: Option<String>,
    /// Forecast hour override (if not auto-detected from filename)
    #[serde(default)]
    pub forecast_hour: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestResponse {
    pub success: bool,
    pub message: String,
    pub datasets_registered: usize,
    pub model: Option<String>,
    pub reference_time: Option<String>,
    pub parameters: Vec<String>,
}

// ============================================================================
// Handlers
// ============================================================================

/// GET /admin/ingestion/status - Get overall ingestion status
pub async fn ingestion_status_handler(
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    info!("Admin: Getting ingestion status");

    let catalog = &state.catalog;

    // Get aggregated model stats directly from database
    let model_stats = catalog.get_model_stats().await.unwrap_or_default();

    // Convert to API response format
    let mut models: Vec<ModelStatus> = model_stats
        .iter()
        .map(|s| ModelStatus {
            id: s.model.clone(),
            name: format!("{} Model", s.model.to_uppercase()),
            status: "active".to_string(),
            enabled: true,
            last_ingest: s
                .last_ingest
                .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
            total_files: s.dataset_count,
            parameters: s.parameters.clone(),
        })
        .collect();

    // Sort models by name for consistent ordering
    models.sort_by(|a, b| a.id.cmp(&b.id));

    // Get detailed storage stats from MinIO (raw vs shredded breakdown)
    let storage_stats = state.storage.detailed_stats().await.unwrap_or_else(|e| {
        warn!(error = %e, "Failed to get detailed storage stats, using defaults");
        storage::DetailedStorageStats {
            raw_size_bytes: 0,
            raw_object_count: 0,
            shredded_size_bytes: 0,
            shredded_object_count: 0,
            total_size_bytes: 0,
            total_object_count: 0,
            bucket: "unknown".to_string(),
        }
    });

    // Calculate totals from model stats
    let total_datasets: u64 = model_stats.iter().map(|s| s.dataset_count).sum();
    let total_parameters: u64 = model_stats.iter().map(|s| s.parameter_count).sum();

    let catalog_summary = CatalogSummary {
        total_datasets,
        total_parameters,
        total_size_bytes: storage_stats.total_size_bytes,
        raw_size_bytes: storage_stats.raw_size_bytes,
        shredded_size_bytes: storage_stats.shredded_size_bytes,
        raw_object_count: storage_stats.raw_object_count,
        shredded_object_count: storage_stats.shredded_object_count,
        models: models
            .iter()
            .map(|m| ModelCatalogInfo {
                model: m.id.clone(),
                parameter_count: m.parameters.len() as u64,
                dataset_count: m.total_files,
            })
            .collect(),
    };

    let cpu_cores = num_cpus::get();
    let system_info = SystemInfo {
        cache_enabled: true,
        rendering_workers: cpu_cores,
        uptime_seconds: 0, // TODO: track actual uptime
        cpu_cores,
        worker_threads: cpu_cores, // Default to CPU cores
    };

    let response = IngestionStatusResponse {
        models,
        catalog_summary,
        system_info,
    };

    Json(response)
}

/// GET /admin/database/details - Get detailed database ingestion stats
/// Returns per-parameter statistics including counts and time ranges
pub async fn database_details_handler(
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    info!("Admin: Getting detailed database stats");

    let catalog = &state.catalog;

    // Get detailed per-parameter stats
    let param_stats = match catalog.get_detailed_parameter_stats().await {
        Ok(stats) => {
            info!("Got {} parameter stats from database", stats.len());
            stats
        }
        Err(e) => {
            error!("Failed to get detailed parameter stats: {}", e);
            Vec::new()
        }
    };

    // Group by model for the response
    let mut models_map: std::collections::HashMap<String, Vec<ParameterDetail>> =
        std::collections::HashMap::new();

    for stat in &param_stats {
        models_map
            .entry(stat.model.clone())
            .or_default()
            .push(ParameterDetail {
                parameter: stat.parameter.clone(),
                count: stat.count,
                oldest: stat.oldest.map(|t| t.to_rfc3339()),
                newest: stat.newest.map(|t| t.to_rfc3339()),
                total_size_bytes: stat.total_size_bytes,
            });
    }

    // Convert to sorted list
    let mut models: Vec<ModelDetail> = models_map
        .into_iter()
        .map(|(model, parameters)| {
            let total_datasets: u64 = parameters.iter().map(|p| p.count).sum();
            let total_size: u64 = parameters.iter().map(|p| p.total_size_bytes).sum();
            ModelDetail {
                model,
                parameter_count: parameters.len() as u64,
                dataset_count: total_datasets,
                total_size_bytes: total_size,
                parameters,
            }
        })
        .collect();

    models.sort_by(|a, b| a.model.cmp(&b.model));

    // Get database-level totals
    let total_datasets: u64 = param_stats.iter().map(|s| s.count).sum();
    let total_size: u64 = param_stats.iter().map(|s| s.total_size_bytes).sum();

    Json(DatabaseDetailsResponse {
        models,
        total_datasets,
        total_parameters: param_stats.len() as u64,
        total_size_bytes: total_size,
        updated_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// GET /admin/database/datasets/:model/:parameter - Get all datasets for a parameter
pub async fn database_datasets_handler(
    Extension(state): Extension<Arc<AppState>>,
    Path((model, parameter)): Path<(String, String)>,
) -> impl IntoResponse {
    info!("Admin: Getting datasets for {}/{}", model, parameter);

    let catalog = &state.catalog;

    match catalog.get_datasets_for_parameter(&model, &parameter).await {
        Ok(datasets) => {
            let response: Vec<DatasetInfoResponse> = datasets
                .into_iter()
                .map(|d| DatasetInfoResponse {
                    model: d.model,
                    parameter: d.parameter,
                    level: d.level,
                    reference_time: d.reference_time.to_rfc3339(),
                    forecast_hour: d.forecast_hour,
                    valid_time: d.valid_time.to_rfc3339(),
                    storage_path: d.storage_path,
                    file_size: d.file_size,
                })
                .collect();
            Json(response).into_response()
        }
        Err(e) => {
            error!("Failed to get datasets: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get datasets: {}", e),
            )
                .into_response()
        }
    }
}

/// GET /admin/storage/tree - Get MinIO storage as a tree structure
pub async fn storage_tree_handler(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Getting storage tree");

    // List all objects with sizes in MinIO
    let all_objects = match state.storage.list_with_sizes("").await {
        Ok(paths) => paths,
        Err(e) => {
            error!("Failed to list storage: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to list storage: {}", e),
            )
                .into_response();
        }
    };

    // Build tree structure from paths
    let tree = build_storage_tree(&all_objects);

    Json(tree).into_response()
}

/// Build a tree structure from flat list of paths with sizes
fn build_storage_tree(objects: &[(String, u64)]) -> StorageTreeResponse {
    use std::collections::HashMap;

    // First pass: collect all directories and files
    let mut dir_sizes: HashMap<String, (u64, u64)> = HashMap::new(); // path -> (size, count)
    let mut files: Vec<(String, String, u64)> = Vec::new(); // (dir_path, filename, size)

    let mut total_size: u64 = 0;
    let mut total_objects: u64 = 0;

    for (path, file_size) in objects {
        total_size += file_size;
        total_objects += 1;

        let parts: Vec<&str> = path.split('/').collect();
        if parts.is_empty() {
            continue;
        }

        // Track file
        if parts.len() >= 2 {
            let dir_path = parts[..parts.len() - 1].join("/");
            let filename = parts[parts.len() - 1].to_string();
            files.push((dir_path, filename, *file_size));
        } else {
            files.push(("".to_string(), parts[0].to_string(), *file_size));
        }

        // Accumulate sizes for all parent directories
        let mut current = String::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                current.push('/');
            }
            current.push_str(part);

            // Only track directories (not the file itself)
            if i < parts.len() - 1 {
                let entry = dir_sizes.entry(current.clone()).or_insert((0, 0));
                entry.0 += file_size;
                entry.1 += 1;
            }
        }
    }

    // Build tree structure
    fn build_node(
        path: &str,
        name: &str,
        dir_sizes: &HashMap<String, (u64, u64)>,
        files: &[(String, String, u64)],
    ) -> StorageTreeNode {
        let (size, file_count) = dir_sizes.get(path).copied().unwrap_or((0, 0));

        // Get immediate children
        let mut children: Vec<StorageTreeNode> = Vec::new();

        // Add subdirectories
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{}/", path)
        };
        let mut seen_subdirs: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (dir_path, _) in dir_sizes.iter() {
            if dir_path.starts_with(&prefix) {
                let remainder = &dir_path[prefix.len()..];
                if let Some(subdir) = remainder.split('/').next() {
                    if !subdir.is_empty() && seen_subdirs.insert(subdir.to_string()) {
                        let child_path = if path.is_empty() {
                            subdir.to_string()
                        } else {
                            format!("{}/{}", path, subdir)
                        };
                        children.push(build_node(&child_path, subdir, dir_sizes, files));
                    }
                }
            }
        }

        // Add files in this directory
        for (file_dir, filename, fsize) in files {
            if file_dir == path {
                children.push(StorageTreeNode {
                    name: filename.clone(),
                    path: if path.is_empty() {
                        filename.clone()
                    } else {
                        format!("{}/{}", path, filename)
                    },
                    node_type: "file".to_string(),
                    size: *fsize,
                    children: None,
                    file_count: 1,
                });
            }
        }

        // Sort: directories first, then files, alphabetically
        children.sort_by(|a, b| match (&a.node_type[..], &b.node_type[..]) {
            ("directory", "file") => std::cmp::Ordering::Less,
            ("file", "directory") => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        });

        StorageTreeNode {
            name: name.to_string(),
            path: path.to_string(),
            node_type: "directory".to_string(),
            size,
            children: Some(children),
            file_count,
        }
    }

    // Build root nodes
    let mut root_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (dir_path, _) in &dir_sizes {
        if let Some(root) = dir_path.split('/').next() {
            root_names.insert(root.to_string());
        }
    }

    let mut nodes: Vec<StorageTreeNode> = root_names
        .into_iter()
        .map(|name| build_node(&name, &name, &dir_sizes, &files))
        .collect();

    nodes.sort_by(|a, b| a.name.cmp(&b.name));

    StorageTreeResponse {
        nodes,
        total_size,
        total_objects,
        updated_at: chrono::Utc::now().to_rfc3339(),
    }
}

/// GET /admin/config/models - List all model configurations
pub async fn list_models_handler(Extension(_state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Listing model configurations");

    // Try to load model configs from YAML
    match load_model_summaries_from_yaml().await {
        Ok(models) => Json(ModelsListResponse { models }).into_response(),
        Err(e) => {
            warn!("Failed to load model configs: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load configs: {}", e),
            )
                .into_response()
        }
    }
}

/// GET /admin/config/models/:id - Get specific model configuration (returns raw YAML)
pub async fn get_model_config_handler(
    Extension(_state): Extension<Arc<AppState>>,
    Path(model_id): Path<String>,
) -> impl IntoResponse {
    info!("Admin: Getting config for model: {}", model_id);

    match load_model_yaml(&model_id).await {
        Ok(Some(yaml)) => Json(ModelConfigYamlResponse { id: model_id, yaml }).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            format!("Model '{}' not found", model_id),
        )
            .into_response(),
        Err(e) => {
            warn!("Failed to load model config: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load config: {}", e),
            )
                .into_response()
        }
    }
}

/// GET /admin/ingestion/log - Get recent ingestion activity
pub async fn ingestion_log_handler(
    Extension(state): Extension<Arc<AppState>>,
    Query(params): Query<IngestionLogQuery>,
) -> impl IntoResponse {
    info!("Admin: Getting ingestion log");

    let limit = params.limit.unwrap_or(50).min(500);
    let catalog = &state.catalog;

    // Get recent ingestions (last 60 minutes by default)
    match catalog.get_recent_ingestions(60).await {
        Ok(datasets) => {
            let mut entries: Vec<IngestionLogEntry> = datasets
                .into_iter()
                .filter(|d| {
                    // Filter by model if specified
                    params.model.as_ref().is_none_or(|m| &d.model == m)
                })
                .take(limit)
                .map(|d| IngestionLogEntry {
                    timestamp: d.reference_time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
                    model: d.model,
                    parameter: d.parameter,
                    level: d.level,
                    reference_time: d.reference_time.format("%Y-%m-%d %H:%M UTC").to_string(),
                    forecast_hour: d.forecast_hour,
                    file_size: d.file_size,
                    storage_path: d.storage_path,
                })
                .collect();

            // Sort by timestamp descending (most recent first)
            entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));

            let total_count = entries.len();
            Json(IngestionLogResponse {
                entries,
                total_count,
            })
            .into_response()
        }
        Err(e) => {
            warn!("Failed to get ingestion log: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get log: {}", e),
            )
                .into_response()
        }
    }
}

/// GET /api/admin/ingestion/active - Get currently active and recent ingestions
///
/// Proxies to the ingester service's /status endpoint.
pub async fn ingestion_active_handler(
    Extension(_state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    info!("Admin: Getting active ingestion status from ingester service");

    // Get ingester URL from environment
    let ingester_url =
        std::env::var("INGESTER_URL").unwrap_or_else(|_| "http://ingester:8082".to_string());

    let client = reqwest::Client::new();

    match client.get(format!("{}/status", ingester_url)).send().await {
        Ok(response) => match response.json::<serde_json::Value>().await {
            Ok(status) => Json(status).into_response(),
            Err(e) => {
                warn!(error = %e, "Failed to parse ingester status response");
                Json(serde_json::json!({
                    "active": [],
                    "recent": [],
                    "total_completed": 0,
                    "error": format!("Failed to parse response: {}", e)
                }))
                .into_response()
            }
        },
        Err(e) => {
            warn!(error = %e, "Failed to connect to ingester service for status");
            Json(serde_json::json!({
                "active": [],
                "recent": [],
                "total_completed": 0,
                "error": format!("Ingester service unavailable: {}", e)
            }))
            .into_response()
        }
    }
}

/// POST /admin/ingest - Proxy ingestion request to ingester service
///
/// This endpoint is called by the downloader service after successfully
/// downloading a weather data file. It proxies the request to the dedicated
/// ingester service which handles GRIB2/NetCDF parsing, Zarr conversion,
/// and catalog registration.
pub async fn ingest_handler(
    Extension(state): Extension<Arc<AppState>>,
    Json(payload): Json<IngestRequest>,
) -> impl IntoResponse {
    info!(
        file_path = %payload.file_path,
        source_url = ?payload.source_url,
        model = ?payload.model,
        "Admin: Proxying ingestion request to ingester service"
    );

    // Get ingester URL from environment (default to docker-compose service name)
    let ingester_url =
        std::env::var("INGESTER_URL").unwrap_or_else(|_| "http://ingester:8082".to_string());

    let client = reqwest::Client::new();

    match client
        .post(format!("{}/ingest", ingester_url))
        .json(&payload)
        .send()
        .await
    {
        Ok(response) => {
            let status = response.status();
            match response.json::<IngestResponse>().await {
                Ok(ingest_response) => {
                    if status.is_success() && ingest_response.success {
                        // Invalidate capabilities cache when new data is ingested
                        state.capabilities_cache.invalidate().await;
                        tracing::debug!(
                            "Invalidated capabilities cache after successful ingestion"
                        );
                    }
                    if status.is_success() {
                        (StatusCode::OK, Json(ingest_response)).into_response()
                    } else {
                        (
                            StatusCode::from_u16(status.as_u16())
                                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                            Json(ingest_response),
                        )
                            .into_response()
                    }
                }
                Err(e) => {
                    error!(error = %e, "Failed to parse ingester response");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(IngestResponse {
                            success: false,
                            message: format!("Failed to parse ingester response: {}", e),
                            datasets_registered: 0,
                            model: None,
                            reference_time: None,
                            parameters: vec![],
                        }),
                    )
                        .into_response()
                }
            }
        }
        Err(e) => {
            error!(error = %e, ingester_url = %ingester_url, "Failed to connect to ingester service");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(IngestResponse {
                    success: false,
                    message: format!("Ingester service unavailable: {}", e),
                    datasets_registered: 0,
                    model: None,
                    reference_time: None,
                    parameters: vec![],
                }),
            )
                .into_response()
        }
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Load summary info for all models from YAML files
async fn load_model_summaries_from_yaml() -> anyhow::Result<Vec<ModelSummary>> {
    use std::fs;
    use std::path::Path;

    let models_dir = Path::new("config/models");
    if !models_dir.exists() {
        return Ok(Vec::new());
    }

    let mut summaries = Vec::new();

    for entry in fs::read_dir(models_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("yaml") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(Some(summary)) = load_model_summary(stem).await {
                    summaries.push(summary);
                }
            }
        }
    }

    Ok(summaries)
}

/// Load summary info for a single model
async fn load_model_summary(model_id: &str) -> anyhow::Result<Option<ModelSummary>> {
    use std::fs;
    use std::path::Path;

    let config_path = Path::new("config/models").join(format!("{}.yaml", model_id));

    if !config_path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(&config_path)?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;

    let model = yaml.get("model");
    let source = yaml.get("source");
    let grid = yaml.get("grid");
    let parameters = yaml.get("parameters");

    let summary = ModelSummary {
        id: model_id.to_string(),
        name: model
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(model_id)
            .to_string(),
        model_type: model
            .and_then(|m| m.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        source_type: source
            .and_then(|s| s.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        projection: grid
            .and_then(|g| g.get("projection"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        parameter_count: parameters
            .and_then(|p| p.as_sequence())
            .map(|s| s.len())
            .unwrap_or(0),
    };

    Ok(Some(summary))
}

/// Path of `<models_dir>/<model_id>.yaml`, or `None` if `model_id` is not the
/// plain name of a model file inside `models_dir`.
///
/// `model_id` comes from the URL (`/api/admin/config/models/:id`, percent-decoded
/// by the router), so `..%2F..%2Fx` or an absolute `%2Fetc%2Fx` used to reach any
/// readable `*.yaml` on the machine. Two independent guards:
/// 1. the id must be a single file-name component made of `[A-Za-z0-9._-]`, not
///    starting with a dot (no separators, no `..`, no NUL, no absolute paths);
/// 2. the resolved file must exist and, after canonicalisation (symlinks
///    followed), still lie inside the canonical `models_dir`.
pub fn confined_model_config_path(
    models_dir: &std::path::Path,
    model_id: &str,
) -> Option<std::path::PathBuf> {
    let plain_name = !model_id.is_empty()
        && model_id.len() <= 128
        && !model_id.starts_with('.')
        && model_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !plain_name {
        return None;
    }
    let dir = models_dir.canonicalize().ok()?;
    let file = dir.join(format!("{}.yaml", model_id)).canonicalize().ok()?;
    (file.starts_with(&dir) && file.is_file()).then_some(file)
}

/// Load raw YAML content for a model
async fn load_model_yaml(model_id: &str) -> anyhow::Result<Option<String>> {
    use std::fs;
    use std::path::Path;

    let Some(config_path) = confined_model_config_path(Path::new("config/models"), model_id) else {
        return Ok(None);
    };

    let contents = fs::read_to_string(&config_path)?;
    Ok(Some(contents))
}

// ============================================================================
// Cleanup/Retention Types and Handlers
// ============================================================================
// Cleanup/Retention Types and Handlers
// ============================================================================
// Cleanup/Retention Types and Handlers
// ============================================================================

/// Response for cleanup status endpoint
#[derive(Debug, Clone, Serialize)]
pub struct CleanupStatusResponse {
    pub enabled: bool,
    pub interval_secs: u64,
    pub next_run_in_secs: Option<u64>,
    pub last_run: Option<String>,
    pub model_retentions: Vec<ModelRetentionInfo>,
    pub purge_preview: Vec<ModelPurgePreview>,
    pub expired_count: i64,
    pub total_purge_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelRetentionInfo {
    pub model: String,
    pub retention_hours: u32,
    /// Model type: "forecast" or "observation"
    pub model_type: String,
    /// For forecast models: number of complete runs to always keep
    pub keep_latest_runs: u32,
    /// For observation models: number of observations to always keep
    pub keep_latest_observations: u32,
    /// For forecast models: expected number of forecast hours per run
    pub expected_forecast_hours: Option<u32>,
    /// List of currently protected runs/observations
    pub protected_runs: Vec<ProtectedRunDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProtectedRunDetail {
    pub reference_time: String,
    pub dataset_count: i64,
    pub is_complete: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelPurgePreview {
    pub model: String,
    pub retention_hours: u32,
    pub cutoff_time: String,
    pub dataset_count: u64,
    pub total_size_bytes: u64,
    pub oldest_data: Option<String>,
    pub next_purge_in: Option<String>,
}

/// Response for manual cleanup trigger
#[derive(Debug, Clone, Serialize)]
pub struct CleanupRunResponse {
    pub success: bool,
    pub message: String,
    pub marked_expired: u64,
    pub files_deleted: u64,
    pub records_deleted: u64,
    pub errors: u64,
}

/// GET /api/admin/cleanup/status - Get cleanup/retention status
pub async fn cleanup_status_handler(
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    info!("Admin: Getting cleanup status");

    let config_dir = std::env::var("CONFIG_DIR").unwrap_or_else(|_| "/app/config".to_string());
    let config = retention::CleanupConfig::from_env_and_configs(&config_dir);
    let cleanup_task = retention::CleanupTask::new(state.retention_context(), config.clone());

    let expired_count = state.catalog.count_expired().await.unwrap_or(0);

    // Get list of models from the database
    let models = state.catalog.list_models().await.unwrap_or_default();

    let mut model_retentions: Vec<ModelRetentionInfo> = Vec::new();
    let mut purge_preview: Vec<ModelPurgePreview> = Vec::new();
    let mut total_purge_size_bytes: u64 = 0;

    let now = Utc::now();

    for model in &models {
        let model_config = config.get_model_config(model);
        let retention_hours = model_config.hours;
        let cutoff = now - chrono::Duration::hours(retention_hours as i64);

        // Get protected runs for this model
        let protected_runs = cleanup_task
            .get_protected_runs(model)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| ProtectedRunDetail {
                reference_time: r.reference_time.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                dataset_count: r.dataset_count,
                is_complete: r.is_complete,
                reason: r.reason,
            })
            .collect();

        let model_type_str = match model_config.model_type {
            retention::ModelType::Forecast => "forecast",
            retention::ModelType::Observation => "observation",
            retention::ModelType::Static => "static",
        };

        model_retentions.push(ModelRetentionInfo {
            model: model.clone(),
            retention_hours,
            model_type: model_type_str.to_string(),
            keep_latest_runs: model_config.keep_latest_runs,
            keep_latest_observations: model_config.keep_latest_observations,
            expected_forecast_hours: model_config.expected_forecast_hours,
            protected_runs,
        });

        // Get preview of what would be purged
        let preview = state
            .catalog
            .preview_model_expiration(model, cutoff)
            .await
            .unwrap_or_default();

        // Get oldest dataset time to calculate when next purge will happen
        let oldest_time = state
            .catalog
            .get_oldest_dataset_time(model)
            .await
            .ok()
            .flatten();

        let (oldest_data, next_purge_in) = if let Some(oldest) = oldest_time {
            let oldest_str = oldest.format("%Y-%m-%d %H:%M UTC").to_string();

            // Calculate when the oldest data will be purged
            let purge_time = oldest + chrono::Duration::hours(retention_hours as i64);
            let time_until_purge = purge_time - now;

            let next_purge_str = if time_until_purge.num_seconds() <= 0 {
                Some("Now (next cleanup cycle)".to_string())
            } else if time_until_purge.num_hours() < 1 {
                Some(format!("{} minutes", time_until_purge.num_minutes()))
            } else if time_until_purge.num_hours() < 24 {
                Some(format!("{} hours", time_until_purge.num_hours()))
            } else {
                Some(format!("{} days", time_until_purge.num_days()))
            };

            (Some(oldest_str), next_purge_str)
        } else {
            (None, None)
        };

        total_purge_size_bytes += preview.total_size_bytes;

        purge_preview.push(ModelPurgePreview {
            model: model.clone(),
            retention_hours,
            cutoff_time: cutoff.format("%Y-%m-%d %H:%M UTC").to_string(),
            dataset_count: preview.dataset_count,
            total_size_bytes: preview.total_size_bytes,
            oldest_data,
            next_purge_in,
        });
    }

    // Also add models from config that might not have data yet
    for (model, model_config) in &config.model_configs {
        if !models.contains(model) {
            let model_type_str = match model_config.model_type {
                retention::ModelType::Forecast => "forecast",
                retention::ModelType::Observation => "observation",
                retention::ModelType::Static => "static",
            };

            model_retentions.push(ModelRetentionInfo {
                model: model.clone(),
                retention_hours: model_config.hours,
                model_type: model_type_str.to_string(),
                keep_latest_runs: model_config.keep_latest_runs,
                keep_latest_observations: model_config.keep_latest_observations,
                expected_forecast_hours: model_config.expected_forecast_hours,
                protected_runs: vec![], // No data yet
            });
        }
    }

    Json(CleanupStatusResponse {
        enabled: config.enabled,
        interval_secs: config.interval_secs,
        next_run_in_secs: Some(config.interval_secs), // Approximate - could track actual last run
        last_run: None,                               // Would need to track this in state
        model_retentions,
        purge_preview,
        expired_count,
        total_purge_size_bytes,
    })
}

/// POST /api/admin/cleanup/run - Manually trigger cleanup
pub async fn cleanup_run_handler(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Manual cleanup triggered");

    let config_dir = std::env::var("CONFIG_DIR").unwrap_or_else(|_| "/app/config".to_string());
    let config = retention::CleanupConfig::from_env_and_configs(&config_dir);

    let cleanup_task = retention::CleanupTask::new(state.retention_context(), config);

    match cleanup_task.run_once().await {
        Ok(stats) => {
            // Exported via the recorder; these only reflect runs triggered through this
            // endpoint on this replica (the periodic loop runs in the ingester).
            metrics::gauge!("retention_last_run_timestamp_seconds")
                .set(Utc::now().timestamp() as f64);
            metrics::counter!("retention_datasets_deleted_total").increment(stats.records_deleted);
            Json(CleanupRunResponse {
                success: true,
                message: "Cleanup completed successfully".to_string(),
                marked_expired: stats.marked_expired,
                files_deleted: stats.files_deleted,
                records_deleted: stats.records_deleted,
                // Models skipped because their expiry marking failed count as errors too.
                errors: stats.delete_errors + stats.mark_errors,
            })
        }
        Err(e) => {
            error!(error = %e, "Manual cleanup failed");
            Json(CleanupRunResponse {
                success: false,
                message: format!("Cleanup failed: {}", e),
                marked_expired: 0,
                files_deleted: 0,
                records_deleted: 0,
                errors: 1,
            })
        }
    }
}

// ============================================================================
// Database/Storage Sync Types and Handlers
// ============================================================================

/// Response for sync status/dry-run endpoint
#[derive(Debug, Clone, Serialize)]
pub struct SyncStatusResponse {
    pub db_records_checked: u64,
    pub minio_objects_checked: u64,
    pub orphan_db_records: u64,
    pub orphan_minio_objects: u64,
    pub orphan_db_deleted: u64,
    pub orphan_minio_deleted: u64,
    pub errors: Vec<String>,
    pub dry_run: bool,
    pub message: String,
}

/// Sync configuration of the admin endpoints: the environment's limits plus
/// the models the retention configuration protects (static datasets, models
/// whose retention config could not be read) - exactly what the ingester's
/// hourly sync uses. `SyncTask::new_default` has the delete ceiling but no
/// protected models, so an operator-triggered sync could delete a static
/// dataset the scheduled one never touches (WX-132).
pub fn admin_sync_config(config_dir: &str) -> retention::SyncConfig {
    retention::SyncConfig::from_env()
        .protecting(&retention::CleanupConfig::from_env_and_configs(config_dir))
}

fn admin_sync_task(state: &AppState) -> retention::SyncTask {
    let config_dir = std::env::var("CONFIG_DIR").unwrap_or_else(|_| "/app/config".to_string());
    retention::SyncTask::new(state.retention_context(), admin_sync_config(&config_dir))
}

/// What a sync pass refused or skipped, for the operator-facing message.
fn sync_guard_summary(stats: &retention::SyncStats) -> String {
    let mut summary = String::new();
    if stats.protected_skipped > 0 {
        summary.push_str(&format!(
            "; {} orphan(s) of protected (static / held) models left alone",
            stats.protected_skipped
        ));
    }
    if !stats.refusals.is_empty() {
        summary.push_str(&format!(
            "; REFUSED TO DELETE: {}",
            stats.refusals.join(" | ")
        ));
    }
    summary
}

/// GET /api/admin/sync/status - Preview sync status (dry run)
pub async fn sync_status_handler(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Getting sync status (dry run)");

    let sync_task = admin_sync_task(&state);

    match sync_task.dry_run().await {
        Ok(stats) => {
            let message = if stats.orphan_db_records == 0 && stats.orphan_minio_objects == 0 {
                "Database and storage are in sync".to_string()
            } else {
                format!(
                    "Found {} orphan DB records and {} orphan MinIO objects",
                    stats.orphan_db_records, stats.orphan_minio_objects
                )
            };

            Json(SyncStatusResponse {
                db_records_checked: stats.db_records_checked,
                minio_objects_checked: stats.minio_objects_checked,
                orphan_db_records: stats.orphan_db_records,
                orphan_minio_objects: stats.orphan_minio_objects,
                orphan_db_deleted: 0,
                orphan_minio_deleted: 0,
                errors: stats.errors,
                dry_run: true,
                message,
            })
        }
        Err(e) => {
            error!(error = %e, "Sync status check failed");
            Json(SyncStatusResponse {
                db_records_checked: 0,
                minio_objects_checked: 0,
                orphan_db_records: 0,
                orphan_minio_objects: 0,
                orphan_db_deleted: 0,
                orphan_minio_deleted: 0,
                errors: vec![format!("Sync check failed: {}", e)],
                dry_run: true,
                message: format!("Failed to check sync status: {}", e),
            })
        }
    }
}

/// Response for sync preview endpoint - shows what will be deleted
#[derive(Debug, Clone, Serialize)]
pub struct SyncPreviewResponse {
    pub orphan_db_paths: Vec<String>,
    pub orphan_minio_paths: Vec<String>,
    pub db_records_checked: u64,
    pub minio_objects_checked: u64,
}

/// GET /api/admin/sync/preview - Get detailed list of what will be synced
pub async fn sync_preview_handler(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Getting sync preview (detailed orphan list)");

    let sync_task = admin_sync_task(&state);

    match sync_task.preview().await {
        Ok(preview) => Json(SyncPreviewResponse {
            orphan_db_paths: preview.orphan_db_paths,
            orphan_minio_paths: preview.orphan_minio_paths,
            db_records_checked: preview.db_records_checked,
            minio_objects_checked: preview.minio_objects_checked,
        })
        .into_response(),
        Err(e) => {
            error!(error = %e, "Sync preview failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to generate preview: {}", e),
            )
                .into_response()
        }
    }
}

/// POST /api/admin/sync/run - Run sync and delete orphans
pub async fn sync_run_handler(Extension(state): Extension<Arc<AppState>>) -> impl IntoResponse {
    info!("Admin: Running sync to clean up orphans");

    let sync_task = admin_sync_task(&state);

    match sync_task.run().await {
        Ok(stats) => {
            let message = format!(
                "Sync complete: deleted {} orphan DB records and {} orphan MinIO objects{}",
                stats.orphan_db_deleted,
                stats.orphan_minio_deleted,
                sync_guard_summary(&stats)
            );

            Json(SyncStatusResponse {
                db_records_checked: stats.db_records_checked,
                minio_objects_checked: stats.minio_objects_checked,
                orphan_db_records: stats.orphan_db_records,
                orphan_minio_objects: stats.orphan_minio_objects,
                orphan_db_deleted: stats.orphan_db_deleted,
                orphan_minio_deleted: stats.orphan_minio_deleted,
                errors: stats.errors,
                dry_run: false,
                message,
            })
        }
        Err(e) => {
            error!(error = %e, "Sync run failed");
            Json(SyncStatusResponse {
                db_records_checked: 0,
                minio_objects_checked: 0,
                orphan_db_records: 0,
                orphan_minio_objects: 0,
                orphan_db_deleted: 0,
                orphan_minio_deleted: 0,
                errors: vec![format!("Sync failed: {}", e)],
                dry_run: false,
                message: format!("Sync failed: {}", e),
            })
        }
    }
}

// ============================================================================
// Full Configuration Endpoint (for dashboard widget)
// ============================================================================

/// Response for the full configuration endpoint
#[derive(Debug, Clone, Serialize)]
pub struct FullConfigurationResponse {
    pub models: Vec<ModelConfigSummary>,
    pub styles: Vec<StyleConfigSummary>,
    pub ingestion: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelConfigSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub source_type: String,
    pub source_bucket: Option<String>,
    pub projection: String,
    pub resolution: Option<String>,
    pub bbox: Option<BBoxInfo>,
    pub schedule_type: String, // "forecast" or "observation"
    pub cycles: Vec<u8>,       // For forecast models
    pub forecast_hours: Option<ForecastHoursInfo>,
    pub poll_interval_secs: u64,
    pub retention_hours: u32,
    pub precaching_enabled: bool,
    pub precache_keep_recent: Option<u32>,
    pub precache_warm_on_ingest: Option<bool>,
    pub precache_parameters: Option<Vec<String>>,
    pub parameter_count: usize,
    pub parameters: Vec<ParameterSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForecastHoursInfo {
    pub start: u32,
    pub end: u32,
    pub step: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParameterSummary {
    pub name: String,
    pub description: String,
    pub units: String,
    pub level_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StyleConfigSummary {
    pub filename: String,
    pub name: String,
    pub description: String,
    pub style_count: usize,
    pub styles: Vec<StyleInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StyleInfo {
    pub id: String,
    pub name: String,
    pub style_type: String,
    pub units: String,
    pub range_min: Option<f64>,
    pub range_max: Option<f64>,
    pub stop_count: usize,
}

/// GET /api/admin/config/full - Get complete configuration for dashboard
pub async fn full_config_handler() -> impl IntoResponse {
    info!("Admin: Getting full configuration for dashboard");

    match load_full_configuration().await {
        Ok(config) => Json(config).into_response(),
        Err(e) => {
            error!(error = %e, "Failed to load full configuration");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load config: {}", e),
            )
                .into_response()
        }
    }
}

async fn load_full_configuration() -> anyhow::Result<FullConfigurationResponse> {
    // Load model configurations
    let models = load_all_model_configs().await?;

    // Load style configurations
    let styles = load_all_style_configs().await?;

    // Load ingestion config
    let ingestion = load_ingestion_config().await?;

    Ok(FullConfigurationResponse {
        models,
        styles,
        ingestion,
    })
}

async fn load_all_model_configs() -> anyhow::Result<Vec<ModelConfigSummary>> {
    use std::fs;
    use std::path::Path;

    let models_dir = Path::new("config/models");
    if !models_dir.exists() {
        return Ok(Vec::new());
    }

    let mut configs = Vec::new();

    for entry in fs::read_dir(models_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("yaml") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(Some(config)) = load_model_config_summary(stem).await {
                    configs.push(config);
                }
            }
        }
    }

    // Sort by model ID
    configs.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(configs)
}

async fn load_model_config_summary(model_id: &str) -> anyhow::Result<Option<ModelConfigSummary>> {
    use std::fs;
    use std::path::Path;

    let config_path = Path::new("config/models").join(format!("{}.yaml", model_id));

    if !config_path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(&config_path)?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;

    let model = yaml.get("model");
    let source = yaml.get("source");
    let grid = yaml.get("grid");
    let schedule = yaml.get("schedule");
    let retention = yaml.get("retention");
    let precaching = yaml.get("precaching");
    let parameters = yaml.get("parameters");

    // Determine schedule type
    let schedule_type = schedule
        .and_then(|s| s.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| {
            // If no type specified but has cycles, it's a forecast model
            if schedule.and_then(|s| s.get("cycles")).is_some() {
                "forecast"
            } else {
                "observation"
            }
        })
        .to_string();

    // Parse forecast hours if present.
    // For the multi-range form ({ranges: [...]}) the summary shows the
    // overall span: first range start .. last range end, first range step.
    let forecast_hours = schedule
        .and_then(|s| s.get("forecast_hours"))
        .and_then(|fh| {
            if let Some(ranges) = fh.get("ranges").and_then(|r| r.as_sequence()) {
                let first = ranges.first()?;
                let last = ranges.last()?;
                Some(ForecastHoursInfo {
                    start: first.get("start")?.as_u64()? as u32,
                    end: last.get("end")?.as_u64()? as u32,
                    step: first.get("step").and_then(|v| v.as_u64()).unwrap_or(1) as u32,
                })
            } else {
                Some(ForecastHoursInfo {
                    start: fh.get("start")?.as_u64()? as u32,
                    end: fh.get("end")?.as_u64()? as u32,
                    step: fh.get("step")?.as_u64()? as u32,
                })
            }
        });

    // Parse parameters
    let params_list: Vec<ParameterSummary> = parameters
        .and_then(|p| p.as_sequence())
        .map(|params| {
            params
                .iter()
                .filter_map(|param| {
                    let name = param.get("name")?.as_str()?.to_string();
                    let description = param
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let units = param
                        .get("units")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    // Count levels
                    let level_count = param
                        .get("levels")
                        .and_then(|l| l.as_sequence())
                        .map(|levels| {
                            levels
                                .iter()
                                .map(|level| {
                                    // Count values array if present, otherwise 1
                                    level
                                        .get("values")
                                        .and_then(|v| v.as_sequence())
                                        .map(|vals| vals.len())
                                        .unwrap_or(1)
                                })
                                .sum()
                        })
                        .unwrap_or(0);

                    Some(ParameterSummary {
                        name,
                        description,
                        units,
                        level_count,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let config = ModelConfigSummary {
        id: model_id.to_string(),
        name: model
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(model_id)
            .to_string(),
        description: model
            .and_then(|m| m.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        enabled: model
            .and_then(|m| m.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        source_type: source
            .and_then(|s| s.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        source_bucket: source
            .and_then(|s| s.get("bucket"))
            .and_then(|v| v.as_str())
            .map(String::from),
        projection: grid
            .and_then(|g| g.get("projection"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        resolution: grid
            .and_then(|g| g.get("resolution"))
            .and_then(|v| v.as_str())
            .map(String::from),
        bbox: grid.and_then(|g| g.get("bbox")).and_then(|bbox| {
            Some(BBoxInfo {
                min_lon: bbox.get("min_lon")?.as_f64()?,
                min_lat: bbox.get("min_lat")?.as_f64()?,
                max_lon: bbox.get("max_lon")?.as_f64()?,
                max_lat: bbox.get("max_lat")?.as_f64()?,
            })
        }),
        schedule_type,
        cycles: schedule
            .and_then(|s| s.get("cycles"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect()
            })
            .unwrap_or_default(),
        forecast_hours,
        poll_interval_secs: schedule
            .and_then(|s| s.get("poll_interval_secs"))
            .and_then(|v| v.as_u64())
            .unwrap_or(3600),
        retention_hours: retention
            .and_then(|r| r.get("hours"))
            .and_then(|v| v.as_u64())
            .unwrap_or(24) as u32,
        precaching_enabled: precaching
            .and_then(|p| p.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        precache_keep_recent: precaching
            .and_then(|p| p.get("keep_recent"))
            .and_then(|v| v.as_u64())
            .map(|v| v as u32),
        precache_warm_on_ingest: precaching
            .and_then(|p| p.get("warm_on_ingest"))
            .and_then(|v| v.as_bool()),
        precache_parameters: precaching
            .and_then(|p| p.get("parameters"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            }),
        parameter_count: params_list.len(),
        parameters: params_list,
    };

    Ok(Some(config))
}

async fn load_all_style_configs() -> anyhow::Result<Vec<StyleConfigSummary>> {
    use std::fs;
    use std::path::Path;

    let styles_dir = Path::new("config/styles");
    if !styles_dir.exists() {
        return Ok(Vec::new());
    }

    let mut configs = Vec::new();

    for entry in fs::read_dir(styles_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                // Skip schema example
                if stem == "schema.example" {
                    continue;
                }
                if let Ok(Some(config)) = load_style_config_summary(&path).await {
                    configs.push(config);
                }
            }
        }
    }

    // Sort by filename
    configs.sort_by(|a, b| a.filename.cmp(&b.filename));

    Ok(configs)
}

async fn load_style_config_summary(
    path: &std::path::Path,
) -> anyhow::Result<Option<StyleConfigSummary>> {
    use std::fs;

    let contents = fs::read_to_string(path)?;
    let json: serde_json::Value = serde_json::from_str(&contents)?;

    let filename = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let metadata = json.get("metadata");
    let styles_obj = json.get("styles");

    let mut styles = Vec::new();

    if let Some(styles_map) = styles_obj.and_then(|s| s.as_object()) {
        for (id, style) in styles_map {
            let name = style
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(id)
                .to_string();
            let style_type = style
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("gradient")
                .to_string();
            let units = style
                .get("units")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let range = style.get("range");
            let range_min = range.and_then(|r| r.get("min")).and_then(|v| v.as_f64());
            let range_max = range.and_then(|r| r.get("max")).and_then(|v| v.as_f64());
            let stop_count = style
                .get("stops")
                .and_then(|s| s.as_array())
                .map(|arr| arr.len())
                .unwrap_or(0);

            styles.push(StyleInfo {
                id: id.clone(),
                name,
                style_type,
                units,
                range_min,
                range_max,
                stop_count,
            });
        }
    }

    let name = metadata
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(&filename)
        .to_string();

    Ok(Some(StyleConfigSummary {
        filename,
        name,
        description: metadata
            .and_then(|m| m.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        style_count: styles.len(),
        styles,
    }))
}

// ============================================================================
// Trail sync (OSM/Overpass) manual trigger
// ============================================================================

/// POST /api/admin/trails/refresh - Manually trigger an OSM/Overpass trail
/// sync now, instead of waiting for the weekly scheduled cycle in the
/// ingester. Shares the exact same `trail_sync::run_once` logic as the
/// scheduled loop (see crates/trail-sync) -- this is a one-off invocation,
/// not a separate code path, so behavior never drifts between "scheduled"
/// and "on demand".
pub async fn trails_refresh_handler(
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    info!("Admin: Manual trail sync triggered");

    let config = match trail_sync::TrailSyncConfig::load_from_config_dir() {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "Failed to load trail sync config");
            return Json(trail_sync::SyncSummary {
                errors: vec![format!("Failed to load config: {}", e)],
                ..Default::default()
            });
        }
    };

    if config.regions.is_empty() {
        return Json(trail_sync::SyncSummary {
            errors: vec!["No regions configured in config/trail-sync.yaml".to_string()],
            ..Default::default()
        });
    }

    let linear_catalog = storage::LinearFeatureCatalog::new(state.catalog.pool_clone());
    let observation_catalog = storage::ObservationCatalog::new(state.catalog.pool_clone());

    let summary = trail_sync::run_once(&config, &linear_catalog, &observation_catalog).await;

    info!(
        regions = summary.regions_synced,
        ways_upserted = summary.ways_upserted,
        ways_deactivated = summary.ways_deactivated,
        trailheads_upserted = summary.trailheads_upserted,
        errors = summary.errors.len(),
        "Manual trail sync complete"
    );

    Json(summary)
}

async fn load_ingestion_config() -> anyhow::Result<serde_json::Value> {
    use std::fs;
    use std::path::Path;

    let config_path = Path::new("config/ingestion.yaml");

    if !config_path.exists() {
        return Ok(serde_json::json!({}));
    }

    let contents = fs::read_to_string(config_path)?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;

    // Convert YAML to JSON for easier frontend handling
    let json_str = serde_json::to_string(&yaml)?;
    let json: serde_json::Value = serde_json::from_str(&json_str)?;

    Ok(json)
}

#[cfg(test)]
mod tests {
    /// WX-132: the admin sync runs under the retention configuration's
    /// protections, not the bare defaults.
    #[test]
    fn the_admin_sync_protects_what_the_scheduled_sync_protects() {
        // No retention policy can be read from this directory: the scheduled
        // sync then deletes nothing, and so must the admin-triggered one.
        let unknown = super::admin_sync_config("/nonexistent-config-dir-wx132");
        let bare = retention::SyncConfig::from_env();
        assert!(bare.hold_all_reason.is_none() && bare.protected_models.is_empty());
        assert!(
            unknown.hold_all_reason.is_some(),
            "no known policy must hold every deletion"
        );

        // With the repository's configuration it is the scheduled sync's config.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config");
        let expected = retention::SyncConfig::from_env()
            .protecting(&retention::CleanupConfig::from_env_and_configs(dir));
        let got = super::admin_sync_config(dir);
        assert_eq!(got.protected_models, expected.protected_models);
        assert_eq!(got.hold_all_reason, expected.hold_all_reason);

        // ... and no handler builds the unprotected task any more
        let source = include_str!("admin.rs");
        let code = &source[..source.rfind("#[cfg(test)]").unwrap()];
        assert!(!code.contains("SyncTask::new_default("));

        let stats = retention::SyncStats {
            protected_skipped: 3,
            refusals: vec!["bucket side: 90% orphans".to_string()],
            ..Default::default()
        };
        let summary = super::sync_guard_summary(&stats);
        assert!(summary.contains("3 orphan(s)") && summary.contains("REFUSED TO DELETE"));
        assert_eq!(
            super::sync_guard_summary(&retention::SyncStats::default()),
            ""
        );
    }

    use super::confined_model_config_path;
    use std::path::{Path, PathBuf};

    fn config_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
    }

    /// WX-042 / F-STOR-12(4): `/api/admin/config/models/:id` reads only model files.
    #[test]
    fn model_config_path_accepts_real_model_ids() {
        let models = config_dir().join("models");
        for id in ["gfs", "hrrr", "nbm-conus", "goes18-fulldisk", "mrms-qpe"] {
            let path = confined_model_config_path(&models, id)
                .unwrap_or_else(|| panic!("{id} must resolve"));
            assert_eq!(
                path,
                models.canonicalize().unwrap().join(format!("{id}.yaml"))
            );
        }
        // a relative, non-canonical models dir (what the handler passes) works too
        let odd = config_dir().join("models/../models");
        assert!(confined_model_config_path(&odd, "gfs").is_some());
        // unknown model
        assert_eq!(confined_model_config_path(&models, "nosuchmodel"), None);
    }

    #[test]
    fn model_config_path_rejects_traversal_and_absolute_paths() {
        let models = config_dir().join("models");
        // premise: these files exist, so a plain join() WOULD have read them
        assert!(config_dir().join("layers/gfs.yaml").is_file());
        assert!(models.join("../layers/gfs.yaml").is_file());
        let absolute = config_dir()
            .join("layers/gfs")
            .canonicalize()
            .unwrap_or_else(|_| config_dir().canonicalize().unwrap().join("layers/gfs"));
        let absolute = absolute.to_string_lossy().into_owned();
        assert!(Path::new("config/models")
            .join(format!("{absolute}.yaml"))
            .is_absolute());

        for id in [
            "../layers/gfs",
            "..%2Flayers%2Fgfs",
            "../../config/layers/gfs",
            "./gfs",
            "sub/../gfs",
            "..",
            ".",
            "",
            ".hidden",
            "gfs\0",
            "gfs/",
            "\\..\\layers\\gfs",
            "/etc/passwd",
            absolute.as_str(),
        ] {
            assert_eq!(
                confined_model_config_path(&models, id),
                None,
                "{id:?} must not resolve"
            );
        }
        let long = "a".repeat(4096);
        assert_eq!(confined_model_config_path(&models, &long), None);
        // a models dir that does not exist resolves nothing (no panic)
        assert_eq!(
            confined_model_config_path(Path::new("/nonexistent/models"), "gfs"),
            None
        );
    }
}
