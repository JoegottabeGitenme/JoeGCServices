//! Capabilities document caching.
//!
//! Caches the generated WMS and WMTS capabilities documents so that a
//! GetCapabilities request does not query the catalog once per layer.
//!
//! A cached document stops being fresh when
//! - its TTL runs out (`CAPABILITIES_CACHE_TTL_SECS`, default 120);
//! - the catalog changes: [`watch_catalog`] polls a cheap per-model summary
//!   (dataset count, newest run, newest ingest) and marks the documents stale
//!   when it differs from the last one seen. Ingestion and retention run in the
//!   ingester process, so this poll is how an ingest or a purge reaches this
//!   cache (`CAPABILITIES_WATCH_INTERVAL_SECS`, default 15; 0 disables);
//! - the configuration is reloaded or an ingest is proxied through this
//!   service: [`CapabilitiesCache::invalidate`] drops the documents.
//!
//! Rebuilding is single-flight ([`CapabilitiesCache::get_or_build`]): one
//! request builds, requests arriving meanwhile are answered with the previous
//! document if there is one (stale-while-revalidate) and otherwise wait for
//! that one build instead of each running their own.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

/// Cached capabilities document with generation timestamp.
struct CachedCapabilities {
    xml: Arc<String>,
    generated_at: Instant,
    /// Distinguishes this document from every other one the slot has held.
    generation: u64,
    /// Value of [`CapabilitiesCache::catalog_changes`] when the build of this
    /// document started; the document is stale once that has moved on.
    catalog_seq: u64,
}

/// Which capabilities document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilitiesKind {
    Wms,
    Wmts,
}

#[derive(Default)]
struct Slot {
    entry: RwLock<Option<CachedCapabilities>>,
    /// Held by the one request that is building the document.
    build: Mutex<()>,
}

/// A document handed out by the cache.
#[derive(Debug, Clone)]
pub struct CachedDocument {
    pub xml: Arc<String>,
    /// Identifies the document; a derived form ([`CapabilitiesCache::set_wms_111`])
    /// is only served for the document it was derived from.
    pub generation: u64,
    /// True when this is the previous document, served while another request
    /// rebuilds it.
    pub stale: bool,
}

/// Cache for WMS and WMTS capabilities documents.
///
/// Both capabilities documents are cached independently with a shared TTL.
pub struct CapabilitiesCache {
    wms: Slot,
    wmts: Slot,
    /// WMS 1.1.1 form of the WMS document with this generation
    wms_111_xml: RwLock<Option<(u64, Arc<String>)>>,
    ttl: Duration,
    generations: AtomicU64,
    /// Number of catalog changes seen ([`Self::mark_stale`])
    catalog_changes: AtomicU64,
    /// Last catalog summary seen by [`Self::observe_catalog`]
    catalog_token: std::sync::Mutex<Option<String>>,
}

impl CapabilitiesCache {
    /// Create a new capabilities cache with the specified TTL in seconds.
    pub fn new(ttl_secs: u64) -> Self {
        info!(ttl_secs = ttl_secs, "Initializing capabilities cache");
        Self {
            wms: Slot::default(),
            wmts: Slot::default(),
            wms_111_xml: RwLock::new(None),
            ttl: Duration::from_secs(ttl_secs),
            generations: AtomicU64::new(0),
            catalog_changes: AtomicU64::new(0),
            catalog_token: std::sync::Mutex::new(None),
        }
    }

    fn slot(&self, kind: CapabilitiesKind) -> &Slot {
        match kind {
            CapabilitiesKind::Wms => &self.wms,
            CapabilitiesKind::Wmts => &self.wmts,
        }
    }

    /// The cached document and whether it is still fresh.
    async fn peek(&self, kind: CapabilitiesKind) -> Option<(CachedDocument, bool)> {
        let slot = self.slot(kind);
        let guard = slot.entry.read().await;
        let cached = guard.as_ref()?;
        let fresh = cached.generated_at.elapsed() < self.ttl
            && cached.catalog_seq == self.catalog_changes.load(Ordering::Acquire);
        Some((
            CachedDocument {
                xml: cached.xml.clone(),
                generation: cached.generation,
                stale: !fresh,
            },
            fresh,
        ))
    }

    async fn store(&self, kind: CapabilitiesKind, xml: String, catalog_seq: u64) -> CachedDocument {
        let slot = self.slot(kind);
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        let xml = Arc::new(xml);
        *slot.entry.write().await = Some(CachedCapabilities {
            xml: xml.clone(),
            generated_at: Instant::now(),
            generation,
            catalog_seq,
        });
        debug!(?kind, generation, "capabilities cached");
        CachedDocument {
            xml,
            generation,
            stale: false,
        }
    }

    /// The capabilities document of `kind`, building it with `build` when the
    /// cache has none that is fresh.
    ///
    /// Single flight: while one caller builds, callers that find a previous
    /// document get that one at once (`stale = true`); callers that find
    /// nothing wait for the build in progress and share its result. `build` is
    /// therefore run by one caller at a time per document.
    ///
    /// The document is tied to the catalog state seen when its build STARTED,
    /// so a catalog change noticed while it runs (whose data the build may or
    /// may not have read) leaves the new document stale and the next request
    /// rebuilds.
    pub async fn get_or_build<F, Fut>(&self, kind: CapabilitiesKind, build: F) -> CachedDocument
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = String>,
    {
        let previous = match self.peek(kind).await {
            Some((document, true)) => return document,
            Some((document, false)) => Some(document),
            None => None,
        };
        let slot = self.slot(kind);
        let _building = match slot.build.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some(document) = previous {
                    debug!(
                        ?kind,
                        "capabilities rebuild in progress: serving the previous document"
                    );
                    return document;
                }
                // Cold: wait for the build in progress, then use its result.
                let guard = slot.build.lock().await;
                if let Some((document, true)) = self.peek(kind).await {
                    return document;
                }
                guard
            }
        };
        // The lock was free, but a build may have finished between the peek
        // above and here.
        if let Some((document, true)) = self.peek(kind).await {
            return document;
        }
        let catalog_seq = self.catalog_changes.load(Ordering::Acquire);
        let xml = build().await;
        self.store(kind, xml, catalog_seq).await
    }

    /// Get cached WMS capabilities if still valid.
    pub async fn get_wms(&self) -> Option<String> {
        match self.peek(CapabilitiesKind::Wms).await {
            Some((document, true)) => Some(document.xml.as_ref().clone()),
            _ => None,
        }
    }

    /// Store WMS capabilities in cache.
    pub async fn set_wms(&self, xml: String) {
        let seq = self.catalog_changes.load(Ordering::Acquire);
        self.store(CapabilitiesKind::Wms, xml, seq).await;
    }

    /// The WMS 1.1.1 form of the WMS document with this `generation`, if it
    /// has been derived.
    pub async fn get_wms_111(&self, generation: u64) -> Option<Arc<String>> {
        match self.wms_111_xml.read().await.as_ref() {
            Some((of, xml)) if *of == generation => Some(xml.clone()),
            _ => None,
        }
    }

    /// Store the WMS 1.1.1 form of the WMS document with this `generation`.
    pub async fn set_wms_111(&self, generation: u64, xml: String) {
        *self.wms_111_xml.write().await = Some((generation, Arc::new(xml)));
    }

    /// Get cached WMTS capabilities if still valid.
    pub async fn get_wmts(&self) -> Option<String> {
        match self.peek(CapabilitiesKind::Wmts).await {
            Some((document, true)) => Some(document.xml.as_ref().clone()),
            _ => None,
        }
    }

    /// Store WMTS capabilities in cache.
    pub async fn set_wmts(&self, xml: String) {
        let seq = self.catalog_changes.load(Ordering::Acquire);
        self.store(CapabilitiesKind::Wmts, xml, seq).await;
    }

    /// Drop both documents. For changes after which the previous document
    /// must not be served at all (configuration reload).
    pub async fn invalidate(&self) {
        *self.wms.entry.write().await = None;
        *self.wmts.entry.write().await = None;
        *self.wms_111_xml.write().await = None;
        debug!("Capabilities cache invalidated");
    }

    /// Mark both documents stale: the next request rebuilds them (others are
    /// served the previous document meanwhile). For catalog changes.
    pub fn mark_stale(&self) {
        self.catalog_changes.fetch_add(1, Ordering::AcqRel);
    }

    /// Record the catalog summary `token` (see [`catalog_change_token`]).
    /// Returns true, and marks the documents stale, when it differs from the
    /// previous one. The first observation only records.
    pub fn observe_catalog(&self, token: String) -> bool {
        let mut last = self.catalog_token.lock().unwrap_or_else(|e| e.into_inner());
        let changed = last.as_ref().is_some_and(|previous| *previous != token);
        *last = Some(token);
        drop(last);
        if changed {
            self.mark_stale();
        }
        changed
    }

    /// Get the configured TTL.
    pub fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }
}

/// One line per model: what an ingest (newest `ingested_at`, count, newest
/// run) or a purge (count) changes. Equal tokens: the capabilities documents
/// would come out the same as far as the catalog is concerned.
pub fn catalog_change_token(models: &[storage::ModelFreshness]) -> String {
    let mut lines: Vec<String> = models
        .iter()
        .map(|m| {
            format!(
                "{}:{}:{}:{}",
                m.model,
                m.dataset_count,
                m.latest_reference_time.map_or(0, |t| t.timestamp()),
                m.latest_ingested_at.map_or(0, |t| t.timestamp_micros()),
            )
        })
        .collect();
    lines.sort();
    lines.join("\n")
}

/// How often [`watch_catalog`] looks at the catalog, from
/// `CAPABILITIES_WATCH_INTERVAL_SECS` (default 15 s; `0` disables the watch,
/// leaving the TTL as the only freshness bound).
pub fn watch_interval(setting: Option<&str>) -> Option<Duration> {
    let secs = match setting.map(str::trim) {
        None | Some("") => 15,
        Some(value) => value.parse::<u64>().unwrap_or(15),
    };
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Poll the catalog summary forever and mark the capabilities documents stale
/// when it changes. A failed poll changes nothing (the TTL still applies).
pub async fn watch_catalog(state: Arc<crate::state::AppState>, every: Duration) {
    info!(
        interval_secs = every.as_secs(),
        "Capabilities catalog watch started"
    );
    let mut ticker = tokio::time::interval(every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        match state.catalog.get_model_freshness().await {
            Ok(models) => {
                if state
                    .capabilities_cache
                    .observe_catalog(catalog_change_token(&models))
                {
                    info!("Catalog changed: capabilities documents marked stale");
                }
            }
            Err(e) => warn!(error = %e, "capabilities catalog watch: summary query failed"),
        }
    }
}

/// Create a shared capabilities cache from environment configuration.
///
/// Environment variable: CAPABILITIES_CACHE_TTL_SECS (default: 120)
pub fn create_capabilities_cache() -> Arc<CapabilitiesCache> {
    let ttl_secs = std::env::var("CAPABILITIES_CACHE_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);

    Arc::new(CapabilitiesCache::new(ttl_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn test_cache_hit_within_ttl() {
        let cache = CapabilitiesCache::new(60);
        cache.set_wms("test xml".to_string()).await;
        assert_eq!(cache.get_wms().await.as_deref(), Some("test xml"));
    }

    #[tokio::test]
    async fn test_cache_miss_when_empty() {
        let cache = CapabilitiesCache::new(60);
        assert!(cache.get_wms().await.is_none());
    }

    #[tokio::test]
    async fn test_invalidate_clears_cache() {
        let cache = CapabilitiesCache::new(60);
        cache.set_wms("wms xml".to_string()).await;
        cache.set_wmts("wmts xml".to_string()).await;

        cache.invalidate().await;

        assert!(cache.get_wms().await.is_none());
        assert!(cache.get_wmts().await.is_none());
    }

    #[tokio::test]
    async fn test_cache_expires_after_ttl() {
        let cache = CapabilitiesCache::new(0); // 0 second TTL = immediate expiration
        cache.set_wms("test xml".to_string()).await;
        assert!(cache.get_wms().await.is_none());
    }

    #[tokio::test]
    async fn test_wms_and_wmts_independent() {
        let cache = CapabilitiesCache::new(60);
        cache.set_wms("wms xml".to_string()).await;
        assert!(cache.get_wms().await.is_some());
        assert!(cache.get_wmts().await.is_none());
    }

    /// WX-061: N concurrent requests on a cold cache run one build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cold_requests_share_one_build() {
        let cache = Arc::new(CapabilitiesCache::new(60));
        let builds = Arc::new(AtomicUsize::new(0));
        let mut requests = Vec::new();
        for _ in 0..16 {
            let (cache, builds) = (cache.clone(), builds.clone());
            requests.push(tokio::spawn(async move {
                cache
                    .get_or_build(CapabilitiesKind::Wms, || async {
                        builds.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        "doc".to_string()
                    })
                    .await
            }));
        }
        for request in requests {
            let document = request.await.unwrap();
            assert_eq!(document.xml.as_str(), "doc");
            assert!(!document.stale);
        }
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        // the other document is not affected
        assert!(cache.get_wmts().await.is_none());
    }

    /// WX-061: while a stale document is being rebuilt, other requests get the
    /// previous document immediately instead of queueing or rebuilding too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rebuild_serves_the_previous_document_to_everyone_else() {
        let cache = Arc::new(CapabilitiesCache::new(60));
        cache.set_wmts("old".to_string()).await;
        cache.mark_stale();
        assert!(cache.get_wmts().await.is_none(), "stale is not fresh");

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let builder = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .get_or_build(CapabilitiesKind::Wmts, || async {
                        let _ = started_tx.send(());
                        let _ = finish_rx.await;
                        "new".to_string()
                    })
                    .await
            })
        };
        started_rx.await.unwrap();

        // rebuild in progress: answered at once with the previous document
        let begun = Instant::now();
        let meanwhile = cache
            .get_or_build(CapabilitiesKind::Wmts, || async {
                panic!("a second build must not start")
            })
            .await;
        assert_eq!(meanwhile.xml.as_str(), "old");
        assert!(meanwhile.stale);
        assert!(begun.elapsed() < Duration::from_millis(500));

        finish_tx.send(()).unwrap();
        let rebuilt = builder.await.unwrap();
        assert_eq!(rebuilt.xml.as_str(), "new");
        assert!(!rebuilt.stale);
        assert_ne!(rebuilt.generation, meanwhile.generation);
        assert_eq!(cache.get_wmts().await.as_deref(), Some("new"));
    }

    /// A build that is dropped half-way (client gone, request timeout) does
    /// not wedge the cache: the next request builds.
    #[tokio::test]
    async fn an_abandoned_build_is_retried_by_the_next_request() {
        let cache = Arc::new(CapabilitiesCache::new(60));
        let abandoned = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .get_or_build(CapabilitiesKind::Wms, || async {
                        std::future::pending::<()>().await;
                        unreachable!()
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        abandoned.abort();
        let _ = abandoned.await;
        let document = tokio::time::timeout(
            Duration::from_secs(2),
            cache.get_or_build(CapabilitiesKind::Wms, || async { "doc".to_string() }),
        )
        .await
        .expect("not wedged");
        assert_eq!(document.xml.as_str(), "doc");
    }

    /// WX-061: an ingest or a purge (seen as a changed catalog summary) makes
    /// the documents stale; an unchanged summary does not.
    #[tokio::test]
    async fn a_catalog_change_marks_the_documents_stale() {
        use chrono::{TimeZone, Utc};
        let model = |name: &str, count: u64, ingested: i64| storage::ModelFreshness {
            model: name.to_string(),
            dataset_count: count,
            latest_reference_time: Some(Utc.timestamp_opt(1_700_000_000, 0).unwrap()),
            latest_ingested_at: Some(Utc.timestamp_opt(ingested, 0).unwrap()),
        };
        let before = vec![
            model("gfs", 100, 1_700_000_100),
            model("hrrr", 50, 1_700_000_200),
        ];
        let token = catalog_change_token(&before);
        // order of the rows does not matter
        let reversed: Vec<_> = before.iter().rev().cloned().collect();
        assert_eq!(token, catalog_change_token(&reversed));
        // an ingest (newer ingested_at, same count: re-ingest), a purge (count)
        // and a new model all change it
        let re_ingest = vec![
            model("gfs", 100, 1_700_000_900),
            model("hrrr", 50, 1_700_000_200),
        ];
        let purge = vec![
            model("gfs", 90, 1_700_000_100),
            model("hrrr", 50, 1_700_000_200),
        ];
        let new_model = vec![before[0].clone(), before[1].clone(), model("mrms", 1, 1)];
        for changed in [&re_ingest, &purge, &new_model] {
            assert_ne!(token, catalog_change_token(changed));
        }

        let cache = CapabilitiesCache::new(60);
        cache.set_wms("wms".to_string()).await;
        cache.set_wmts("wmts".to_string()).await;
        assert!(!cache.observe_catalog(token.clone()), "first observation");
        assert!(!cache.observe_catalog(token.clone()), "unchanged");
        assert!(cache.get_wms().await.is_some() && cache.get_wmts().await.is_some());

        assert!(cache.observe_catalog(catalog_change_token(&re_ingest)));
        assert!(cache.get_wms().await.is_none() && cache.get_wmts().await.is_none());
        // the next request rebuilds; the rebuilt document is fresh again
        let rebuilt = cache
            .get_or_build(CapabilitiesKind::Wms, || async { "wms 2".to_string() })
            .await;
        assert_eq!(rebuilt.xml.as_str(), "wms 2");
        assert_eq!(cache.get_wms().await.as_deref(), Some("wms 2"));
        assert!(!cache.observe_catalog(catalog_change_token(&re_ingest)));
        assert!(cache.get_wms().await.is_some());

        // a change seen WHILE a build runs leaves the new document stale
        cache.mark_stale();
        let during = cache
            .get_or_build(CapabilitiesKind::Wms, || async {
                cache.observe_catalog(catalog_change_token(&purge));
                "wms 3".to_string()
            })
            .await;
        assert_eq!(during.xml.as_str(), "wms 3");
        assert!(cache.get_wms().await.is_none(), "rebuilt again next time");
    }

    /// The 1.1.1 form is only served for the document it was derived from.
    #[tokio::test]
    async fn the_111_form_belongs_to_one_generation_of_the_wms_document() {
        let cache = CapabilitiesCache::new(60);
        let first = cache
            .get_or_build(CapabilitiesKind::Wms, || async { "a".to_string() })
            .await;
        cache
            .set_wms_111(first.generation, "a111".to_string())
            .await;
        assert_eq!(
            cache
                .get_wms_111(first.generation)
                .await
                .as_deref()
                .map(String::as_str),
            Some("a111")
        );
        cache.mark_stale();
        let second = cache
            .get_or_build(CapabilitiesKind::Wms, || async { "b".to_string() })
            .await;
        assert!(cache.get_wms_111(second.generation).await.is_none());
        cache.invalidate().await;
        assert!(cache.get_wms_111(first.generation).await.is_none());
    }

    #[test]
    fn the_watch_interval_setting_is_parsed_defensively() {
        assert_eq!(watch_interval(None), Some(Duration::from_secs(15)));
        assert_eq!(watch_interval(Some("")), Some(Duration::from_secs(15)));
        assert_eq!(watch_interval(Some("5")), Some(Duration::from_secs(5)));
        assert_eq!(watch_interval(Some("0")), None);
        assert_eq!(watch_interval(Some("x")), Some(Duration::from_secs(15)));
    }
}
