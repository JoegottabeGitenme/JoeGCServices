//! Memory pressure monitoring and cache eviction.
//!
//! This module monitors system memory usage and triggers cache evictions
//! when memory pressure exceeds configured thresholds.

use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;
use tracing::{debug, info, warn};

use crate::state::AppState;

/// Memory pressure monitor that runs in the background.
pub struct MemoryPressureMonitor {
    state: Arc<AppState>,
    /// Memory limit in bytes (0 = auto-detect)
    memory_limit_bytes: u64,
    /// Threshold at which to start evicting (0.0-1.0)
    threshold: f64,
    /// Target memory usage after eviction (0.0-1.0)
    target: f64,
    /// Check interval
    check_interval: Duration,
    /// When the chunk cache was last cleared under pressure
    last_chunk_clear: std::sync::Mutex<Option<std::time::Instant>>,
}

/// Minimum time between two pressure-triggered evictions of the chunk cache.
///
/// Freed memory is returned to the allocator, not necessarily to the OS, so
/// RSS need not fall after an eviction; the monitor then finds the process
/// still above the threshold at the next check and would evict again, every
/// 30 s, for as long as RSS stayed high. One eviction per cool-down bounds
/// that.
pub const CHUNK_CACHE_CLEAR_COOLDOWN: Duration = Duration::from_secs(300);

/// Whether a pressure pass should evict from the chunk cache.
///
/// The eviction is partial (WX-142): the least recently used chunks go until
/// the cache holds half of its byte budget
/// (`ChunkCache::evict_lru_to_half_budget`), so the chunks of the tiles being
/// rendered right now stay. It used to be a clear of the whole cache (4 GiB
/// in production).
///
/// `bytes_to_free` is how far RSS is above the target, `chunk_cache_bytes`
/// what the cache holds, `chunk_cache_budget` its byte limit,
/// `since_last_eviction` the time since the previous pressure eviction
/// (`None`: never).
pub fn should_evict_chunk_cache(
    bytes_to_free: u64,
    chunk_cache_bytes: u64,
    chunk_cache_budget: u64,
    since_last_eviction: Option<Duration>,
    cooldown: Duration,
) -> bool {
    if bytes_to_free == 0 {
        return false;
    }
    // Eviction stops at half the budget: a cache at or below it has nothing to give.
    if chunk_cache_bytes <= chunk_cache_budget / 2 {
        return false;
    }
    since_last_eviction.is_none_or(|elapsed| elapsed >= cooldown)
}

impl MemoryPressureMonitor {
    /// Create a new memory pressure monitor from configuration.
    pub fn new(state: Arc<AppState>) -> Self {
        // Read config values first to avoid borrow conflicts
        let memory_limit_mb = state.optimization_config.memory_limit_mb;
        let threshold = state.optimization_config.memory_pressure_threshold;
        let target = state.optimization_config.memory_pressure_target;
        let check_interval_secs = state.optimization_config.memory_check_interval_secs;

        // Determine memory limit
        let memory_limit_bytes = if memory_limit_mb > 0 {
            memory_limit_mb as u64 * 1024 * 1024
        } else {
            // Auto-detect from cgroup or system
            detect_memory_limit()
        };

        Self {
            state,
            memory_limit_bytes,
            threshold,
            target,
            check_interval: Duration::from_secs(check_interval_secs),
            last_chunk_clear: std::sync::Mutex::new(None),
        }
    }

    /// Run the memory pressure monitor forever.
    pub async fn run_forever(&self) {
        info!(
            memory_limit_mb = self.memory_limit_bytes / (1024 * 1024),
            threshold_percent = self.threshold * 100.0,
            target_percent = self.target * 100.0,
            check_interval_secs = self.check_interval.as_secs(),
            "Memory pressure monitor started"
        );

        let mut ticker = interval(self.check_interval);

        loop {
            ticker.tick().await;

            if let Err(e) = self.check_and_evict().await {
                warn!(error = %e, "Memory pressure check failed");
            }
        }
    }

    /// Check memory pressure and evict if necessary.
    async fn check_and_evict(&self) -> Result<(), String> {
        let current_rss = get_process_rss();
        let usage_ratio = current_rss as f64 / self.memory_limit_bytes as f64;

        debug!(
            current_rss_mb = current_rss / (1024 * 1024),
            limit_mb = self.memory_limit_bytes / (1024 * 1024),
            usage_percent = usage_ratio * 100.0,
            threshold_percent = self.threshold * 100.0,
            "Memory pressure check"
        );

        // Record metrics
        metrics::gauge!("memory_pressure_usage_ratio").set(usage_ratio);
        metrics::gauge!("memory_pressure_limit_bytes").set(self.memory_limit_bytes as f64);

        if usage_ratio > self.threshold {
            warn!(
                current_rss_mb = current_rss / (1024 * 1024),
                limit_mb = self.memory_limit_bytes / (1024 * 1024),
                usage_percent = format!("{:.1}%", usage_ratio * 100.0),
                threshold_percent = format!("{:.1}%", self.threshold * 100.0),
                "Memory pressure threshold exceeded, starting eviction"
            );

            self.evict_to_target().await?;
        }

        Ok(())
    }

    /// Evict cache entries until we're below the target memory usage.
    async fn evict_to_target(&self) -> Result<(), String> {
        let target_bytes = (self.memory_limit_bytes as f64 * self.target) as u64;
        let mut total_evicted = 0usize;

        // Get current cache stats
        let chunk_stats = self.state.grid_processor_factory.cache_stats().await;
        let l1_stats = self.state.tile_memory_cache.stats();

        let chunk_cache_mb = chunk_stats.memory_bytes as f64 / (1024.0 * 1024.0);

        info!(
            chunk_cache_mb = chunk_cache_mb,
            l1_cache_bytes = l1_stats
                .size_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            target_rss_mb = target_bytes / (1024 * 1024),
            "Starting cache eviction"
        );

        // Calculate how much we need to free
        let current_rss = get_process_rss();
        if current_rss <= target_bytes {
            info!("Memory already below target after GC");
            return Ok(());
        }

        let bytes_to_free = current_rss - target_bytes;

        // Strategy: Evict in order of data size (largest first)
        // 1. Chunk cache (Zarr chunks, variable size)
        // 2. L1 tile cache (tiles are ~30KB each)

        // Evict from chunk cache first (largest entries)
        if chunk_stats.memory_bytes > 0 {
            let chunk_cache = self.state.grid_processor_factory.chunk_cache();
            let chunk_budget = chunk_cache.read().await.memory_limit() as u64;
            let since_last_clear = self
                .last_chunk_clear
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map(|at| at.elapsed());
            if should_evict_chunk_cache(
                bytes_to_free,
                chunk_stats.memory_bytes,
                chunk_budget,
                since_last_clear,
                CHUNK_CACHE_CLEAR_COOLDOWN,
            ) {
                // Partial eviction: least recently used chunks, down to half the budget
                let (evicted, freed_bytes) = chunk_cache.write().await.evict_lru_to_half_budget();
                *self
                    .last_chunk_clear
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
                total_evicted += evicted;
                info!(
                    evicted_entries = evicted,
                    freed_mb = freed_bytes / (1024 * 1024),
                    chunk_budget_mb = chunk_budget / (1024 * 1024),
                    "Evicted least recently used chunks down to half the chunk cache budget"
                );
                metrics::counter!("memory_pressure_chunk_evictions").increment(evicted as u64);
            } else if since_last_clear.is_some_and(|elapsed| elapsed < CHUNK_CACHE_CLEAR_COOLDOWN) {
                debug!(
                    chunk_cache_mb = chunk_cache_mb,
                    "Chunk cache was evicted recently; not evicting from it again yet"
                );
                metrics::counter!("memory_pressure_chunk_clear_skipped").increment(1);
            }
        }

        // Check if we freed enough
        let current_rss_after = get_process_rss();
        if current_rss_after <= target_bytes {
            info!(
                total_evicted = total_evicted,
                new_rss_mb = current_rss_after / (1024 * 1024),
                "Memory pressure relieved after chunk cache eviction"
            );
            return Ok(());
        }

        // Evict from L1 tile cache if still under pressure
        let l1_size = l1_stats
            .size_bytes
            .load(std::sync::atomic::Ordering::Relaxed);
        if l1_size > 0 {
            let remaining_to_free = current_rss_after - target_bytes;
            let evict_ratio = (remaining_to_free as f64 / l1_size as f64).min(0.3);
            if evict_ratio > 0.05 {
                let evicted = self
                    .state
                    .tile_memory_cache
                    .evict_percentage(evict_ratio)
                    .await;
                total_evicted += evicted;
                info!(
                    evicted_entries = evicted,
                    evict_ratio = format!("{:.0}%", evict_ratio * 100.0),
                    "Evicted from L1 tile cache"
                );
                metrics::counter!("memory_pressure_l1_evictions").increment(evicted as u64);
            }
        }

        let final_rss = get_process_rss();
        info!(
            total_evicted = total_evicted,
            initial_rss_mb = current_rss / (1024 * 1024),
            final_rss_mb = final_rss / (1024 * 1024),
            freed_mb = (current_rss.saturating_sub(final_rss)) / (1024 * 1024),
            "Memory pressure eviction complete"
        );

        metrics::counter!("memory_pressure_eviction_runs").increment(1);

        Ok(())
    }
}

/// Detect memory limit from cgroup (for containerized environments) or system.
fn detect_memory_limit() -> u64 {
    // Try cgroup v2 first
    if let Ok(limit) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
        if let Ok(bytes) = limit.trim().parse::<u64>() {
            if bytes < u64::MAX / 2 {
                return bytes;
            }
        }
    }

    // Try cgroup v1
    if let Ok(limit) = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes") {
        if let Ok(bytes) = limit.trim().parse::<u64>() {
            if bytes < u64::MAX / 2 {
                return bytes;
            }
        }
    }

    // Fall back to system memory
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            if line.starts_with("MemTotal:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(kb) = parts[1].parse::<u64>() {
                        return kb * 1024;
                    }
                }
            }
        }
    }

    // Default to 16GB if we can't detect
    16 * 1024 * 1024 * 1024
}

/// Get the current process RSS (Resident Set Size) in bytes.
fn get_process_rss() -> u64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(kb) = parts[1].parse::<u64>() {
                        return kb * 1024;
                    }
                }
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// WX-142: RSS that stays above the threshold after an eviction must not
    /// evict from the (refilling) chunk cache again at every 30 s check, and
    /// the eviction is partial: only a cache above half its budget gives.
    #[test]
    fn the_chunk_cache_is_not_evicted_again_within_the_cooldown() {
        let cooldown = CHUNK_CACHE_CLEAR_COOLDOWN;
        let budget = 4 * GIB;
        let evict =
            |to_free, held, since| should_evict_chunk_cache(to_free, held, budget, since, cooldown);
        // first time under pressure: evict
        assert!(evict(2 * GIB, 4 * GIB, None));
        // 30 s later, RSS unchanged, cache refilling: leave it
        assert!(!evict(2 * GIB, 3 * GIB, Some(Duration::from_secs(30))));
        assert!(!evict(
            2 * GIB,
            4 * GIB,
            Some(cooldown - Duration::from_secs(1))
        ));
        // after the cool-down it may be evicted again
        assert!(evict(2 * GIB, 4 * GIB, Some(cooldown)));
        // nothing to gain: empty cache, nothing to free, or a cache that is
        // already at or below half its budget (where the eviction stops)
        assert!(!evict(2 * GIB, 0, None));
        assert!(!evict(0, 4 * GIB, None));
        assert!(!evict(2 * GIB, 2 * GIB, None));
        assert!(evict(2 * GIB, 2 * GIB + 1, None));
        // a small overshoot is worth a partial eviction (it was not worth a full clear)
        assert!(evict(GIB / 4, 4 * GIB, None));
        assert!(cooldown >= Duration::from_secs(120));
    }
}
