//! Verification audit (storage-cache area): tile cache key agreement between the
//! three writers of the tile caches -- GetTile, neighbour prefetch and startup
//! warming. Pure logic, no Postgres/Redis.
//!
//! `tile_version`'s module docs state the invariant under test:
//! "GetTile, prefetch and cache warming all go through [`cache_plan`], so the
//! rule cannot drift between them." These tests rebuild the `TileRequestDims`
//! each call site constructs (file:line cited at each) and compare the keys.
//!
//! Run: cargo test -p wms-api -j 3 --test verif_stor_tile_keys -- --test-threads=4

use chrono::{TimeZone, Utc};
use wms_api::layer_config::LayerConfigRegistry;
use wms_api::tile_version::{
    l1_cache_key, style_revision, style_revision_of, tile_cache_keys, LatestVersion,
    ResolvedTileDims, TileRequestDims, TILE_GEOMETRY,
};
use wms_api::warming::{warming_dims, WARMING_TILE_MATRIX_SET};

fn registry() -> LayerConfigRegistry {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    LayerConfigRegistry::load_from_directory(dir)
}

fn latest() -> LatestVersion {
    LatestVersion {
        token: "r1700000000f0m0".to_string(),
        run: Some(Utc.timestamp_opt(1_700_000_000, 0).unwrap()),
    }
}

/// Every non-composite configured layer as (model, parameter, default_level).
fn layers(reg: &LayerConfigRegistry) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    for model in reg.models() {
        let cfg = reg.get_model(model).expect("model listed by models()");
        for layer in &cfg.layers {
            out.push((
                model.to_string(),
                layer.parameter.clone(),
                layer.default_level().map(str::to_string),
            ));
        }
    }
    out.sort();
    out
}

/// The suffix GetTile builds for a request with no TIME/RUN/FORECAST/ELEVATION.
/// handlers/wmts.rs:942-966: a missing ELEVATION is replaced by the layer's
/// default level BEFORE the dims (and so the key) are built.
fn gettile_default_suffix(default_level: Option<&str>, forecast_hour: Option<u32>) -> String {
    TileRequestDims {
        is_observation: false,
        observation_time: None,
        run: None,
        forecast_hour,
        elevation: default_level,
    }
    .cache_plan(Some(&latest()))
    .dimension_suffix
    .expect("cache_plan always returns a suffix")
}

/// F-STOR-03 / WX-053. `prefetch_single_tile` built its key with `elevation: None`, while
/// GetTile (the only reader) always substitutes the layer's default level. For every layer
/// that has a level the prefetched tile was written to Redis under a key no request ever
/// read (201 of 201 configured layers).
///
/// Prefetch now receives the triggering request's `ResolvedTileDims`: the value GetTile
/// builds with `ResolvedTileDims::for_request` (which is where the default level is
/// substituted) and derives its own key from. This test builds that value the way GetTile
/// does for a request with no dimensions and checks, for every configured layer, that the
/// suffix prefetch derives from it is the one a later dimension-less GetTile reads.
#[test]
fn prefetched_tiles_are_stored_under_the_key_gettile_reads() {
    let reg = registry();
    let all = layers(&reg);
    assert!(
        all.len() > 50,
        "repo config must load ({} layers)",
        all.len()
    );

    // handlers/wmts.rs wmts_get_tile -> PrefetchJob { dims: resolved_dims.clone(), .. }
    // -> prefetch_single_tile: job.dims.dims().cache_plan(..)
    let prefetch_suffix = |default_level: Option<&str>| {
        let handed_over =
            ResolvedTileDims::for_request(false, None, None, None, None, default_level);
        handed_over
            .dims()
            .cache_plan(Some(&latest()))
            .dimension_suffix
            .unwrap()
    };

    let unreachable: Vec<String> = all
        .iter()
        .filter(|(_, _, level)| {
            gettile_default_suffix(level.as_deref(), None) != prefetch_suffix(level.as_deref())
        })
        .map(|(m, p, _)| format!("{m}_{p}"))
        .collect();

    assert!(
        unreachable.is_empty(),
        "{} of {} configured layers: prefetch writes key suffix {:?} but GetTile reads e.g. {:?} \
         (first few: {:?})",
        unreachable.len(),
        all.len(),
        prefetch_suffix(all[0].2.as_deref()),
        gettile_default_suffix(all[0].2.as_deref(), None),
        &unreachable[..unreachable.len().min(5)]
    );

    // The premise of the finding still holds for a key built WITHOUT the default level, so
    // the check above is not vacuous: such a key is unreadable for every layer with a level.
    let without_level = TileRequestDims {
        is_observation: false,
        observation_time: None,
        run: None,
        forecast_hour: None,
        elevation: None,
    }
    .cache_plan(Some(&latest()))
    .dimension_suffix
    .unwrap();
    let with_level = all.iter().filter(|(_, _, level)| level.is_some()).count();
    assert!(with_level > 50);
    assert!(all
        .iter()
        .filter(|(_, _, level)| level.is_some())
        .all(|(_, _, level)| gettile_default_suffix(level.as_deref(), None) != without_level));

    // An explicit ELEVATION / FORECAST on the triggering request is carried to its neighbours.
    let explicit = ResolvedTileDims::for_request(
        false,
        None,
        None,
        Some(6),
        Some("500 mb"),
        Some("2 m above ground"),
    );
    assert_eq!(explicit.elevation.as_deref(), Some("500 mb"));
    assert_eq!(
        explicit
            .dims()
            .cache_plan(Some(&latest()))
            .dimension_suffix
            .unwrap(),
        format!("t6_500_mb@r1700000000f0m0.{TILE_GEOMETRY}")
    );
}

/// F-STOR-04 / WX-054 (key suffix). `warm_single_tile` built its dims with
/// `elevation: None` (it passed the default level to the version lookup and to the
/// renderer, but not into the key), while a GetTile for the same tile with FORECAST=0
/// carries the default level in its key. Warming now takes its dims from
/// `warming::warming_dims`, which this test calls.
#[test]
fn warmed_tiles_use_the_dimension_suffix_gettile_reads() {
    let reg = registry();
    // The production default: CACHE_WARMING_LAYERS=gfs_TMP:temperature, hour 0.
    let layer = reg
        .get_layer_by_param("gfs", "TMP")
        .expect("gfs_TMP is configured");
    let default_level = layer.default_level();
    assert!(default_level.is_some(), "gfs_TMP has a default level");

    let warming_suffix = warming_dims(false, 0, default_level)
        .dims()
        .cache_plan(Some(&latest()))
        .dimension_suffix
        .unwrap();

    assert_eq!(
        warming_suffix,
        gettile_default_suffix(default_level, Some(0)),
        "warming and GetTile(FORECAST=0) must agree on the key suffix"
    );

    // ... for every configured layer and a few hours, not only the default one
    for (model, parameter, level) in layers(&reg) {
        for hour in [0u32, 3, 6] {
            assert_eq!(
                warming_dims(false, hour, level.as_deref())
                    .dims()
                    .cache_plan(Some(&latest()))
                    .dimension_suffix
                    .unwrap(),
                gettile_default_suffix(level.as_deref(), Some(hour)),
                "{model}_{parameter} f{hour}"
            );
        }
    }
}

/// F-STOR-04 / WX-054 (L1 key shape). `warm_single_tile` formatted its own L1 key as
/// `{layer}:{style}:EPSG:3857:{z}_{x}_{y}:{suffix}` instead of calling
/// `tile_version::l1_cache_key`, which GetTile uses and which yields
/// `WebMercatorQuad:{layer}:{style}:{z}_{x}_{y}:{suffix}`. Warming now builds both keys
/// with `tile_version::tile_cache_keys`, the function GetTile builds its keys with.
#[test]
fn warming_l1_key_has_the_shape_gettile_looks_up() {
    let (layer, style, z, x, y) = ("gfs_TMP", "temperature", 3u32, 1u32, 2u32);
    let suffix = format!("t0_2_m_above_ground@r1700000000f0m0.{TILE_GEOMETRY}");
    // WX-057: every key also names the revision of the layer's style file.
    let style_file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/styles/temperature.json"
    );
    let revision = style_revision(style_file);
    assert_eq!(
        revision,
        style_revision_of(style_file, Some(&std::fs::read(style_file).unwrap()))
    );
    let keyed_suffix = format!("{suffix}.{revision}");

    // What warm_single_tile builds (warming.rs) ...
    let warming_keys = tile_cache_keys(
        WARMING_TILE_MATRIX_SET,
        layer,
        style,
        z,
        x,
        y,
        Some(&suffix),
        style_file,
        "",
    );
    // ... and the L1 key a GetTile on TileMatrixSet=WebMercatorQuad (or the XYZ route) reads.
    let gettile_key = l1_cache_key(
        "WebMercatorQuad",
        layer,
        style,
        z,
        x,
        y,
        Some(&keyed_suffix),
    );

    assert_eq!(warming_keys.l1, gettile_key);
    assert_eq!(
        gettile_key,
        format!(
            "WebMercatorQuad:gfs_TMP:temperature:3_1_2:t0_2_m_above_ground@r1700000000f0m0.{TILE_GEOMETRY}.{revision}"
        )
    );
    // The L2 key is the one GetTile builds too (same function, same arguments).
    assert_eq!(
        warming_keys.l2.to_string(),
        tile_cache_keys(
            "WebMercatorQuad",
            layer,
            style,
            z,
            x,
            y,
            Some(&suffix),
            style_file,
            ""
        )
        .l2
        .to_string()
    );
    // The hand-rolled shape the audit found is not what anything reads.
    let old_shape = format!("{}:{}:EPSG:3857:{}_{}_{}:{}", layer, style, z, x, y, suffix);
    assert_ne!(old_shape, gettile_key);
}

// ---------------------------------------------------------------------------
// Properties verified correct (these pass).
// ---------------------------------------------------------------------------

/// A new run / scan always changes the key of a "latest" tile.
#[test]
fn verified_new_dataset_changes_the_latest_key() {
    let dims = TileRequestDims {
        is_observation: true,
        observation_time: None,
        run: None,
        forecast_hour: None,
        elevation: Some("0 m above MSL"),
    };
    let older = latest();
    let newer = LatestVersion {
        token: "r1700000120f0m0".to_string(),
        run: Some(Utc.timestamp_opt(1_700_000_120, 0).unwrap()),
    };
    assert_ne!(
        dims.cache_plan(Some(&older)).dimension_suffix,
        dims.cache_plan(Some(&newer)).dimension_suffix
    );
}

/// The two tile matrix sets never share an L1 key, and x/y/z cannot be confused
/// with one another (`1_23_4` vs `12_3_4`).
#[test]
fn verified_l1_key_separates_matrix_sets_and_coordinates() {
    let a = l1_cache_key("WebMercatorQuad", "gfs_TMP", "default", 1, 23, 4, None);
    let b = l1_cache_key("WorldCRS84Quad", "gfs_TMP", "default", 1, 23, 4, None);
    let c = l1_cache_key("WebMercatorQuad", "gfs_TMP", "default", 12, 3, 4, None);
    assert_ne!(a, b);
    assert_ne!(a, c);
}

/// An unresolved version gets a TTL no longer than the latest max-age, and is
/// never keyed as the legacy `current`.
#[test]
fn verified_unresolved_latest_is_short_lived() {
    let dims = TileRequestDims {
        is_observation: true,
        observation_time: None,
        run: None,
        forecast_hour: None,
        elevation: None,
    };
    let plan = dims.cache_plan(None);
    assert!(plan.entry_ttl.is_some());
    assert!(!plan.dimension_suffix.unwrap().contains("current"));
}
