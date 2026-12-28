//! Metadata catalog using PostgreSQL.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgPoolOptions, FromRow, PgPool};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::run_completeness::RunExpectation;

use wms_common::{BoundingBox, LayerId, WmsError, WmsResult};

/// Database connection pool and catalog operations.
///
/// `Clone` is cheap and shares the underlying connection pool (`PgPool` is
/// `Arc`-backed), so cloning does not open new connections. This lets a single
/// service hand a catalog handle to background tasks (e.g. the retention
/// tasks in `crates/retention`) without a second pool.
#[derive(Clone)]
pub struct Catalog {
    pool: PgPool,
    /// `register_dataset` calls that returned an error, shared by all clones (see
    /// `register_failure_count`).
    register_failures: Arc<AtomicU64>,
    /// Forecast hours each model schedules per run, from the model configs (WX-133).
    run_expectations: Arc<HashMap<String, RunExpectation>>,
    /// model -> (when looked up, the run defaults are answered from); see `default_run`.
    default_runs: Arc<DefaultRunCache>,
}

type DefaultRunCache = Mutex<HashMap<String, (Instant, Option<DateTime<Utc>>)>>;

/// How long a model's default run is remembered before the catalog is asked again.
const DEFAULT_RUN_TTL: Duration = Duration::from_secs(15);

/// Runs of a model with their dataset and distinct-forecast-hour counts, newest first.
/// `$2` is the model's `schedule.complete_through_hour` (NULL: count every hour); hours
/// beyond it are not counted, because completeness is judged up to it only.
const RUNS_WITH_HOUR_COUNTS_SQL: &str = "SELECT reference_time, COUNT(*) AS datasets, \
     COUNT(DISTINCT forecast_hour) \
         FILTER (WHERE $2::int IS NULL OR forecast_hour <= $2::int) AS hours \
     FROM datasets \
     WHERE model = $1 AND status = 'available' \
     GROUP BY reference_time \
     ORDER BY reference_time DESC";

/// The same for the `$3` newest runs only (the default-run lookup, which runs often).
const NEWEST_RUNS_WITH_HOUR_COUNTS_SQL: &str = "SELECT reference_time, COUNT(*) AS datasets, \
     COUNT(DISTINCT forecast_hour) \
         FILTER (WHERE $2::int IS NULL OR forecast_hour <= $2::int) AS hours \
     FROM datasets \
     WHERE model = $1 AND status = 'available' \
       AND reference_time IN ( \
           SELECT DISTINCT reference_time FROM datasets \
           WHERE model = $1 AND status = 'available' \
           ORDER BY reference_time DESC LIMIT $3) \
     GROUP BY reference_time \
     ORDER BY reference_time DESC";

/// Key of the ingest time (epoch seconds) inside a dataset's `zarr_metadata`.
pub const INGESTED_AT_KEY: &str = "ingested_at";

/// `zarr_metadata` as it is stored: the caller's, with the ingest time added (objects only).
fn stamp_ingest_revision(
    zarr_metadata: Option<&serde_json::Value>,
    ingested_at: DateTime<Utc>,
) -> Option<serde_json::Value> {
    let mut stamped = zarr_metadata?.clone();
    if let serde_json::Value::Object(map) = &mut stamped {
        map.insert(
            INGESTED_AT_KEY.to_string(),
            serde_json::Value::from(ingested_at.timestamp()),
        );
    }
    Some(stamped)
}

/// What `mark_model_expired` would mark: same predicate, counted instead of updated.
const PREVIEW_MODEL_EXPIRATION_SQL: &str =
    "SELECT COUNT(*), COALESCE(SUM(file_size), 0)::bigint FROM datasets \
     WHERE model = $1 AND reference_time < $2 AND status = 'available'";

/// (rows stored at path `$1`, how many of them are not `expired`).
const PATH_EXPIRY_STATE_SQL: &str = "SELECT COUNT(*), \
     COALESCE(SUM(CASE WHEN status = 'expired' THEN 0 ELSE 1 END), 0)::bigint \
     FROM datasets WHERE storage_path = $1";

/// A path may be purged only while it has rows and all of them are `expired`.
fn path_is_still_expired(rows: i64, not_expired: i64) -> bool {
    rows > 0 && not_expired == 0
}

/// Columns of [`DatasetRow`], for `SELECT`s over `datasets d`.
const DATASET_COLUMNS_D: &str = "d.model, d.parameter, d.level, d.reference_time, \
     d.forecast_hour, d.forecast_minute, \
     d.bbox_min_x, d.bbox_min_y, d.bbox_max_x, d.bbox_max_y, \
     d.storage_path, d.file_size, d.zarr_metadata";

/// "Latest run, earliest step" (the default tile). `$3` is the default run (NULL: newest run
/// of the parameter); `level_clause` is empty or ` AND level = $4`. Ties are broken by step
/// and then level, so the answer does not depend on the order Postgres finds the rows in.
fn latest_run_earliest_forecast_sql(with_level: bool) -> String {
    format!(
        "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
         bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
         storage_path, file_size, zarr_metadata FROM datasets \
         WHERE model = $1 AND parameter = $2 AND status = 'available' \
           AND ($3::timestamptz IS NULL OR reference_time <= $3){} \
         ORDER BY reference_time DESC, forecast_hour ASC, forecast_minute ASC, \
                  level ASC, ingested_at DESC LIMIT 1",
        if with_level { " AND level = $4" } else { "" }
    )
}

/// The `latest_run` CTE of the nearest-valid-time queries: the run (`ref_time`) they read.
/// `$3` is the default run (NULL: no bound), `$4` the wanted valid time, `level` an optional
/// ` AND level = $n`.
///
/// Normally the newest run of the parameter not after `$3`. With `reach_target` (models
/// with `schedule.complete_through_hour`, whose default run may still lack its tail) the
/// newest such run that has a step at or after `$4`, and only when no run reaches `$4` the
/// newest one: `run_completeness::choose_run_for_valid_time` is the same rule in Rust.
fn latest_run_cte_sql(level: &str, reach_target: bool) -> String {
    let newest = |extra: &str| {
        format!(
            "SELECT MAX(reference_time) FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
               AND ($3::timestamptz IS NULL OR reference_time <= $3){level}{extra}"
        )
    };
    if reach_target {
        format!(
            "latest_run AS ( SELECT COALESCE(({}), ({})) AS ref_time )",
            newest(" AND valid_time >= $4"),
            newest("")
        )
    } else {
        format!("latest_run AS ( SELECT ({}) AS ref_time )", newest(""))
    }
}

/// "Step of the default run whose valid time is nearest `$4`", one row. `$3` as above;
/// with a level it is `$5`. `valid_time` includes the minute of sub-hourly steps.
/// `reach_target`: see [`latest_run_cte_sql`].
fn forecast_closest_to_time_sql(with_level: bool, reach_target: bool) -> String {
    let level = if with_level { " AND level = $5" } else { "" };
    let d_level = if with_level { " AND d.level = $5" } else { "" };
    let latest_run = latest_run_cte_sql(level, reach_target);
    format!(
        "WITH {latest_run} \
         SELECT {DATASET_COLUMNS_D} \
         FROM datasets d, latest_run lr \
         WHERE d.model = $1 AND d.parameter = $2 AND d.status = 'available' \
           AND d.reference_time = lr.ref_time{d_level} \
         ORDER BY ABS(EXTRACT(EPOCH FROM (d.valid_time - $4))) ASC, \
                  d.valid_time ASC, d.level ASC \
         LIMIT 1"
    )
}

/// Every level of the step of the default run whose valid time is nearest `$4`.
/// `reach_target`: see [`latest_run_cte_sql`].
fn all_levels_forecast_at_time_sql(reach_target: bool) -> String {
    let latest_run = latest_run_cte_sql("", reach_target);
    format!(
        "WITH {latest_run}, \
         best_forecast AS ( \
             SELECT d.forecast_hour, d.forecast_minute \
             FROM datasets d, latest_run lr \
             WHERE d.model = $1 AND d.parameter = $2 AND d.status = 'available' \
               AND d.reference_time = lr.ref_time \
             ORDER BY ABS(EXTRACT(EPOCH FROM (d.valid_time - $4))) ASC, d.valid_time ASC \
             LIMIT 1 \
         ) \
         SELECT {DATASET_COLUMNS_D} \
         FROM datasets d, latest_run lr, best_forecast bf \
         WHERE d.model = $1 AND d.parameter = $2 AND d.status = 'available' \
           AND d.reference_time = lr.ref_time \
           AND d.forecast_hour = bf.forecast_hour \
           AND d.forecast_minute = bf.forecast_minute \
         ORDER BY d.level"
    )
}

impl Catalog {
    /// Create a new catalog connection from database URL with default pool size.
    pub async fn connect(database_url: &str) -> WmsResult<Self> {
        Self::connect_with_pool_size(database_url, 10).await
    }

    /// Create a new catalog connection from database URL with custom pool size.
    pub async fn connect_with_pool_size(
        database_url: &str,
        max_connections: u32,
    ) -> WmsResult<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(database_url)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Connection failed: {}", e)))?;

        let run_expectations = match crate::run_completeness::models_dir_from_env() {
            Some(dir) => crate::run_completeness::load_run_expectations(&dir),
            None => HashMap::new(),
        };
        tracing::info!(
            models = run_expectations.len(),
            "Catalog: forecast models whose default run must be complete"
        );

        Ok(Self {
            pool,
            register_failures: Arc::new(AtomicU64::new(0)),
            run_expectations: Arc::new(run_expectations),
            default_runs: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Replace the per-model run expectations (loaded from the model configs at connect).
    pub fn with_run_expectations(mut self, expectations: HashMap<String, RunExpectation>) -> Self {
        self.run_expectations = Arc::new(expectations);
        self.default_runs = Arc::new(Mutex::new(HashMap::new()));
        self
    }

    /// The forecast hours `model` schedules per run, when its config says.
    pub fn run_expectation(&self, model: &str) -> Option<&RunExpectation> {
        self.run_expectations.get(model)
    }

    /// `schedule.complete_through_hour` of `model`, when its config sets one.
    fn complete_through_hour(&self, model: &str) -> Option<i32> {
        self.run_expectations
            .get(model)
            .and_then(|e| e.complete_through_hour())
            .map(|h| h as i32)
    }

    /// Every run of a model: (reference_time, datasets, distinct forecast hours), newest
    /// first. The hour count is what run completeness is judged by: for a model with
    /// `schedule.complete_through_hour` it counts the hours up to that hour only.
    pub async fn get_model_runs_with_hour_counts(
        &self,
        model: &str,
    ) -> WmsResult<Vec<(DateTime<Utc>, i64, i64)>> {
        sqlx::query_as::<_, (DateTime<Utc>, i64, i64)>(RUNS_WITH_HOUR_COUNTS_SQL)
            .bind(model)
            .bind(self.complete_through_hour(model))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))
    }

    /// The run that requests naming no time are answered from: the newest COMPLETE run of
    /// the model (see [`crate::run_completeness`]). `None` when the model has no run
    /// expectation (or no data, or the lookup failed): callers then use the newest run of
    /// the parameter, as before. Remembered for [`DEFAULT_RUN_TTL`].
    pub async fn default_run(&self, model: &str) -> Option<DateTime<Utc>> {
        let expectation = self.run_expectations.get(model)?;
        if let Ok(cache) = self.default_runs.lock() {
            if let Some((at, run)) = cache.get(model) {
                if at.elapsed() < DEFAULT_RUN_TTL {
                    return *run;
                }
            }
        }
        let runs = sqlx::query_as::<_, (DateTime<Utc>, i64, i64)>(NEWEST_RUNS_WITH_HOUR_COUNTS_SQL)
            .bind(model)
            .bind(self.complete_through_hour(model))
            .bind(crate::run_completeness::DEFAULT_RUN_LOOKBACK as i64)
            .fetch_all(&self.pool)
            .await;
        let run = match runs {
            Ok(runs) => {
                let runs: Vec<(DateTime<Utc>, i64)> = runs
                    .into_iter()
                    .map(|(run, _, hours)| (run, hours))
                    .collect();
                crate::run_completeness::choose_default_run(&runs, Some(expectation))
            }
            Err(e) => {
                tracing::warn!(model = %model, error = %e, "Default-run lookup failed; using the newest run");
                None
            }
        };
        if let Ok(mut cache) = self.default_runs.lock() {
            cache.insert(model.to_string(), (Instant::now(), run));
        }
        run
    }

    /// Number of `register_dataset` calls that have failed on this catalog (all clones).
    ///
    /// Ingestion logs and skips a dataset it could not register, so a caller compares this
    /// counter before and after an ingest to tell a catalog outage from a file that held
    /// nothing wanted.
    pub fn register_failure_count(&self) -> u64 {
        self.register_failures.load(Ordering::Relaxed)
    }

    /// Run database migrations for gridded datasets.
    ///
    /// Runs at every wms-api and ingester start, so on a schema that is already current it must
    /// not ask for a lock on `datasets` at all: an `ALTER TABLE ... IF [NOT] EXISTS` waits for
    /// `ACCESS EXCLUSIVE` before it looks whether there is anything to do, and every reader and
    /// writer of the table then queues behind that waiting request (the 2026-10-26 incident).
    /// Columns, indexes and the old constraint are therefore looked up in the system catalogs
    /// first, and DDL that is really needed runs under a short `lock_timeout` and is tried again,
    /// so a blocked migration fails the start instead of stalling the table.
    pub async fn migrate(&self) -> WmsResult<()> {
        const WHAT: &str = "Datasets";
        apply_schema(&self.pool, SCHEMA_SQL, WHAT).await?;
        // Order matters on a database from before sub-hourly products: the column, then the
        // unique key that includes it, and only then the old key goes.
        add_missing_columns(&self.pool, "datasets", &DATASETS_ADDED_COLUMNS, WHAT).await?;
        apply_schema(&self.pool, DATASETS_INDEXES_SQL, WHAT).await?;
        drop_constraint_if_present(&self.pool, "datasets", DATASETS_OLD_UNIQUE_KEY, WHAT).await
    }

    /// Run database migrations for point observations (requires PostGIS).
    ///
    /// This creates the `locations` and `observations` tables with PostGIS
    /// spatial indexing. Call this after `migrate()` if observation support is needed.
    pub async fn migrate_observations(&self) -> WmsResult<()> {
        for statement in OBSERVATIONS_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!("Observations migration failed: {}", e))
                    })?;
            }
        }

        Ok(())
    }

    /// Run database migrations for storm events (requires PostGIS).
    ///
    /// Creates the `tiger_counties` and `storm_events` tables plus the
    /// `mv_county_event_counts` materialized view. Call this after
    /// `migrate_observations()` (which enables PostGIS).
    pub async fn migrate_storm_events(&self) -> WmsResult<()> {
        migrate_storm_events_schema(&self.pool).await
    }

    /// Run database migrations for linear features (trails/tracks; requires PostGIS).
    ///
    /// Creates the `linear_features` table backing the EDR `trails` collection.
    /// Call this after `migrate_observations()` (which enables PostGIS, unaccent,
    /// and pg_trgm).
    pub async fn migrate_linear_features(&self) -> WmsResult<()> {
        for statement in LINEAR_FEATURES_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!("Linear features migration failed: {}", e))
                    })?;
            }
        }

        Ok(())
    }

    /// Run database migrations for trail condition reports (requires PostGIS).
    ///
    /// Phase-0 label archive for the trail-conditions design (see
    /// `docs/trail-conditions-design.md`). Call this after
    /// `migrate_observations()` (which enables PostGIS).
    pub async fn migrate_trail_reports(&self) -> WmsResult<()> {
        for statement in TRAIL_REPORTS_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!("Trail reports migration failed: {}", e))
                    })?;
            }
        }

        Ok(())
    }

    /// Run database migrations for per-segment trail condition output
    /// (requires PostGIS, though the table itself has no geometry column --
    /// geometry lives in `linear_features`; this just needs PostGIS enabled
    /// first in the migration sequence).
    ///
    /// Written to by `services/trail-physics` (Python), not by any Rust
    /// service. Call this after `migrate_linear_features()`.
    pub async fn migrate_segment_conditions(&self) -> WmsResult<()> {
        const WHAT: &str = "Segment conditions";
        apply_schema(&self.pool, SEGMENT_CONDITIONS_SCHEMA_SQL, WHAT).await?;
        add_missing_columns(
            &self.pool,
            "segment_conditions",
            &SEGMENT_CONDITIONS_ADDED_COLUMNS,
            WHAT,
        )
        .await
    }

    /// Run database migrations for `trail_physics_progress` -- the durable
    /// work ledger `services/trail-physics` uses to track which
    /// (model, reference_time, forecast_hour) combinations it has already
    /// processed (Session 12: replaces reprocessing every HRRR run on
    /// every poll cycle with an incremental, ingest-keyed job queue).
    ///
    /// Written to by `services/trail-physics` (Python), same as
    /// `segment_conditions`. Call this after `migrate_segment_conditions()`.
    pub async fn migrate_trail_physics_progress(&self) -> WmsResult<()> {
        for statement in TRAIL_PHYSICS_PROGRESS_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!(
                            "Trail physics progress migration failed: {}",
                            e
                        ))
                    })?;
            }
        }

        Ok(())
    }

    /// Run database migrations for `lightning_flashes` -- GOES GLM lightning
    /// flashes written by the ingester (`/ingest/lightning`) and read by the EDR
    /// `glm-lightning` collection. Requires PostGIS (call after
    /// `migrate_observations()`, which enables it).
    pub async fn migrate_lightning(&self) -> WmsResult<()> {
        for statement in LIGHTNING_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!("Lightning migration failed: {}", e))
                    })?;
            }
        }

        Ok(())
    }

    /// Run database migrations for NWS alerts (requires PostGIS).
    ///
    /// Creates `nws_zones`, `nws_alerts` and `nws_alerts_status`. Call after
    /// `migrate_observations()` (which enables PostGIS).
    pub async fn migrate_nws_alerts(&self) -> WmsResult<()> {
        for statement in NWS_ALERTS_SCHEMA_SQL.split(';') {
            let trimmed = statement.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| {
                        WmsError::DatabaseError(format!("NWS alerts migration failed: {}", e))
                    })?;
            }
        }
        self.add_nws_alerts_columns().await
    }

    /// Add the [`NWS_ALERTS_ADDED_COLUMNS`] a table made by an older release lacks.
    ///
    /// `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` takes an `ACCESS EXCLUSIVE` lock before it looks
    /// whether the column is there, and the EDR API's reads queue behind a waiting lock request:
    /// run at every start, it would stall them whenever a transaction on `nws_alerts` is still
    /// open (they run under a time limit, so they would fail). So the columns are looked up first
    /// and the `ALTER` runs only for one that is missing, under a `lock_timeout` short enough that
    /// the queue behind it never builds up, and is tried again.
    async fn add_nws_alerts_columns(&self) -> WmsResult<()> {
        add_missing_columns(
            &self.pool,
            "nws_alerts",
            &NWS_ALERTS_ADDED_COLUMNS,
            "NWS alerts",
        )
        .await
    }

    /// Get a reference to the underlying connection pool.
    ///
    /// This allows creating an `ObservationCatalog` that shares the same pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Clone the connection pool for use in other components.
    pub fn pool_clone(&self) -> PgPool {
        self.pool.clone()
    }

    /// Register a new ingested dataset.
    pub async fn register_dataset(&self, entry: &CatalogEntry) -> WmsResult<Uuid> {
        let id = Uuid::new_v4();
        // One instant for the column and for the copy inside zarr_metadata, which is what
        // readers of a `CatalogEntry` see (`CatalogEntry::ingest_revision`, WX-141)
        let ingested_at = Utc::now();
        let zarr_metadata = stamp_ingest_revision(entry.zarr_metadata.as_ref(), ingested_at);

        sqlx::query(
            r#"
            INSERT INTO datasets (
                id, model, parameter, level,
                reference_time, forecast_hour, valid_time,
                bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y,
                storage_path, file_size, ingested_at, status, zarr_metadata,
                forecast_minute
            ) VALUES (
                $1, $2, $3, $4,
                $5, $6, $7,
                $8, $9, $10, $11,
                $12, $13, $14, $15, $16,
                $17
            )
            ON CONFLICT (model, parameter, level, reference_time, forecast_hour, forecast_minute)
            DO UPDATE SET
                storage_path = EXCLUDED.storage_path,
                file_size = EXCLUDED.file_size,
                ingested_at = EXCLUDED.ingested_at,
                status = EXCLUDED.status,
                zarr_metadata = EXCLUDED.zarr_metadata
            "#,
        )
        .bind(id)
        .bind(&entry.model)
        .bind(&entry.parameter)
        .bind(&entry.level)
        .bind(entry.reference_time)
        .bind(entry.forecast_hour as i32)
        .bind(entry.valid_time())
        .bind(entry.bbox.min_x)
        .bind(entry.bbox.min_y)
        .bind(entry.bbox.max_x)
        .bind(entry.bbox.max_y)
        .bind(&entry.storage_path)
        .bind(entry.file_size as i64)
        .bind(ingested_at)
        .bind("available")
        .bind(&zarr_metadata)
        .bind(entry.forecast_minute as i16)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            self.register_failures.fetch_add(1, Ordering::Relaxed);
            WmsError::DatabaseError(format!("Insert failed: {}", e))
        })?;

        Ok(id)
    }

    /// Find datasets matching query criteria.
    pub async fn find_datasets(&self, query: &DatasetQuery) -> WmsResult<Vec<CatalogEntry>> {
        // TODO: implement dynamic query building using these variables
        let mut _sql = String::from(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets WHERE status = 'available'",
        );

        let mut _params: Vec<String> = Vec::new();
        let mut _param_idx = 1;

        if let Some(model) = &query.model {
            _sql.push_str(&format!(" AND model = ${}", _param_idx));
            _params.push(model.clone());
            _param_idx += 1;
        }

        if let Some(parameter) = &query.parameter {
            _sql.push_str(&format!(" AND parameter = ${}", _param_idx));
            _params.push(parameter.clone());
            _param_idx += 1;
        }

        // For now, use a simpler approach - full query building would need runtime SQL
        let rows = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets WHERE status = 'available' \
             ORDER BY valid_time DESC LIMIT 100",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Get aggregated statistics per model.
    /// Returns (model_id, dataset_count, parameter_count, last_ingest_time, parameters_list)
    pub async fn get_model_stats(&self) -> WmsResult<Vec<ModelStats>> {
        #[derive(sqlx::FromRow)]
        struct ModelStatsRow {
            model: String,
            dataset_count: i64,
            param_count: i64,
            last_ingest: Option<chrono::DateTime<Utc>>,
        }

        let rows = sqlx::query_as::<_, ModelStatsRow>(
            "SELECT model, COUNT(*) as dataset_count, \
             COUNT(DISTINCT parameter) as param_count, \
             MAX(reference_time) as last_ingest \
             FROM datasets WHERE status = 'available' \
             GROUP BY model ORDER BY model",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        // Also get parameter names per model
        #[derive(sqlx::FromRow)]
        struct ParamRow {
            model: String,
            parameter: String,
        }

        let param_rows = sqlx::query_as::<_, ParamRow>(
            "SELECT DISTINCT model, parameter FROM datasets WHERE status = 'available' ORDER BY model, parameter",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        // Group parameters by model
        let mut params_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for row in param_rows {
            params_map.entry(row.model).or_default().push(row.parameter);
        }

        Ok(rows
            .into_iter()
            .map(|r| ModelStats {
                model: r.model.clone(),
                dataset_count: r.dataset_count as u64,
                parameter_count: r.param_count as u64,
                last_ingest: r.last_ingest,
                parameters: params_map.remove(&r.model).unwrap_or_default(),
            })
            .collect())
    }

    /// Per-model freshness for monitoring: available dataset count, newest reference
    /// (run/valid) time and newest `ingested_at`, in a single aggregate query.
    pub async fn get_model_freshness(&self) -> WmsResult<Vec<ModelFreshness>> {
        let rows =
            sqlx::query_as::<_, (String, i64, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
                "SELECT model, COUNT(*), MAX(reference_time), MAX(ingested_at) \
             FROM datasets WHERE status = 'available' \
             GROUP BY model ORDER BY model",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(
                |(model, dataset_count, latest_reference_time, latest_ingested_at)| {
                    ModelFreshness {
                        model,
                        dataset_count: dataset_count.max(0) as u64,
                        latest_reference_time,
                        latest_ingested_at,
                    }
                },
            )
            .collect())
    }

    /// Get the most recent dataset for a layer.
    pub async fn get_latest(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY valid_time DESC, reference_time DESC, level ASC, ingested_at DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Find dataset closest to requested valid time.
    pub async fn find_by_time(
        &self,
        model: &str,
        parameter: &str,
        valid_time: DateTime<Utc>,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY ABS(EXTRACT(EPOCH FROM (valid_time - $3))) ASC, \
                      reference_time DESC, level ASC, ingested_at DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(valid_time)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Every available dataset for `model`/`parameter` whose valid time lies in
    /// `[from, to]` (both inclusive), optionally restricted to one `level`, oldest first, with
    /// its valid time. For equal valid times the newest run comes first (then the most recently
    /// ingested): a forecast model has one dataset per run for every instant, and the best answer for
    /// an instant is the newest run's, whatever order the files happened to be ingested in.
    ///
    /// One query for a whole time series. `find_by_time` / `find_by_time_and_level` answer
    /// "which dataset is nearest to this instant" and are run once per step, so a 72-step
    /// series meant 72 sequential round trips. The caller matches steps against this list in
    /// memory.
    pub async fn find_datasets_in_valid_time_range(
        &self,
        model: &str,
        parameter: &str,
        level: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> WmsResult<Vec<(DateTime<Utc>, CatalogEntry)>> {
        self.query_valid_time_range(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata, valid_time FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
               AND ($3::text IS NULL OR level = $3) \
               AND valid_time >= $4 AND valid_time <= $5 \
             ORDER BY valid_time ASC, reference_time DESC, ingested_at DESC",
            model,
            parameter,
            level,
            from,
            to,
        )
        .await
    }

    /// Like [`find_datasets_in_valid_time_range`](Self::find_datasets_in_valid_time_range), but
    /// ONE dataset per distinct valid time: the one that function lists first for that instant
    /// (newest run, then most recently ingested), which is also the one
    /// `find_by_time[_and_level]` picks when that instant is its nearest. A forecast series only
    /// ever uses that first dataset, and a model keeps many runs, so this returns a fraction of
    /// the rows (and of their `zarr_metadata` documents) for the same answer.
    pub async fn find_newest_datasets_in_valid_time_range(
        &self,
        model: &str,
        parameter: &str,
        level: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> WmsResult<Vec<(DateTime<Utc>, CatalogEntry)>> {
        self.query_valid_time_range(
            "SELECT DISTINCT ON (valid_time) \
             model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata, valid_time FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
               AND ($3::text IS NULL OR level = $3) \
               AND valid_time >= $4 AND valid_time <= $5 \
             ORDER BY valid_time ASC, reference_time DESC, ingested_at DESC",
            model,
            parameter,
            level,
            from,
            to,
        )
        .await
    }

    /// Shared body of the two range queries above: `sql` takes `$1..$5` as
    /// `model, parameter, level, from, to` and selects `DatasetRow`'s columns plus `valid_time`.
    async fn query_valid_time_range(
        &self,
        sql: &str,
        model: &str,
        parameter: &str,
        level: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> WmsResult<Vec<(DateTime<Utc>, CatalogEntry)>> {
        #[derive(FromRow)]
        struct RangeRow {
            #[sqlx(flatten)]
            row: DatasetRow,
            valid_time: DateTime<Utc>,
        }

        let rows = sqlx::query_as::<_, RangeRow>(sql)
            .bind(model)
            .bind(parameter)
            .bind(level)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| (r.valid_time, r.row.into()))
            .collect())
    }

    /// Find dataset closest to requested valid time at a specific level.
    pub async fn find_by_time_and_level(
        &self,
        model: &str,
        parameter: &str,
        valid_time: DateTime<Utc>,
        level: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND level = $4 AND status = 'available' \
             ORDER BY ABS(EXTRACT(EPOCH FROM (valid_time - $3))) ASC, \
                      reference_time DESC, level ASC, ingested_at DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(valid_time)
        .bind(level)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Find dataset by forecast hour.
    pub async fn find_by_forecast_hour(
        &self,
        model: &str,
        parameter: &str,
        forecast_hour: u32,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND forecast_hour = $3 AND forecast_minute = 0 AND status = 'available' \
             ORDER BY reference_time DESC, level ASC, ingested_at DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(forecast_hour as i32)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get available time steps for a layer.
    pub async fn get_available_times(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<DateTime<Utc>>> {
        let rows = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT valid_time FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY valid_time DESC",
        )
        .bind(model)
        .bind(parameter)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get list of available models.
    pub async fn list_models(&self) -> WmsResult<Vec<String>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT model FROM datasets WHERE status = 'available' ORDER BY model",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get list of parameters for a model.
    pub async fn list_parameters(&self, model: &str) -> WmsResult<Vec<String>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT parameter FROM datasets WHERE model = $1 AND status = 'available' ORDER BY parameter"
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get recently ingested datasets (last N minutes).
    pub async fn get_recent_ingestions(&self, minutes: i64) -> WmsResult<Vec<CatalogEntry>> {
        let cutoff = Utc::now() - chrono::Duration::minutes(minutes);
        let rows = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE ingested_at > $1 AND status = 'available' \
             ORDER BY ingested_at DESC LIMIT 50",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Mark old datasets for cleanup.
    pub async fn mark_expired(&self, older_than: DateTime<Utc>) -> WmsResult<u64> {
        let result = sqlx::query(
            "UPDATE datasets SET status = 'expired' WHERE valid_time < $1 AND status = 'available'",
        )
        .bind(older_than)
        .execute(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Update failed: {}", e)))?;

        Ok(result.rows_affected())
    }

    /// Mark old datasets for a specific model as expired based on retention hours.
    /// Uses reference_time (model run initialization time) for simpler, more predictable cleanup.
    pub async fn mark_model_expired(
        &self,
        model: &str,
        older_than: DateTime<Utc>,
    ) -> WmsResult<u64> {
        let result = sqlx::query(
            "UPDATE datasets SET status = 'expired' WHERE model = $1 AND reference_time < $2 AND status = 'available'",
        )
        .bind(model)
        .bind(older_than)
        .execute(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Update failed: {}", e)))?;

        Ok(result.rows_affected())
    }

    /// Mark old datasets for a specific model as expired, but protect specified runs.
    ///
    /// This is the main retention safeguard method. It marks datasets as expired if:
    /// - reference_time < older_than (exceeds retention period)
    /// - reference_time is NOT in the protected_runs list
    ///
    /// This ensures we always keep at least N recent runs even during ingestion outages.
    pub async fn mark_model_expired_except_runs(
        &self,
        model: &str,
        older_than: DateTime<Utc>,
        protected_runs: &[DateTime<Utc>],
    ) -> WmsResult<u64> {
        if protected_runs.is_empty() {
            // No protection, use standard expiration
            return self.mark_model_expired(model, older_than).await;
        }

        // Build the query with protected runs excluded
        // We need to use a parameterized IN clause
        let placeholders: Vec<String> = (3..=protected_runs.len() + 2)
            .map(|i| format!("${}", i))
            .collect();
        let in_clause = placeholders.join(", ");

        let query = format!(
            "UPDATE datasets SET status = 'expired' \
             WHERE model = $1 AND reference_time < $2 AND status = 'available' \
             AND reference_time NOT IN ({})",
            in_clause
        );

        let mut query_builder = sqlx::query(&query).bind(model).bind(older_than);

        for run in protected_runs {
            query_builder = query_builder.bind(*run);
        }

        let result = query_builder
            .execute(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Update failed: {}", e)))?;

        Ok(result.rows_affected())
    }

    /// Get all runs (reference_times) for a model with their dataset counts.
    ///
    /// Returns a list of (reference_time, dataset_count) tuples, ordered by reference_time DESC.
    /// This is used to determine run completeness and decide which runs to protect.
    pub async fn get_model_runs_with_counts(
        &self,
        model: &str,
    ) -> WmsResult<Vec<(DateTime<Utc>, i64)>> {
        let rows = sqlx::query_as::<_, (DateTime<Utc>, i64)>(
            "SELECT reference_time, COUNT(*) as count \
             FROM datasets \
             WHERE model = $1 AND status = 'available' \
             GROUP BY reference_time \
             ORDER BY reference_time DESC",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get the count of distinct forecast hours for a specific run.
    ///
    /// This is used to determine if a run is "complete" by comparing against expected forecast hours.
    pub async fn count_run_forecast_hours(
        &self,
        model: &str,
        reference_time: DateTime<Utc>,
    ) -> WmsResult<i64> {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT forecast_hour) \
             FROM datasets \
             WHERE model = $1 AND reference_time = $2 AND status = 'available'",
        )
        .bind(model)
        .bind(reference_time)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(count)
    }

    /// Get storage paths for expired datasets (for deletion from object storage).
    pub async fn get_expired_storage_paths(&self) -> WmsResult<Vec<String>> {
        let paths = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT storage_path FROM datasets WHERE status = 'expired'",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(paths)
    }

    /// Delete ALL expired dataset records from the database, whether or not
    /// their files have actually been removed from object storage.
    ///
    /// Call this only AFTER deleting files from object storage. Retention no
    /// longer uses it (a storage failure would orphan the objects of the rows
    /// it blindly drops); it deletes incrementally with
    /// [`Catalog::delete_expired_by_paths`] instead.
    pub async fn delete_expired(&self) -> WmsResult<u64> {
        let result = sqlx::query("DELETE FROM datasets WHERE status = 'expired'")
            .execute(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Delete failed: {}", e)))?;

        Ok(result.rows_affected())
    }

    /// Delete the expired dataset records whose `storage_path` is in `paths`.
    ///
    /// Call this AFTER the files behind `paths` were removed from object
    /// storage. Only rows still marked `expired` are touched, so a path that
    /// has since been re-registered as available is left alone, and expired
    /// rows whose storage delete failed (not passed in) stay for the next
    /// cleanup cycle to retry. Returns the number of rows deleted.
    pub async fn delete_expired_by_paths(&self, paths: &[String]) -> WmsResult<u64> {
        if paths.is_empty() {
            return Ok(0);
        }

        let result =
            sqlx::query("DELETE FROM datasets WHERE status = 'expired' AND storage_path = ANY($1)")
                .bind(paths)
                .execute(&self.pool)
                .await
                .map_err(|e| WmsError::DatabaseError(format!("Delete failed: {}", e)))?;

        Ok(result.rows_affected())
    }

    /// Whether every dataset row stored at `path` is still marked `expired` (WX-137).
    ///
    /// `false` as soon as one row of the path is `available` again (a re-ingest upserted it)
    /// and also when the path has no row left. Retention asks this immediately before it
    /// deletes the path's objects.
    pub async fn is_path_still_expired(&self, path: &str) -> WmsResult<bool> {
        let (rows, not_expired) = sqlx::query_as::<_, (i64, i64)>(PATH_EXPIRY_STATE_SQL)
            .bind(path)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;
        Ok(path_is_still_expired(rows, not_expired))
    }

    /// Get count of expired datasets.
    pub async fn count_expired(&self) -> WmsResult<i64> {
        let count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM datasets WHERE status = 'expired'")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(count)
    }

    /// Preview what datasets would be expired for a specific model based on retention.
    /// Returns count and total size of datasets that would be purged.
    ///
    /// Filters on `reference_time`, exactly like the real expiry
    /// ([`Catalog::mark_model_expired`]); it used to filter on `valid_time`, which counted
    /// the early hours of runs that are not expiring and missed the late hours of runs that
    /// are (WX-142). The runs retention protects (`keep_latest_runs`, newest complete run)
    /// are NOT subtracted here, so the preview is an upper bound.
    pub async fn preview_model_expiration(
        &self,
        model: &str,
        older_than: DateTime<Utc>,
    ) -> WmsResult<PurgePreview> {
        let row = sqlx::query_as::<_, (i64, Option<i64>)>(PREVIEW_MODEL_EXPIRATION_SQL)
            .bind(model)
            .bind(older_than)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(PurgePreview {
            dataset_count: row.0 as u64,
            total_size_bytes: row.1.unwrap_or(0) as u64,
        })
    }

    /// Get the oldest dataset time for a model (for calculating when next purge will happen).
    pub async fn get_oldest_dataset_time(&self, model: &str) -> WmsResult<Option<DateTime<Utc>>> {
        // MIN returns NULL when no rows match, so we use Option<Option<DateTime>>
        let oldest = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT MIN(valid_time) FROM datasets WHERE model = $1 AND status = 'available'",
        )
        .bind(model)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(oldest)
    }

    /// Get available model run times (reference_time) for a model/parameter.
    pub async fn get_available_runs(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<DateTime<Utc>>> {
        let rows = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT reference_time FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY reference_time DESC",
        )
        .bind(model)
        .bind(parameter)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get available forecast hours for a model/parameter.
    pub async fn get_available_forecast_hours(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<i32>> {
        let rows = sqlx::query_scalar::<_, i32>(
            "SELECT DISTINCT forecast_hour FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY forecast_hour ASC",
        )
        .bind(model)
        .bind(parameter)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get available levels for a model/parameter.
    pub async fn get_available_levels(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<String>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT level FROM datasets \
             WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY level ASC",
        )
        .bind(model)
        .bind(parameter)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Find dataset by forecast hour and level.
    pub async fn find_by_forecast_hour_and_level(
        &self,
        model: &str,
        parameter: &str,
        forecast_hour: u32,
        level: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND forecast_hour = $3 AND forecast_minute = 0 AND level = $4 AND status = 'available' \
             ORDER BY reference_time DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(forecast_hour as i32)
        .bind(level)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get the most recent dataset for a layer at a specific level.
    pub async fn get_latest_at_level(
        &self,
        model: &str,
        parameter: &str,
        level: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND level = $3 AND status = 'available' \
             ORDER BY valid_time DESC, reference_time DESC, level ASC, ingested_at DESC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(level)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get dataset from latest run with earliest forecast hour.
    /// This is the preferred default: most recent model run, but showing analysis/F00.
    ///
    /// "Latest run" is the newest COMPLETE run of the model when its config schedules
    /// forecast hours (see [`crate::run_completeness`]): a run that is still arriving does
    /// not become the default until its last hour is in.
    pub async fn get_latest_run_earliest_forecast(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let default_run = self.default_run(model).await;
        let row = sqlx::query_as::<_, DatasetRow>(&latest_run_earliest_forecast_sql(false))
            .bind(model)
            .bind(parameter)
            .bind(default_run)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get dataset from latest run with earliest forecast hour at a specific level.
    pub async fn get_latest_run_earliest_forecast_at_level(
        &self,
        model: &str,
        parameter: &str,
        level: &str,
    ) -> WmsResult<Option<CatalogEntry>> {
        let default_run = self.default_run(model).await;
        let row = sqlx::query_as::<_, DatasetRow>(&latest_run_earliest_forecast_sql(true))
            .bind(model)
            .bind(parameter)
            .bind(default_run)
            .bind(level)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get the forecast entry from the latest run with valid_time closest to now.
    ///
    /// For a given model/parameter/level, this finds:
    /// 1. The latest available COMPLETE model run (see `get_latest_run_earliest_forecast`)
    /// 2. The step of that run whose valid time is closest to now
    ///
    /// This is useful for getting the most relevant "current" forecast data.
    pub async fn get_forecast_closest_to_now(
        &self,
        model: &str,
        parameter: &str,
        level: Option<&str>,
    ) -> WmsResult<Option<CatalogEntry>> {
        let now = Utc::now();
        let default_run = self.default_run(model).await;

        let sql = forecast_closest_to_time_sql(
            level.is_some(),
            self.complete_through_hour(model).is_some(),
        );
        let mut query = sqlx::query_as::<_, DatasetRow>(&sql)
            .bind(model)
            .bind(parameter)
            .bind(default_run)
            .bind(now);
        if let Some(lvl) = level {
            query = query.bind(lvl);
        }
        let row = query
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get all forecast entries from the latest run for a parameter, one per level,
    /// with forecast hour closest to now for each.
    ///
    /// Returns entries for all available levels at the optimal forecast hour.
    pub async fn get_all_levels_forecast_closest_to_now(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<CatalogEntry>> {
        self.get_all_levels_forecast_at_time(model, parameter, Utc::now())
            .await
    }

    /// Get all levels for forecast data whose valid time is closest to
    /// `target`. Uses the latest COMPLETE reference_time (model run) and picks the
    /// step (hour and minute) whose valid time is nearest `target`. Powers point
    /// forecasts "at a particular timestamp".
    pub async fn get_all_levels_forecast_at_time(
        &self,
        model: &str,
        parameter: &str,
        target: DateTime<Utc>,
    ) -> WmsResult<Vec<CatalogEntry>> {
        let default_run = self.default_run(model).await;
        let sql = all_levels_forecast_at_time_sql(self.complete_through_hour(model).is_some());
        let rows = sqlx::query_as::<_, DatasetRow>(&sql)
            .bind(model)
            .bind(parameter)
            .bind(default_run)
            .bind(target)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Get the latest observation entry (for GOES, MRMS, etc.) closest to now.
    ///
    /// For observation data, reference_time IS the observation time and forecast_hour is 0.
    pub async fn get_observation_closest_to_now(
        &self,
        model: &str,
        parameter: &str,
        level: Option<&str>,
    ) -> WmsResult<Option<CatalogEntry>> {
        let now = Utc::now();

        let row = if let Some(lvl) = level {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND level = $3 AND status = 'available' \
                 ORDER BY ABS(EXTRACT(EPOCH FROM (reference_time - $4))), \
                          reference_time DESC \
                 LIMIT 1",
            )
            .bind(model)
            .bind(parameter)
            .bind(lvl)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?
        } else {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND status = 'available' \
                 ORDER BY ABS(EXTRACT(EPOCH FROM (reference_time - $3))), \
                          reference_time DESC, level ASC \
                 LIMIT 1",
            )
            .bind(model)
            .bind(parameter)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?
        };

        Ok(row.map(|r| r.into()))
    }

    /// Get all levels for observation data closest to now.
    pub async fn get_all_levels_observation_closest_to_now(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<CatalogEntry>> {
        self.get_all_levels_observation_at_time(model, parameter, Utc::now())
            .await
    }

    /// Get all levels for observation data whose observation time is closest
    /// to `target`.
    pub async fn get_all_levels_observation_at_time(
        &self,
        model: &str,
        parameter: &str,
        target: DateTime<Utc>,
    ) -> WmsResult<Vec<CatalogEntry>> {
        let now = target;

        // Find the observation time closest to now, then get all levels at that time
        let rows = sqlx::query_as::<_, DatasetRow>(
            "WITH best_time AS (
                SELECT reference_time as obs_time
                FROM datasets
                WHERE model = $1 AND parameter = $2 AND status = 'available'
                ORDER BY ABS(EXTRACT(EPOCH FROM (reference_time - $3)))
                LIMIT 1
            )
            SELECT d.model, d.parameter, d.level, d.reference_time, d.forecast_hour,
                   d.bbox_min_x, d.bbox_min_y, d.bbox_max_x, d.bbox_max_y,
                   d.storage_path, d.file_size, d.zarr_metadata
            FROM datasets d, best_time bt
            WHERE d.model = $1 AND d.parameter = $2
              AND d.status = 'available'
              AND d.reference_time = bt.obs_time
            ORDER BY d.level",
        )
        .bind(model)
        .bind(parameter)
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Get available runs and forecast hours for all layers of a model.
    /// Returns (runs, forecast_hours) where runs are ISO8601 strings and forecast_hours are integers.
    pub async fn get_model_dimensions(&self, model: &str) -> WmsResult<(Vec<String>, Vec<i32>)> {
        // Get distinct reference times, truncated to nearest minute to group similar ingestion times
        let runs = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT DATE_TRUNC('minute', reference_time) as ref_time FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY ref_time DESC",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        let forecast_hours = sqlx::query_scalar::<_, i32>(
            "SELECT DISTINCT forecast_hour FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY forecast_hour ASC",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        // Format runs as ISO8601 strings
        let run_strings: Vec<String> = runs
            .into_iter()
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .collect();

        Ok((run_strings, forecast_hours))
    }

    /// Get the geographic bounding box for a model
    /// Returns the union of all dataset bounding boxes for the model
    pub async fn get_model_bbox(&self, model: &str) -> WmsResult<BoundingBox> {
        let result = sqlx::query_as::<_, (f64, f64, f64, f64)>(
            "SELECT \
                MIN(bbox_min_x) as min_x, \
                MIN(bbox_min_y) as min_y, \
                MAX(bbox_max_x) as max_x, \
                MAX(bbox_max_y) as max_y \
             FROM datasets \
             WHERE model = $1 AND status = 'available'",
        )
        .bind(model)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(BoundingBox::new(result.0, result.1, result.2, result.3))
    }

    /// Get list of models that have available data (alias for list_models).
    pub async fn get_available_models(&self) -> WmsResult<Vec<String>> {
        self.list_models().await
    }

    /// Get recent entries for a model (for cache warming).
    /// Returns the N most recent unique observations, ordered by reference_time DESC.
    pub async fn get_recent_entries(
        &self,
        model: &str,
        limit: usize,
    ) -> WmsResult<Vec<CatalogEntry>> {
        let rows = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY reference_time DESC, parameter ASC \
             LIMIT $2",
        )
        .bind(model)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Get the latest dataset for a model, optionally filtering by parameter.
    pub async fn get_latest_dataset(
        &self,
        model: &str,
        parameter: Option<&str>,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = if let Some(param) = parameter {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND status = 'available' \
                 ORDER BY reference_time DESC, forecast_hour ASC LIMIT 1",
            )
            .bind(model)
            .bind(param)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?
        } else {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND status = 'available' \
                 ORDER BY reference_time DESC, forecast_hour ASC LIMIT 1",
            )
            .bind(model)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?
        };

        Ok(row.map(|r| r.into()))
    }

    // ========== Sync/Orphan Detection Methods ==========

    /// Get all storage paths from the database (for sync validation).
    pub async fn get_all_storage_paths(&self) -> WmsResult<Vec<String>> {
        let paths = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT storage_path FROM datasets WHERE status = 'available'",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(paths)
    }

    /// Every available storage path with the newest `ingested_at` of the rows that use it.
    ///
    /// Used by the sync task, which must know when each row was written relative to its MinIO
    /// listing: a row written after the listing started may reference objects the lister had
    /// already passed.
    pub async fn get_storage_paths_with_ingested_at(
        &self,
    ) -> WmsResult<Vec<(String, DateTime<Utc>)>> {
        let rows = sqlx::query_as::<_, (String, DateTime<Utc>)>(
            "SELECT storage_path, MAX(ingested_at) FROM datasets \
             WHERE status = 'available' GROUP BY storage_path",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Delete database records for paths that no longer exist in storage.
    /// Returns the number of records deleted.
    pub async fn delete_orphan_records(&self, orphan_paths: &[String]) -> WmsResult<u64> {
        if orphan_paths.is_empty() {
            return Ok(0);
        }

        // Delete in batches to avoid query size limits
        let mut total_deleted = 0u64;
        for chunk in orphan_paths.chunks(100) {
            let placeholders: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(i, _)| format!("${}", i + 1))
                .collect();
            let sql = format!(
                "DELETE FROM datasets WHERE storage_path IN ({})",
                placeholders.join(", ")
            );

            let mut query = sqlx::query(&sql);
            for path in chunk {
                query = query.bind(path);
            }

            let result = query
                .execute(&self.pool)
                .await
                .map_err(|e| WmsError::DatabaseError(format!("Delete failed: {}", e)))?;

            total_deleted += result.rows_affected();
        }

        Ok(total_deleted)
    }

    /// Get count of available datasets.
    pub async fn count_available(&self) -> WmsResult<i64> {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM datasets WHERE status = 'available'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(count)
    }

    /// Get total database record count (all statuses).
    pub async fn count_all(&self) -> WmsResult<i64> {
        let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM datasets")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(count)
    }

    /// Get detailed per-parameter statistics for the database panel.
    /// Returns stats for each model+parameter combination including counts and time ranges.
    pub async fn get_detailed_parameter_stats(&self) -> WmsResult<Vec<ParameterStats>> {
        #[derive(sqlx::FromRow)]
        struct ParamStatsRow {
            model: String,
            parameter: String,
            count: i64,
            oldest: Option<chrono::DateTime<Utc>>,
            newest: Option<chrono::DateTime<Utc>>,
            total_size: Option<i64>, // Cast in SQL to avoid NUMERIC
        }

        let rows = sqlx::query_as::<_, ParamStatsRow>(
            "SELECT model, parameter, COUNT(*) as count, \
             MIN(valid_time) as oldest, MAX(valid_time) as newest, \
             CAST(COALESCE(SUM(file_size), 0) AS BIGINT) as total_size \
             FROM datasets WHERE status = 'available' \
             GROUP BY model, parameter \
             ORDER BY model, parameter",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| ParameterStats {
                model: r.model,
                parameter: r.parameter,
                count: r.count as u64,
                oldest: r.oldest,
                newest: r.newest,
                total_size_bytes: r.total_size.unwrap_or(0) as u64,
            })
            .collect())
    }

    /// Get all datasets for a specific model and parameter.
    /// Returns full dataset details for drill-down views.
    pub async fn get_datasets_for_parameter(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Vec<DatasetInfo>> {
        #[derive(sqlx::FromRow)]
        struct DatasetRow {
            model: String,
            parameter: String,
            level: String,
            reference_time: chrono::DateTime<Utc>,
            forecast_hour: i32,
            valid_time: chrono::DateTime<Utc>,
            storage_path: String,
            file_size: i64,
        }

        let rows = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, \
             valid_time, storage_path, file_size \
             FROM datasets WHERE model = $1 AND parameter = $2 AND status = 'available' \
             ORDER BY valid_time DESC",
        )
        .bind(model)
        .bind(parameter)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| DatasetInfo {
                model: r.model,
                parameter: r.parameter,
                level: r.level,
                reference_time: r.reference_time,
                forecast_hour: r.forecast_hour as u32,
                valid_time: r.valid_time,
                storage_path: r.storage_path,
                file_size: r.file_size as u64,
            })
            .collect())
    }

    /// Get the temporal extent (min/max valid times) for a model.
    /// Returns (oldest_valid_time, newest_valid_time) or None if no data exists.
    pub async fn get_model_temporal_extent(
        &self,
        model: &str,
    ) -> WmsResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
        let result = sqlx::query_as::<_, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT MIN(valid_time), MAX(valid_time) \
             FROM datasets \
             WHERE model = $1 AND status = 'available'",
        )
        .bind(model)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        match result {
            (Some(min), Some(max)) => Ok(Some((min, max))),
            _ => Ok(None),
        }
    }

    /// Get all available valid times for a model (for populating temporal extent values).
    /// Returns unique valid times sorted ascending.
    pub async fn get_model_valid_times(&self, model: &str) -> WmsResult<Vec<DateTime<Utc>>> {
        let times = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT valid_time FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY valid_time ASC",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(times)
    }

    /// Every `(reference_time, valid_time)` the model holds for any of `parameters`, unique,
    /// ordered by valid time. [`Self::get_model_valid_times`] with the run each instant belongs
    /// to, for [`stitch_valid_times`]. Only the parameters asked for shape the axis: a run that
    /// so far holds just a 12-hourly one must not make the hourly ones coarse.
    pub async fn get_model_run_valid_times(
        &self,
        model: &str,
        parameters: &[String],
    ) -> WmsResult<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
        sqlx::query_as::<_, (DateTime<Utc>, DateTime<Utc>)>(
            "SELECT DISTINCT reference_time, valid_time FROM datasets \
             WHERE model = $1 AND parameter = ANY($2) AND status = 'available' \
             ORDER BY valid_time ASC, reference_time DESC",
        )
        .bind(model)
        .bind(parameters)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))
    }

    /// The valid times one model run holds (any parameter), unique and ascending. Empty for a run
    /// the catalog does not hold. The run's own share of [`Self::get_model_valid_times`], for a
    /// request that names the run and a span of time: the model's earliest instant may belong to
    /// an older run, which says nothing about this one.
    pub async fn get_run_valid_times(
        &self,
        model: &str,
        reference_time: DateTime<Utc>,
    ) -> WmsResult<Vec<DateTime<Utc>>> {
        let times = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT valid_time FROM datasets \
             WHERE model = $1 AND reference_time = $2 AND status = 'available' \
             ORDER BY valid_time ASC",
        )
        .bind(model)
        .bind(reference_time)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(times)
    }

    /// Get the forecast time range for a specific model run.
    /// Returns (start_time, end_time) where start_time is the run time
    /// and end_time is the latest valid_time from all forecasts in that run.
    pub async fn get_run_forecast_range(
        &self,
        model: &str,
        reference_time: DateTime<Utc>,
    ) -> WmsResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
        let result = sqlx::query_as::<_, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT MIN(valid_time), MAX(valid_time) \
             FROM datasets \
             WHERE model = $1 AND reference_time = $2 AND status = 'available'",
        )
        .bind(model)
        .bind(reference_time)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        match result {
            (Some(min), Some(max)) => Ok(Some((min, max))),
            _ => Ok(None),
        }
    }

    /// Get availability information for a specific parameter.
    /// Returns None if no data exists for this model/parameter combination.
    /// Used by capabilities generation to ensure we only advertise available data.
    ///
    /// One round trip: the five facts we need (row count, distinct run times,
    /// forecast hours, levels, bbox) all share the same WHERE clause, so they
    /// are aggregated in a single pass over the matching rows instead of five
    /// separate scans (the previous implementation). Orderings are unchanged:
    /// times newest first, forecast hours and levels ascending. Run times are
    /// truncated to the minute before de-duplication.
    pub async fn get_parameter_availability(
        &self,
        model: &str,
        parameter: &str,
    ) -> WmsResult<Option<ParameterAvailability>> {
        type Row = (
            i64,
            Option<Vec<DateTime<Utc>>>,
            Option<Vec<i32>>,
            Option<Vec<String>>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
        );

        let (count, times, forecast_hours, levels, min_x, min_y, max_x, max_y) =
            sqlx::query_as::<_, Row>(
                "SELECT \
                    COUNT(*), \
                    array_agg(DISTINCT DATE_TRUNC('minute', reference_time) \
                              ORDER BY DATE_TRUNC('minute', reference_time) DESC), \
                    array_agg(DISTINCT forecast_hour ORDER BY forecast_hour ASC), \
                    array_agg(DISTINCT level::text ORDER BY level::text ASC), \
                    MIN(bbox_min_x), MIN(bbox_min_y), MAX(bbox_max_x), MAX(bbox_max_y) \
                 FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND status = 'available'",
            )
            .bind(model)
            .bind(parameter)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        if count == 0 {
            return Ok(None);
        }

        // Format times as ISO8601 strings
        let time_strings: Vec<String> = times
            .unwrap_or_default()
            .into_iter()
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .collect();

        Ok(Some(ParameterAvailability {
            times: time_strings,
            forecast_hours: forecast_hours.unwrap_or_default(),
            levels: levels.unwrap_or_default(),
            bbox: BoundingBox::new(
                min_x.unwrap_or_default(),
                min_y.unwrap_or_default(),
                max_x.unwrap_or_default(),
                max_y.unwrap_or_default(),
            ),
        }))
    }

    // =========================================================================
    // Methods for custom dimension support (run/forecast-hour)
    // =========================================================================

    /// Get all available forecast hours for a specific model run.
    ///
    /// Returns a sorted list of forecast hours (ascending) that are available
    /// for the given model at the specified reference time.
    pub async fn get_run_forecast_hours(
        &self,
        model: &str,
        reference_time: DateTime<Utc>,
    ) -> WmsResult<Vec<i32>> {
        let rows = sqlx::query_scalar::<_, i32>(
            "SELECT DISTINCT forecast_hour FROM datasets \
             WHERE model = $1 AND reference_time = $2 AND status = 'available' \
               AND forecast_minute = 0 \
             ORDER BY forecast_hour ASC",
        )
        .bind(model)
        .bind(reference_time)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }

    /// Get comprehensive info about the latest model run.
    ///
    /// Returns information about the most recent model run including:
    /// - The reference time
    /// - All available forecast hours for that run
    /// - The valid time range (start and end)
    ///
    /// Returns None if no runs exist for the model.
    pub async fn get_latest_run_info(&self, model: &str) -> WmsResult<Option<LatestRunInfo>> {
        // Get the latest reference_time
        let latest_ref = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT reference_time FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY reference_time DESC LIMIT 1",
        )
        .bind(model)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        let Some(reference_time) = latest_ref else {
            return Ok(None);
        };

        // Get all forecast hours for this run
        let forecast_hours = self.get_run_forecast_hours(model, reference_time).await?;

        // Get the valid time range for this run
        let time_range = sqlx::query_as::<_, (DateTime<Utc>, DateTime<Utc>)>(
            "SELECT MIN(valid_time), MAX(valid_time) \
             FROM datasets \
             WHERE model = $1 AND reference_time = $2 AND status = 'available'",
        )
        .bind(model)
        .bind(reference_time)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(Some(LatestRunInfo {
            reference_time,
            forecast_hours,
            valid_time_start: time_range.0,
            valid_time_end: time_range.1,
        }))
    }

    /// Find dataset by specific run (reference_time) and forecast hour.
    ///
    /// Unlike `find_by_forecast_hour` which uses the latest run, this method
    /// requires an exact run specification. Returns an error if the data is not
    /// available for the specified run.
    ///
    /// This is used for "strict mode" queries where the user has explicitly
    /// specified which model run to use.
    pub async fn find_by_run_and_forecast_hour(
        &self,
        model: &str,
        parameter: &str,
        reference_time: DateTime<Utc>,
        forecast_hour: i32,
        level: Option<&str>,
    ) -> WmsResult<CatalogEntry> {
        let row = if let Some(lvl) = level {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND reference_time = $3 \
                   AND forecast_hour = $4 AND forecast_minute = 0 AND level = $5 AND status = 'available' \
                 LIMIT 1",
            )
            .bind(model)
            .bind(parameter)
            .bind(reference_time)
            .bind(forecast_hour)
            .bind(lvl)
            .fetch_optional(&self.pool)
            .await
        } else {
            sqlx::query_as::<_, DatasetRow>(
                "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                 bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                 storage_path, file_size, zarr_metadata FROM datasets \
                 WHERE model = $1 AND parameter = $2 AND reference_time = $3 \
                   AND forecast_hour = $4 AND forecast_minute = 0 AND status = 'available' \
                 LIMIT 1",
            )
            .bind(model)
            .bind(parameter)
            .bind(reference_time)
            .bind(forecast_hour)
            .fetch_optional(&self.pool)
            .await
        }
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        row.map(|r| r.into()).ok_or_else(|| {
            WmsError::DataNotAvailable(format!(
                "No data for {}/{} at run {} forecast hour {}{}",
                model,
                parameter,
                reference_time.format("%Y-%m-%dT%H:%M:%SZ"),
                forecast_hour,
                level.map(|l| format!(" level {}", l)).unwrap_or_default()
            ))
        })
    }

    /// The first dataset of one model run: its earliest forecast hour, and within that hour its
    /// earliest minute. `None` when the run holds nothing for this parameter (and level, if given).
    ///
    /// Not [`Self::find_by_run_and_forecast_hour`] at hour 0: a run need not start there (every
    /// NBM run starts at hour 1, and GFS accumulations such as APCP have no f000), so "the run's
    /// first forecast" has to be looked up.
    pub async fn find_run_first_forecast(
        &self,
        model: &str,
        parameter: &str,
        reference_time: DateTime<Utc>,
        level: Option<&str>,
    ) -> WmsResult<Option<CatalogEntry>> {
        let row = sqlx::query_as::<_, DatasetRow>(
            "SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
             bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
             storage_path, file_size, zarr_metadata FROM datasets \
             WHERE model = $1 AND parameter = $2 AND reference_time = $3 \
               AND ($4::text IS NULL OR level = $4) AND status = 'available' \
             ORDER BY forecast_hour ASC, forecast_minute ASC LIMIT 1",
        )
        .bind(model)
        .bind(parameter)
        .bind(reference_time)
        .bind(level)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(row.map(|r| r.into()))
    }

    /// Get best available data for a time range, falling back across runs.
    ///
    /// For each valid_time in the requested range, returns the dataset from
    /// the most recent model run that has data for that time. This enables
    /// "best available" queries that can seamlessly merge data from multiple
    /// runs when the latest run doesn't cover the full requested time range.
    ///
    /// Results are ordered by valid_time ASC.
    pub async fn get_best_available_for_time_range(
        &self,
        model: &str,
        parameter: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        level: Option<&str>,
    ) -> WmsResult<Vec<CatalogEntry>> {
        // Use a window function to get the best (most recent run) dataset per valid_time
        let rows = if let Some(lvl) = level {
            sqlx::query_as::<_, DatasetRow>(
                "WITH ranked AS (
                    SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                           bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                           storage_path, file_size, zarr_metadata, valid_time,
                           ROW_NUMBER() OVER (
                               PARTITION BY valid_time
                               ORDER BY reference_time DESC
                           ) as rn
                    FROM datasets
                    WHERE model = $1 AND parameter = $2 AND level = $3
                      AND valid_time >= $4 AND valid_time <= $5
                      AND status = 'available'
                )
                SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                       bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                       storage_path, file_size, zarr_metadata
                FROM ranked WHERE rn = 1
                ORDER BY valid_time ASC",
            )
            .bind(model)
            .bind(parameter)
            .bind(lvl)
            .bind(start_time)
            .bind(end_time)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query_as::<_, DatasetRow>(
                "WITH ranked AS (
                    SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                           bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                           storage_path, file_size, zarr_metadata, valid_time,
                           ROW_NUMBER() OVER (
                               PARTITION BY valid_time
                               ORDER BY reference_time DESC
                           ) as rn
                    FROM datasets
                    WHERE model = $1 AND parameter = $2
                      AND valid_time >= $3 AND valid_time <= $4
                      AND status = 'available'
                )
                SELECT model, parameter, level, reference_time, forecast_hour, forecast_minute, \
                       bbox_min_x, bbox_min_y, bbox_max_x, bbox_max_y, \
                       storage_path, file_size, zarr_metadata
                FROM ranked WHERE rn = 1
                ORDER BY valid_time ASC",
            )
            .bind(model)
            .bind(parameter)
            .bind(start_time)
            .bind(end_time)
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    /// Get all available model runs for a model (not filtered by parameter).
    ///
    /// Returns run times ordered by reference_time DESC (most recent first).
    /// This is used for populating the "run" custom dimension in collection metadata.
    pub async fn get_all_model_runs(&self, model: &str) -> WmsResult<Vec<DateTime<Utc>>> {
        let rows = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT DISTINCT reference_time FROM datasets \
             WHERE model = $1 AND status = 'available' \
             ORDER BY reference_time DESC",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| WmsError::DatabaseError(format!("Query failed: {}", e)))?;

        Ok(rows)
    }
}

/// Information about the latest model run.
#[derive(Debug, Clone)]
pub struct LatestRunInfo {
    /// The reference time (model initialization time) of the latest run.
    pub reference_time: DateTime<Utc>,
    /// All available forecast hours for this run.
    pub forecast_hours: Vec<i32>,
    /// The earliest valid time in this run.
    pub valid_time_start: DateTime<Utc>,
    /// The latest valid time in this run.
    pub valid_time_end: DateTime<Utc>,
}

/// Full dataset information for tree views.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetInfo {
    pub model: String,
    pub parameter: String,
    pub level: String,
    pub reference_time: DateTime<Utc>,
    pub forecast_hour: u32,
    pub valid_time: DateTime<Utc>,
    pub storage_path: String,
    pub file_size: u64,
}

/// Detailed statistics for a parameter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterStats {
    pub model: String,
    pub parameter: String,
    pub count: u64,
    pub oldest: Option<DateTime<Utc>>,
    pub newest: Option<DateTime<Utc>>,
    pub total_size_bytes: u64,
}

/// A catalog entry representing an ingested dataset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub model: String,
    pub parameter: String,
    pub level: String,
    pub reference_time: DateTime<Utc>,
    pub forecast_hour: u32,
    /// Minutes past `forecast_hour` (0-59). Zero for every hourly product; sub-hourly products
    /// (HRRR's 15-minute steps) use it so that 15, 30 and 45 minutes are distinct datasets.
    /// The lead time is `forecast_hour` hours plus `forecast_minute` minutes.
    #[serde(default)]
    pub forecast_minute: u32,
    pub bbox: BoundingBox,
    pub storage_path: String,
    pub file_size: u64,
    /// Zarr metadata (for new Zarr-format grids).
    /// Contains shape, chunk_shape, bbox, compression info etc.
    /// None for legacy GRIB2/NetCDF format files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zarr_metadata: Option<serde_json::Value>,
}

impl CatalogEntry {
    pub fn valid_time(&self) -> DateTime<Utc> {
        self.reference_time
            + chrono::Duration::hours(self.forecast_hour as i64)
            + chrono::Duration::minutes(self.forecast_minute as i64)
    }

    /// When this dataset was (last) ingested, epoch seconds: the `ingested_at` that
    /// [`Catalog::register_dataset`] stamps into `zarr_metadata` on every registration.
    /// `None` for rows registered before that stamp existed or without zarr metadata.
    pub fn ingest_revision(&self) -> Option<i64> {
        self.zarr_metadata.as_ref()?.get(INGESTED_AT_KEY)?.as_i64()
    }

    /// Identifies this dataset AND this ingest of it (WX-141): run, forecast hour, minute
    /// and, when known, the ingest revision. Re-ingesting the same run and hour (corrected
    /// or re-downloaded data) upserts the same catalog key, so a token of run/hour/minute
    /// alone stays the same and caches keep serving the old data; this one changes.
    /// Contains no `:` or glob characters (safe in L1 and Redis keys).
    pub fn version_token(&self) -> String {
        let base = format!(
            "r{}f{}m{}",
            self.reference_time.timestamp(),
            self.forecast_hour,
            self.forecast_minute
        );
        match self.ingest_revision() {
            Some(revision) => format!("{base}i{revision}"),
            None => base,
        }
    }

    pub fn layer_id(&self) -> LayerId {
        LayerId::new(format!("{}:{}", self.model, self.parameter))
    }
}

/// Query parameters for finding datasets.
#[derive(Debug, Default)]
pub struct DatasetQuery {
    pub model: Option<String>,
    pub parameter: Option<String>,
    pub level: Option<String>,
    pub time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub bbox: Option<BoundingBox>,
}

/// Preview of what would be purged for a model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PurgePreview {
    /// Number of datasets that would be purged
    pub dataset_count: u64,
    /// Total size of datasets that would be purged
    pub total_size_bytes: u64,
}

/// Aggregated statistics for a model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStats {
    /// Model identifier (e.g., "gfs", "hrrr")
    pub model: String,
    /// Total number of datasets for this model
    pub dataset_count: u64,
    /// Number of unique parameters
    pub parameter_count: u64,
    /// Most recent reference time
    pub last_ingest: Option<DateTime<Utc>>,
    /// List of parameter names
    pub parameters: Vec<String>,
}

/// Per-model freshness summary (see [`Catalog::get_model_freshness`]).
#[derive(Debug, Clone)]
pub struct ModelFreshness {
    /// Model identifier (e.g., "gfs", "hrrr")
    pub model: String,
    /// Number of available datasets
    pub dataset_count: u64,
    /// Newest reference time (model run time / observation time)
    pub latest_reference_time: Option<DateTime<Utc>>,
    /// Newest time a dataset row was ingested
    pub latest_ingested_at: Option<DateTime<Utc>>,
}

/// Internal row type for database queries.
#[derive(FromRow)]
struct DatasetRow {
    model: String,
    parameter: String,
    level: String,
    reference_time: DateTime<Utc>,
    forecast_hour: i32,
    /// Absent from the few queries that do not select it, which then read as 0.
    #[sqlx(default)]
    forecast_minute: i16,
    bbox_min_x: f64,
    bbox_min_y: f64,
    bbox_max_x: f64,
    bbox_max_y: f64,
    storage_path: String,
    file_size: i64,
    zarr_metadata: Option<serde_json::Value>,
}

impl From<DatasetRow> for CatalogEntry {
    fn from(row: DatasetRow) -> Self {
        CatalogEntry {
            model: row.model,
            parameter: row.parameter,
            level: row.level,
            reference_time: row.reference_time,
            forecast_hour: row.forecast_hour as u32,
            forecast_minute: row.forecast_minute.max(0) as u32,
            bbox: BoundingBox::new(
                row.bbox_min_x,
                row.bbox_min_y,
                row.bbox_max_x,
                row.bbox_max_y,
            ),
            storage_path: row.storage_path,
            file_size: row.file_size as u64,
            zarr_metadata: row.zarr_metadata,
        }
    }
}

/// Availability information for a specific parameter.
/// Used by capabilities generation to determine which dimensions to advertise.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterAvailability {
    /// For forecast models: RUN times (ISO8601)
    /// For observation models: TIME values (ISO8601)
    pub times: Vec<String>,
    /// Forecast hours (empty for observation models)
    pub forecast_hours: Vec<i32>,
    /// Available levels for this parameter
    pub levels: Vec<String>,
    /// Bounding box for this parameter's data
    pub bbox: BoundingBox,
}

/// Database schema SQL for gridded datasets.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS datasets (
    id UUID PRIMARY KEY,
    model VARCHAR(50) NOT NULL,
    parameter VARCHAR(100) NOT NULL,
    level VARCHAR(50) NOT NULL,
    reference_time TIMESTAMPTZ NOT NULL,
    forecast_hour INTEGER NOT NULL,
    forecast_minute SMALLINT NOT NULL DEFAULT 0,
    valid_time TIMESTAMPTZ NOT NULL,
    bbox_min_x DOUBLE PRECISION NOT NULL,
    bbox_min_y DOUBLE PRECISION NOT NULL,
    bbox_max_x DOUBLE PRECISION NOT NULL,
    bbox_max_y DOUBLE PRECISION NOT NULL,
    storage_path TEXT NOT NULL,
    file_size BIGINT NOT NULL,
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    status VARCHAR(20) NOT NULL DEFAULT 'available',
    zarr_metadata JSONB
);

-- Sub-hourly products (HRRR wrfsubhf) put four datasets in one forecast hour, so the lead time
-- is hour + minute. A database from before that gets the forecast_minute column, the unique key
-- that includes it and loses its old key in Catalog::migrate, which looks first and only then
-- alters. A fresh database has none of that to do: the CREATE TABLE above is already current.

CREATE TABLE IF NOT EXISTS layer_styles (
    id UUID PRIMARY KEY,
    layer_id VARCHAR(200) NOT NULL,
    style_name VARCHAR(100) NOT NULL,
    style_config JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    UNIQUE(layer_id, style_name)
)
"#;

/// Columns of `datasets` that a table made by an older release lacks, with their definitions.
/// Adding `forecast_minute` is instant (a constant default), with every existing row at 0.
const DATASETS_ADDED_COLUMNS: [(&str, &str); 1] =
    [("forecast_minute", "SMALLINT NOT NULL DEFAULT 0")];

/// Indexes of `datasets`, created after [`DATASETS_ADDED_COLUMNS`] exist. Each is looked up
/// before it is created (see `apply_schema`).
const DATASETS_INDEXES_SQL: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS datasets_model_parameter_level_ref_fh_fm_key
    ON datasets(model, parameter, level, reference_time, forecast_hour, forecast_minute);
CREATE INDEX IF NOT EXISTS idx_datasets_model_param ON datasets(model, parameter);
CREATE INDEX IF NOT EXISTS idx_datasets_valid_time ON datasets(valid_time DESC);
CREATE INDEX IF NOT EXISTS idx_datasets_status ON datasets(status)
"#;

/// The unique key of `datasets` from before `forecast_minute`, dropped once the new one exists
/// (never a moment without one).
const DATASETS_OLD_UNIQUE_KEY: &str =
    "datasets_model_parameter_level_reference_time_forecast_hour_key";

/// How long a startup DDL statement waits for its lock (ms), and how many times it is tried.
/// Short, so that the readers and writers queueing behind the waiting request are released
/// after two seconds at most. A start that cannot get its lock in five tries fails.
const MIGRATION_LOCK_TIMEOUT_MS: u32 = 2000;
const MIGRATION_LOCK_ATTEMPTS: u32 = 5;

/// The index that a `CREATE [UNIQUE] INDEX IF NOT EXISTS <name> ...` statement creates.
/// `None` for any other statement.
fn index_created_by(statement: &str) -> Option<&str> {
    let words: Vec<&str> = statement
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .flat_map(str::split_whitespace)
        .take(7)
        .collect();
    let upper: Vec<String> = words.iter().map(|w| w.to_ascii_uppercase()).collect();
    let upper: Vec<&str> = upper.iter().map(String::as_str).collect();
    let name = match upper.as_slice() {
        ["CREATE", "INDEX", "IF", "NOT", "EXISTS", _, ..] => words[5],
        ["CREATE", "UNIQUE", "INDEX", "IF", "NOT", "EXISTS", _] => words[6],
        _ => return None,
    };
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    plain.then_some(name)
}

/// Run one DDL statement under [`MIGRATION_LOCK_TIMEOUT_MS`], trying again when the lock was
/// not granted in time. `what` names the schema in the error.
async fn execute_ddl_bounded(pool: &PgPool, sql: &str, what: &str) -> WmsResult<()> {
    let failed = |e: sqlx::Error| WmsError::DatabaseError(format!("{what} migration failed: {e}"));
    for attempt in 1.. {
        let mut tx = pool.begin().await.map_err(failed)?;
        let ran = async {
            sqlx::query(&format!(
                "SET LOCAL lock_timeout = {MIGRATION_LOCK_TIMEOUT_MS}"
            ))
            .execute(&mut *tx)
            .await?;
            sqlx::query(sql).execute(&mut *tx).await
        };
        match ran.await {
            Ok(_) => {
                tx.commit().await.map_err(failed)?;
                break;
            }
            // 55P03: the lock was not granted in time; whoever holds it will let go
            Err(sqlx::Error::Database(d))
                if d.code().as_deref() == Some("55P03") && attempt < MIGRATION_LOCK_ATTEMPTS =>
            {
                tracing::warn!(
                    schema = what,
                    attempt,
                    statement = sql
                        .lines()
                        .find(|l| !l.trim_start().starts_with("--"))
                        .unwrap_or(""),
                    "Migration: the table is locked; trying again"
                );
                drop(tx);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => return Err(failed(e)),
        }
    }
    Ok(())
}

/// Run a schema that is applied at every service start: its `;`-separated statements, one at a
/// time (so no statement body may contain a `;`, comments included).
///
/// On a schema that is already current this asks for no table lock: `CREATE TABLE IF NOT
/// EXISTS` returns before locking anything, and an index that exists is skipped here, because
/// `CREATE INDEX IF NOT EXISTS` locks the table against writes before it looks. What does have
/// to run, runs under a short lock timeout (see [`execute_ddl_bounded`]).
async fn apply_schema(pool: &PgPool, schema: &str, what: &str) -> WmsResult<()> {
    for statement in schema.split(';') {
        let trimmed = statement.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(index) = index_created_by(trimmed) {
            let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(index)
                .fetch_one(pool)
                .await
                .map_err(|e| WmsError::DatabaseError(format!("{what} migration failed: {e}")))?;
            if exists {
                continue;
            }
        }
        execute_ddl_bounded(pool, trimmed, what).await?;
    }
    Ok(())
}

/// Add those of `columns` (name, definition) that `table` lacks.
///
/// `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` takes an `ACCESS EXCLUSIVE` lock before it looks
/// whether the column is there, so the columns are looked up first and the `ALTER` runs only
/// for one that is missing.
async fn add_missing_columns(
    pool: &PgPool,
    table: &str,
    columns: &[(&str, &str)],
    what: &str,
) -> WmsResult<()> {
    let names: Vec<&str> = columns.iter().map(|(n, _)| *n).collect();
    let present: Vec<String> = sqlx::query_scalar(
        "SELECT attname::text FROM pg_attribute \
         WHERE attrelid = to_regclass($1) AND attname::text = ANY($2) AND NOT attisdropped",
    )
    .bind(table)
    .bind(&names)
    .fetch_all(pool)
    .await
    .map_err(|e| WmsError::DatabaseError(format!("{what} migration failed: {e}")))?;
    for (name, definition) in columns {
        if present.iter().any(|p| p == name) {
            continue;
        }
        let sql = format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {name} {definition}");
        execute_ddl_bounded(pool, &sql, what).await?;
    }
    Ok(())
}

/// Drop `constraint` from `table` if the table still has it (looked up first, for the same
/// reason as in [`add_missing_columns`]).
async fn drop_constraint_if_present(
    pool: &PgPool,
    table: &str,
    constraint: &str,
    what: &str,
) -> WmsResult<()> {
    let present: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_constraint \
         WHERE conrelid = to_regclass($1) AND conname::text = $2)",
    )
    .bind(table)
    .bind(constraint)
    .fetch_one(pool)
    .await
    .map_err(|e| WmsError::DatabaseError(format!("{what} migration failed: {e}")))?;
    if !present {
        return Ok(());
    }
    let sql = format!("ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {constraint}");
    execute_ddl_bounded(pool, &sql, what).await
}

/// Columns of `storm_events` that a table made by an older release lacks (narrative and report
/// fields from the NOAA Storm Events CSV).
const STORM_EVENTS_ADDED_COLUMNS: [(&str, &str); 10] = [
    ("event_narrative", "TEXT"),
    ("episode_narrative", "TEXT"),
    ("report_source", "TEXT"),
    ("damage_property", "TEXT"),
    ("damage_crops", "TEXT"),
    ("injuries_direct", "INT"),
    ("deaths_direct", "INT"),
    ("begin_location", "TEXT"),
    ("tor_length_mi", "DOUBLE PRECISION"),
    ("tor_width_yd", "DOUBLE PRECISION"),
];

/// Columns of `segment_conditions` that a table made by an older release lacks.
const SEGMENT_CONDITIONS_ADDED_COLUMNS: [(&str, &str); 1] = [("saturation", "REAL")];

/// The storm-events startup migration: the schema, then the columns an older table lacks (no
/// index and not the county aggregate depends on those). Shared by `Catalog` and
/// `StormEventCatalog`.
pub(crate) async fn migrate_storm_events_schema(pool: &PgPool) -> WmsResult<()> {
    const WHAT: &str = "Storm events";
    apply_schema(pool, STORM_EVENTS_SCHEMA_SQL, WHAT).await?;
    add_missing_columns(pool, "storm_events", &STORM_EVENTS_ADDED_COLUMNS, WHAT).await
}

/// Database schema SQL for point observations (requires PostGIS).
/// This is run separately after the main schema to handle PostGIS extension.
pub const OBSERVATIONS_SCHEMA_SQL: &str = r#"
-- Enable PostGIS extension (requires superuser or extension already installed)
CREATE EXTENSION IF NOT EXISTS postgis;

-- Observation stations / locations (airports, weather stations, etc.)
-- This table serves as the canonical location registry for all EDR location queries.
CREATE TABLE IF NOT EXISTS locations (
    id VARCHAR(20) PRIMARY KEY,
    name VARCHAR(200) NOT NULL,
    description TEXT,
    location GEOGRAPHY(Point, 4326) NOT NULL,
    elevation_m REAL,
    location_type VARCHAR(50),
    country VARCHAR(10),
    region VARCHAR(50),
    properties JSONB DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_locations_geo ON locations USING GIST(location);
CREATE INDEX IF NOT EXISTS idx_locations_type ON locations(location_type);
CREATE INDEX IF NOT EXISTS idx_locations_country ON locations(country);

-- Text search support for populated-place name search (EDR ?q=)
-- unaccent gives accent-insensitive matching, pg_trgm gives fast substring
-- and prefix matching via a GIN index (no semicolons in comments: the
-- migration runner splits statements on the semicolon character)
CREATE EXTENSION IF NOT EXISTS unaccent;
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Trigram index on lower(name) accelerates substring matches as the place set
-- grows. The search query normalizes further (unaccent plus punctuation
-- stripping), applied by the planner as a post-filter on the trigram candidates
CREATE INDEX IF NOT EXISTS idx_locations_name_trgm ON locations USING GIN (lower(name) gin_trgm_ops);

-- Surface observations (METARs, MADIS surface data, etc.)
-- All values stored in SI units for consistency.
CREATE TABLE IF NOT EXISTS observations (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    location_id VARCHAR(20) NOT NULL REFERENCES locations(id) ON DELETE CASCADE,
    source VARCHAR(50) NOT NULL,
    obs_time TIMESTAMPTZ NOT NULL,
    receipt_time TIMESTAMPTZ,

    -- Core meteorological parameters (SI units)
    temperature_k REAL,
    dewpoint_k REAL,
    wind_direction_deg SMALLINT,
    wind_speed_ms REAL,
    wind_gust_ms REAL,
    altimeter_pa REAL,
    sea_level_pressure_pa REAL,
    visibility_m REAL,
    precip_1hr_mm REAL,
    relative_humidity_pct REAL,

    -- Aviation-specific fields
    raw_text TEXT,
    flight_category VARCHAR(10),
    wx_string VARCHAR(100),
    cloud_layers JSONB,

    -- Ocean/marine parameters (SI units, for NDBC buoy data)
    wave_height_m REAL,             -- Significant wave height (meters)
    dominant_wave_period_s REAL,    -- Dominant wave period (seconds)
    average_wave_period_s REAL,     -- Average wave period (seconds)
    mean_wave_direction_deg SMALLINT, -- Mean wave direction (degrees true)
    water_temp_k REAL,              -- Sea surface temperature (Kelvin)
    tide_m REAL,                    -- Water level above/below MLLW (meters)
    water_column_height_m REAL,     -- Water column height (meters, for DART tsunami buoys)

    -- QC flags (MADIS convention: V=valid, S=suspect, X=failed, C=coarse)
    temperature_qc CHAR(1),
    dewpoint_qc CHAR(1),
    wind_qc CHAR(1),
    pressure_qc CHAR(1),

    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Unique constraint to prevent duplicate observations
CREATE UNIQUE INDEX IF NOT EXISTS idx_observations_dedup
    ON observations(location_id, source, obs_time);

-- Query indexes
CREATE INDEX IF NOT EXISTS idx_observations_time ON observations(obs_time DESC);
CREATE INDEX IF NOT EXISTS idx_observations_source_time ON observations(source, obs_time DESC);
CREATE INDEX IF NOT EXISTS idx_observations_location_time
    ON observations(location_id, obs_time DESC);

-- Compound index for common query pattern: source + time range
CREATE INDEX IF NOT EXISTS idx_observations_source_location_time
    ON observations(source, location_id, obs_time DESC);

-- =============================================================================
-- TAF (Terminal Aerodrome Forecast) tables
-- =============================================================================

-- TAF forecasts (header/metadata)
-- Each TAF has an issue time and validity period (typically 24-30 hours)
CREATE TABLE IF NOT EXISTS taf_forecasts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    location_id VARCHAR(20) NOT NULL REFERENCES locations(id) ON DELETE CASCADE,
    issue_time TIMESTAMPTZ NOT NULL,
    valid_from TIMESTAMPTZ NOT NULL,
    valid_to TIMESTAMPTZ NOT NULL,
    raw_taf TEXT,
    remarks TEXT,
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT taf_forecasts_unique UNIQUE (location_id, issue_time)
);

CREATE INDEX IF NOT EXISTS idx_taf_forecasts_location_valid
    ON taf_forecasts(location_id, valid_from DESC);
CREATE INDEX IF NOT EXISTS idx_taf_forecasts_valid_range
    ON taf_forecasts(valid_from, valid_to);
CREATE INDEX IF NOT EXISTS idx_taf_forecasts_issue_time
    ON taf_forecasts(issue_time DESC);

-- TAF forecast periods (detail)
-- Each TAF contains multiple periods: base forecast + FM/BECMG/TEMPO changes
-- All values stored in SI units for consistency with METAR observations
CREATE TABLE IF NOT EXISTS taf_periods (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    taf_id UUID NOT NULL REFERENCES taf_forecasts(id) ON DELETE CASCADE,
    period_from TIMESTAMPTZ NOT NULL,
    period_to TIMESTAMPTZ NOT NULL,
    change_indicator VARCHAR(10),  -- null (base), FM, BECMG, TEMPO, PROB
    probability SMALLINT,          -- null, 30, or 40
    wind_direction_deg SMALLINT,
    wind_speed_ms REAL,
    wind_gust_ms REAL,
    visibility_m REAL,
    wx_string VARCHAR(100),
    cloud_layers JSONB,
    period_order SMALLINT NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_taf_periods_taf ON taf_periods(taf_id);
CREATE INDEX IF NOT EXISTS idx_taf_periods_time ON taf_periods(period_from, period_to)
"#;

/// Schema for SPC / NOAA Storm Events severe-convective reports and the
/// TIGER county polygons used to stamp `county_fips` onto each event.
///
/// Requires the PostGIS extension (enabled by `OBSERVATIONS_SCHEMA_SQL`).
/// Geometry is stored in two typed columns: `geom_point` (begin location, all
/// event types) and `geom_track` (LineString, tornadoes only).
pub const STORM_EVENTS_SCHEMA_SQL: &str = r#"
-- PostGIS is enabled by the observations schema migration.
-- Enabling it here too so this script works standalone.
CREATE EXTENSION IF NOT EXISTS postgis;

-- TIGER/Line county polygons (Census). Loaded once via scripts/load_tiger_counties.sh.
-- Source of truth for stamping county_fips and for serving county boundary geometry.
CREATE TABLE IF NOT EXISTS tiger_counties (
    geoid CHAR(5) PRIMARY KEY,          -- 5-digit county FIPS (state + county)
    name VARCHAR(100) NOT NULL,
    state_fips CHAR(2),
    state_abbr CHAR(2),
    geom GEOMETRY(MultiPolygon, 4326) NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tiger_counties_geom ON tiger_counties USING GIST(geom);
CREATE INDEX IF NOT EXISTS idx_tiger_counties_state ON tiger_counties(state_abbr);

-- Storm Events (Hail / Thunderstorm Wind / Tornado).
-- One row per EVENT_ID. Geometry split into point (begin) and track (tornado line).
CREATE TABLE IF NOT EXISTS storm_events (
    event_id BIGINT PRIMARY KEY,        -- NOAA Storm Events EVENT_ID (dedup key)
    episode_id BIGINT,
    event_type VARCHAR(20) NOT NULL,    -- 'hail' | 'wind' | 'tornado'
    begin_time TIMESTAMPTZ NOT NULL,
    end_time TIMESTAMPTZ,

    -- Geometry (separate typed columns)
    geom_point GEOMETRY(Point, 4326),       -- begin location (all types)
    geom_track GEOMETRY(LineString, 4326),  -- tornado track (nullable)

    -- Raw coordinates (for reference / re-derivation)
    begin_lat DOUBLE PRECISION,
    begin_lon DOUBLE PRECISION,
    end_lat DOUBLE PRECISION,
    end_lon DOUBLE PRECISION,

    -- Magnitude (canonical units): hail inches, wind knots, tornado EF in tor_f_scale
    magnitude DOUBLE PRECISION,
    magnitude_unit TEXT,
    tor_f_scale SMALLINT,               -- 0..5, tornadoes only

    -- Administrative / reference fields from the CSV
    state TEXT,
    cz_name TEXT,
    cz_fips VARCHAR(10),
    cz_type CHAR(1),                    -- C=county, Z=zone (raw, not authoritative)

    -- County stamped via spatial join to tiger_counties (source of truth)
    county_fips CHAR(5),

    -- Narrative / report fields from the NOAA Storm Events CSV
    event_narrative TEXT,             -- EVENT_NARRATIVE: per-event comment text (shown on NOAA/SPC site)
    episode_narrative TEXT,           -- EPISODE_NARRATIVE: storm-system-level narrative
    report_source TEXT,               -- SOURCE: who reported the event (e.g. "Trained Spotter", "ASOS")
    damage_property TEXT,             -- DAMAGE_PROPERTY: raw string e.g. "120.00K"
    damage_crops TEXT,                -- DAMAGE_CROPS: raw string e.g. "0.00K"
    injuries_direct INT,              -- INJURIES_DIRECT
    deaths_direct INT,                -- DEATHS_DIRECT
    begin_location TEXT,              -- human-readable: composed from BEGIN_RANGE + BEGIN_AZIMUTH + BEGIN_LOCATION
    tor_length_mi DOUBLE PRECISION,   -- TOR_LENGTH: tornado path length in miles
    tor_width_yd DOUBLE PRECISION,    -- TOR_WIDTH: tornado path width in yards

    source VARCHAR(30) NOT NULL DEFAULT 'storm_events',
    raw JSONB DEFAULT '{}',
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- The narrative/report columns are added to a table made by an older release by
-- migrate_storm_events_schema (STORM_EVENTS_ADDED_COLUMNS), which looks before it alters.

CREATE INDEX IF NOT EXISTS idx_storm_events_geom_point ON storm_events USING GIST(geom_point);
CREATE INDEX IF NOT EXISTS idx_storm_events_geom_track ON storm_events USING GIST(geom_track);
CREATE INDEX IF NOT EXISTS idx_storm_events_type_time ON storm_events(event_type, begin_time);
CREATE INDEX IF NOT EXISTS idx_storm_events_county ON storm_events(county_fips);

-- Monthly-refreshed county aggregate: counts by (county, type, year).
-- Refreshed via REFRESH MATERIALIZED VIEW CONCURRENTLY (needs a unique index).
-- Note: state is NOT in the GROUP BY because the same county_fips can appear
-- with different state strings in the raw CSV data (data quality variation).
-- State is sourced from tiger_counties at query time instead.
CREATE MATERIALIZED VIEW IF NOT EXISTS mv_county_event_counts AS
SELECT
    county_fips,
    event_type,
    EXTRACT(YEAR FROM begin_time)::INT AS year,
    COUNT(*)::BIGINT AS count
FROM storm_events
WHERE county_fips IS NOT NULL
GROUP BY county_fips, event_type, EXTRACT(YEAR FROM begin_time);

CREATE UNIQUE INDEX IF NOT EXISTS idx_mv_county_event_counts_key
    ON mv_county_event_counts(county_fips, event_type, year)
"#;

/// Schema for `linear_features` — OSM-sourced trail/track/road centerlines
/// backing the EDR `trails` feature collection (see trail-conditions design
/// doc). One row per OSM way. Geometry, extension enablement, and query
/// style (raw GeoJSON via ST_AsGeoJSON, no Rust geometry crate) intentionally
/// mirror STORM_EVENTS_SCHEMA_SQL above.
///
/// Unlike storm events, rows are periodically re-synced from a live source
/// (Overpass/OSM) rather than append-only. Since OSM way ids can be reused
/// after a mapper splits or redraws a way, a sync pass never hard-deletes:
/// features missing from the latest pass for their region are marked
/// `active = false` (see LinearFeatureCatalog::mark_inactive_except) rather
/// than removed, so historical geometry referenced by a client is never
/// pulled out from under it without at least a soft-delete signal.
pub const LINEAR_FEATURES_SCHEMA_SQL: &str = r#"
-- PostGIS is enabled by the observations schema migration. Enabling it here
-- too so this script works standalone (matches STORM_EVENTS_SCHEMA_SQL).
CREATE EXTENSION IF NOT EXISTS postgis;
CREATE EXTENSION IF NOT EXISTS unaccent;
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE IF NOT EXISTS linear_features (
    feature_id BIGINT PRIMARY KEY,       -- OSM way id
    feature_class VARCHAR(30) NOT NULL,  -- 'mtb_trail' | 'hiking_trail' | 'track' | 'bridleway' | ...
    name TEXT,
    system TEXT,                         -- trail-system / area grouping (from OSM tags, best-effort)
    geom GEOMETRY(LineString, 4326) NOT NULL,
    tags JSONB DEFAULT '{}',
    region TEXT NOT NULL,                -- sync-region key (config/trail-sync.yaml) that produced this row
    active BOOLEAN NOT NULL DEFAULT TRUE,
    source VARCHAR(30) NOT NULL DEFAULT 'osm',
    first_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_linear_features_geom ON linear_features USING GIST(geom);
CREATE INDEX IF NOT EXISTS idx_linear_features_class ON linear_features(feature_class);
CREATE INDEX IF NOT EXISTS idx_linear_features_region ON linear_features(region);
CREATE INDEX IF NOT EXISTS idx_linear_features_active ON linear_features(active);

-- Name search (?q= on the trails collection). Matches idx_locations_name_trgm's
-- actual index expression exactly: trigram index on lower(name) only. unaccent()
-- is STABLE, not IMMUTABLE, so it cannot appear in the index expression itself
-- (Postgres would reject the CREATE INDEX) -- it is applied query-side instead,
-- same as the populated-places search, with the trigram index serving as an
-- approximate pre-filter.
CREATE INDEX IF NOT EXISTS idx_linear_features_name_trgm
    ON linear_features USING GIN (lower(coalesce(name, '')) gin_trgm_ops)
"#;

/// Schema for `trail_reports` -- Phase 0 groundwork from the trail-conditions
/// design doc (Rung 2). This is a raw label store, not a served collection:
/// crowdsourced/scraped condition reports (Trailforks, MTB Project, manual
/// org exports) accumulate here so a future session can test whether the
/// physics feature stack (aspect, soil texture, canopy, frozen state)
/// separates reported condition classes at all, before any physics gets
/// built. No EDR exposure, no retention policy -- this is a training-label
/// archive, kept indefinitely like storm_events.
pub const TRAIL_REPORTS_SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS postgis;

CREATE TABLE IF NOT EXISTS trail_reports (
    id BIGSERIAL PRIMARY KEY,
    source VARCHAR(30) NOT NULL,
    source_id TEXT,
    trail_ref TEXT,
    feature_id BIGINT,
    reported_at TIMESTAMPTZ NOT NULL,
    condition_raw TEXT,
    condition_class VARCHAR(20),
    geom GEOMETRY(Point, 4326),
    raw JSONB DEFAULT '{}',
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE(source, source_id)
);

CREATE INDEX IF NOT EXISTS idx_trail_reports_geom ON trail_reports USING GIST(geom);
CREATE INDEX IF NOT EXISTS idx_trail_reports_reported_at ON trail_reports(reported_at);
CREATE INDEX IF NOT EXISTS idx_trail_reports_feature ON trail_reports(feature_id)
"#;

/// Schema for `segment_conditions` -- per-segment, per-hour output of the
/// `trail-physics` downscaling pipeline (S8 aggregation; see
/// docs/trail-conditions-design.md Section 5 and
/// services/trail-physics/). One row per (feature_id, valid_time): analysis
/// plus each forecast hour, matching the "pre-render everything, EDR reads
/// precomputed rows" architecture already used for gridded model output.
///
/// `feature_id` intentionally has **no foreign key** to
/// `linear_features.feature_id` -- the same loose-coupling choice already
/// made for `trail_reports.feature_id`. Trail geometry churns weekly (OSM
/// sync, soft-delete); condition rows for a way that's gone inactive (or
/// been reassigned a new OSM id after a mapper edit) should not be silently
/// deleted by a geometry sync, and a physics run should never be blocked by
/// a missing FK target.
///
/// Not wired into `crates/retention` -- this is the training-label/history
/// archive the design doc calls out keeping indefinitely (Section 6:
/// "keep the full segment timeseries indefinitely (small, and it is your
/// training set)"), same posture as `storm_events` and `trail_reports`.
///
/// **`saturation` (Session 14)**: degree of saturation, `soil_moisture /
/// theta_s` clipped to [0, 1] -- a unitless "how full is the soil" number a
/// UI can color-ramp directly (raw m3/m3 soil moisture means little without
/// the soil's own porosity). NULL outside static-stack coverage, where no
/// theta_s exists. The trailing `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`
/// is what adds it to deployments created before this column existed
/// (`CREATE TABLE IF NOT EXISTS` alone never alters an existing table);
/// it is a no-op on fresh installs, which get the column from the CREATE.
///
/// v1 caveat: as of this session, only `soil_moisture` (Eq. 1 +
/// reconstructed Eq. 2/7 relaxation) and `frozen_fraction` (the TSOIL<=273.15K
/// proxy, since HRRR has no soil-ice-fraction field) have an implemented
/// producer. `swe`, `frost_depth_m`, `softness_index`, and `confidence` are
/// schema'd now so later phases (S2 snow-lite, S6 softness index, S1
/// triple-collocation confidence) don't require a migration to add them --
/// they are nullable and unpopulated until those stages exist.
pub const SEGMENT_CONDITIONS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS segment_conditions (
    id BIGSERIAL PRIMARY KEY,
    feature_id BIGINT NOT NULL,
    run_time TIMESTAMPTZ NOT NULL,
    valid_time TIMESTAMPTZ NOT NULL,
    forecast_hour INT NOT NULL,
    soil_moisture REAL,
    saturation REAL,
    frozen_fraction REAL,
    frost_depth_m REAL,
    swe_mm REAL,
    softness_index REAL,
    confidence REAL,
    model_version TEXT NOT NULL DEFAULT 'trail-physics-v0',
    raw JSONB DEFAULT '{}',
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE(feature_id, valid_time, model_version)
);

CREATE INDEX IF NOT EXISTS idx_segment_conditions_feature_valid
    ON segment_conditions(feature_id, valid_time);
CREATE INDEX IF NOT EXISTS idx_segment_conditions_valid_time
    ON segment_conditions(valid_time);
CREATE INDEX IF NOT EXISTS idx_segment_conditions_run_time
    ON segment_conditions(run_time)
"#;

/// Schema for `trail_physics_progress` -- the durable work ledger the
/// `trail-physics` Python service uses to track which
/// (model, reference_time, forecast_hour) combinations it has already
/// turned into `segment_conditions` rows.
///
/// **Why this exists** (Session 12): before this, `trail-physics` polled
/// `datasets` for "the latest run" every cycle and reprocessed it in full
/// every time (idempotent only via `segment_conditions`'s own upsert) --
/// simple, but it means (a) there's no durable record of exactly what's
/// been processed, so a restart can't distinguish "already done" from
/// "not started yet" without redoing everything, and (b) it can only ever
/// look at the single latest run, not incrementally pick up forecast
/// hours as they land across a run that's still ingesting. This table
/// makes "what's left to do" an explicit SQL query (`datasets` rows that
/// exist, minus `trail_physics_progress` rows that exist) instead of an
/// implicit "reprocess everything, every time" policy.
///
/// `model_version` is part of the uniqueness key (matching
/// `segment_conditions`'s own convention) so that bumping the physics
/// version (e.g. a future equation change) doesn't get silently blocked
/// by an old version's ledger entries -- old and new versions' progress
/// coexist, exactly like `segment_conditions`'s own rows do.
///
/// Written to by `services/trail-physics` (Python), not by any Rust
/// service.
pub const TRAIL_PHYSICS_PROGRESS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS trail_physics_progress (
    id BIGSERIAL PRIMARY KEY,
    model TEXT NOT NULL,
    reference_time TIMESTAMPTZ NOT NULL,
    forecast_hour INT NOT NULL,
    model_version TEXT NOT NULL,
    rows_written INT NOT NULL DEFAULT 0,
    processed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE(model, reference_time, forecast_hour, model_version)
);

CREATE INDEX IF NOT EXISTS idx_trail_physics_progress_lookup
    ON trail_physics_progress(model, reference_time, forecast_hour)
"#;

/// Schema for `lightning_flashes` -- GOES-R GLM L2 LCFA flashes, CONUS-clipped.
///
/// A live-map feed, not an archive: rows are deleted after
/// `LIGHTNING_RETENTION_HOURS` (default 24) by a timer in the ingester.
///
/// - `location` is `geometry(Point,4326)`, not `geography`, so a viewport bbox is
///   an exact lon/lat rectangle (see `storage::lightning`'s module docs).
/// - `flash_id` is GLM's rolling `u16` counter (it wraps about every 25 minutes
///   at ~900 flashes per 20 s granule), so it is only unique *with* the time:
///   `UNIQUE(satellite, flash_time, flash_id)` makes re-ingesting a granule a
///   no-op without ever collapsing two distinct flashes.
/// - `id` is also a change-feed cursor; `insert_flashes` serializes writers so
///   ids become visible in order.
/// - `satellite` is the role (`goes-east` / `goes-west`), not the platform: the
///   East/West slots are re-assigned to new spacecraft over the years.
///
/// `lightning_ingest_progress` records, per satellite, the newest granule
/// window processed -- *including granules with no CONUS flashes*. That is the
/// right freshness signal for monitoring: over CONUS there are legitimately
/// hours without a single flash (winter nights), so "newest flash is old" can
/// not tell a quiet sky from a dead pipeline, while granules keep arriving every
/// 20 s regardless.
pub const LIGHTNING_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS lightning_flashes (
    id BIGSERIAL PRIMARY KEY,
    satellite TEXT NOT NULL,
    flash_time TIMESTAMPTZ NOT NULL,
    flash_id INTEGER NOT NULL,
    location GEOMETRY(Point, 4326) NOT NULL,
    energy_j REAL,
    quality SMALLINT NOT NULL DEFAULT 0,
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (satellite, flash_time, flash_id)
);

CREATE INDEX IF NOT EXISTS idx_lightning_flash_time ON lightning_flashes(flash_time);
CREATE INDEX IF NOT EXISTS idx_lightning_location ON lightning_flashes USING GIST(location);

CREATE TABLE IF NOT EXISTS lightning_ingest_progress (
    satellite TEXT PRIMARY KEY,
    last_window_end TIMESTAMPTZ NOT NULL,
    last_ingested_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
)
"#;

/// The valid times a forecast model's time axis should offer, from the `(reference_time,
/// valid_time)` pairs of its runs (see [`Catalog::get_model_run_valid_times`]): one run's own
/// cadence at every stretch, never a mix of runs'.
///
/// The union of every run's valid times is not that. A model whose runs do not all step alike
/// (NBM: hourly for two days, then every 3 h on valid times that are multiples of 3 for most runs
/// but shifted by the cycle hour for the long ones) has, in its tail, one phase of 3-hourly times
/// per kind of run, so the union alternates 1 h and 2 h. A series asked for those instants finds
/// no grid at the extra ones and answers with the neighbouring one, a value repeated under
/// another time.
///
/// Runs are taken newest first. The newest contributes every time it has. An older run then
/// fills only what the times so far leave open:
/// - times before the earliest or after the latest (the past, and the tail of a longer run, e.g.
///   HRRR's extended cycle behind the newest hourly one);
/// - times inside a hole: an instant between two taken times that are further apart than the
///   steps on either side of the pair, like a file of the newest run that was ingested late. A
///   gap as wide as a neighbouring one is the cadence itself (NBM's 1 h to 3 h change) and is
///   left alone.
///
/// Returns the times unique and ascending.
pub fn stitch_valid_times(runs: &[(DateTime<Utc>, DateTime<Utc>)]) -> Vec<DateTime<Utc>> {
    let mut by_run: std::collections::BTreeMap<DateTime<Utc>, Vec<DateTime<Utc>>> =
        std::collections::BTreeMap::new();
    for (reference, valid) in runs {
        by_run.entry(*reference).or_default().push(*valid);
    }

    let mut taken: Vec<DateTime<Utc>> = Vec::new();
    for (_, mut times) in by_run.into_iter().rev() {
        times.sort_unstable();
        times.dedup();
        if taken.is_empty() {
            taken = times;
            continue;
        }
        // Judged against what the earlier runs left, not against this run's own additions.
        let finest_from = finest_steps_from(&taken);
        let open: Vec<DateTime<Utc>> = times
            .into_iter()
            .filter(|t| is_open(&taken, &finest_from, *t))
            .collect();
        taken.extend(open);
        taken.sort_unstable();
    }
    taken
}

/// For each index `i` of the sorted `taken`, the finest step it takes from `taken[i]` onward
/// (`None` for the last: no step follows).
fn finest_steps_from(taken: &[DateTime<Utc>]) -> Vec<Option<chrono::Duration>> {
    let mut finest = vec![None; taken.len()];
    for i in (0..taken.len().saturating_sub(1)).rev() {
        let step = taken[i + 1] - taken[i];
        finest[i] = Some(finest[i + 1].map_or(step, |later: chrono::Duration| later.min(step)));
    }
    finest
}

/// Whether the sorted, non-empty `taken` leaves `t` open (see [`stitch_valid_times`]);
/// `finest_from` is [`finest_steps_from`] of `taken`.
///
/// A gap is a hole when it is wider than the finest step the run takes from there on, not just
/// wider than its neighbours: with every other hour missing, each 2 h gap has a 2 h neighbour. A
/// gap wider than the step before it but equal to the finest step after it is a change of
/// cadence (NBM's 1 h to 3 h) and is left alone.
fn is_open(
    taken: &[DateTime<Utc>],
    finest_from: &[Option<chrono::Duration>],
    t: DateTime<Utc>,
) -> bool {
    let i = taken.partition_point(|x| *x < t);
    if i == 0 || i == taken.len() {
        return taken.get(i) != Some(&t);
    }
    if taken[i] == t {
        return false;
    }
    let gap = taken[i] - taken[i - 1];
    let before = i
        .checked_sub(2)
        .map_or(chrono::Duration::zero(), |j| taken[i - 1] - taken[j]);
    let later = finest_from[i];
    later.is_some_and(|finest| gap > finest) || (gap > before && Some(gap) != later)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Highest `$n` placeholder of a query and whether every one below it occurs.
    fn placeholders(sql: &str) -> (usize, bool) {
        let highest = (1..=9)
            .filter(|n| sql.contains(&format!("${n}")))
            .max()
            .unwrap_or(0);
        (
            highest,
            (1..=highest).all(|n| sql.contains(&format!("${n}"))),
        )
    }

    #[test]
    fn re_ingesting_a_dataset_changes_its_version_token() {
        // WX-141
        let entry = |zarr_metadata: Option<serde_json::Value>| CatalogEntry {
            model: "hrrr".to_string(),
            parameter: "TMP".to_string(),
            level: "2 m above ground".to_string(),
            reference_time: Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap(),
            forecast_hour: 3,
            forecast_minute: 0,
            bbox: BoundingBox::new(-130.0, 20.0, -60.0, 55.0),
            storage_path: "grids/hrrr/20261226_12z/tmp_2_m_above_ground_f003.zarr".to_string(),
            file_size: 1,
            zarr_metadata,
        };
        let metadata = serde_json::json!({"shape": [10, 10]});
        let first_ingest = Utc.with_ymd_and_hms(2026, 12, 26, 13, 5, 0).unwrap();
        let second_ingest = Utc.with_ymd_and_hms(2026, 12, 26, 14, 40, 0).unwrap();
        // what register_dataset stores for two ingests of the same run and hour
        let first = entry(stamp_ingest_revision(Some(&metadata), first_ingest));
        let second = entry(stamp_ingest_revision(Some(&metadata), second_ingest));
        assert_eq!(first.ingest_revision(), Some(first_ingest.timestamp()));
        assert_eq!(
            first.zarr_metadata.as_ref().unwrap()["shape"],
            metadata["shape"]
        );
        assert_ne!(first.version_token(), second.version_token());
        assert_eq!(
            first.version_token(),
            format!("r1798286400f3m0i{}", first_ingest.timestamp())
        );
        assert!(!first.version_token().contains([':', '*', '?', '[']));
        // rows from before the stamp, or without metadata: the old token
        assert_eq!(entry(Some(metadata)).version_token(), "r1798286400f3m0");
        assert_eq!(entry(None).version_token(), "r1798286400f3m0");
        assert_eq!(stamp_ingest_revision(None, first_ingest), None);
    }

    #[test]
    fn the_purge_preview_uses_the_predicate_of_the_real_expiry() {
        // WX-142: mark_model_expired filters on reference_time; the preview said valid_time
        assert!(PREVIEW_MODEL_EXPIRATION_SQL
            .contains("WHERE model = $1 AND reference_time < $2 AND status = 'available'"));
        assert!(!PREVIEW_MODEL_EXPIRATION_SQL.contains("valid_time"));
    }

    #[test]
    fn a_path_is_purgeable_only_while_all_of_its_rows_are_expired() {
        // WX-137 (the SQL itself is not run here)
        assert!(path_is_still_expired(1, 0));
        assert!(path_is_still_expired(3, 0));
        assert!(!path_is_still_expired(1, 1), "re-ingested: available again");
        assert!(!path_is_still_expired(3, 1));
        assert!(
            !path_is_still_expired(0, 0),
            "no row left: nothing to purge for"
        );
        assert!(PATH_EXPIRY_STATE_SQL.contains("storage_path = $1"));
    }

    #[test]
    fn default_queries_are_bounded_by_the_default_run_and_break_ties() {
        // WX-133. NOT run against Postgres here: this pins the shape of the SQL only.
        for with_level in [false, true] {
            let sql = latest_run_earliest_forecast_sql(with_level);
            assert!(sql.contains("($3::timestamptz IS NULL OR reference_time <= $3)"));
            assert!(sql.contains(
                "ORDER BY reference_time DESC, forecast_hour ASC, forecast_minute ASC, level ASC"
            ));
            assert_eq!(placeholders(&sql), (if with_level { 4 } else { 3 }, true));
            assert_eq!(sql.contains("level = $4"), with_level);

            let sql = forecast_closest_to_time_sql(with_level, false);
            assert!(sql.contains("($3::timestamptz IS NULL OR reference_time <= $3)"));
            assert!(
                !sql.contains("COALESCE") && !sql.contains("valid_time >= $4"),
                "strict models: one newest-run lookup"
            );
            // sub-hourly steps: the minute is selected and the distance is to valid_time
            assert!(sql.contains("d.forecast_minute"));
            assert!(sql.contains("ABS(EXTRACT(EPOCH FROM (d.valid_time - $4)))"));
            assert!(!sql.contains("interval '1 hour'"));
            assert_eq!(placeholders(&sql), (if with_level { 5 } else { 4 }, true));
            assert_eq!(
                sql.matches("level = $5").count(),
                if with_level { 2 } else { 0 }
            );
        }
        let sql = all_levels_forecast_at_time_sql(false);
        assert!(!sql.contains("COALESCE"));
        assert!(sql.contains("($3::timestamptz IS NULL OR reference_time <= $3)"));
        assert!(sql.contains("d.forecast_minute = bf.forecast_minute"));
        assert_eq!(placeholders(&sql), (4, true));
        // balanced parentheses in every builder
        for sql in [
            latest_run_earliest_forecast_sql(true),
            forecast_closest_to_time_sql(true, false),
            forecast_closest_to_time_sql(true, true),
            all_levels_forecast_at_time_sql(false),
            all_levels_forecast_at_time_sql(true),
            RUNS_WITH_HOUR_COUNTS_SQL.to_string(),
            NEWEST_RUNS_WITH_HOUR_COUNTS_SQL.to_string(),
        ] {
            assert_eq!(sql.matches('(').count(), sql.matches(')').count(), "{sql}");
            assert!(!sql.contains("  ,") && !sql.contains("{"), "{sql}");
        }
        assert_eq!(placeholders(NEWEST_RUNS_WITH_HOUR_COUNTS_SQL), (3, true));
        assert!(NEWEST_RUNS_WITH_HOUR_COUNTS_SQL.contains("LIMIT $3"));
        assert_eq!(placeholders(RUNS_WITH_HOUR_COUNTS_SQL), (2, true));
        assert!(RUNS_WITH_HOUR_COUNTS_SQL.contains("COUNT(DISTINCT forecast_hour)"));
    }

    #[test]
    fn complete_through_hour_bounds_the_hour_count_and_adds_the_run_fallback() {
        // WX-133 OWNER DECISION 2. NOT run against Postgres here: SQL shape only.
        for sql in [RUNS_WITH_HOUR_COUNTS_SQL, NEWEST_RUNS_WITH_HOUR_COUNTS_SQL] {
            assert!(sql.contains("COUNT(DISTINCT forecast_hour) FILTER (WHERE $2::int IS NULL OR forecast_hour <= $2::int) AS hours"), "{sql}");
        }
        for with_level in [false, true] {
            let sql = forecast_closest_to_time_sql(with_level, true);
            // newest run that reaches the wanted valid time, else the newest run
            assert!(
                sql.starts_with("WITH latest_run AS ( SELECT COALESCE((SELECT MAX("),
                "{sql}"
            );
            assert_eq!(sql.matches("AND valid_time >= $4").count(), 1);
            assert_eq!(
                sql.matches("($3::timestamptz IS NULL OR reference_time <= $3)")
                    .count(),
                2,
                "both lookups stay bounded by the default run"
            );
            let reaching = sql.find("valid_time >= $4").unwrap();
            let second = sql.rfind("SELECT MAX(reference_time)").unwrap();
            assert!(
                reaching < second,
                "the run that reaches the time is preferred"
            );
            assert_eq!(placeholders(&sql), (if with_level { 5 } else { 4 }, true));
            // the level restricts both lookups and the final select
            assert_eq!(
                sql.matches("level = $5").count(),
                if with_level { 3 } else { 0 }
            );
        }
        let sql = all_levels_forecast_at_time_sql(true);
        assert!(sql.starts_with("WITH latest_run AS ( SELECT COALESCE(("));
        assert!(sql.contains(") AS ref_time ), best_forecast AS ("), "{sql}");
        assert_eq!(placeholders(&sql), (4, true));
    }
    use chrono::TimeZone;

    // =========================================================================
    // startup migrations
    // =========================================================================

    #[test]
    fn index_created_by_reads_the_name_of_an_if_not_exists_index_only() {
        assert_eq!(
            index_created_by("CREATE INDEX IF NOT EXISTS idx_datasets_status ON datasets(status)"),
            Some("idx_datasets_status")
        );
        assert_eq!(
            index_created_by(
                "-- a comment first\n\ncreate unique index if not exists\n    some_key\n    ON t(a, b)"
            ),
            Some("some_key")
        );
        // Not skippable: the statement has to run (and fail, if it must) as written.
        assert_eq!(index_created_by("CREATE INDEX idx ON t(a)"), None);
        assert_eq!(
            index_created_by("CREATE TABLE IF NOT EXISTS t (a INT)"),
            None
        );
        assert_eq!(
            index_created_by("CREATE INDEX IF NOT EXISTS \"Odd Name\" ON t(a)"),
            None
        );
        assert_eq!(
            index_created_by("DROP INDEX CONCURRENTLY IF EXISTS idx_x"),
            None
        );
        assert_eq!(index_created_by(""), None);
    }

    /// Every statement of the schemas that go through `apply_schema`.
    fn startup_statements() -> Vec<&'static str> {
        [
            SCHEMA_SQL,
            DATASETS_INDEXES_SQL,
            STORM_EVENTS_SCHEMA_SQL,
            SEGMENT_CONDITIONS_SCHEMA_SQL,
        ]
        .into_iter()
        .flat_map(|schema| schema.split(';'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
    }

    /// On a current schema nothing may ask for a table lock: every statement is either one that
    /// returns before locking when its object exists, or an index that is looked up first.
    #[test]
    fn startup_schemas_hold_only_statements_that_are_free_when_current() {
        for statement in startup_statements() {
            let code: String = statement
                .lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join(" ");
            let code = code.trim();
            let free = code.starts_with("CREATE TABLE IF NOT EXISTS ")
                || code.starts_with("CREATE EXTENSION IF NOT EXISTS ")
                || code.starts_with("CREATE MATERIALIZED VIEW IF NOT EXISTS ")
                || index_created_by(statement).is_some();
            assert!(free, "takes a lock at every start: {code}");
        }
    }

    /// The indexes of `datasets` are all recognised (so all skipped when present), including the
    /// unique key that `register_dataset`'s ON CONFLICT relies on.
    #[test]
    fn datasets_indexes_are_all_looked_up_before_they_are_created() {
        let names: Vec<&str> = DATASETS_INDEXES_SQL
            .split(';')
            .filter_map(index_created_by)
            .collect();
        assert_eq!(
            names,
            [
                "datasets_model_parameter_level_ref_fh_fm_key",
                "idx_datasets_model_param",
                "idx_datasets_valid_time",
                "idx_datasets_status",
            ]
        );
    }

    /// A column that is only added by `add_missing_columns` on an old table must also be in the
    /// `CREATE TABLE`, or a fresh database would get it through an `ALTER` at its first start
    /// and, worse, the two could drift apart.
    #[test]
    fn added_columns_are_part_of_the_create_table_too() {
        for (schema, columns) in [
            (SCHEMA_SQL, &DATASETS_ADDED_COLUMNS[..]),
            (STORM_EVENTS_SCHEMA_SQL, &STORM_EVENTS_ADDED_COLUMNS[..]),
            (
                SEGMENT_CONDITIONS_SCHEMA_SQL,
                &SEGMENT_CONDITIONS_ADDED_COLUMNS[..],
            ),
        ] {
            for (name, definition) in columns {
                let wanted = format!("{name} {definition}");
                let found = schema.lines().any(|line| {
                    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
                    line.starts_with(&wanted)
                });
                assert!(found, "no `{wanted}` in the CREATE TABLE");
            }
        }
    }

    /// Postgres cuts identifiers at 63 bytes; a longer name here would never match `conname`.
    #[test]
    fn the_old_datasets_key_name_fits_a_postgres_identifier() {
        assert!(DATASETS_OLD_UNIQUE_KEY.len() <= 63);
    }

    // =========================================================================
    // stitch_valid_times
    // =========================================================================

    fn day(d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, d, h, 0, 0).unwrap()
    }

    /// `(run, valid)` pairs for a run at `run` holding the lead hours `leads`.
    fn run_at(
        run: DateTime<Utc>,
        leads: impl IntoIterator<Item = i64>,
    ) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        leads
            .into_iter()
            .map(|h| (run, run + chrono::Duration::hours(h)))
            .collect()
    }

    fn steps_h(times: &[DateTime<Utc>]) -> Vec<i64> {
        times
            .windows(2)
            .map(|w| (w[1] - w[0]).num_hours())
            .collect()
    }

    /// NBM as ingested: every run hourly to f48; the 00z run then steps 3 h on valid times that are
    /// multiples of 3 (f51, f54 ...), a 19z run hourly to f60 and then 3 h on ITS lead hours
    /// (f63 = 10z), so its tail is shifted one hour from the other's.
    #[test]
    fn a_tail_of_runs_with_different_phases_is_served_from_the_newest_run_alone() {
        let mut rows = run_at(day(4, 0), (1..=48).chain((51..=120).step_by(3)));
        rows.extend(run_at(day(3, 23), (1..=48).chain((49..=58).step_by(3))));
        rows.extend(run_at(day(3, 19), (1..=60).chain((63..=120).step_by(3))));

        let union: std::collections::BTreeSet<_> = rows.iter().map(|(_, v)| *v).collect();
        assert!(
            steps_h(&union.into_iter().collect::<Vec<_>>()).contains(&2),
            "the premise: the union alternates 1 h and 2 h"
        );

        let axis = stitch_valid_times(&rows);
        // the past comes from the older runs, hourly
        assert_eq!(axis[0], day(3, 20));
        // after the newest run's first hour: hourly to its f48 (06T00), then every 3 h
        let from = axis.iter().position(|t| *t == day(4, 1)).unwrap();
        let steps = steps_h(&axis[from..]);
        let hourly = 47;
        assert!(steps[..hourly].iter().all(|s| *s == 1), "{steps:?}");
        assert!(steps[hourly..].iter().all(|s| *s == 3), "{steps:?}");
        assert_eq!(axis[from + 48], day(6, 3), "f51 of the newest run");
        assert_eq!(
            *axis.last().unwrap(),
            day(4, 0) + chrono::Duration::hours(120)
        );
        assert!(axis.windows(2).all(|w| w[0] < w[1]), "unique and ascending");
    }

    #[test]
    fn the_tail_of_a_longer_older_run_is_used_behind_a_shorter_newest_one() {
        // HRRR: the newest cycle stops at f18, the 00z extended one runs to f48
        let mut rows = run_at(day(4, 5), 0..=18);
        rows.extend(run_at(day(4, 4), 0..=18));
        rows.extend(run_at(day(4, 0), 0..=48));
        let axis = stitch_valid_times(&rows);
        assert_eq!(axis.first(), Some(&day(4, 0)));
        assert_eq!(axis.last(), Some(&day(6, 0)));
        assert!(
            steps_h(&axis).iter().all(|s| *s == 1),
            "{:?}",
            steps_h(&axis)
        );
    }

    #[test]
    fn a_hole_in_the_newest_run_is_filled_from_an_older_one() {
        let mut newest = run_at(day(4, 5), 0..=18);
        newest.retain(|(_, v)| *v != day(4, 10) && *v != day(4, 11));
        let mut rows = newest;
        rows.extend(run_at(day(4, 4), 0..=18));
        let axis = stitch_valid_times(&rows);
        assert!(axis.contains(&day(4, 10)) && axis.contains(&day(4, 11)));
        assert!(
            steps_h(&axis).iter().all(|s| *s == 1),
            "{:?}",
            steps_h(&axis)
        );
    }

    #[test]
    fn a_newest_run_still_arriving_is_continued_by_the_previous_one() {
        let mut rows = run_at(day(4, 0), 1..=3);
        rows.extend(run_at(day(3, 23), (1..=48).chain((49..=58).step_by(3))));
        let axis = stitch_valid_times(&rows);
        assert_eq!(axis[0], day(4, 0));
        assert!(
            axis.contains(&day(4, 12)),
            "the previous run takes over after f3"
        );
        assert!(axis.windows(2).all(|w| w[0] < w[1]));
    }

    /// GFS 18z mid-ingest (captured 2026-10-29): files arrived out of order, so every other
    /// hour is missing around f77-f83 and the 12z run holds them hourly.
    #[test]
    fn alternate_hours_missing_in_the_newest_run_are_filled_from_an_older_one() {
        let mut rows = run_at(day(4, 18), [77, 79, 81, 83, 84]);
        rows.extend(run_at(day(4, 12), 70..=90));
        let axis = stitch_valid_times(&rows);
        let from = axis
            .iter()
            .position(|t| *t == day(4, 18) + chrono::Duration::hours(77));
        let from = from.unwrap();
        let until = axis
            .iter()
            .position(|t| *t == day(4, 18) + chrono::Duration::hours(84))
            .unwrap();
        assert!(
            steps_h(&axis[from..=until]).iter().all(|s| *s == 1),
            "{:?}",
            steps_h(&axis[from..=until])
        );
    }

    #[test]
    fn stitching_nothing_or_one_run() {
        assert!(stitch_valid_times(&[]).is_empty());
        let rows = run_at(day(4, 0), [3, 1, 2, 2]);
        assert_eq!(
            stitch_valid_times(&rows),
            vec![day(4, 1), day(4, 2), day(4, 3)]
        );
    }

    // =========================================================================
    // CatalogEntry Tests
    // =========================================================================

    fn create_test_entry(reference_time: DateTime<Utc>, forecast_hour: u32) -> CatalogEntry {
        CatalogEntry {
            model: "gfs".to_string(),
            parameter: "temperature_2m".to_string(),
            level: "surface".to_string(),
            reference_time,
            forecast_hour,
            forecast_minute: 0,
            bbox: BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
            storage_path: "/data/gfs/2024/01/15/12z/000/temperature_2m.zarr".to_string(),
            file_size: 1024 * 1024,
            zarr_metadata: None,
        }
    }

    #[test]
    fn test_catalog_entry_valid_time_analysis() {
        // Analysis (F00) - valid_time equals reference_time
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let entry = create_test_entry(ref_time, 0);
        assert_eq!(entry.valid_time(), ref_time);
    }

    #[test]
    fn test_catalog_entry_valid_time_forecast() {
        // F006 - valid_time is 6 hours after reference_time
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let entry = create_test_entry(ref_time, 6);
        let expected = Utc.with_ymd_and_hms(2024, 1, 15, 18, 0, 0).unwrap();
        assert_eq!(entry.valid_time(), expected);
    }

    #[test]
    fn test_catalog_entry_valid_time_adds_the_forecast_minute() {
        // HRRR sub-hourly: 75 minutes after the cycle is hour 1, minute 15
        let ref_time = Utc.with_ymd_and_hms(2026, 10, 11, 18, 0, 0).unwrap();
        let mut entry = create_test_entry(ref_time, 1);
        entry.forecast_minute = 15;
        assert_eq!(
            entry.valid_time(),
            Utc.with_ymd_and_hms(2026, 10, 11, 19, 15, 0).unwrap()
        );
        // and it crosses an hour and a day boundary correctly
        let mut entry = create_test_entry(Utc.with_ymd_and_hms(2026, 10, 11, 23, 0, 0).unwrap(), 0);
        entry.forecast_minute = 45;
        assert_eq!(
            entry.valid_time(),
            Utc.with_ymd_and_hms(2026, 10, 11, 23, 45, 0).unwrap()
        );
        entry.forecast_hour = 1;
        assert_eq!(
            entry.valid_time(),
            Utc.with_ymd_and_hms(2026, 10, 12, 0, 45, 0).unwrap()
        );
    }

    #[test]
    fn a_catalog_entry_without_a_minute_deserializes_with_zero() {
        // entries cached or serialized before forecast_minute existed
        let json = serde_json::json!({
            "model": "hrrr", "parameter": "TMP", "level": "2 m above ground",
            "reference_time": "2026-10-11T18:00:00Z", "forecast_hour": 3,
            "bbox": {"min_x": 0.0, "min_y": 0.0, "max_x": 1.0, "max_y": 1.0},
            "storage_path": "p", "file_size": 1
        });
        let entry: CatalogEntry = serde_json::from_value(json).expect("old shape parses");
        assert_eq!(entry.forecast_minute, 0);
    }

    #[test]
    fn test_catalog_entry_valid_time_next_day() {
        // F024 - valid_time crosses to next day
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let entry = create_test_entry(ref_time, 24);
        let expected = Utc.with_ymd_and_hms(2024, 1, 16, 12, 0, 0).unwrap();
        assert_eq!(entry.valid_time(), expected);
    }

    #[test]
    fn test_catalog_entry_valid_time_long_range() {
        // F384 (16 days) - long range forecast
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 0, 0, 0).unwrap();
        let entry = create_test_entry(ref_time, 384);
        let expected = Utc.with_ymd_and_hms(2024, 1, 31, 0, 0, 0).unwrap();
        assert_eq!(entry.valid_time(), expected);
    }

    #[test]
    fn test_catalog_entry_layer_id() {
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let entry = create_test_entry(ref_time, 0);
        let layer_id = entry.layer_id();
        assert_eq!(layer_id.0, "gfs:temperature_2m");
    }

    #[test]
    fn test_catalog_entry_layer_id_different_model() {
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let mut entry = create_test_entry(ref_time, 0);
        entry.model = "hrrr".to_string();
        entry.parameter = "wind_speed".to_string();
        let layer_id = entry.layer_id();
        assert_eq!(layer_id.0, "hrrr:wind_speed");
    }

    // =========================================================================
    // DatasetQuery Tests
    // =========================================================================

    #[test]
    fn test_dataset_query_default() {
        let query = DatasetQuery::default();
        assert!(query.model.is_none());
        assert!(query.parameter.is_none());
        assert!(query.level.is_none());
        assert!(query.time_range.is_none());
        assert!(query.bbox.is_none());
    }

    #[test]
    fn test_dataset_query_with_filters() {
        let query = DatasetQuery {
            model: Some("gfs".to_string()),
            parameter: Some("temperature_2m".to_string()),
            level: None,
            time_range: None,
            bbox: None,
        };
        assert_eq!(query.model.as_deref(), Some("gfs"));
        assert_eq!(query.parameter.as_deref(), Some("temperature_2m"));
    }

    // =========================================================================
    // PurgePreview Tests
    // =========================================================================

    #[test]
    fn test_purge_preview_default() {
        let preview = PurgePreview::default();
        assert_eq!(preview.dataset_count, 0);
        assert_eq!(preview.total_size_bytes, 0);
    }

    // =========================================================================
    // ModelStats Tests
    // =========================================================================

    #[test]
    fn test_model_stats_creation() {
        let stats = ModelStats {
            model: "gfs".to_string(),
            dataset_count: 1000,
            parameter_count: 25,
            last_ingest: Some(Utc::now()),
            parameters: vec!["temperature_2m".to_string(), "wind_speed".to_string()],
        };
        assert_eq!(stats.model, "gfs");
        assert_eq!(stats.dataset_count, 1000);
        assert_eq!(stats.parameters.len(), 2);
    }

    // =========================================================================
    // ParameterAvailability Tests
    // =========================================================================

    #[test]
    fn test_parameter_availability_forecast_model() {
        let avail = ParameterAvailability {
            times: vec![
                "2024-01-15T00:00:00Z".to_string(),
                "2024-01-15T06:00:00Z".to_string(),
            ],
            forecast_hours: vec![0, 6, 12, 18, 24],
            levels: vec!["surface".to_string()],
            bbox: BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
        };
        assert_eq!(avail.times.len(), 2);
        assert_eq!(avail.forecast_hours.len(), 5);
    }

    #[test]
    fn test_parameter_availability_observation_model() {
        // Observation models have times but no forecast hours
        let avail = ParameterAvailability {
            times: vec![
                "2024-01-15T12:00:00Z".to_string(),
                "2024-01-15T12:15:00Z".to_string(),
            ],
            forecast_hours: vec![], // Empty for observations
            levels: vec!["surface".to_string()],
            bbox: BoundingBox::new(-125.0, 24.0, -66.0, 50.0),
        };
        assert!(avail.forecast_hours.is_empty());
        assert_eq!(avail.times.len(), 2);
    }

    // =========================================================================
    // DatasetInfo Tests
    // =========================================================================

    #[test]
    fn test_dataset_info_creation() {
        let info = DatasetInfo {
            model: "hrrr".to_string(),
            parameter: "reflectivity".to_string(),
            level: "surface".to_string(),
            reference_time: Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap(),
            forecast_hour: 3,
            valid_time: Utc.with_ymd_and_hms(2024, 1, 15, 15, 0, 0).unwrap(),
            storage_path: "/data/hrrr/reflectivity.zarr".to_string(),
            file_size: 512 * 1024,
        };
        assert_eq!(info.model, "hrrr");
        assert_eq!(info.forecast_hour, 3);
    }

    // =========================================================================
    // LatestRunInfo Tests
    // =========================================================================

    #[test]
    fn test_latest_run_info_creation() {
        let ref_time = Utc.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
        let info = LatestRunInfo {
            reference_time: ref_time,
            forecast_hours: vec![0, 1, 2, 3, 6, 12, 18, 24],
            valid_time_start: ref_time,
            valid_time_end: ref_time + chrono::Duration::hours(24),
        };
        assert_eq!(info.forecast_hours.len(), 8);
        assert_eq!(
            info.valid_time_end - info.valid_time_start,
            chrono::Duration::hours(24)
        );
    }

    // =========================================================================
    // ParameterStats Tests
    // =========================================================================

    #[test]
    fn test_parameter_stats_with_data() {
        let stats = ParameterStats {
            model: "gfs".to_string(),
            parameter: "temperature_2m".to_string(),
            count: 500,
            oldest: Some(Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap()),
            newest: Some(Utc.with_ymd_and_hms(2024, 1, 15, 18, 0, 0).unwrap()),
            total_size_bytes: 1024 * 1024 * 500, // 500 MB
        };
        assert!(stats.oldest.is_some());
        assert!(stats.newest.is_some());
        assert!(stats.newest.unwrap() > stats.oldest.unwrap());
    }

    #[test]
    fn test_parameter_stats_empty() {
        let stats = ParameterStats {
            model: "new_model".to_string(),
            parameter: "new_param".to_string(),
            count: 0,
            oldest: None,
            newest: None,
            total_size_bytes: 0,
        };
        assert_eq!(stats.count, 0);
        assert!(stats.oldest.is_none());
    }
}

/// Columns of `nws_alerts` that a table made by an older release lacks, with their types.
/// `CREATE TABLE IF NOT EXISTS` leaves such a table as it is; see `Catalog::migrate_nws_alerts`.
const NWS_ALERTS_ADDED_COLUMNS: [(&str, &str); 2] =
    [("content_hash", "TEXT"), ("hashed_seen_at", "TIMESTAMPTZ")];

/// NWS alerts (api.weather.gov). See `storage::nws_alerts`.
///
/// Statements are split on `;`, so no statement body may contain one.
pub const NWS_ALERTS_SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS postgis;

-- Polygonal-only, valid, multi: the one shape every geometry column here holds.
-- (OFFSET 0 keeps the planner from pulling the subquery up, which would write ST_MakeValid out
-- twice, once for the CASE and once for its value, and run it twice: half the time of every call.)
CREATE OR REPLACE FUNCTION nws_clean_geom(g geometry) RETURNS geometry
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN ST_IsEmpty(m) THEN NULL ELSE m END
    FROM (SELECT ST_Multi(ST_CollectionExtract(ST_MakeValid(g), 3)) AS m OFFSET 0) s
$$;

-- Zone geometry cache, filled lazily as alerts reference zones.
CREATE TABLE IF NOT EXISTS nws_zones (
    zone_key TEXT PRIMARY KEY,                 -- 'forecast/KSZ001' (URL path under /zones/)
    zone_type TEXT NOT NULL,                   -- URL type: forecast | county | fire
    zone_id TEXT NOT NULL,                     -- 'KSZ001' (the UGC code)
    name TEXT,
    state TEXT,
    kind TEXT,                                 -- NWS properties.type: public, coastal, offshore, county, fire ...
    geom GEOMETRY(MultiPolygon, 4326),         -- NULL when the zone has none / 404
    fetch_status TEXT NOT NULL,                -- 'ok' | 'not_found' | 'no_geometry' | 'error' (transient, retried in 15 min) | 'invalid_geometry'
    fetched_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_nws_zones_geom ON nws_zones USING GIST(geom);
CREATE INDEX IF NOT EXISTS idx_nws_zones_id ON nws_zones(zone_id);

-- One row per NWS message id (an Update is a new id, and the message it replaces gets superseded_by).
CREATE TABLE IF NOT EXISTS nws_alerts (
    id TEXT PRIMARY KEY,                       -- 'urn:oid:2.49.0.1.840.0.<hash>.001.1'
    event TEXT NOT NULL,                       -- 'Winter Storm Warning'
    severity TEXT,                             -- Extreme | Severe | Moderate | Minor | Unknown
    urgency TEXT,
    certainty TEXT,
    category TEXT,
    status TEXT,                               -- Actual | Test | ...
    message_type TEXT NOT NULL,                -- Alert | Update | Cancel
    response TEXT,
    headline TEXT,
    nws_headline TEXT,                         -- parameters.NWSheadline
    description TEXT,                          -- raw, hard-wrapped
    instruction TEXT,
    description_text TEXT,                     -- same, wraps collapsed into paragraphs
    instruction_text TEXT,
    area_desc TEXT,
    sender TEXT,
    sender_name TEXT,
    web TEXT,
    sent TIMESTAMPTZ,
    effective TIMESTAMPTZ,
    onset TIMESTAMPTZ,
    expires TIMESTAMPTZ,                       -- message expiry
    ends TIMESTAMPTZ,                          -- hazard end
    end_time TIMESTAMPTZ GENERATED ALWAYS AS (COALESCE(ends, expires)) STORED,
    ugc TEXT[] NOT NULL DEFAULT '{}',          -- geocode.UGC ('KSZ001', 'KSC045', 'PZZ455')
    same TEXT[] NOT NULL DEFAULT '{}',         -- geocode.SAME
    zone_keys TEXT[] NOT NULL DEFAULT '{}',    -- affectedZones as 'forecast/KSZ001' (join to nws_zones)
    is_marine BOOLEAN NOT NULL DEFAULT FALSE,
    vtec JSONB NOT NULL DEFAULT '[]',          -- every parsed VTEC string
    vtec_event_key TEXT,                       -- first VTEC: 'KTOP.WS.W.0012' (groups the messages of one event)
    vtec_office TEXT,
    vtec_phenomenon TEXT,                      -- WS, SV, TO, FF, SC ...
    vtec_significance CHAR(1),                 -- W warning, A watch, Y advisory, S statement
    vtec_action TEXT,                          -- NEW CON EXT EXA EXB UPG CAN EXP COR ROU
    vtec_etn INTEGER,
    sections JSONB NOT NULL DEFAULT '{}',      -- what/where/when/impacts/hazard/source/impact/... + narrative[]
    parameters JSONB NOT NULL DEFAULT '{}',    -- NWS parameters (VTEC, NWSheadline, maxWindGust, ...)
    color TEXT NOT NULL,                       -- '#RRGGBB' NWS hazard-map colour
    references_ids TEXT[] NOT NULL DEFAULT '{}',  -- earlier messages this one replaces
    superseded_by TEXT,                        -- id of the message that replaced this one
    superseded_at TIMESTAMPTZ,
    ended_at TIMESTAMPTZ,                      -- dropped from the feed / Cancel / VTEC CAN (EXP waits for end_time)
    geom GEOMETRY(MultiPolygon, 4326),         -- effective geometry (own polygon, else union of zones)
    geometry_source TEXT NOT NULL DEFAULT 'pending',  -- polygon | zones | pending | none
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL,         -- last poll that listed it (not indexed, see below)
    updated_at TIMESTAMPTZ NOT NULL,           -- last time its content changed (ETag seed)
    content_hash TEXT,                         -- what the row was derived from: NWS feature and derivation version, hashed. NULL = unknown, so the next poll rewrites the row
    hashed_seen_at TIMESTAMPTZ                 -- last_seen_at as the writer that knows content_hash set it, which any other writer leaves behind (then content_hash no longer describes the row)
);

CREATE INDEX IF NOT EXISTS idx_nws_alerts_geom ON nws_alerts USING GIST(geom);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_geom_live ON nws_alerts USING GIST(geom)
    WHERE superseded_by IS NULL AND ended_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_nws_alerts_end_time ON nws_alerts(end_time);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_effective ON nws_alerts(effective);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_event ON nws_alerts(event);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_ugc ON nws_alerts USING GIN(ugc);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_zone_keys ON nws_alerts USING GIN(zone_keys);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_vtec_event ON nws_alerts(vtec_event_key);
CREATE INDEX IF NOT EXISTS idx_nws_alerts_pending ON nws_alerts(geometry_source)
    WHERE geometry_source = 'pending';
-- last_seen_at is not indexed: every poll sets it on every alert, and an indexed column rules out a HOT update.
-- Only the retention sweep read that index, and a scan of the retained rows does as well. CONCURRENTLY, so no lock queues readers.
DROP INDEX CONCURRENTLY IF EXISTS idx_nws_alerts_last_seen;

-- Single row: poll health, for a data-age indicator.
CREATE TABLE IF NOT EXISTS nws_alerts_status (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    last_attempt_at TIMESTAMPTZ,
    last_success_at TIMESTAMPTZ,               -- last 200-applied or 304
    last_change_at TIMESTAMPTZ,                -- last 200
    feed_updated_at TIMESTAMPTZ,               -- NWS 'updated' of the last 200
    last_alert_count INTEGER,
    last_error TEXT,
    last_error_at TIMESTAMPTZ
)
"#;
