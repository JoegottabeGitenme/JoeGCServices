//! HTTP server for the ingester service.
//!
//! Provides endpoints for:
//! - `POST /ingest` - Ingest a file (called by downloader)
//! - `POST /ingest/observations` - Ingest observation data (METAR, etc.)
//! - `POST /ingest/lightning` - Ingest one GOES GLM L2 LCFA granule (raw netCDF body)
//! - `GET /status` - Get active/recent ingestions
//! - `GET /health` - Health check
//! - `GET /metrics` - Prometheus metrics

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Json, Query},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use uuid::Uuid;

use ingestion::{IngestOptions, Ingester, IngestionResult};
use storage::observations::{Location, Observation, ObservationCatalog, TafForecast, TafPeriod};
use storage::storm_events::{StormEvent, StormEventCatalog};
use storage::trail_reports::{TrailReport, TrailReportCatalog};
use storage::{LightningCatalog, NwsAlertCatalog};

/// Shared state for the HTTP server.
pub struct ServerState {
    /// Core ingester for gridded data
    pub ingester: Ingester,
    /// Observation catalog for point data (METAR, etc.)
    pub observation_catalog: Option<ObservationCatalog>,
    /// Storm event catalog for severe-convective reports (hail/wind/tornado)
    pub storm_event_catalog: Option<StormEventCatalog>,
    /// Trail report catalog (Phase 0 label archive; not EDR-exposed)
    pub trail_report_catalog: Option<TrailReportCatalog>,
    /// GLM lightning flashes (EDR `glm-lightning`)
    pub lightning_catalog: Option<LightningCatalog>,
    /// NWS alerts (EDR alerts collection; phase B)
    pub nws_alert_catalog: Option<NwsAlertCatalog>,
    /// Tracking for active/completed ingestions
    pub tracker: IngestionTracker,
}

/// Request body for /ingest endpoint.
#[derive(Debug, Deserialize)]
pub struct IngestRequest {
    /// Path to the file to ingest
    pub file_path: String,
    /// Source URL (for logging/tracking)
    #[serde(default)]
    #[allow(dead_code)]
    pub source_url: Option<String>,
    /// Override model detection
    #[serde(default)]
    pub model: Option<String>,
    /// Override forecast hour detection
    #[serde(default)]
    pub forecast_hour: Option<u32>,
}

/// Request body for /ingest/observations endpoint.
#[derive(Debug, Deserialize)]
pub struct ObservationIngestRequest {
    /// Source identifier (e.g., "metar")
    pub source: String,
    /// List of observations
    pub observations: Vec<ObservationData>,
}

/// Single observation from the downloader.
#[derive(Debug, Deserialize)]
pub struct ObservationData {
    /// Location identifier (ICAO code)
    pub location_id: String,
    /// Station name
    pub name: Option<String>,
    /// Longitude
    pub longitude: f64,
    /// Latitude
    pub latitude: f64,
    /// Elevation in meters
    pub elevation_m: Option<f32>,
    /// Observation time (ISO 8601)
    pub obs_time: String,
    /// Receipt time (ISO 8601)
    pub receipt_time: Option<String>,
    /// Temperature in Kelvin
    pub temperature_k: Option<f32>,
    /// Dewpoint in Kelvin
    pub dewpoint_k: Option<f32>,
    /// Wind direction in degrees
    pub wind_direction_deg: Option<i16>,
    /// Wind speed in m/s
    pub wind_speed_mps: Option<f32>,
    /// Wind gust in m/s
    pub wind_gust_mps: Option<f32>,
    /// Visibility in meters
    pub visibility_m: Option<f32>,
    /// Altimeter setting in Pascals
    pub altimeter_pa: Option<f32>,
    /// Sea level pressure in Pascals
    pub sea_level_pressure_pa: Option<f32>,
    /// Significant wave height in meters
    pub wave_height_m: Option<f32>,
    /// Dominant wave period in seconds
    pub dominant_wave_period_s: Option<f32>,
    /// Average wave period in seconds
    pub average_wave_period_s: Option<f32>,
    /// Mean wave direction in degrees
    pub mean_wave_direction_deg: Option<i16>,
    /// Water temperature in Kelvin
    pub water_temp_k: Option<f32>,
    /// Tide / water level in meters
    pub tide_m: Option<f32>,
    /// Water column height in meters (DART tsunami buoys)
    pub water_column_height_m: Option<f32>,
    /// Cloud layers as JSON
    pub cloud_layers: Option<serde_json::Value>,
    /// Flight category
    pub flight_category: Option<String>,
    /// Weather phenomena string
    pub wx_string: Option<String>,
    /// Raw observation text
    pub raw_observation: Option<String>,
}

/// Response for /ingest/observations endpoint.
#[derive(Debug, Serialize)]
pub struct ObservationIngestResponse {
    pub success: bool,
    pub message: String,
    pub observations_ingested: usize,
    pub locations_updated: usize,
}

/// Request body for /ingest/tafs endpoint.
#[derive(Debug, Deserialize)]
pub struct TafIngestRequest {
    /// Source identifier (e.g., "taf")
    pub source: String,
    /// List of TAF forecasts
    pub forecasts: Vec<TafData>,
}

/// Single TAF forecast from the downloader.
#[derive(Debug, Deserialize)]
pub struct TafData {
    /// Location identifier (ICAO code)
    pub location_id: String,
    /// Station name
    pub name: Option<String>,
    /// Longitude
    pub longitude: f64,
    /// Latitude
    pub latitude: f64,
    /// Elevation in meters
    pub elevation_m: Option<f32>,
    /// Issue time (ISO 8601)
    pub issue_time: String,
    /// Start of validity (ISO 8601)
    pub valid_from: String,
    /// End of validity (ISO 8601)
    pub valid_to: String,
    /// Raw TAF text
    pub raw_taf: Option<String>,
    /// Forecast periods
    pub periods: Vec<TafPeriodData>,
}

/// Single TAF period from the downloader.
#[derive(Debug, Deserialize)]
pub struct TafPeriodData {
    /// Start of period (ISO 8601)
    pub period_from: String,
    /// End of period (ISO 8601)
    pub period_to: String,
    /// Change indicator: null, "FM", "BECMG", "TEMPO"
    pub change_indicator: Option<String>,
    /// Probability (30 or 40)
    pub probability: Option<i16>,
    /// Wind direction in degrees
    pub wind_direction_deg: Option<i16>,
    /// Wind speed in m/s
    pub wind_speed_ms: Option<f32>,
    /// Wind gust in m/s
    pub wind_gust_ms: Option<f32>,
    /// Visibility in meters
    pub visibility_m: Option<f32>,
    /// Weather phenomena string
    pub wx_string: Option<String>,
    /// Cloud layers as JSON
    pub cloud_layers: Option<serde_json::Value>,
}

/// Response for /ingest/tafs endpoint.
#[derive(Debug, Serialize)]
pub struct TafIngestResponse {
    pub success: bool,
    pub message: String,
    pub tafs_ingested: usize,
    pub locations_updated: usize,
}

/// Response body for /ingest endpoint.
#[derive(Debug, Serialize)]
pub struct IngestResponse {
    pub success: bool,
    pub message: String,
    pub datasets_registered: usize,
    pub model: Option<String>,
    pub reference_time: Option<String>,
    pub parameters: Vec<String>,
}

impl From<IngestionResult> for IngestResponse {
    fn from(result: IngestionResult) -> Self {
        Self {
            success: true,
            message: format!("Ingested {} datasets", result.datasets_registered),
            datasets_registered: result.datasets_registered,
            model: Some(result.model),
            reference_time: Some(result.reference_time.to_rfc3339()),
            parameters: result.parameters,
        }
    }
}

/// Tracking for ingestion operations.
pub struct IngestionTracker {
    active: Mutex<std::collections::HashMap<String, ActiveIngestion>>,
    completed: Mutex<VecDeque<CompletedIngestion>>,
    max_completed: usize,
}

/// An active ingestion operation.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveIngestion {
    pub id: String,
    pub file_path: String,
    pub started_at: DateTime<Utc>,
    pub status: String,
}

/// A completed ingestion operation.
#[derive(Debug, Clone, Serialize)]
pub struct CompletedIngestion {
    pub id: String,
    pub file_path: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub success: bool,
    pub datasets_registered: usize,
    pub parameters: Vec<String>,
    pub error_message: Option<String>,
}

impl IngestionTracker {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(std::collections::HashMap::new()),
            completed: Mutex::new(VecDeque::new()),
            max_completed: 100,
        }
    }

    pub async fn start(&self, id: &str, file_path: &str) {
        let ingestion = ActiveIngestion {
            id: id.to_string(),
            file_path: file_path.to_string(),
            started_at: Utc::now(),
            status: "processing".to_string(),
        };
        self.active.lock().await.insert(id.to_string(), ingestion);
    }

    pub async fn complete(
        &self,
        id: &str,
        success: bool,
        datasets_registered: usize,
        parameters: Vec<String>,
        error_message: Option<String>,
    ) {
        let mut active = self.active.lock().await;
        if let Some(ingestion) = active.remove(id) {
            let completed_at = Utc::now();
            let duration_ms = (completed_at - ingestion.started_at).num_milliseconds() as u64;

            let completed = CompletedIngestion {
                id: ingestion.id,
                file_path: ingestion.file_path,
                started_at: ingestion.started_at,
                completed_at,
                duration_ms,
                success,
                datasets_registered,
                parameters,
                error_message,
            };

            let mut completed_list = self.completed.lock().await;
            completed_list.push_front(completed);

            // Keep only recent entries
            while completed_list.len() > self.max_completed {
                completed_list.pop_back();
            }
        }
    }

    pub async fn get_status(&self) -> StatusResponse {
        let active = self.active.lock().await;
        let completed = self.completed.lock().await;

        StatusResponse {
            active: active.values().cloned().collect(),
            recent: completed.iter().take(20).cloned().collect(),
            total_completed: completed.len(),
        }
    }
}

/// Response for /status endpoint.
#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub active: Vec<ActiveIngestion>,
    pub recent: Vec<CompletedIngestion>,
    pub total_completed: usize,
}

/// Health check response.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
    pub version: String,
}

/// POST /ingest - Ingest a file
async fn ingest_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Json(request): Json<IngestRequest>,
) -> impl IntoResponse {
    let id = Uuid::new_v4().to_string();

    info!(
        id = %id,
        file_path = %request.file_path,
        model = ?request.model,
        "Received ingest request"
    );

    // Track start
    state.tracker.start(&id, &request.file_path).await;

    // Build options
    let options = IngestOptions {
        model: request.model,
        forecast_hour: request.forecast_hour,
    };

    // The work runs in its own task, not in this handler's future: axum drops the handler when
    // the client goes away (the downloader gives up after its timeout), and a file abandoned
    // there keeps the datasets written so far and silently loses the rest, while its tracker
    // entry stays "processing" forever. A spawned task finishes the file regardless.
    let task_state = state.clone();
    let task_id = id.clone();
    match tokio::spawn(async move {
        run_ingest(&task_state, &task_id, &request.file_path, options).await
    })
    .await
    {
        Ok(response) => response,
        Err(e) => {
            error!(id = %id, error = %e, "Ingestion task panicked");
            state
                .tracker
                .complete(&id, false, 0, vec![], Some(e.to_string()))
                .await;
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(IngestResponse {
                    success: false,
                    message: format!("Ingestion failed: {}", e),
                    datasets_registered: 0,
                    model: None,
                    reference_time: None,
                    parameters: vec![],
                }),
            )
        }
    }
}

/// Ingest one file and record the outcome in the tracker.
async fn run_ingest(
    state: &ServerState,
    id: &str,
    file_path: &str,
    options: IngestOptions,
) -> (StatusCode, Json<IngestResponse>) {
    // Ingestion logs and skips a grid it could not upload or register and still returns Ok, so
    // its result alone cannot tell "nothing wanted in this file" from "MinIO/Postgres was down".
    // The write-failure counters of the two clients can.
    let put_failures_before = state.ingester.storage().put_failure_count();
    let register_failures_before = state.ingester.catalog().register_failure_count();

    let outcome = state.ingester.ingest_file(file_path, options).await;

    let put_failures = state
        .ingester
        .storage()
        .put_failure_count()
        .saturating_sub(put_failures_before);
    let register_failures = state
        .ingester
        .catalog()
        .register_failure_count()
        .saturating_sub(register_failures_before);

    let outcome = match outcome {
        Ok(result) => {
            match write_failure_message(result.datasets_registered, put_failures, register_failures)
            {
                None => Ok(result),
                Some(message) => Err((StatusCode::SERVICE_UNAVAILABLE, message)),
            }
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };

    match outcome {
        Ok(result) => {
            info!(
                id = %id,
                datasets = result.datasets_registered,
                parameters = ?result.parameters,
                "Ingestion completed successfully"
            );

            state
                .tracker
                .complete(
                    id,
                    true,
                    result.datasets_registered,
                    result.parameters.clone(),
                    None,
                )
                .await;

            (StatusCode::OK, Json(IngestResponse::from(result)))
        }
        Err((status, e)) => {
            error!(id = %id, error = %e, status = %status, "Ingestion failed");

            state
                .tracker
                .complete(id, false, 0, vec![], Some(e.clone()))
                .await;

            let response = IngestResponse {
                success: false,
                message: format!("Ingestion failed: {}", e),
                datasets_registered: 0,
                model: None,
                reference_time: None,
                parameters: vec![],
            };

            (status, Json(response))
        }
    }
}

/// Why an ingest that returned `Ok` must still be answered with an error, if it must.
///
/// `put_failures` / `register_failures` are the object-store writes and catalog upserts that
/// failed while the file was being ingested. Any of them means a wanted grid is missing, so the
/// caller has to keep the source file and send it again (registration is an upsert, so a repeat
/// is harmless). With no write failure the result stands, including zero datasets: a file whose
/// messages are all unwanted or undecodable would not do better on a retry.
///
/// The counters belong to the clients, not to one request, so a failure in one of several
/// concurrent ingests fails all of them. That errs on the side of keeping files.
fn write_failure_message(
    datasets_registered: usize,
    put_failures: u64,
    register_failures: u64,
) -> Option<String> {
    if put_failures == 0 && register_failures == 0 {
        return None;
    }
    Some(format!(
        "{} object-store write(s) and {} catalog registration(s) failed during this ingest \
         ({} dataset(s) registered); keep the file and retry",
        put_failures, register_failures, datasets_registered
    ))
}

/// POST /ingest/observations - Ingest observation data (METAR, etc.)
async fn ingest_observations_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Json(request): Json<ObservationIngestRequest>,
) -> impl IntoResponse {
    let catalog = match &state.observation_catalog {
        Some(c) => c,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ObservationIngestResponse {
                    success: false,
                    message: "Observation catalog not configured".to_string(),
                    observations_ingested: 0,
                    locations_updated: 0,
                }),
            );
        }
    };

    info!(
        source = %request.source,
        count = request.observations.len(),
        "Received observation ingest request"
    );

    let mut locations_to_upsert = Vec::new();
    let mut observations_to_insert = Vec::new();

    for obs_data in &request.observations {
        // Parse observation time
        let obs_time = match chrono::DateTime::parse_from_rfc3339(&obs_data.obs_time) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(
                    location_id = %obs_data.location_id,
                    obs_time = %obs_data.obs_time,
                    error = %e,
                    "Failed to parse observation time, skipping"
                );
                continue;
            }
        };

        // Parse receipt time if present
        let receipt_time = obs_data.receipt_time.as_ref().and_then(|rt| {
            chrono::DateTime::parse_from_rfc3339(rt)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        // Build location
        let name = obs_data
            .name
            .clone()
            .unwrap_or_else(|| obs_data.location_id.clone());
        let mut location = Location::new(
            obs_data.location_id.clone(),
            name,
            obs_data.longitude,
            obs_data.latitude,
        );

        if let Some(elev) = obs_data.elevation_m {
            location = location.with_elevation(elev);
        }
        location = location.with_type(&request.source);

        locations_to_upsert.push(location);

        // Build observation
        let observation = Observation {
            id: None, // Auto-generated
            location_id: obs_data.location_id.clone(),
            source: request.source.clone(),
            obs_time,
            receipt_time,
            temperature_k: obs_data.temperature_k,
            dewpoint_k: obs_data.dewpoint_k,
            wind_direction_deg: obs_data.wind_direction_deg,
            wind_speed_ms: obs_data.wind_speed_mps,
            wind_gust_ms: obs_data.wind_gust_mps,
            visibility_m: obs_data.visibility_m,
            altimeter_pa: obs_data.altimeter_pa,
            sea_level_pressure_pa: obs_data.sea_level_pressure_pa,
            wave_height_m: obs_data.wave_height_m,
            dominant_wave_period_s: obs_data.dominant_wave_period_s,
            average_wave_period_s: obs_data.average_wave_period_s,
            mean_wave_direction_deg: obs_data.mean_wave_direction_deg,
            water_temp_k: obs_data.water_temp_k,
            tide_m: obs_data.tide_m,
            water_column_height_m: obs_data.water_column_height_m,
            cloud_layers: obs_data.cloud_layers.clone(),
            flight_category: obs_data.flight_category.clone(),
            wx_string: obs_data.wx_string.clone(),
            raw_text: obs_data.raw_observation.clone(),
            ..Default::default()
        };

        observations_to_insert.push(observation);
    }

    // Upsert locations first
    let locations_updated = match catalog.upsert_locations(&locations_to_upsert).await {
        Ok(count) => count,
        Err(e) => {
            error!(error = %e, "Failed to upsert locations");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ObservationIngestResponse {
                    success: false,
                    message: format!("Failed to upsert locations: {}", e),
                    observations_ingested: 0,
                    locations_updated: 0,
                }),
            );
        }
    };

    // Insert observations
    let insert_result = match catalog.insert_observations(&observations_to_insert).await {
        Ok(result) => result,
        Err(e) => {
            error!(error = %e, "Failed to insert observations");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ObservationIngestResponse {
                    success: false,
                    message: format!("Failed to insert observations: {}", e),
                    observations_ingested: 0,
                    locations_updated,
                }),
            );
        }
    };

    let observations_ingested = insert_result.inserted;

    info!(
        source = %request.source,
        observations_ingested = observations_ingested,
        duplicates_skipped = insert_result.duplicates,
        locations_updated = locations_updated,
        "Observation ingestion completed"
    );

    (
        StatusCode::OK,
        Json(ObservationIngestResponse {
            success: true,
            message: format!(
                "Ingested {} observations ({} duplicates skipped), updated {} locations",
                observations_ingested, insert_result.duplicates, locations_updated
            ),
            observations_ingested,
            locations_updated,
        }),
    )
}

/// POST /ingest/tafs - Ingest TAF forecast data
async fn ingest_tafs_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Json(request): Json<TafIngestRequest>,
) -> impl IntoResponse {
    let catalog = match &state.observation_catalog {
        Some(c) => c,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(TafIngestResponse {
                    success: false,
                    message: "Observation catalog not configured".to_string(),
                    tafs_ingested: 0,
                    locations_updated: 0,
                }),
            );
        }
    };

    info!(
        source = %request.source,
        count = request.forecasts.len(),
        "Received TAF ingest request"
    );

    let mut locations_to_upsert = Vec::new();
    let mut tafs_ingested = 0;
    let mut errors = Vec::new();

    for taf_data in &request.forecasts {
        // Parse times
        let issue_time = match chrono::DateTime::parse_from_rfc3339(&taf_data.issue_time) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(
                    location_id = %taf_data.location_id,
                    issue_time = %taf_data.issue_time,
                    error = %e,
                    "Failed to parse TAF issue time, skipping"
                );
                continue;
            }
        };

        let valid_from = match chrono::DateTime::parse_from_rfc3339(&taf_data.valid_from) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(
                    location_id = %taf_data.location_id,
                    valid_from = %taf_data.valid_from,
                    error = %e,
                    "Failed to parse TAF valid_from time, skipping"
                );
                continue;
            }
        };

        let valid_to = match chrono::DateTime::parse_from_rfc3339(&taf_data.valid_to) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(
                    location_id = %taf_data.location_id,
                    valid_to = %taf_data.valid_to,
                    error = %e,
                    "Failed to parse TAF valid_to time, skipping"
                );
                continue;
            }
        };

        // Build location
        let name = taf_data
            .name
            .clone()
            .unwrap_or_else(|| taf_data.location_id.clone());
        let mut location = Location::new(
            taf_data.location_id.clone(),
            name,
            taf_data.longitude,
            taf_data.latitude,
        );

        if let Some(elev) = taf_data.elevation_m {
            location = location.with_elevation(elev);
        }
        location = location.with_type("airport");

        locations_to_upsert.push(location);

        // Build TafForecast
        let forecast = TafForecast {
            id: None,
            location_id: taf_data.location_id.clone(),
            issue_time,
            valid_from,
            valid_to,
            raw_taf: taf_data.raw_taf.clone(),
            remarks: None,
        };

        // Build TafPeriods
        let mut periods = Vec::new();
        for period_data in &taf_data.periods {
            let period_from = match chrono::DateTime::parse_from_rfc3339(&period_data.period_from) {
                Ok(dt) => dt.with_timezone(&Utc),
                Err(e) => {
                    warn!(
                        location_id = %taf_data.location_id,
                        period_from = %period_data.period_from,
                        error = %e,
                        "Failed to parse TAF period_from time, skipping period"
                    );
                    continue;
                }
            };

            let period_to = match chrono::DateTime::parse_from_rfc3339(&period_data.period_to) {
                Ok(dt) => dt.with_timezone(&Utc),
                Err(e) => {
                    warn!(
                        location_id = %taf_data.location_id,
                        period_to = %period_data.period_to,
                        error = %e,
                        "Failed to parse TAF period_to time, skipping period"
                    );
                    continue;
                }
            };

            periods.push(TafPeriod {
                id: None,
                period_from,
                period_to,
                change_indicator: period_data.change_indicator.clone(),
                probability: period_data.probability,
                wind_direction_deg: period_data.wind_direction_deg,
                wind_speed_ms: period_data.wind_speed_ms,
                wind_gust_ms: period_data.wind_gust_ms,
                visibility_m: period_data.visibility_m,
                wx_string: period_data.wx_string.clone(),
                cloud_layers: period_data.cloud_layers.clone(),
            });
        }

        // Upsert TAF
        match catalog.upsert_taf(&forecast, &periods).await {
            Ok(_) => {
                tafs_ingested += 1;
            }
            Err(e) => {
                warn!(
                    location_id = %taf_data.location_id,
                    error = %e,
                    "Failed to upsert TAF"
                );
                errors.push(format!("{}: {}", taf_data.location_id, e));
            }
        }
    }

    // Upsert locations
    let locations_updated = match catalog.upsert_locations(&locations_to_upsert).await {
        Ok(count) => count,
        Err(e) => {
            error!(error = %e, "Failed to upsert locations");
            0
        }
    };

    let message = if errors.is_empty() {
        format!(
            "Ingested {} TAFs, updated {} locations",
            tafs_ingested, locations_updated
        )
    } else {
        format!(
            "Ingested {} TAFs, updated {} locations ({} errors)",
            tafs_ingested,
            locations_updated,
            errors.len()
        )
    };

    info!(
        source = %request.source,
        tafs_ingested = tafs_ingested,
        locations_updated = locations_updated,
        errors = errors.len(),
        "TAF ingestion completed"
    );

    (
        StatusCode::OK,
        Json(TafIngestResponse {
            success: errors.is_empty(),
            message,
            tafs_ingested,
            locations_updated,
        }),
    )
}

/// GET /status - Get ingestion status
async fn status_handler(Extension(state): Extension<Arc<ServerState>>) -> impl IntoResponse {
    let status = state.tracker.get_status().await;
    Json(status)
}

/// GET /health - Health check
async fn health_handler() -> impl IntoResponse {
    Json(HealthResponse {
        status: "ok".to_string(),
        service: "ingester".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

/// GET /metrics - Prometheus metrics
async fn metrics_handler() -> impl IntoResponse {
    // For now, return a simple placeholder
    // TODO: Integrate with actual metrics collection
    "# HELP ingester_info Ingester service information\n\
     # TYPE ingester_info gauge\n\
     ingester_info{version=\"0.1.0\"} 1\n"
}

/// Build the HTTP router.
// =============================================================================
// Storm events ingest (SPC / NOAA Storm Events: hail / wind / tornado)
// =============================================================================

/// Request body for /ingest/storm-events.
#[derive(Debug, Deserialize)]
pub struct StormEventIngestRequest {
    /// The storm event records to upsert.
    pub events: Vec<StormEventData>,
}

/// A single storm event in an ingest request.
///
/// Mirrors `storage::storm_events::StormEvent` but with RFC3339 string times,
/// matching the JSON-over-HTTP convention used by the observation endpoints.
#[derive(Debug, Deserialize)]
pub struct StormEventData {
    /// NOAA `EVENT_ID`.
    pub event_id: i64,
    /// `EPISODE_ID`.
    #[serde(default)]
    pub episode_id: Option<i64>,
    /// Normalized type: `"hail"`, `"wind"`, or `"tornado"`.
    pub event_type: String,
    /// Begin time (RFC3339).
    pub begin_time: String,
    /// End time (RFC3339).
    #[serde(default)]
    pub end_time: Option<String>,
    #[serde(default)]
    pub begin_lat: Option<f64>,
    #[serde(default)]
    pub begin_lon: Option<f64>,
    #[serde(default)]
    pub end_lat: Option<f64>,
    #[serde(default)]
    pub end_lon: Option<f64>,
    #[serde(default)]
    pub magnitude: Option<f64>,
    #[serde(default)]
    pub magnitude_unit: Option<String>,
    #[serde(default)]
    pub tor_f_scale: Option<i16>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub cz_name: Option<String>,
    #[serde(default)]
    pub cz_fips: Option<String>,
    #[serde(default)]
    pub cz_type: Option<String>,
    #[serde(default)]
    pub event_narrative: Option<String>,
    #[serde(default)]
    pub episode_narrative: Option<String>,
    #[serde(default)]
    pub report_source: Option<String>,
    #[serde(default)]
    pub damage_property: Option<String>,
    #[serde(default)]
    pub damage_crops: Option<String>,
    #[serde(default)]
    pub injuries_direct: Option<i32>,
    #[serde(default)]
    pub deaths_direct: Option<i32>,
    #[serde(default)]
    pub begin_location: Option<String>,
    #[serde(default)]
    pub tor_length_mi: Option<f64>,
    #[serde(default)]
    pub tor_width_yd: Option<f64>,
    #[serde(default)]
    pub raw: serde_json::Value,
}

/// Response for /ingest/storm-events.
#[derive(Debug, Serialize)]
pub struct StormEventIngestResponse {
    pub success: bool,
    pub message: String,
    pub events_ingested: usize,
}

/// POST /ingest/storm-events - Upsert storm event reports.
async fn ingest_storm_events_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Json(request): Json<StormEventIngestRequest>,
) -> impl IntoResponse {
    let catalog = match &state.storm_event_catalog {
        Some(c) => c,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(StormEventIngestResponse {
                    success: false,
                    message: "Storm event catalog not configured".to_string(),
                    events_ingested: 0,
                }),
            );
        }
    };

    info!(
        count = request.events.len(),
        "Received storm event ingest request"
    );

    let mut events = Vec::with_capacity(request.events.len());
    for ev in &request.events {
        let begin_time = match DateTime::parse_from_rfc3339(&ev.begin_time) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(event_id = ev.event_id, error = %e, "Bad begin_time, skipping");
                continue;
            }
        };
        let end_time = ev.end_time.as_ref().and_then(|t| {
            DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        events.push(StormEvent {
            event_id: ev.event_id,
            episode_id: ev.episode_id,
            event_type: ev.event_type.clone(),
            begin_time,
            end_time,
            begin_lat: ev.begin_lat,
            begin_lon: ev.begin_lon,
            end_lat: ev.end_lat,
            end_lon: ev.end_lon,
            magnitude: ev.magnitude,
            magnitude_unit: ev.magnitude_unit.clone(),
            tor_f_scale: ev.tor_f_scale,
            state: ev.state.clone(),
            cz_name: ev.cz_name.clone(),
            cz_fips: ev.cz_fips.clone(),
            cz_type: ev.cz_type.clone(),
            event_narrative: ev.event_narrative.clone(),
            episode_narrative: ev.episode_narrative.clone(),
            report_source: ev.report_source.clone(),
            damage_property: ev.damage_property.clone(),
            damage_crops: ev.damage_crops.clone(),
            injuries_direct: ev.injuries_direct,
            deaths_direct: ev.deaths_direct,
            begin_location: ev.begin_location.clone(),
            tor_length_mi: ev.tor_length_mi,
            tor_width_yd: ev.tor_width_yd,
            raw: ev.raw.clone(),
        });
    }

    match catalog.upsert_events(&events).await {
        Ok(n) => (
            StatusCode::OK,
            Json(StormEventIngestResponse {
                success: true,
                message: format!("Ingested {} storm events", n),
                events_ingested: n,
            }),
        ),
        Err(e) => {
            error!(error = %e, "Storm event ingest failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(StormEventIngestResponse {
                    success: false,
                    message: format!("Ingest failed: {}", e),
                    events_ingested: 0,
                }),
            )
        }
    }
}

/// Response for /ingest/storm-events/refresh-counties.
#[derive(Debug, Serialize)]
pub struct RefreshCountiesResponse {
    pub success: bool,
    pub message: String,
}

/// POST /ingest/storm-events/refresh-counties - Refresh the county aggregate
/// materialized view (monthly exposure cadence; triggered by the downloader).
async fn refresh_counties_handler(
    Extension(state): Extension<Arc<ServerState>>,
) -> impl IntoResponse {
    let catalog = match &state.storm_event_catalog {
        Some(c) => c,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(RefreshCountiesResponse {
                    success: false,
                    message: "Storm event catalog not configured".to_string(),
                }),
            );
        }
    };

    match catalog.refresh_county_counts().await {
        Ok(()) => (
            StatusCode::OK,
            Json(RefreshCountiesResponse {
                success: true,
                message: "County aggregate refreshed".to_string(),
            }),
        ),
        Err(e) => {
            error!(error = %e, "County aggregate refresh failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(RefreshCountiesResponse {
                    success: false,
                    message: format!("Refresh failed: {}", e),
                }),
            )
        }
    }
}

// =============================================================================
// Trail reports ingest (Phase 0 label archive; scripts/scrape_trail_reports.py)
// =============================================================================

/// Request body for /ingest/trail-reports.
#[derive(Debug, Deserialize)]
pub struct TrailReportIngestRequest {
    pub reports: Vec<TrailReportData>,
}

/// A single trail report in an ingest request. Mirrors
/// `storage::trail_reports::TrailReport` but with an RFC3339 string time,
/// matching the JSON-over-HTTP convention used by the other ingest endpoints.
#[derive(Debug, Deserialize)]
pub struct TrailReportData {
    pub source: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub trail_ref: Option<String>,
    #[serde(default)]
    pub feature_id: Option<i64>,
    pub reported_at: String,
    #[serde(default)]
    pub condition_raw: Option<String>,
    #[serde(default)]
    pub condition_class: Option<String>,
    #[serde(default)]
    pub lon: Option<f64>,
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub raw: serde_json::Value,
}

/// Response for /ingest/trail-reports.
#[derive(Debug, Serialize)]
pub struct TrailReportIngestResponse {
    pub success: bool,
    pub message: String,
    pub reports_ingested: usize,
}

/// POST /ingest/trail-reports - Insert/upsert trail condition reports.
async fn ingest_trail_reports_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Json(request): Json<TrailReportIngestRequest>,
) -> impl IntoResponse {
    let catalog = match &state.trail_report_catalog {
        Some(c) => c,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(TrailReportIngestResponse {
                    success: false,
                    message: "Trail report catalog not configured".to_string(),
                    reports_ingested: 0,
                }),
            );
        }
    };

    info!(
        count = request.reports.len(),
        "Received trail report ingest request"
    );

    let mut reports = Vec::with_capacity(request.reports.len());
    for r in &request.reports {
        let reported_at = match DateTime::parse_from_rfc3339(&r.reported_at) {
            Ok(dt) => dt.with_timezone(&Utc),
            Err(e) => {
                warn!(source = %r.source, error = %e, "Bad reported_at, skipping");
                continue;
            }
        };

        reports.push(TrailReport {
            source: r.source.clone(),
            source_id: r.source_id.clone(),
            trail_ref: r.trail_ref.clone(),
            feature_id: r.feature_id,
            reported_at,
            condition_raw: r.condition_raw.clone(),
            condition_class: r.condition_class.clone(),
            lon: r.lon,
            lat: r.lat,
            raw: r.raw.clone(),
        });
    }

    match catalog.insert_reports(&reports).await {
        Ok(n) => (
            StatusCode::OK,
            Json(TrailReportIngestResponse {
                success: true,
                message: format!("Ingested {} trail reports", n),
                reports_ingested: n,
            }),
        ),
        Err(e) => {
            error!(error = %e, "Trail report ingest failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(TrailReportIngestResponse {
                    success: false,
                    message: format!("Ingest failed: {}", e),
                    reports_ingested: 0,
                }),
            )
        }
    }
}

// =============================================================================
// GLM lightning ingest
// =============================================================================

/// Query parameters of `POST /ingest/lightning`.
#[derive(Debug, Deserialize)]
pub struct LightningIngestQuery {
    /// Where the granule came from (logging only).
    #[serde(default)]
    pub source_url: Option<String>,
}

/// Response of `POST /ingest/lightning`.
#[derive(Debug, Serialize)]
pub struct LightningIngestResponse {
    pub success: bool,
    pub message: String,
    pub satellite: Option<String>,
    pub platform: Option<String>,
    pub window_start: Option<DateTime<Utc>>,
    pub window_end: Option<DateTime<Utc>>,
    /// Flashes in the granule, before the CONUS clip.
    pub flashes_in_file: usize,
    /// Flashes dropped because the file gave them no usable position.
    pub flashes_skipped_invalid: usize,
    /// Flashes inside the CONUS box.
    pub flashes_in_conus: usize,
    /// Newly stored (a re-sent granule inserts 0).
    pub flashes_inserted: usize,
    /// Seconds from the end of the 20 s observation window to now: what a user
    /// pays for GLM's own downlink + the download + this ingest.
    pub latency_secs: Option<f64>,
}

impl LightningIngestResponse {
    fn failure(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            satellite: None,
            platform: None,
            window_start: None,
            window_end: None,
            flashes_in_file: 0,
            flashes_skipped_invalid: 0,
            flashes_in_conus: 0,
            flashes_inserted: 0,
            latency_secs: None,
        }
    }
}

/// POST /ingest/lightning - body is one raw GLM L2 LCFA netCDF granule.
///
/// Status codes drive the downloader's retry behaviour: `422` means the upload
/// itself is unusable (retrying cannot help, so it is dropped); `5xx` means try
/// again later.
async fn ingest_lightning_handler(
    Extension(state): Extension<Arc<ServerState>>,
    Query(query): Query<LightningIngestQuery>,
    body: Bytes,
) -> impl IntoResponse {
    let Some(catalog) = &state.lightning_catalog else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(LightningIngestResponse::failure(
                "Lightning catalog not configured",
            )),
        );
    };

    // libnetcdf is blocking and a granule takes tens of ms: keep it off the async workers.
    let bytes = body.to_vec();
    let processed = match tokio::task::spawn_blocking(move || {
        crate::lightning::process_granule(&bytes)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            warn!(source_url = ?query.source_url, error = %e, "Rejected lightning granule");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(LightningIngestResponse::failure(e.to_string())),
            );
        }
        Err(e) => {
            error!(error = %e, "Lightning parse task panicked");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(LightningIngestResponse::failure(
                    "internal error while parsing granule",
                )),
            );
        }
    };

    let inserted = match catalog.insert_flashes(&processed.flashes).await {
        Ok(ids) => ids.len(),
        Err(e) => {
            error!(error = %e, "Lightning insert failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(LightningIngestResponse::failure(format!(
                    "database error: {e}"
                ))),
            );
        }
    };

    // Recorded even when the granule had no CONUS flashes: this is the
    // freshness signal monitoring uses (see LIGHTNING_SCHEMA_SQL).
    if let Err(e) = catalog
        .record_granule(processed.satellite, processed.window_end)
        .await
    {
        warn!(error = %e, "Failed to record lightning granule progress");
    }

    let latency_secs = (Utc::now() - processed.window_end).num_milliseconds() as f64 / 1000.0;
    info!(
        satellite = processed.satellite,
        platform = %processed.platform,
        window_start = %processed.window_start,
        flashes_in_file = processed.flashes_in_file,
        skipped_invalid = processed.skipped_invalid,
        flashes_in_conus = processed.flashes.len(),
        inserted,
        latency_secs,
        "Ingested GLM granule"
    );

    (
        StatusCode::OK,
        Json(LightningIngestResponse {
            success: true,
            message: "ok".to_string(),
            satellite: Some(processed.satellite.to_string()),
            platform: Some(processed.platform),
            window_start: Some(processed.window_start),
            window_end: Some(processed.window_end),
            flashes_in_file: processed.flashes_in_file,
            flashes_skipped_invalid: processed.skipped_invalid,
            flashes_in_conus: processed.flashes.len(),
            flashes_inserted: inserted,
            latency_secs: Some(latency_secs),
        }),
    )
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/ingest", post(ingest_handler))
        .route("/ingest/observations", post(ingest_observations_handler))
        .route("/ingest/tafs", post(ingest_tafs_handler))
        .route(
            "/ingest/storm-events",
            // The downloader posts 2,000 events per batch, each with its narratives and the raw
            // CSV row (~2-3 KB), so a batch is several MB; axum's 2 MB default answered 413 and
            // those years never loaded.
            post(ingest_storm_events_handler).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/ingest/storm-events/refresh-counties",
            post(refresh_counties_handler),
        )
        .route(
            "/ingest/nws-alerts",
            // A full active feed is ~2 MB and can pass 8 MB in a big outbreak.
            post(crate::nws_alerts::ingest_nws_alerts_handler)
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/ingest/nws-zones",
            post(crate::nws_alerts::ingest_nws_zones_handler)
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/ingest/trail-reports", post(ingest_trail_reports_handler))
        .route(
            "/ingest/lightning",
            // A granule is 0.2-0.5 MB; axum's 2 MB default would reject a
            // bigger-than-usual one. 32 MB is far above any real GLM file.
            post(ingest_lightning_handler).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/status", get(status_handler))
        .route("/health", get(health_handler))
        .route("/metrics", get(metrics_handler))
        .layer(Extension(state))
}

/// Start the HTTP server. Returns after a SIGTERM or SIGINT, once the requests that were in
/// flight have been answered.
pub async fn start_server(state: Arc<ServerState>, port: u16) -> anyhow::Result<()> {
    let app = build_router(state);

    // Before binding: as PID 1 in its container the process ignores a SIGTERM it has no handler
    // for, so every `docker stop` / deploy used to end in SIGKILL after the grace period.
    let signal = shutdown_signal()?;

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!(port = port, "Starting ingester HTTP server");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_until_shutdown(listener, app, signal).await?;

    info!("Ingester HTTP server stopped");
    Ok(())
}

/// Serve `app` until `signal` resolves, then stop accepting connections and return once the
/// requests in flight have been answered (an ingest that is under way is not cut off).
async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    app: Router,
    signal: impl std::future::Future<Output = &'static str> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let name = signal.await;
            info!(
                signal = name,
                "Received shutdown signal: no new requests, finishing the ones in flight"
            );
        })
        .await
}

/// Install the handlers for SIGTERM and SIGINT now, and return a future that resolves with the
/// name of the first one to arrive. Two steps, so that a signal sent right after this returns
/// is already caught.
pub fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = &'static str>> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    Ok(async move {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = terminate.recv() => "SIGTERM",
                _ = interrupt.recv() => "SIGINT",
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await.ok();
            "Ctrl+C"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // Shutdown
    // =========================================================================

    /// `docker stop` sends SIGTERM. Send one to this very process while a request is being
    /// handled: the request is answered, then the server stops listening and returns.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_lets_the_request_in_flight_finish_and_then_stops_the_server() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Handlers first: from here on SIGTERM no longer terminates the test process.
        let signal = shutdown_signal().expect("install signal handlers");

        let app = Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(400)).await;
                "done"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_until_shutdown(listener, app, signal));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /slow HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        // Let the request reach its handler, then ask the process to stop.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success());

        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut response))
            .await
            .expect("the request in flight was never answered")
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("done"), "{response}");

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server did not stop after SIGTERM")
            .expect("server task panicked")
            .expect("server returned an error");
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "still listening after shutdown"
        );
    }

    #[tokio::test]
    async fn test_tracker_new() {
        let tracker = IngestionTracker::new();
        let status = tracker.get_status().await;
        assert!(status.active.is_empty());
        assert!(status.recent.is_empty());
        assert_eq!(status.total_completed, 0);
    }

    #[tokio::test]
    async fn test_tracker_start() {
        let tracker = IngestionTracker::new();
        tracker.start("test-id", "/path/to/file.grib2").await;

        let status = tracker.get_status().await;
        assert_eq!(status.active.len(), 1);
        assert_eq!(status.active[0].id, "test-id");
        assert_eq!(status.active[0].file_path, "/path/to/file.grib2");
        assert_eq!(status.active[0].status, "processing");
    }

    #[tokio::test]
    async fn test_tracker_complete_success() {
        let tracker = IngestionTracker::new();
        tracker.start("test-id", "/path/to/file.grib2").await;

        tracker
            .complete(
                "test-id",
                true,
                5,
                vec!["TMP".to_string(), "UGRD".to_string()],
                None,
            )
            .await;

        let status = tracker.get_status().await;
        assert!(status.active.is_empty());
        assert_eq!(status.recent.len(), 1);
        assert_eq!(status.recent[0].id, "test-id");
        assert!(status.recent[0].success);
        assert_eq!(status.recent[0].datasets_registered, 5);
        assert_eq!(status.recent[0].parameters.len(), 2);
        assert!(status.recent[0].error_message.is_none());
    }

    #[tokio::test]
    async fn test_tracker_complete_failure() {
        let tracker = IngestionTracker::new();
        tracker.start("test-id", "/path/to/file.grib2").await;

        tracker
            .complete("test-id", false, 0, vec![], Some("Parse error".to_string()))
            .await;

        let status = tracker.get_status().await;
        assert!(status.active.is_empty());
        assert_eq!(status.recent.len(), 1);
        assert!(!status.recent[0].success);
        assert_eq!(status.recent[0].datasets_registered, 0);
        assert_eq!(
            status.recent[0].error_message,
            Some("Parse error".to_string())
        );
    }

    #[tokio::test]
    async fn test_tracker_multiple_ingestions() {
        let tracker = IngestionTracker::new();

        // Start multiple ingestions
        tracker.start("id-1", "/file1.grib2").await;
        tracker.start("id-2", "/file2.grib2").await;
        tracker.start("id-3", "/file3.grib2").await;

        let status = tracker.get_status().await;
        assert_eq!(status.active.len(), 3);

        // Complete some
        tracker
            .complete("id-1", true, 3, vec!["A".into()], None)
            .await;
        tracker
            .complete("id-2", false, 0, vec![], Some("err".into()))
            .await;

        let status = tracker.get_status().await;
        assert_eq!(status.active.len(), 1); // id-3 still active
        assert_eq!(status.recent.len(), 2);
    }

    #[tokio::test]
    async fn test_tracker_max_completed_limit() {
        let tracker = IngestionTracker::new();

        // Complete more than max_completed (100)
        for i in 0..150 {
            let id = format!("id-{}", i);
            tracker.start(&id, &format!("/file{}.grib2", i)).await;
            tracker.complete(&id, true, 1, vec![], None).await;
        }

        let status = tracker.get_status().await;
        // Should be capped at max_completed (100)
        assert_eq!(status.total_completed, 100);
    }

    #[tokio::test]
    async fn test_tracker_complete_nonexistent() {
        let tracker = IngestionTracker::new();

        // Try to complete an ingestion that was never started
        tracker.complete("nonexistent", true, 1, vec![], None).await;

        let status = tracker.get_status().await;
        assert!(status.active.is_empty());
        assert!(status.recent.is_empty()); // Should not add anything
    }

    #[tokio::test]
    async fn test_tracker_duration_calculation() {
        let tracker = IngestionTracker::new();
        tracker.start("test-id", "/file.grib2").await;

        // Small delay to ensure duration > 0
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        tracker.complete("test-id", true, 1, vec![], None).await;

        let status = tracker.get_status().await;
        assert!(status.recent[0].duration_ms >= 10);
    }

    // =========================================================================
    // IngestResponse tests
    // =========================================================================

    #[test]
    fn ingest_with_failed_writes_is_an_error_and_an_empty_file_is_not() {
        // Nothing wanted in the file, nothing failed: success, the downloader may delete it.
        assert_eq!(write_failure_message(0, 0, 0), None);
        assert_eq!(write_failure_message(12, 0, 0), None);

        // MinIO down: every upload failed, nothing registered.
        let msg = write_failure_message(0, 40, 0).expect("object-store outage is an error");
        assert!(msg.contains("40 object-store write(s)"), "{msg}");

        // Postgres down: grids uploaded, none registered.
        assert!(write_failure_message(0, 0, 40).is_some());

        // A partial ingest (some grids stored, some lost) must be retried as well.
        assert!(write_failure_message(30, 1, 0).is_some());
        assert!(write_failure_message(30, 0, 1).is_some());
    }

    #[test]
    fn test_ingest_response_from_result() {
        let result = IngestionResult {
            datasets_registered: 10,
            model: "gfs".to_string(),
            reference_time: Utc::now(),
            parameters: vec!["TMP".to_string(), "UGRD".to_string(), "VGRD".to_string()],
            bytes_written: 1024 * 1024,
        };

        let response = IngestResponse::from(result);
        assert!(response.success);
        assert_eq!(response.datasets_registered, 10);
        assert_eq!(response.model, Some("gfs".to_string()));
        assert!(response.reference_time.is_some());
        assert_eq!(response.parameters.len(), 3);
        assert!(response.message.contains("10 datasets"));
    }

    // =========================================================================
    // Request/Response struct tests
    // =========================================================================

    #[test]
    fn test_ingest_request_deserialize() {
        let json = r#"{
            "file_path": "/data/gfs.grib2",
            "source_url": "https://nomads.ncep.noaa.gov/gfs.grib2",
            "model": "gfs",
            "forecast_hour": 6
        }"#;

        let request: IngestRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.file_path, "/data/gfs.grib2");
        assert_eq!(request.model, Some("gfs".to_string()));
        assert_eq!(request.forecast_hour, Some(6));
    }

    #[test]
    fn test_ingest_request_deserialize_minimal() {
        let json = r#"{"file_path": "/data/file.grib2"}"#;

        let request: IngestRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.file_path, "/data/file.grib2");
        assert!(request.model.is_none());
        assert!(request.forecast_hour.is_none());
    }

    #[test]
    fn test_observation_ingest_request_deserialize() {
        let json = r#"{
            "source": "metar",
            "observations": [
                {
                    "location_id": "KJFK",
                    "longitude": -73.7789,
                    "latitude": 40.6397,
                    "obs_time": "2024-01-15T12:00:00Z",
                    "temperature_k": 280.0
                }
            ]
        }"#;

        let request: ObservationIngestRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.source, "metar");
        assert_eq!(request.observations.len(), 1);
        assert_eq!(request.observations[0].location_id, "KJFK");
        assert_eq!(request.observations[0].temperature_k, Some(280.0));
    }

    #[test]
    fn test_health_response_serialize() {
        let response = HealthResponse {
            status: "ok".to_string(),
            service: "ingester".to_string(),
            version: "0.1.0".to_string(),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"status\":\"ok\""));
        assert!(json.contains("\"service\":\"ingester\""));
    }

    #[test]
    fn test_status_response_serialize() {
        let response = StatusResponse {
            active: vec![ActiveIngestion {
                id: "test".to_string(),
                file_path: "/file.grib2".to_string(),
                started_at: Utc::now(),
                status: "processing".to_string(),
            }],
            recent: vec![],
            total_completed: 0,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"active\""));
        assert!(json.contains("\"recent\""));
        assert!(json.contains("\"total_completed\""));
    }

    #[test]
    fn test_active_ingestion_serialize() {
        let ingestion = ActiveIngestion {
            id: "abc-123".to_string(),
            file_path: "/data/test.grib2".to_string(),
            started_at: Utc::now(),
            status: "processing".to_string(),
        };

        let json = serde_json::to_string(&ingestion).unwrap();
        assert!(json.contains("\"id\":\"abc-123\""));
        assert!(json.contains("\"status\":\"processing\""));
    }

    #[test]
    fn test_completed_ingestion_serialize() {
        let now = Utc::now();
        let completed = CompletedIngestion {
            id: "xyz-789".to_string(),
            file_path: "/data/test.grib2".to_string(),
            started_at: now,
            completed_at: now,
            duration_ms: 1500,
            success: true,
            datasets_registered: 5,
            parameters: vec!["TMP".to_string()],
            error_message: None,
        };

        let json = serde_json::to_string(&completed).unwrap();
        assert!(json.contains("\"duration_ms\":1500"));
        assert!(json.contains("\"success\":true"));
        assert!(json.contains("\"datasets_registered\":5"));
    }
}

/// `POST /ingest` must finish the file even when the client gives up halfway: the downloader
/// times out on slow ingests, and before the work was detached from the handler that left runs
/// with some parameters of a file registered and the rest missing (and the tracker entry open).
/// `#[ignore]`d (Docker):
///
/// ```text
/// cargo test -p ingester -- --ignored cancel_tests
/// ```
#[cfg(test)]
mod cancel_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::path::Path;
    use std::time::Duration;
    use storage::{Catalog, ObjectStorage, ObjectStorageConfig};
    use tower::ServiceExt;

    /// Real `hrrr.t18z.wrfsubhf01` messages: 6 parameters x 4 lead times, 24 datasets.
    const FILE: &str = "hrrr-subh_20261011_18z_f001.grib2";
    const DATASETS: i64 = 24;

    async fn datasets(catalog: &Catalog) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM datasets WHERE model = 'hrrr-subh'")
            .fetch_one(catalog.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires Docker"]
    async fn an_ingest_whose_client_hangs_up_still_registers_the_whole_file() {
        std::env::set_var(
            "CONFIG_DIR",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
        );
        let infra = test_utils::containers::TestInfrastructure::start().await;
        infra.create_minio_bucket("test-bucket").await.unwrap();
        let catalog = Catalog::connect(&infra.postgres_url()).await.unwrap();
        catalog.migrate().await.unwrap();
        let storage = Arc::new(
            ObjectStorage::new(&ObjectStorageConfig {
                endpoint: infra.minio_url(),
                bucket: "test-bucket".to_string(),
                access_key_id: "minioadmin".to_string(),
                secret_access_key: "minioadmin".to_string(),
                region: "us-east-1".to_string(),
                allow_http: true,
            })
            .unwrap(),
        );
        let state = Arc::new(ServerState {
            ingester: Ingester::new(storage, catalog.clone()),
            observation_catalog: None,
            storm_event_catalog: None,
            trail_report_catalog: None,
            lightning_catalog: None,
            nws_alert_catalog: None,
            tracker: IngestionTracker::new(),
        });
        let router = build_router(state.clone());

        let file_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/ingestion/tests/fixtures/hrrr-subh")
            .join(FILE);
        let request = Request::post("/ingest")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "file_path": file_path }).to_string(),
            ))
            .unwrap();

        // Hang up the moment the first dataset is registered, i.e. mid-file: dropping the
        // request future is exactly what the server does when the client's connection closes.
        let first_row = async {
            while datasets(&catalog).await == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            _ = router.oneshot(request) => {
                panic!("the ingest finished before it could be cancelled; nothing was tested")
            }
            _ = first_row => {}
        }
        assert!(
            datasets(&catalog).await < DATASETS,
            "cancelled after the file was done"
        );

        // The rest of the file still lands, and the tracker closes the entry.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while state.tracker.get_status().await.total_completed == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ingest never completed after the hang-up ({} of {DATASETS} datasets)",
                datasets(&catalog).await
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let status = state.tracker.get_status().await;
        assert!(status.active.is_empty(), "left open: {:?}", status.active);
        assert!(status.recent[0].success, "{:?}", status.recent[0]);
        assert_eq!(status.recent[0].datasets_registered, DATASETS as usize);
        assert_eq!(datasets(&catalog).await, DATASETS);
    }
}

/// A full downloader batch of storm events is several MB; it must be accepted, not refused with
/// 413 by axum's 2 MB default body limit. `#[ignore]`d (Docker):
///
/// ```text
/// cargo test -p ingester -- --ignored storm_events_http_tests
/// ```
#[cfg(test)]
mod storm_events_http_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use storage::{Catalog, ObjectStorage, ObjectStorageConfig};
    use tower::ServiceExt;

    /// The downloader's batch size (`storm_events_runner.rs`).
    const BATCH: usize = 2000;

    #[tokio::test]
    #[ignore = "requires Docker"]
    async fn a_full_batch_of_storm_events_is_accepted_and_stored() {
        let infra = test_utils::containers::TestInfrastructure::start().await;
        let catalog = Catalog::connect(&infra.postgres_url()).await.unwrap();
        catalog.migrate().await.unwrap();
        catalog.migrate_storm_events().await.unwrap();
        // Never contacted by this route.
        let storage = Arc::new(
            ObjectStorage::new(&ObjectStorageConfig {
                endpoint: "http://127.0.0.1:1".to_string(),
                bucket: "unused".to_string(),
                access_key_id: "x".to_string(),
                secret_access_key: "x".to_string(),
                region: "us-east-1".to_string(),
                allow_http: true,
            })
            .unwrap(),
        );
        let state = Arc::new(ServerState {
            ingester: Ingester::new(storage, catalog.clone()),
            observation_catalog: None,
            storm_event_catalog: Some(StormEventCatalog::new(catalog.pool_clone())),
            trail_report_catalog: None,
            lightning_catalog: None,
            nws_alert_catalog: None,
            tracker: IngestionTracker::new(),
        });

        // Narratives of the length real reports carry, plus the raw row, as the downloader sends.
        let narrative =
            "Quarter size hail was reported along the highway near the county line. ".repeat(10);
        let events: Vec<serde_json::Value> = (0..BATCH)
            .map(|i| {
                serde_json::json!({
                    "event_id": 9_000_000 + i as i64,
                    "episode_id": 100_000 + (i / 10) as i64,
                    "event_type": "hail",
                    "begin_time": "2000-06-01T21:30:00Z",
                    "begin_lat": 39.5 + (i % 100) as f64 * 0.01,
                    "begin_lon": -104.9,
                    "magnitude": 1.0,
                    "magnitude_unit": "in",
                    "state": "COLORADO",
                    "event_narrative": narrative,
                    "episode_narrative": narrative,
                    "raw": { "EVENT_NARRATIVE": narrative, "EPISODE_NARRATIVE": narrative },
                })
            })
            .collect();
        let body = serde_json::json!({ "events": events }).to_string();
        assert!(body.len() > 4 << 20, "batch is only {} bytes", body.len());

        let response = build_router(state)
            .oneshot(
                Request::post("/ingest/storm-events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM storm_events")
            .fetch_one(catalog.pool())
            .await
            .unwrap();
        assert_eq!(stored, BATCH as i64);

        // ... and written by ONE transaction (every row carries the writing transaction's id in
        // xmin): one WAL flush for the batch, not 2,000, and the batch lands whole or not at all.
        let transactions: i64 =
            sqlx::query_scalar("SELECT COUNT(DISTINCT xmin::text) FROM storm_events")
                .fetch_one(catalog.pool())
                .await
                .unwrap();
        assert_eq!(
            transactions, 1,
            "the batch must be written in a single transaction"
        );
    }
}
