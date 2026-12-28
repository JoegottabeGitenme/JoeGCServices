//! Where rendering runs, how much of it runs at once, and how concurrent
//! requests for the same tile share one render.
//!
//! # Why
//!
//! Resampling, colour mapping, PNG encoding and format conversion are CPU
//! work of milliseconds to hundreds of milliseconds, and the renderers call
//! them inline between their awaits. Run on the async workers, every render
//! parks a worker for its whole CPU part: with as many concurrent cache misses
//! as workers, cache hits and `/health` queue behind renders. There was also no
//! bound on how many renders ran at once, and N concurrent misses for one tile
//! rendered it N times.
//!
//! # What
//!
//! - [`RenderPool::run`] drives a whole render future (its catalog and chunk
//!   I/O included) on a thread of tokio's blocking pool, so no async worker is
//!   ever blocked by it. A semaphore bounds how many run at once
//!   (`RENDER_MAX_CONCURRENCY`), a counter bounds how many may wait for a
//!   permit (`RENDER_MAX_QUEUE`); beyond that the caller gets
//!   [`PoolError::Busy`] at once (HTTP 503) instead of piling up.
//! - [`SingleFlight`] makes identical concurrent misses share one render. The
//!   render runs in its own task, so it completes (and fills the caches) even
//!   when the request that started it times out or disconnects.
//! - [`request_timeout`] is the time an OGC request may take
//!   (`OGC_REQUEST_TIMEOUT_SECS`).
//!
//! A cache hit touches none of this: no permit, no thread hop, no task.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

/// Renders running at once. Default: the number of CPU cores (at least 2).
pub const RENDER_MAX_CONCURRENCY_ENV: &str = "RENDER_MAX_CONCURRENCY";

/// Renders that may wait for a permit before new ones are refused with 503.
/// Default: 32 per concurrent render.
pub const RENDER_MAX_QUEUE_ENV: &str = "RENDER_MAX_QUEUE";

/// Seconds a WMS / WMTS / XYZ request may take before it is answered with 503.
/// Default: 30. `0` disables the limit.
pub const OGC_REQUEST_TIMEOUT_ENV: &str = "OGC_REQUEST_TIMEOUT_SECS";

const DEFAULT_QUEUE_PER_PERMIT: usize = 32;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

/// A positive integer from the environment, or `default` when the variable is
/// unset, empty, zero or not a number.
fn positive_env(name: &str, default: usize) -> usize {
    parse_positive(std::env::var(name).ok().as_deref(), default)
}

fn parse_positive(value: Option<&str>, default: usize) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// The request time limit for a raw `OGC_REQUEST_TIMEOUT_SECS` value: `None`
/// (no limit) for `0`, the default for anything unset or unreadable.
pub fn parse_request_timeout(value: Option<&str>) -> Option<Duration> {
    let secs = match value.map(str::trim) {
        Some(v) if !v.is_empty() => v.parse::<u64>().unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS),
        _ => DEFAULT_REQUEST_TIMEOUT_SECS,
    };
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// How long an OGC request may take (read once from the environment).
pub fn request_timeout() -> Option<Duration> {
    static LIMIT: OnceLock<Option<Duration>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        parse_request_timeout(std::env::var(OGC_REQUEST_TIMEOUT_ENV).ok().as_deref())
    })
}

/// Why the pool did not return a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// Every permit is in use and the wait queue is full.
    Busy,
    /// The job panicked. The panic stays inside the pool thread.
    Panicked,
}

/// A bounded pool for CPU-bound jobs, on tokio's blocking threads.
pub struct RenderPool {
    permits: Arc<Semaphore>,
    max_queue: usize,
    queued: AtomicUsize,
}

/// Decrements the wait counter when a caller stops waiting, however it stops.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl RenderPool {
    /// A pool running at most `max_concurrency` jobs with at most `max_queue`
    /// callers waiting for a permit.
    pub fn new(max_concurrency: usize, max_queue: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_concurrency.max(1))),
            max_queue,
            queued: AtomicUsize::new(0),
        }
    }

    /// The pool every tile render goes through (GetTile, prefetch, warming).
    pub fn global() -> &'static RenderPool {
        static POOL: OnceLock<RenderPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let concurrency = positive_env(RENDER_MAX_CONCURRENCY_ENV, num_cpus::get().max(2));
            let queue = positive_env(
                RENDER_MAX_QUEUE_ENV,
                concurrency.saturating_mul(DEFAULT_QUEUE_PER_PERMIT),
            );
            tracing::info!(
                max_concurrency = concurrency,
                max_queue = queue,
                "Render pool configured"
            );
            RenderPool::new(concurrency, queue)
        })
    }

    /// The pool for converting a cached PNG tile to JPEG / WebP. Separate from
    /// the render pool so a format conversion (a millisecond or two) never
    /// waits behind renders.
    pub fn transcode() -> &'static RenderPool {
        static POOL: OnceLock<RenderPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let concurrency = num_cpus::get().max(2);
            RenderPool::new(concurrency, concurrency.saturating_mul(256))
        })
    }

    /// Callers waiting for a permit now.
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    async fn permit(&self) -> Result<OwnedSemaphorePermit, PoolError> {
        if let Ok(permit) = self.permits.clone().try_acquire_owned() {
            return Ok(permit);
        }
        let ahead = self.queued.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.queued);
        if ahead >= self.max_queue {
            return Err(PoolError::Busy);
        }
        self.permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| PoolError::Busy)
    }

    /// Drive the future `make` builds to completion on a blocking-pool thread.
    ///
    /// The future's CPU sections block that thread, not an async worker; its
    /// awaits (catalog, object store) are served by the runtime as usual. It
    /// is built on the pool thread, so it does not have to be `Send`.
    pub async fn run<F, Fut, T>(&self, make: F) -> Result<T, PoolError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T>,
        T: Send + 'static,
    {
        let permit = self.permit().await?;
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            runtime.block_on(make())
        })
        .await
        .map_err(|_| PoolError::Panicked)
    }

    /// Run a synchronous CPU-bound job on a blocking-pool thread.
    pub async fn run_blocking<F, T>(&self, job: F) -> Result<T, PoolError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.permit().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            job()
        })
        .await
        .map_err(|_| PoolError::Panicked)
    }
}

type Flights<V> = Arc<Mutex<HashMap<String, watch::Receiver<Option<V>>>>>;

/// Per-key single flight: concurrent callers with the same key share the
/// result of one job.
pub struct SingleFlight<V> {
    flights: Flights<V>,
}

/// Removes a flight from the map when its task ends, also by panic.
struct Landing<V> {
    flights: Flights<V>,
    key: String,
}

impl<V> Drop for Landing<V> {
    fn drop(&mut self) {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl<V> Default for SingleFlight<V> {
    fn default() -> Self {
        Self {
            flights: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<V: Clone + Send + Sync + 'static> SingleFlight<V> {
    /// Flights in progress.
    pub fn in_flight(&self) -> usize {
        self.flights.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The result of the job for `key`: of the flight already in progress, or
    /// of a new one running the future `make` builds.
    ///
    /// Returns the value and whether this caller started the flight. The value
    /// is `None` only if the job panicked.
    ///
    /// The job runs in its own task: it is not cancelled when the caller that
    /// started it goes away, so the others still get their result and whatever
    /// the job stores (the tile caches) is stored. The flight is over once the
    /// job returns; a job that caches its result should therefore look in the
    /// cache first, for the caller that missed the cache just before an
    /// earlier flight landed.
    pub async fn run<F, Fut>(&self, key: &str, make: F) -> (Option<V>, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        let (mut landed, takeoff) = {
            let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            match flights.get(key) {
                Some(landed) => (landed.clone(), None),
                None => {
                    let (result, landed) = watch::channel(None);
                    flights.insert(key.to_string(), landed.clone());
                    (landed, Some(result))
                }
            }
        };
        let led = takeoff.is_some();
        if let Some(result) = takeoff {
            let job = make();
            let landing = Landing {
                flights: self.flights.clone(),
                key: key.to_string(),
            };
            tokio::spawn(async move {
                // Dropped last (also when `job` panics): the flight leaves the
                // map after its result is published, so nobody who finds it in
                // the map can miss the result.
                let (_landing, result) = (landing, result);
                let value = job.await;
                let _ = result.send(Some(value));
            });
        }
        let value = match landed.wait_for(|value| value.is_some()).await {
            Ok(value) => value.clone(),
            Err(_) => None,
        };
        (value, led)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A flight leaves the map just after it publishes its result.
    async fn landed<V: Clone + Send + Sync + 'static>(flights: &SingleFlight<V>) {
        while flights.in_flight() != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[test]
    fn limits_come_from_the_environment_with_sane_defaults() {
        assert_eq!(parse_positive(None, 8), 8);
        assert_eq!(parse_positive(Some("4"), 8), 4);
        assert_eq!(parse_positive(Some(" 16 "), 8), 16);
        for bad in ["", "0", "-1", "many"] {
            assert_eq!(parse_positive(Some(bad), 8), 8, "{bad:?}");
        }
        assert_eq!(parse_request_timeout(None), Some(Duration::from_secs(30)));
        assert_eq!(
            parse_request_timeout(Some("")),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_request_timeout(Some("5")),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_request_timeout(Some("soon")),
            Some(Duration::from_secs(30))
        );
        assert_eq!(parse_request_timeout(Some("0")), None);
    }

    /// The point of the pool: a job that blocks its thread does not block the
    /// async worker. On a current-thread runtime the only worker is this test,
    /// so a timer that fires while the job is still blocking proves the job is
    /// somewhere else.
    #[tokio::test]
    async fn a_blocking_render_does_not_hold_up_the_async_worker() {
        let pool = RenderPool::new(2, 8);
        let started = Instant::now();
        let render = pool.run(|| async {
            std::thread::sleep(Duration::from_millis(400));
            // awaits inside the job are served by the runtime
            tokio::time::sleep(Duration::from_millis(1)).await;
            7
        });
        let health_check = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            started.elapsed()
        };
        let (render, answered_after) = tokio::join!(render, health_check);
        assert_eq!(render, Ok(7));
        assert!(
            answered_after < Duration::from_millis(300),
            "the async worker was blocked for {answered_after:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_pool_bounds_how_many_jobs_run_at_once() {
        let pool = Arc::new(RenderPool::new(2, 64));
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let mut jobs = Vec::new();
        for _ in 0..12 {
            let (pool, running, most) = (pool.clone(), running.clone(), most.clone());
            jobs.push(tokio::spawn(async move {
                pool.run_blocking(move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            }));
        }
        for job in jobs {
            assert_eq!(job.await.unwrap(), Ok(()));
        }
        assert_eq!(most.load(Ordering::SeqCst), 2);
        assert_eq!(pool.queued(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_queue_is_refused_at_once_instead_of_piling_up() {
        let pool = Arc::new(RenderPool::new(1, 1));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let (entered, is_running) = tokio::sync::oneshot::channel::<()>();
        let running = {
            let pool = pool.clone();
            tokio::spawn(async move {
                pool.run_blocking(move || {
                    let _ = entered.send(());
                    let _ = hold.recv();
                    "first"
                })
                .await
            })
        };
        is_running.await.unwrap();
        // one may wait ...
        let waiting = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.run_blocking(|| "second").await })
        };
        while pool.queued() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // ... the next is turned away immediately
        let refused = tokio::time::timeout(Duration::from_secs(5), pool.run_blocking(|| "third"))
            .await
            .expect("a refusal must not wait for a permit");
        assert_eq!(refused, Err(PoolError::Busy));
        assert_eq!(pool.queued(), 1, "the refused caller left the queue");

        release.send(()).unwrap();
        assert_eq!(running.await.unwrap(), Ok("first"));
        assert_eq!(waiting.await.unwrap(), Ok("second"));
        assert_eq!(pool.queued(), 0);
        // and the pool is usable again
        assert_eq!(pool.run_blocking(|| "fourth").await, Ok("fourth"));
    }

    #[tokio::test]
    async fn a_panicking_job_is_an_error_and_frees_its_permit() {
        let pool = RenderPool::new(1, 4);
        let result: Result<(), PoolError> = pool.run_blocking(|| panic!("renderer bug")).await;
        assert_eq!(result, Err(PoolError::Panicked));
        let result: Result<u8, PoolError> = pool.run(|| async { panic!("renderer bug") }).await;
        assert_eq!(result, Err(PoolError::Panicked));
        assert_eq!(pool.run_blocking(|| 1).await, Ok(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identical_concurrent_misses_render_once() {
        let flights: Arc<SingleFlight<u64>> = Arc::new(SingleFlight::default());
        let renders = Arc::new(AtomicUsize::new(0));
        let mut requests = Vec::new();
        for _ in 0..16 {
            let (flights, renders) = (flights.clone(), renders.clone());
            requests.push(tokio::spawn(async move {
                flights
                    .run("WebMercatorQuad:gfs_TMP:default:3_2_1:t6", || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        42
                    })
                    .await
            }));
        }
        let mut leaders = 0;
        for request in requests {
            let (value, led) = request.await.unwrap();
            assert_eq!(value, Some(42));
            leaders += usize::from(led);
        }
        assert_eq!(
            renders.load(Ordering::SeqCst),
            1,
            "one render for 16 requests"
        );
        assert_eq!(leaders, 1);
        landed(&flights).await;

        // a later miss is a new flight; another key never shares one
        let again = flights.run("WebMercatorQuad:gfs_TMP:default:3_2_1:t6", || async { 43 });
        let other = flights.run("WebMercatorQuad:gfs_TMP:default:3_2_2:t6", || async { 44 });
        let (again, other) = tokio::join!(again, other);
        assert_eq!((again, other), ((Some(43), true), (Some(44), true)));
    }

    /// The request that started a render may time out or disconnect; the
    /// render still finishes for the requests waiting on it.
    #[tokio::test]
    async fn a_flight_outlives_the_request_that_started_it() {
        let flights: Arc<SingleFlight<&'static str>> = Arc::new(SingleFlight::default());
        let finished = Arc::new(AtomicUsize::new(0));
        let job = {
            let finished = finished.clone();
            move || async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                finished.fetch_add(1, Ordering::SeqCst);
                "tile"
            }
        };
        let leader = tokio::time::timeout(Duration::from_millis(5), flights.run("k", job)).await;
        assert!(leader.is_err(), "the leader gave up");
        let (value, led) = flights.run("k", || async { "second render" }).await;
        assert_eq!((value, led), (Some("tile"), false));
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        landed(&flights).await;
    }

    #[tokio::test]
    async fn a_panicking_flight_fails_its_waiters_and_releases_the_key() {
        let flights: SingleFlight<u8> = SingleFlight::default();
        let (value, led) = flights.run("k", || async { panic!("renderer bug") }).await;
        assert_eq!((value, led), (None, true));
        landed(&flights).await;
        assert_eq!(flights.run("k", || async { 1 }).await, (Some(1), true));
    }
}
