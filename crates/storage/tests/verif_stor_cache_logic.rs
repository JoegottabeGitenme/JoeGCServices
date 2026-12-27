//! Verification audit (storage-cache area): L1 tile cache accounting, L2 key
//! shape and startup DDL. Pure logic, no Postgres/Redis.
//!
//! Run: cargo test -p storage -j 3 --test verif_stor_cache_logic -- --test-threads=4

use bytes::Bytes;
use storage::{CacheKey, TileMemoryCache};
use wms_common::{BoundingBox, CrsCode};

/// The L2 key GetTile builds (services/wms-api/src/handlers/wmts.rs:1003-1012):
/// x, y, z are packed into the bbox slot.
fn tile_key(layer: &str, style: &str, crs: CrsCode, z: u32, x: u32, y: u32, dims: &str) -> String {
    CacheKey::new(
        layer,
        style,
        crs,
        BoundingBox::new(x as f64, y as f64, z as f64, 0.0),
        256,
        256,
        Some(dims.to_string()),
        "png",
    )
    .to_string()
}

// ---------------------------------------------------------------------------
// Verified correct (these pass)
// ---------------------------------------------------------------------------

/// Every (z, x, y) up to the deepest advertised zoom gets its own L2 key: the
/// `{:.6}` formatting of the bbox slot is exact for integers below 2^53, and the
/// `_` separators keep `1_23` and `12_3` apart.
#[test]
fn verified_l2_key_is_injective_in_tile_coordinates() {
    let mut seen = std::collections::HashSet::new();
    for z in [0u32, 1, 2, 11, 12, 18] {
        let n = 1u32 << z;
        for x in [0, 1, 2, 12, 23, n - 1, n.saturating_sub(2)] {
            for y in [0, 1, 3, 4, 34, n - 1] {
                if x < n && y < n {
                    seen.insert((z, x, y));
                }
            }
        }
    }
    let keys: std::collections::HashSet<String> = seen
        .iter()
        .map(|(z, x, y)| tile_key("gfs_TMP", "default", CrsCode::Epsg3857, *z, *x, *y, "g3"))
        .collect();
    assert_eq!(keys.len(), seen.len());
    // The largest coordinate at z=18 is printed exactly.
    assert!(
        tile_key("l", "s", CrsCode::Epsg3857, 18, 262143, 262143, "g3")
            .contains("262143.000000_262143.000000_18.000000")
    );
}

/// CRS, style and the dimension suffix all separate L2 entries.
#[test]
fn verified_l2_key_separates_crs_style_and_dimensions() {
    let base = tile_key(
        "gfs_TMP",
        "default",
        CrsCode::Epsg3857,
        3,
        1,
        2,
        "t6@r1f6m0.g3",
    );
    assert_ne!(
        base,
        tile_key(
            "gfs_TMP",
            "default",
            CrsCode::Epsg4326,
            3,
            1,
            2,
            "t6@r1f6m0.g3"
        )
    );
    assert_ne!(
        base,
        tile_key(
            "gfs_TMP",
            "isolines",
            CrsCode::Epsg3857,
            3,
            1,
            2,
            "t6@r1f6m0.g3"
        )
    );
    assert_ne!(
        base,
        tile_key(
            "gfs_TMP",
            "default",
            CrsCode::Epsg3857,
            3,
            1,
            2,
            "t7@r1f7m0.g3"
        )
    );
    assert_ne!(
        base,
        tile_key(
            "gfs_TMP",
            "default",
            CrsCode::Epsg3857,
            3,
            1,
            2,
            "t6@r2f6m0.g3"
        )
    );
}

/// Size and entry accounting stay exact through replace, expiry and
/// percentage eviction.
#[tokio::test]
async fn verified_l1_accounting_through_replace_expire_and_evict() {
    let cache = TileMemoryCache::new(10, 60);
    for i in 0..100 {
        cache
            .set(&format!("k{i}"), Bytes::from(vec![0u8; 1000]), None)
            .await;
    }
    assert_eq!(cache.size_bytes(), 100_000);
    assert_eq!(cache.len().await, 100);

    // Replace with a different size.
    cache.set("k0", Bytes::from(vec![0u8; 10]), None).await;
    assert_eq!(cache.size_bytes(), 99_010);
    assert_eq!(cache.len().await, 100);

    // An expired entry is removed and un-accounted on read.
    cache
        .set(
            "short",
            Bytes::from(vec![0u8; 500]),
            Some(std::time::Duration::from_millis(1)),
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(cache.get("short").await.is_none());
    assert_eq!(cache.size_bytes(), 99_010);
    assert_eq!(cache.len().await, 100);

    let evicted = cache.evict_percentage(0.5).await;
    assert_eq!(evicted, 50);
    assert_eq!(cache.len().await, 50);
    // k0 (10 bytes) was re-inserted last, so it is among the survivors.
    assert_eq!(cache.size_bytes(), 49 * 1000 + 10);
}

// ---------------------------------------------------------------------------
// Findings (these fail today)
// ---------------------------------------------------------------------------

/// F-STOR-10. `set` runs ONE batch eviction (5% of the budget) and then inserts
/// unconditionally (tile_memory_cache.rs:196-220), so an entry larger than what
/// that batch freed leaves the cache above `max_bytes`.
#[tokio::test]
async fn l1_cache_stays_within_its_byte_budget() {
    let cache = TileMemoryCache::new(1, 60); // 1 MiB budget, 5% batch = ~52 KiB
    for i in 0..1000 {
        cache
            .set(&format!("small{i}"), Bytes::from(vec![0u8; 1024]), None)
            .await;
    }
    // ~1000 KiB used. A 300 KiB tile arrives.
    cache
        .set("big", Bytes::from(vec![0u8; 300 * 1024]), None)
        .await;
    assert!(
        cache.size_bytes() <= cache.max_bytes(),
        "L1 holds {} bytes with a budget of {}",
        cache.size_bytes(),
        cache.max_bytes()
    );
}

/// F-STOR-05. The follow-up recorded in docs/incident-2026-10-26-datasets-lock.md
/// ("run migrations with a short lock_timeout ... or skip DDL when the schema is
/// already current") was applied to `nws_alerts` only. The `datasets` schema
/// that wms-api (main.rs:124) and the ingester (main.rs:104) execute at every
/// start still contains unconditional `ALTER TABLE datasets ...` statements,
/// each of which takes ACCESS EXCLUSIVE even when it changes nothing, and
/// `Catalog::migrate` sets no `lock_timeout`.
#[test]
fn startup_migration_of_datasets_takes_no_unbounded_exclusive_lock() {
    let src = include_str!("../src/catalog.rs");

    let start = src
        .find("const SCHEMA_SQL: &str = r#\"")
        .expect("SCHEMA_SQL is defined in catalog.rs");
    let schema = &src[start..];
    let schema = &schema[..schema.find("\"#;").expect("raw string ends")];
    let alters: Vec<&str> = schema
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("ALTER TABLE"))
        .collect();

    let migrate_start = src
        .find("pub async fn migrate(&self)")
        .expect("Catalog::migrate exists");
    let migrate_body = &src[migrate_start..];
    let migrate_body = &migrate_body[..migrate_body
        .find("pub async fn migrate_observations")
        .expect("next method")];
    let bounded = migrate_body.contains("lock_timeout");

    assert!(
        alters.is_empty() || bounded,
        "Catalog::migrate runs {} unconditional ALTER TABLE statement(s) on `datasets` at every \
         start with no lock_timeout: {:#?}",
        alters.len(),
        alters
    );
}

/// F-STOR-05 (same class, other tables run by the ingester at every start).
#[test]
fn other_startup_schemas_have_no_unconditional_alter_table() {
    let offenders: Vec<(&str, usize)> = [
        (
            "STORM_EVENTS_SCHEMA_SQL",
            storage::catalog::STORM_EVENTS_SCHEMA_SQL,
        ),
        (
            "SEGMENT_CONDITIONS_SCHEMA_SQL",
            storage::catalog::SEGMENT_CONDITIONS_SCHEMA_SQL,
        ),
        (
            "OBSERVATIONS_SCHEMA_SQL",
            storage::catalog::OBSERVATIONS_SCHEMA_SQL,
        ),
        (
            "LIGHTNING_SCHEMA_SQL",
            storage::catalog::LIGHTNING_SCHEMA_SQL,
        ),
        (
            "LINEAR_FEATURES_SCHEMA_SQL",
            storage::catalog::LINEAR_FEATURES_SCHEMA_SQL,
        ),
    ]
    .into_iter()
    .map(|(name, sql)| {
        (
            name,
            sql.lines()
                .filter(|l| l.trim_start().starts_with("ALTER TABLE"))
                .count(),
        )
    })
    .filter(|(_, n)| *n > 0)
    .collect();

    assert!(
        offenders.is_empty(),
        "schemas executed at every ingester start with unconditional ALTER TABLE: {offenders:?}"
    );
}
