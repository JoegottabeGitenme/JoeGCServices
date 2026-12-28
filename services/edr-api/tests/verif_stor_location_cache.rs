//! Verification audit (storage-cache area): EDR location response cache.
//! Pure logic, no Postgres/MinIO.
//!
//! Run: cargo test -p edr-api -j 3 --test verif_stor_location_cache -- --test-threads=4

use axum::http::{header, HeaderMap, HeaderValue};
use bytes::Bytes;
use edr_api::content_negotiation::{negotiate_format, OutputFormat};
use edr_api::handlers::locations::{location_cache_key, LocationQueryParams};
use edr_api::location_cache::{LocationCache, LocationCacheKey};

fn accept(value: &'static str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::ACCEPT, HeaderValue::from_static(value));
    h
}

/// The key `location_query` builds: the handler's own `location_cache_key`, whose format
/// component is the NEGOTIATED output format (`LocationCacheKey::for_output_format`).
///
/// Before WX-093 the handler passed the raw `f` query parameter as the format; with no `f=`
/// that is `None` for every `Accept`, which is the bug.
fn handler_key(f: Option<&str>, headers: &HeaderMap) -> LocationCacheKey {
    let negotiated = negotiate_format(headers, f).ok().unwrap();
    let params = LocationQueryParams {
        z: None,
        datetime: None,
        parameter_name: Some("TMP".to_string()),
        crs: None,
        f: f.map(str::to_string),
        run: None,
        forecast_hour: None,
        collections: None,
    };
    location_cache_key("hrrr-surface", "KJFK", None, &params, negotiated)
}

/// F-STOR-02. Two requests for the same URL that differ only in their `Accept`
/// header negotiate different output formats (handlers/locations.rs:323) and must
/// not share a cache entry, or the second is answered with the first one's body
/// and Content-Type (handlers/locations.rs:357-370).
#[tokio::test]
async fn a_response_negotiated_by_accept_is_not_served_for_another_accept() {
    let geojson_client = accept("application/geo+json");
    let covjson_client = accept("application/prs.coverage+json");

    // Neither request has `f=`; the handler negotiates from Accept.
    let fmt_a = negotiate_format(&geojson_client, None).ok().unwrap();
    let fmt_b = negotiate_format(&covjson_client, None).ok().unwrap();
    assert_eq!(fmt_a, OutputFormat::GeoJson);
    assert_eq!(fmt_b, OutputFormat::CoverageJson);

    let cache = LocationCache::new(1, 300);

    // Request A misses, renders GeoJSON and stores it (handlers/locations.rs:776-784).
    cache
        .put(
            &handler_key(None, &geojson_client),
            Bytes::from_static(br#"{"type":"FeatureCollection"}"#),
            fmt_a.content_type().to_string(),
            None,
        )
        .await;

    // Request B (CoverageJSON by Accept) checks the cache with the key the handler builds.
    let hit = cache.get(&handler_key(None, &covjson_client)).await;

    assert!(
        hit.is_none(),
        "client asking for {} was served the cached {} body: {:?}",
        fmt_b.content_type(),
        fmt_a.content_type(),
        hit.map(|(body, ct)| (String::from_utf8_lossy(&body).to_string(), ct))
    );

    // A client with no Accept at all gets the default (CoverageJSON): not the GeoJSON entry.
    assert!(cache
        .get(&handler_key(None, &HeaderMap::new()))
        .await
        .is_none());
    // The same negotiation does hit, whichever way the format was asked for.
    assert!(cache
        .get(&handler_key(None, &geojson_client))
        .await
        .is_some());
    assert!(cache
        .get(&handler_key(Some("geojson"), &HeaderMap::new()))
        .await
        .is_some());
    // `f` wins over Accept in the negotiation, and so in the key.
    assert!(cache
        .get(&handler_key(Some("covjson"), &geojson_client))
        .await
        .is_none());
}

/// Verified correct: an explicit `f=` does separate the entries.
#[tokio::test]
async fn verified_explicit_f_parameter_separates_entries() {
    let none = HeaderMap::new();
    let cache = LocationCache::new(1, 300);
    cache
        .put(
            &handler_key(Some("geojson"), &none),
            Bytes::from_static(b"geo"),
            "application/geo+json".to_string(),
            None,
        )
        .await;
    assert!(cache
        .get(&handler_key(Some("covjson"), &none))
        .await
        .is_none());
    assert!(cache
        .get(&handler_key(Some("geojson"), &none))
        .await
        .is_some());
}

/// Verified correct: byte accounting survives replacement and eviction, and the
/// cache stays within its byte budget.
#[tokio::test]
async fn verified_location_cache_accounting_and_budget() {
    use std::sync::atomic::Ordering;
    let cache = LocationCache::new(1, 300); // 1 MB
    let body = Bytes::from(vec![0u8; 100 * 1024]);
    for i in 0..40 {
        let key = LocationCacheKey::new("c", format!("loc{i}"), None, None, None, None, None);
        cache
            .put(&key, body.clone(), "application/json".to_string(), None)
            .await;
    }
    // Replace one entry twice; size must not drift.
    let key = LocationCacheKey::new("c", "loc39", None, None, None, None, None);
    for _ in 0..2 {
        cache
            .put(&key, body.clone(), "application/json".to_string(), None)
            .await;
    }
    let size = cache.stats().size_bytes.load(Ordering::Relaxed);
    let entries = cache.stats().entry_count.load(Ordering::Relaxed);
    assert!(size <= 1024 * 1024, "size {size} exceeds the 1 MB budget");
    assert_eq!(
        size,
        entries * (100 * 1024 + "application/json".len() as u64),
        "accounted bytes must equal entries x entry size"
    );
}
