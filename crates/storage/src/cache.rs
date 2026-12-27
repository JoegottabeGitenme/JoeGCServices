//! Redis-based tile cache for rendered images.

use bytes::Bytes;
use redis::{aio::MultiplexedConnection, AsyncCommands, AsyncConnectionConfig, Client, RedisError};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use wms_common::{BoundingBox, CrsCode, WmsError, WmsResult};

/// `redis_url` with any `user:password@` part replaced, for logging. The URL
/// carries the Redis password (`redis://:<password>@host:port`).
fn redact_credentials(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme_end), Some(at)) if at > scheme_end => {
            format!("{}://<redacted>@{}", &url[..scheme_end], &url[at + 1..])
        }
        _ => url.to_string(),
    }
}

/// How long Redis may hold a caller up.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Limits {
    /// One command on the tile path (GET, SETEX, EXISTS, DEL) or for the statistics.
    op_timeout: Duration,
    /// `KEYS`, which walks the whole keyspace and is only used for invalidation. Also the
    /// connection's own response timeout, as a backstop behind the per-call ones.
    scan_timeout: Duration,
    /// Opening a connection, handshake included.
    connect_timeout: Duration,
    /// After a failure every call is answered as a miss for this long, then one reconnect is
    /// tried in the background.
    retry_after: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            op_timeout: Duration::from_millis(250),
            scan_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(1),
            retry_after: Duration::from_secs(5),
        }
    }
}

impl Limits {
    /// Defaults, with `REDIS_OP_TIMEOUT_MS` and `REDIS_RETRY_AFTER_MS` applied when they hold a
    /// positive number. `lookup` is `std::env::var` in production.
    fn from_env(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let millis = |name: &str, default: Duration| match lookup(name) {
            None => default,
            Some(v) => match v.trim().parse::<u64>() {
                Ok(ms) if ms > 0 => Duration::from_millis(ms),
                _ => {
                    tracing::warn!(name, value = %v, ?default, "Not a positive number of milliseconds, using the default");
                    default
                }
            },
        };
        let d = Self::default();
        Self {
            op_timeout: millis("REDIS_OP_TIMEOUT_MS", d.op_timeout),
            retry_after: millis("REDIS_RETRY_AFTER_MS", d.retry_after),
            ..d
        }
    }
}

/// What all clones of one [`TileCache`] share.
struct Shared {
    client: Client,
    limits: Limits,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The live connection. `None` while Redis is considered down.
    conn: Option<MultiplexedConnection>,
    /// Counts connections, so a late failure on an old one cannot drop its replacement.
    generation: u64,
    /// While down: no reconnect before this.
    retry_at: Option<Instant>,
    /// A background reconnect is running.
    reconnecting: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding it; if something ever does, the state is still usable.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn open_connection(&self) -> Result<MultiplexedConnection, String> {
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(self.limits.connect_timeout)
            .set_response_timeout(self.limits.scan_timeout);
        match tokio::time::timeout(
            self.limits.connect_timeout,
            self.client
                .get_multiplexed_async_connection_with_config(&config),
        )
        .await
        {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!(
                "no connection within {:?}",
                self.limits.connect_timeout
            )),
        }
    }

    /// Stop using connection `generation` and answer misses until `retry_after` has passed.
    fn trip(&self, generation: u64, what: &str, why: &str) {
        let mut state = self.state();
        if state.conn.is_some() && state.generation == generation {
            state.conn = None;
            state.retry_at = Some(Instant::now() + self.limits.retry_after);
            tracing::warn!(
                operation = what,
                error = why,
                retry_after = ?self.limits.retry_after,
                "Redis L2 tile cache is not answering - treating every lookup as a miss \
                 until it reconnects"
            );
        }
    }

    /// One reconnect attempt (the caller has set `reconnecting`).
    async fn reconnect(&self) {
        let result = self.open_connection().await;
        let mut state = self.state();
        state.reconnecting = false;
        match result {
            Ok(conn) => {
                state.conn = Some(conn);
                state.generation += 1;
                state.retry_at = None;
                tracing::info!("Redis L2 tile cache reconnected");
            }
            Err(e) => {
                state.retry_at = Some(Instant::now() + self.limits.retry_after);
                tracing::debug!(error = %e, "Redis L2 tile cache still unreachable");
            }
        }
    }
}

/// Redis tile cache client.
///
/// # Degraded mode
///
/// Redis is an **L2 cache** — it accelerates responses but is not required for
/// correctness, neither at startup nor afterwards:
///
/// - When Redis is unreachable at startup, [`TileCache::connect`] returns a
///   *disabled* cache instead of an error. This exists because a Redis outage
///   once prevented wms-api from starting at all, which silently stopped data
///   retention and filled the disk.
/// - Every command has a deadline (`REDIS_OP_TIMEOUT_MS`, default 250 ms). A
///   command that misses it, or fails on the connection, returns an error (which
///   callers treat as a miss) and marks Redis as down.
/// - While Redis is down all operations are no-ops that return at once (gets
///   miss, sets are dropped), so a stalled Redis costs one caller one deadline,
///   not every request.
/// - Every `REDIS_RETRY_AFTER_MS` (default 5 s) one reconnect is tried in the
///   background; the cache comes back by itself after a Redis restart, or when
///   a Redis that was down at startup appears.
///
/// `Clone` is cheap and all clones share one multiplexed connection, which
/// pipelines concurrent commands. No lock is held across a Redis call, so
/// callers need no mutex around the cache.
#[derive(Clone)]
pub struct TileCache {
    /// `None` only when the URL could not be parsed: nothing to reconnect to.
    shared: Option<Arc<Shared>>,
    default_ttl: Duration,
}

impl TileCache {
    /// Connect to Redis with a specified TTL for cached tiles.
    ///
    /// Never fails on connection problems: if Redis is unreachable, a disabled
    /// cache is returned (see the type-level docs) and the caller should log a
    /// warning. Check [`TileCache::is_enabled`] to report status.
    ///
    /// # Arguments
    /// - `redis_url`: Redis connection URL (e.g., "redis://redis:6379")
    /// - `ttl_secs`: Time-to-live for cached tiles in seconds (default: 3600 = 1 hour)
    pub async fn connect(redis_url: &str, ttl_secs: u64) -> WmsResult<Self> {
        let limits = Limits::from_env(|name| std::env::var(name).ok());
        Ok(Self::connect_with_limits(redis_url, ttl_secs, limits).await)
    }

    async fn connect_with_limits(redis_url: &str, ttl_secs: u64, limits: Limits) -> Self {
        let default_ttl = Duration::from_secs(ttl_secs);

        let client = match Client::open(redis_url) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    url = %redact_credentials(redis_url),
                    "Invalid Redis URL - continuing with L2 tile cache DISABLED"
                );
                return Self {
                    shared: None,
                    default_ttl,
                };
            }
        };

        let shared = Arc::new(Shared {
            client,
            limits,
            state: Mutex::new(State::default()),
        });

        match shared.open_connection().await {
            Ok(conn) => {
                let mut state = shared.state();
                state.conn = Some(conn);
                state.generation = 1;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    url = %redact_credentials(redis_url),
                    "Redis unreachable - continuing with L2 tile cache DISABLED \
                     (service still serves from L1 + object storage, and background \
                     retention keeps running); it is enabled when Redis answers"
                );
                shared.state().retry_at = Some(Instant::now() + limits.retry_after);
            }
        }

        Self {
            shared: Some(shared),
            default_ttl,
        }
    }

    /// Whether the Redis L2 cache is connected and in use right now.
    pub fn is_enabled(&self) -> bool {
        self.shared
            .as_ref()
            .is_some_and(|shared| shared.state().conn.is_some())
    }

    /// The connection to use for one call, or `None` when the call is to be answered as a miss.
    /// Starts a background reconnect when one is due.
    fn checkout(&self) -> Option<(Arc<Shared>, u64, MultiplexedConnection)> {
        let shared = self.shared.as_ref()?;
        let mut state = shared.state();
        if let Some(conn) = &state.conn {
            return Some((shared.clone(), state.generation, conn.clone()));
        }
        let due = state.retry_at.is_none_or(|at| Instant::now() >= at);
        if due && !state.reconnecting {
            state.reconnecting = true;
            drop(state);
            let shared = shared.clone();
            tokio::spawn(async move { shared.reconnect().await });
        }
        None
    }

    /// Run one Redis call with a deadline. `Ok(None)` means Redis is down and nothing was sent.
    async fn run<T, F, Fut>(
        &self,
        what: &'static str,
        limit: Duration,
        op: F,
    ) -> WmsResult<Option<T>>
    where
        F: FnOnce(MultiplexedConnection) -> Fut,
        Fut: Future<Output = Result<T, RedisError>>,
    {
        let Some((shared, generation, conn)) = self.checkout() else {
            return Ok(None);
        };
        match tokio::time::timeout(limit, op(conn)).await {
            Ok(Ok(value)) => Ok(Some(value)),
            Ok(Err(e)) => {
                // An error reply (wrong type, out of memory) says nothing about the connection.
                if e.is_io_error() || e.is_unrecoverable_error() {
                    shared.trip(generation, what, &e.to_string());
                }
                Err(WmsError::CacheError(format!("Cache {what} failed: {e}")))
            }
            Err(_) => {
                let why = format!("no reply within {limit:?}");
                shared.trip(generation, what, &why);
                Err(WmsError::CacheError(format!("Cache {what} failed: {why}")))
            }
        }
    }

    fn op_timeout(&self) -> Duration {
        self.shared
            .as_ref()
            .map_or(Limits::default().op_timeout, |s| s.limits.op_timeout)
    }

    fn scan_timeout(&self) -> Duration {
        self.shared
            .as_ref()
            .map_or(Limits::default().scan_timeout, |s| s.limits.scan_timeout)
    }

    /// Get a cached tile. Always a miss when Redis is disabled or down.
    pub async fn get(&mut self, key: &CacheKey) -> WmsResult<Option<Bytes>> {
        let key_str = key.to_string();
        let result: Option<Option<Vec<u8>>> = self
            .run("get", self.op_timeout(), |mut conn| async move {
                conn.get(&key_str).await
            })
            .await?;

        Ok(result.flatten().map(Bytes::from))
    }

    /// Store a tile in cache. No-op when Redis is disabled or down.
    pub async fn set(
        &mut self,
        key: &CacheKey,
        data: &[u8],
        ttl: Option<Duration>,
    ) -> WmsResult<()> {
        let ttl = ttl.unwrap_or(self.default_ttl);
        let key_str = key.to_string();

        self.run("set", self.op_timeout(), |mut conn| async move {
            conn.set_ex::<_, _, ()>(&key_str, data, ttl.as_secs()).await
        })
        .await?;

        Ok(())
    }

    /// Check if a key exists. Always false when Redis is disabled or down.
    pub async fn exists(&mut self, key: &CacheKey) -> WmsResult<bool> {
        let key_str = key.to_string();
        let exists: Option<bool> = self
            .run("exists check", self.op_timeout(), |mut conn| async move {
                conn.exists(&key_str).await
            })
            .await?;

        Ok(exists.unwrap_or(false))
    }

    /// Delete a specific key. No-op when Redis is disabled or down.
    pub async fn delete(&mut self, key: &CacheKey) -> WmsResult<()> {
        let key_str = key.to_string();
        self.run("delete", self.op_timeout(), |mut conn| async move {
            conn.del::<_, ()>(&key_str).await
        })
        .await?;

        Ok(())
    }

    /// Invalidate all tiles for a layer.
    pub async fn invalidate_layer(&mut self, layer: &str) -> WmsResult<u64> {
        let pattern = format!("wms:{}:*", layer);
        self.delete_by_pattern(&pattern).await
    }

    /// Invalidate all tiles for a layer/time combination.
    pub async fn invalidate_layer_time(&mut self, layer: &str, time: &str) -> WmsResult<u64> {
        let pattern = format!("wms:{}:*:*:*:*:{}:*", layer, time);
        self.delete_by_pattern(&pattern).await
    }

    /// Get keys matching a pattern. Empty when Redis is disabled or down.
    pub async fn keys(&mut self, pattern: &str) -> WmsResult<Vec<String>> {
        let keys: Option<Vec<String>> = self
            .run("pattern search", self.scan_timeout(), |mut conn| async move {
                redis::cmd("KEYS").arg(pattern).query_async(&mut conn).await
            })
            .await?;

        Ok(keys.unwrap_or_default())
    }

    /// Delete keys matching a pattern; returns how many were deleted. No-op when Redis is
    /// disabled or down.
    async fn delete_by_pattern(&mut self, pattern: &str) -> WmsResult<u64> {
        let keys = self.keys(pattern).await?;

        let mut count = 0u64;
        for key in keys {
            let sent = self
                .run("delete", self.op_timeout(), |mut conn| async move {
                    conn.del::<_, ()>(&key).await
                })
                .await?;
            if sent.is_none() {
                // Redis went away part-way through.
                break;
            }
            count += 1;
        }

        Ok(count)
    }

    /// Get cache statistics. Zeroed when Redis is disabled or down.
    pub async fn stats(&mut self) -> WmsResult<CacheStats> {
        let stats: Option<(String, u64)> = self
            .run("stats", self.op_timeout(), |mut conn| async move {
                let info: String = redis::cmd("INFO")
                    .arg("memory")
                    .query_async(&mut conn)
                    .await?;
                let db_size: u64 = redis::cmd("DBSIZE").query_async(&mut conn).await?;
                Ok((info, db_size))
            })
            .await?;
        let Some((info, db_size)) = stats else {
            return Ok(CacheStats {
                key_count: 0,
                memory_used: 0,
            });
        };

        // Parse basic stats from INFO output
        let mut used_memory = 0u64;
        for line in info.lines() {
            if line.starts_with("used_memory:") {
                if let Some(val) = line.strip_prefix("used_memory:") {
                    used_memory = val.parse().unwrap_or(0);
                }
            }
        }

        Ok(CacheStats {
            key_count: db_size,
            memory_used: used_memory,
        })
    }
}

/// Cache key for WMS tiles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheKey {
    pub layer: String,
    pub style: String,
    pub crs: CrsCode,
    pub bbox: BoundingBox,
    pub width: u32,
    pub height: u32,
    pub time: Option<String>,
    pub format: String,
}

impl CacheKey {
    pub fn new(
        layer: impl Into<String>,
        style: impl Into<String>,
        crs: CrsCode,
        bbox: BoundingBox,
        width: u32,
        height: u32,
        time: Option<String>,
        format: impl Into<String>,
    ) -> Self {
        Self {
            layer: layer.into(),
            style: style.into(),
            crs,
            bbox,
            width,
            height,
            time,
            format: format.into(),
        }
    }
}

impl std::fmt::Display for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "wms:{}:{}:{}:{}:{}x{}:{}:{}",
            self.layer,
            self.style,
            self.crs,
            self.bbox.cache_key(),
            self.width,
            self.height,
            self.time.as_deref().unwrap_or("current"),
            self.format
        )
    }
}

/// Cache statistics.
#[derive(Debug, Clone)]
pub struct CacheStats {
    pub key_count: u64,
    pub memory_used: u64,
}

#[cfg(test)]
mod tests {
    #[test]
    fn redact_credentials_hides_the_password() {
        assert_eq!(
            redact_credentials("redis://:s3cret@redis:6379"),
            "redis://<redacted>@redis:6379"
        );
        assert_eq!(
            redact_credentials("redis://user:p@ss@redis:6379/0"),
            "redis://<redacted>@redis:6379/0"
        );
        assert_eq!(
            redact_credentials("redis://redis:6379"),
            "redis://redis:6379"
        );
    }

    use super::*;

    /// A Redis outage must not prevent startup: connect() returns a disabled
    /// cache whose operations are no-ops. Regression guard for the incident
    /// where Redis being down stopped wms-api and therefore data retention.
    #[tokio::test]
    async fn test_connect_unreachable_redis_returns_disabled_cache() {
        // Port 1 is reserved/unused, so this connection always fails fast.
        let cache = TileCache::connect("redis://127.0.0.1:1", 3600).await;
        let mut cache = cache.expect("connect must not error when Redis is down");
        assert!(!cache.is_enabled(), "cache should report disabled");

        let key = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 1.0, 1.0),
            256,
            256,
            None,
            "png",
        );

        // All operations degrade gracefully instead of erroring.
        assert!(cache.get(&key).await.unwrap().is_none());
        assert!(cache.set(&key, b"data", None).await.is_ok());
        assert!(!cache.exists(&key).await.unwrap());
        assert!(cache.delete(&key).await.is_ok());
        assert!(cache.keys("wms:*").await.unwrap().is_empty());
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.key_count, 0);
        assert_eq!(stats.memory_used, 0);
    }

    #[test]
    fn test_cache_key_format() {
        let key = CacheKey::new(
            "gfs:temperature_2m",
            "gradient",
            CrsCode::Epsg3857,
            BoundingBox::new(-125.0, 24.0, -66.0, 50.0),
            512,
            512,
            Some("2024-01-15T12:00:00Z".to_string()),
            "png",
        );

        let key_str = key.to_string();
        assert!(key_str.starts_with("wms:gfs:temperature_2m:gradient:EPSG:3857"));
        assert!(key_str.contains("512x512"));
    }

    #[test]
    fn test_cache_key_no_time() {
        let key = CacheKey::new(
            "metar:temperature",
            "default",
            CrsCode::Epsg4326,
            BoundingBox::new(-180.0, -90.0, 180.0, 90.0),
            256,
            256,
            None,
            "png",
        );

        let key_str = key.to_string();
        assert!(key_str.contains(":current:"));
    }

    #[test]
    fn test_cache_key_different_crs() {
        let key_3857 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg3857,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            256,
            256,
            None,
            "png",
        );

        let key_4326 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            256,
            256,
            None,
            "png",
        );

        assert_ne!(key_3857.to_string(), key_4326.to_string());
        assert!(key_3857.to_string().contains("EPSG:3857"));
        assert!(key_4326.to_string().contains("EPSG:4326"));
    }

    #[test]
    fn test_cache_key_different_dimensions() {
        let key_256 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            256,
            256,
            None,
            "png",
        );

        let key_512 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            512,
            512,
            None,
            "png",
        );

        assert_ne!(key_256.to_string(), key_512.to_string());
        assert!(key_256.to_string().contains("256x256"));
        assert!(key_512.to_string().contains("512x512"));
    }

    #[test]
    fn test_cache_key_different_formats() {
        let key_png = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            256,
            256,
            None,
            "png",
        );

        let key_webp = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 100.0, 100.0),
            256,
            256,
            None,
            "webp",
        );

        assert_ne!(key_png.to_string(), key_webp.to_string());
        assert!(key_png.to_string().ends_with(":png"));
        assert!(key_webp.to_string().ends_with(":webp"));
    }

    #[test]
    fn test_cache_key_deterministic() {
        let key1 = CacheKey::new(
            "gfs:wind",
            "arrows",
            CrsCode::Epsg3857,
            BoundingBox::new(-100.0, 30.0, -90.0, 40.0),
            512,
            512,
            Some("2024-01-15T00:00:00Z".to_string()),
            "png",
        );

        let key2 = CacheKey::new(
            "gfs:wind",
            "arrows",
            CrsCode::Epsg3857,
            BoundingBox::new(-100.0, 30.0, -90.0, 40.0),
            512,
            512,
            Some("2024-01-15T00:00:00Z".to_string()),
            "png",
        );

        assert_eq!(key1.to_string(), key2.to_string());
    }

    #[test]
    fn test_cache_key_different_bbox() {
        let key1 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 10.0, 10.0),
            256,
            256,
            None,
            "png",
        );

        let key2 = CacheKey::new(
            "layer",
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(10.0, 10.0, 20.0, 20.0),
            256,
            256,
            None,
            "png",
        );

        assert_ne!(key1.to_string(), key2.to_string());
    }
}

/// Behaviour while Redis is stalled, restarted or absent, against a minimal in-process RESP
/// server (enough of GET/SETEX/EXISTS/DEL for the tile path; no real Redis is needed).
#[cfg(test)]
mod outage_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::{JoinHandle, JoinSet};

    type Store = Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>;

    /// One complete RESP command (an array of bulk strings) at the front of `buf`, and how many
    /// bytes it took. `None` while it is incomplete.
    fn parse_command(buf: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
        fn line(buf: &[u8], at: usize) -> Option<(&[u8], usize)> {
            let end = buf.get(at..)?.windows(2).position(|w| w == b"\r\n")? + at;
            Some((&buf[at..end], end + 2))
        }
        fn number(line: &[u8], prefix: u8) -> usize {
            assert_eq!(
                line.first(),
                Some(&prefix),
                "unexpected RESP from the client"
            );
            std::str::from_utf8(&line[1..]).unwrap().parse().unwrap()
        }
        let (head, mut at) = line(buf, 0)?;
        let count = number(head, b'*');
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            let (head, next) = line(buf, at)?;
            let len = number(head, b'$');
            if buf.len() < next + len + 2 {
                return None;
            }
            args.push(buf[next..next + len].to_vec());
            at = next + len + 2;
        }
        Some((args, at))
    }

    fn reply(args: &[Vec<u8>], store: &Store) -> Vec<u8> {
        let name = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
        let mut store = store.lock().unwrap();
        match name.as_str() {
            "GET" => match store.get(&args[1]) {
                Some(value) => {
                    let mut out = format!("${}\r\n", value.len()).into_bytes();
                    out.extend_from_slice(value);
                    out.extend_from_slice(b"\r\n");
                    out
                }
                None => b"$-1\r\n".to_vec(),
            },
            "SETEX" => {
                store.insert(args[1].clone(), args[3].clone());
                b"+OK\r\n".to_vec()
            }
            "EXISTS" => format!(":{}\r\n", store.contains_key(&args[1]) as u8).into_bytes(),
            "DEL" => format!(":{}\r\n", store.remove(&args[1]).is_some() as u8).into_bytes(),
            // The client's handshake (CLIENT SETINFO ...).
            _ => b"+OK\r\n".to_vec(),
        }
    }

    async fn serve_connection(mut socket: TcpStream, store: Store, stalled: Arc<AtomicBool>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            while let Some((args, used)) = parse_command(&buf) {
                buf.drain(..used);
                if stalled.load(Ordering::SeqCst) {
                    // Like a paused container: the socket stays open, nothing is answered.
                    continue;
                }
                if socket.write_all(&reply(&args, &store)).await.is_err() {
                    return;
                }
            }
        }
    }

    struct FakeRedis {
        port: u16,
        stalled: Arc<AtomicBool>,
        server: JoinHandle<()>,
    }

    impl FakeRedis {
        /// Listen on `port` (0: any free one).
        async fn start(port: u16) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let stalled = Arc::new(AtomicBool::new(false));
            let store = Store::default();
            let flag = stalled.clone();
            let server = tokio::spawn(async move {
                // Owned by this task, so aborting it closes every connection too.
                let mut connections = JoinSet::new();
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    connections.spawn(serve_connection(socket, store.clone(), flag.clone()));
                }
            });
            Self {
                port,
                stalled,
                server,
            }
        }

        fn url(&self) -> String {
            format!("redis://127.0.0.1:{}", self.port)
        }

        /// Close the listener and every connection; returns the port for a restart.
        async fn stop(self) -> u16 {
            self.server.abort();
            let _ = self.server.await;
            self.port
        }
    }

    fn limits(retry_after: Duration) -> Limits {
        Limits {
            op_timeout: Duration::from_millis(100),
            scan_timeout: Duration::from_millis(300),
            connect_timeout: Duration::from_millis(200),
            retry_after,
        }
    }

    fn key(layer: &str) -> CacheKey {
        CacheKey::new(
            layer,
            "style",
            CrsCode::Epsg4326,
            BoundingBox::new(0.0, 0.0, 1.0, 1.0),
            256,
            256,
            None,
            "png",
        )
    }

    /// Calls are what start a reconnect, so keep calling until one has succeeded.
    async fn wait_until_enabled(cache: &mut TileCache) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cache.is_enabled() {
            assert!(Instant::now() < deadline, "the cache never reconnected");
            let _ = cache.get(&key("probe")).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn the_fake_server_round_trips_the_tile_path_commands() {
        let server = FakeRedis::start(0).await;
        let mut cache =
            TileCache::connect_with_limits(&server.url(), 3600, limits(Duration::from_secs(60)))
                .await;
        assert!(cache.is_enabled());

        assert!(cache.get(&key("a")).await.unwrap().is_none());
        cache.set(&key("a"), b"png bytes", None).await.unwrap();
        assert_eq!(
            cache.get(&key("a")).await.unwrap().as_deref(),
            Some(&b"png bytes"[..])
        );
        assert!(cache.exists(&key("a")).await.unwrap());
        cache.delete(&key("a")).await.unwrap();
        assert!(!cache.exists(&key("a")).await.unwrap());
    }

    #[tokio::test]
    async fn a_stalled_redis_costs_one_deadline_and_then_every_call_is_an_immediate_miss() {
        let server = FakeRedis::start(0).await;
        // A retry far in the future: this test is about the time before any reconnect.
        let mut cache =
            TileCache::connect_with_limits(&server.url(), 3600, limits(Duration::from_secs(60)))
                .await;
        cache.set(&key("a"), b"png", None).await.unwrap();

        server.stalled.store(true, Ordering::SeqCst);

        let started = Instant::now();
        let first = cache.get(&key("a")).await;
        let waited = started.elapsed();
        assert!(
            first.is_err(),
            "a timed-out get is an error (callers: a miss)"
        );
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_secs(1),
            "the get must give up at its deadline, waited {waited:?}"
        );
        assert!(!cache.is_enabled(), "Redis must be marked as down");

        let started = Instant::now();
        for _ in 0..200 {
            assert!(cache.get(&key("a")).await.unwrap().is_none());
            cache.set(&key("a"), b"png", None).await.unwrap();
            assert!(!cache.exists(&key("a")).await.unwrap());
        }
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_millis(100),
            "600 calls while Redis is down took {waited:?}; they must not wait for it"
        );
    }

    #[tokio::test]
    async fn concurrent_callers_of_a_stalled_redis_wait_one_deadline_in_total() {
        let server = FakeRedis::start(0).await;
        let cache =
            TileCache::connect_with_limits(&server.url(), 3600, limits(Duration::from_secs(60)))
                .await;
        server.stalled.store(true, Ordering::SeqCst);

        // Clones share the connection and need no lock around them.
        let started = Instant::now();
        let calls = (0..50).map(|_| {
            let mut cache = cache.clone();
            async move { cache.get(&key("a")).await }
        });
        let results = futures::future::join_all(calls).await;
        let waited = started.elapsed();

        assert!(results.iter().all(|r| !matches!(r, Ok(Some(_)))));
        assert!(
            waited < Duration::from_secs(1),
            "50 concurrent gets took {waited:?}; they must share one 100 ms deadline"
        );
    }

    #[tokio::test]
    async fn the_cache_comes_back_after_a_redis_restart() {
        let server = FakeRedis::start(0).await;
        let mut cache =
            TileCache::connect_with_limits(&server.url(), 3600, limits(Duration::from_millis(50)))
                .await;
        cache.set(&key("a"), b"before", None).await.unwrap();

        let port = server.stop().await;

        // The dead connection is noticed by a call, which is then an error or a miss, not a hang.
        let started = Instant::now();
        while cache.is_enabled() {
            assert!(started.elapsed() < Duration::from_secs(2), "never noticed");
            assert!(!matches!(cache.get(&key("a")).await, Ok(Some(_))));
        }

        // Still down: misses, while reconnects fail in the background.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!matches!(cache.get(&key("a")).await, Ok(Some(_))));

        let _server = FakeRedis::start(port).await;
        wait_until_enabled(&mut cache).await;

        cache.set(&key("a"), b"after", None).await.unwrap();
        assert_eq!(
            cache.get(&key("a")).await.unwrap().as_deref(),
            Some(&b"after"[..])
        );
    }

    #[tokio::test]
    async fn a_redis_that_is_down_at_startup_is_used_once_it_appears() {
        // A port with nothing listening on it.
        let port = FakeRedis::start(0).await.stop().await;
        let mut cache = TileCache::connect_with_limits(
            &format!("redis://127.0.0.1:{port}"),
            3600,
            limits(Duration::from_millis(50)),
        )
        .await;
        assert!(!cache.is_enabled());
        assert!(cache.get(&key("a")).await.unwrap().is_none());

        let _server = FakeRedis::start(port).await;
        wait_until_enabled(&mut cache).await;

        cache.set(&key("a"), b"png", None).await.unwrap();
        assert!(cache.exists(&key("a")).await.unwrap());
    }

    #[tokio::test]
    async fn a_stalled_redis_does_not_hang_the_reconnect_either() {
        let server = FakeRedis::start(0).await;
        server.stalled.store(true, Ordering::SeqCst);

        // The TCP connection is accepted but the handshake is never answered.
        let started = Instant::now();
        let cache =
            TileCache::connect_with_limits(&server.url(), 3600, limits(Duration::from_secs(60)))
                .await;
        assert!(!cache.is_enabled());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn limits_come_from_the_environment_and_fall_back_on_bad_values() {
        let d = Limits::default();
        assert_eq!(Limits::from_env(|_| None), d);

        let set = Limits::from_env(|name| match name {
            "REDIS_OP_TIMEOUT_MS" => Some(" 80 ".to_string()),
            "REDIS_RETRY_AFTER_MS" => Some("1500".to_string()),
            _ => None,
        });
        assert_eq!(set.op_timeout, Duration::from_millis(80));
        assert_eq!(set.retry_after, Duration::from_millis(1500));
        assert_eq!(set.connect_timeout, d.connect_timeout);

        for bad in ["0", "-5", "fast", ""] {
            assert_eq!(Limits::from_env(|_| Some(bad.to_string())), d, "{bad:?}");
        }
    }
}
