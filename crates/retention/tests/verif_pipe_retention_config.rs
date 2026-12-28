//! Verification audit (area: pipeline) -- retention configuration, public API only.
//!
//! No database or object store is needed: these only exercise how retention settings are
//! derived from `config/models/*.yaml` and the environment.
//!
//! Run:  cargo test -p retention -j 3 --test verif_pipe_retention_config -- --test-threads=4
//! Bug demonstrations assert the DESIRED behaviour and are `#[ignore]`d (they fail today):
//!       cargo test -p retention -j 3 --test verif_pipe_retention_config -- --ignored --nocapture

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use retention::{CleanupConfig, ModelType, SyncConfig};

/// `from_env_and_configs` reads process-wide environment variables; serialise every test.
static ENV: Mutex<()> = Mutex::new(());

const ENV_KEYS: [&str; 4] = [
    "ENABLE_CLEANUP",
    "CLEANUP_INTERVAL_SECS",
    "DEFAULT_RETENTION_HOURS",
    "CLEANUP_DELETE_CONCURRENCY",
];

fn clear_env() {
    for k in ENV_KEYS {
        std::env::remove_var(k);
    }
    for k in ["ENABLE_SYNC", "SYNC_INTERVAL_SECS", "SYNC_GRACE_SECS"] {
        std::env::remove_var(k);
    }
}

fn repo_config_dir() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .to_string_lossy()
        .into_owned()
}

fn scratch_config_dir(name: &str, files: &[(&str, &str)]) -> String {
    let dir: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let models = dir.join("models");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&models).unwrap();
    for (file, body) in files {
        std::fs::write(models.join(file), body).unwrap();
    }
    dir.to_string_lossy().into_owned()
}

/// The shipped YAMLs give every gridded model the retention it documents.
#[test]
fn verif_shipped_model_retention_settings() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    clear_env();
    let cfg = CleanupConfig::from_env_and_configs(&repo_config_dir());
    assert!(cfg.enabled);
    assert_eq!(cfg.interval_secs, 3600);

    // (model, type, hours, keep_latest_runs, keep_latest_observations)
    let expected = [
        ("gfs", ModelType::Forecast, 48, 2, 1),
        ("gfswave", ModelType::Forecast, 48, 2, 1),
        ("hrrr", ModelType::Forecast, 24, 4, 1),
        ("hrrr-subh", ModelType::Forecast, 12, 3, 1),
        ("nbm-conus", ModelType::Forecast, 12, 3, 1),
        ("nbm-alaska", ModelType::Forecast, 6, 2, 1),
        ("mrms", ModelType::Observation, 2, 1, 60),
        ("mrms-qpe", ModelType::Observation, 72, 1, 24),
        ("goes18", ModelType::Observation, 3, 1, 36),
        ("goes19", ModelType::Observation, 3, 1, 36),
    ];
    for (model, ty, hours, runs, obs) in expected {
        let m = cfg.get_model_config(model);
        assert_eq!(
            (
                m.model_type,
                m.hours,
                m.keep_latest_runs,
                m.keep_latest_observations
            ),
            (ty, hours, runs, obs),
            "{model}"
        );
    }
    // static data never expires
    assert_eq!(cfg.get_model_config("viirs").model_type, ModelType::Static);
    // disabled + purge_when_disabled: everything goes, nothing protected
    for model in [
        "aigfs",
        "aigefs",
        "ndfd",
        "gldas-noah",
        "goes18-fulldisk",
        "goes19-fulldisk",
    ] {
        let m = cfg.get_model_config(model);
        assert_eq!(
            (m.hours, m.keep_latest_runs, m.keep_latest_observations),
            (0, 0, 0),
            "{model}"
        );
    }
    // disabled WITHOUT purge_when_disabled keeps its window
    assert_eq!(cfg.get_model_config("nldas-noah").hours, 720);
}

/// F-PIPE-07 (fixed, WX-131). A model whose YAML cannot be parsed used to be purged with a
/// guessed "forecast, 24 h, keep 1 run" policy. Its real settings cannot be known, so it is
/// now held: reported as static with an endless retention, and skipped by cleanup and sync.
#[test]
fn verif_a_model_whose_yaml_is_broken_is_not_purged_with_guessed_settings() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    clear_env();
    // One wrong scalar type in `retention` (a unit suffix) makes the whole file fail to parse.
    let dir = scratch_config_dir(
        "verif_pipe_broken_yaml",
        &[
            (
                "mrms-qpe.yaml",
                "model: { id: mrms-qpe }\ndimensions: { type: observation }\nretention: { hours: 72h, keep_latest_observations: 24 }\n",
            ),
            (
                "viirs.yaml",
                "model: { id: viirs }\ndimensions: { type: static }\nretention: { static: yes please }\n",
            ),
        ],
    );
    let cfg = CleanupConfig::from_env_and_configs(&dir);
    let qpe = cfg.get_model_config("mrms-qpe");
    let viirs = cfg.get_model_config("viirs");
    println!(
        "mrms-qpe -> {:?} {} h keep_obs={} | viirs -> {:?} {} h keep_runs={}",
        qpe.model_type,
        qpe.hours,
        qpe.keep_latest_observations,
        viirs.model_type,
        viirs.hours,
        viirs.keep_latest_runs
    );
    assert!(
        qpe.hours >= 72,
        "mrms-qpe (72 h of history) would be cut to {} h as a {:?} model",
        qpe.hours,
        qpe.model_type
    );
    assert_eq!(
        viirs.model_type,
        ModelType::Static,
        "a static dataset became expirable"
    );
    assert!(cfg.hold_reason("mrms-qpe").is_some());
    assert!(cfg.hold_reason("viirs").is_some());
}

/// F-PIPE-10 (fixed, WX-136). Values that stop or crash retention are no longer accepted
/// without complaint: a zero interval and an unrecognised boolean fall back to the default.
#[test]
fn verif_retention_env_values_that_disable_it_are_rejected() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    clear_env();
    let dir = repo_config_dir();
    let mut problems = Vec::new();

    std::env::set_var("CLEANUP_INTERVAL_SECS", "0");
    let c = CleanupConfig::from_env_and_configs(&dir);
    if c.interval_secs == 0 {
        problems.push(
            "CLEANUP_INTERVAL_SECS=0 accepted (tokio interval_at panics on a zero period)"
                .to_string(),
        );
    }
    clear_env();

    for v in ["yes", "on", "TRUE ", "enabled"] {
        std::env::set_var("ENABLE_CLEANUP", v);
        if !CleanupConfig::from_env_and_configs(&dir).enabled {
            problems.push(format!("ENABLE_CLEANUP={v:?} silently turns retention OFF"));
        }
        clear_env();
    }

    std::env::set_var("SYNC_INTERVAL_SECS", "0");
    if SyncConfig::from_env().interval_secs == 0 {
        problems.push("SYNC_INTERVAL_SECS=0 accepted".to_string());
    }
    clear_env();

    for p in &problems {
        println!("{p}");
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Companion to the test above: what a zero period does to the loop that uses it
/// (`run_now_then_every` builds `interval_at(Instant::now() + period, period)`).
#[tokio::test]
async fn verif_a_zero_period_interval_panics() {
    let r = tokio::spawn(async {
        let period = tokio::time::Duration::from_secs(0);
        let mut t = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        t.tick().await;
    })
    .await;
    assert!(r.is_err() && r.unwrap_err().is_panic());
}
