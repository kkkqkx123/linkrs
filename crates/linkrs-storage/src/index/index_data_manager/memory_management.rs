use crate::index::manifest::ManifestCatalog;
use crate::index::shard_runtime::IndexRuntime;
use crate::index::types::IndexIdentity;
use linkrs_core::types::IndexGeneration;
use linkrs_core::StorageResult;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::IndexDataManagerImpl;

impl IndexDataManagerImpl {
    /// Cheap O(1) read of the cached tombstone count. See
    /// [`cached_tombstone_count`](Self::cached_tombstone_count).
    pub fn cached_tombstone_count(&self) -> u64 {
        self.cached_tombstone_count.load(Ordering::Relaxed)
    }

    /// Cheap O(1) read of the cached active entry count.
    pub fn cached_active_entry_count(&self) -> u64 {
        self.cached_active_entry_count.load(Ordering::Relaxed)
    }

    /// Resync both cached counts from one full scan. Called by the rare
    /// GC/retirement/compaction paths where generations are physically removed.
    pub(crate) fn resync_counts(&self) {
        let (tombstones, active) = self.full_counts();
        self.cached_tombstone_count
            .store(tombstones as u64, Ordering::Relaxed);
        self.cached_active_entry_count
            .store(active as u64, Ordering::Relaxed);
    }

    /// Fold one loaded runtime's physical entry counts into the cached
    /// totals. Used once when a runtime is restored from disk so the
    /// incremental counters start from the persisted state.
    pub(crate) fn add_runtime_counts(&self, runtime: &IndexRuntime) {
        let mut tombstones = 0u64;
        let mut active = 0u64;
        let mut count_record = |record: &crate::index::types::IndexRecord| {
            if record.deleted_ts.is_some() {
                tombstones += 1;
            } else {
                active += 1;
            }
        };
        for generation in runtime.generations() {
            for shard in generation.shards() {
                for entry in shard.read_forward().snapshot().values() {
                    count_record(entry);
                }
                for entry in shard.read_reverse().snapshot().values() {
                    count_record(entry);
                }
                for entry in shard.delta_forward.load().values() {
                    count_record(entry);
                }
                for entry in shard.delta_reverse.load().values() {
                    count_record(entry);
                }
            }
        }
        if tombstones > 0 {
            self.cached_tombstone_count
                .fetch_add(tombstones, Ordering::Relaxed);
        }
        if active > 0 {
            self.cached_active_entry_count
                .fetch_add(active, Ordering::Relaxed);
        }
    }

    /// Count `(tombstoned, active)` entries across all runtimes, generations,
    /// shards and pending deltas in a single walk.
    pub(crate) fn full_counts(&self) -> (usize, usize) {
        let mut tombstones = 0;
        let mut active = 0;
        let mut count_record = |record: &crate::index::types::IndexRecord| {
            if record.deleted_ts.is_some() {
                tombstones += 1;
            } else {
                active += 1;
            }
        };
        for runtime in self.runtimes.read().values() {
            for generation in runtime.generations() {
                for shard in generation.shards() {
                    for entry in shard.read_forward().snapshot().values() {
                        count_record(entry);
                    }
                    for entry in shard.read_reverse().snapshot().values() {
                        count_record(entry);
                    }
                    for entry in shard.delta_forward.load().values() {
                        count_record(entry);
                    }
                    for entry in shard.delta_reverse.load().values() {
                        count_record(entry);
                    }
                }
            }
        }
        // Include deltas still awaiting generation publication.
        for entry in self.pending_deltas.lock().values() {
            for (forward, reverse) in entry.per_shard.values() {
                for record in forward.values().chain(reverse.values()) {
                    count_record(record);
                }
            }
        }
        (tombstones, active)
    }

    /// Set memory limit in bytes for all indexes. 0 means unlimited.
    pub fn set_memory_limit_bytes(&self, limit: u64) {
        self.memory_limit_bytes.store(limit, Ordering::Relaxed);
    }

    /// Set per-shard buffer pool capacity in bytes.
    pub fn set_pool_capacity(&self, capacity: u64) {
        self.pool_capacity.store(capacity, Ordering::Relaxed);
    }

    /// Set eviction configuration.
    pub fn set_eviction_config(&self, enabled: bool, high_ratio: f64, low_ratio: f64) {
        self.eviction_enabled.store(enabled, Ordering::Relaxed);
        self.eviction_high_ratio
            .store((high_ratio * 10000.0) as u64, Ordering::Relaxed);
        self.eviction_low_ratio
            .store((low_ratio * 10000.0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn eviction_enabled(&self) -> bool {
        self.eviction_enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn eviction_high_ratio(&self) -> f64 {
        self.eviction_high_ratio.load(Ordering::Relaxed) as f64 / 10000.0
    }

    pub(crate) fn eviction_low_ratio(&self) -> f64 {
        self.eviction_low_ratio.load(Ordering::Relaxed) as f64 / 10000.0
    }

    /// Evict cold chunks when cached usage exceeds the configured limit.
    /// Generation compaction and retirement are watermark-sensitive and hold
    /// the rebuild write gate, so they run on the background GC path instead
    /// of inline inside a foreground delta publication.
    pub(crate) fn check_memory_limit(&self) -> StorageResult<()> {
        let limit = self.memory_limit_bytes.load(Ordering::Relaxed);
        if limit == 0 {
            return Ok(());
        }
        let usage = self.total_memory_usage.load(Ordering::Relaxed);
        if usage <= limit {
            return Ok(());
        }

        if self.eviction_enabled() {
            let high = self.eviction_high_ratio();
            let low = self.eviction_low_ratio();
            self.evict_cold_chunks_for_pressure(limit, high, low)?;
        }

        self.sync_memory_usage();
        Ok(())
    }

    /// Evict cold chunks across all runtimes to bring memory down toward the
    /// low-water ratio of the given limit.
    pub(crate) fn evict_cold_chunks_for_pressure(
        &self,
        limit: u64,
        high_ratio: f64,
        low_ratio: f64,
    ) -> StorageResult<()> {
        // Eviction requires disk persistence; in-memory-only mode cannot recover evicted chunks
        if self.index_root.is_none() {
            return Ok(());
        }
        let high = (limit as f64 * high_ratio) as u64;
        let low = (limit as f64 * low_ratio) as u64;
        let runtimes = self.runtimes.read();
        // Evict from the runtime with the highest memory usage first
        let mut candidates: Vec<(IndexIdentity, u64)> = runtimes
            .iter()
            .map(|(id, rt)| (*id, rt.memory_usage_bytes()))
            .collect();
        drop(runtimes);
        candidates.sort_by_key(|b| std::cmp::Reverse(b.1));

        for (identity, _mem) in candidates {
            let current = self.memory_usage_bytes();
            if current <= low {
                break;
            }
            let runtimes = self.runtimes.read();
            let runtime = match runtimes.get(&identity) {
                Some(rt) => Arc::clone(rt),
                None => continue,
            };
            drop(runtimes);
            runtime.evict_cold_chunks(current, high, low)?;
        }
        Ok(())
    }

    pub(crate) fn record_manifest_state(&self, catalog: &ManifestCatalog) {
        if let Some(stats) = &self.stats_manager {
            let state = catalog.stats();
            stats.set_manifest_state(state.active_readers, state.retired_generations);
        }
    }

    pub(crate) fn initial_checkpoint_path(&self, space_id: u64, index_id: u64) -> PathBuf {
        let relative = PathBuf::from(format!("{space_id}/{index_id}/generation-1/shard-0"));
        match self.index_root.as_ref() {
            Some(root) => root.join(relative),
            None => PathBuf::from("memory-index").join(relative),
        }
    }

    pub fn memory_usage_bytes(&self) -> u64 {
        self.runtimes
            .read()
            .values()
            .map(|runtime| runtime.memory_usage_bytes())
            .sum()
    }

    /// Export aggregated bloom counters from all runtimes into the
    /// StatsManager. Called by periodic metric refresh so the collected
    /// per-shard pre-check counters reach dashboards. Exports deltas since
    /// the last call to avoid double counting cumulative totals.
    pub fn export_bloom_stats(&self) {
        let Some(stats) = &self.stats_manager else {
            return;
        };
        let mut queries = 0u64;
        let mut hits = 0u64;
        for runtime in self.runtimes.read().values() {
            let (q, h, _) = runtime.bloom_stats();
            queries = queries.saturating_add(q);
            hits = hits.saturating_add(h);
        }
        let last_q = self.last_bloom_queries.load(Ordering::Relaxed);
        let last_h = self.last_bloom_hits.load(Ordering::Relaxed);
        let delta_q = queries.saturating_sub(last_q);
        let delta_h = hits.saturating_sub(last_h);
        self.last_bloom_queries.store(queries, Ordering::Relaxed);
        self.last_bloom_hits.store(hits, Ordering::Relaxed);
        if delta_q > 0 || delta_h > 0 {
            stats.record_bloom_snapshot(delta_q, delta_h);
        }
    }

    /// Cheap O(1) snapshot of index memory usage maintained by
    /// publish/retire/split paths via `sync_memory_usage`.
    ///
    /// Safe to call on hot paths (e.g. per-statement write admission checks)
    /// where a full traversal over all runtimes and generations would be
    /// quadratic in the number of generations.
    pub fn cached_memory_usage_bytes(&self) -> u64 {
        self.total_memory_usage.load(Ordering::Relaxed)
    }

    /// Sync cached memory counter with actual usage.
    pub(crate) fn sync_memory_usage(&self) {
        let usage = self.memory_usage_bytes();
        self.total_memory_usage.store(usage, Ordering::Relaxed);
    }

    pub(crate) fn generation_checkpoint_path(
        &self,
        space_id: u64,
        index_id: u64,
        generation: IndexGeneration,
        shard_id: u32,
    ) -> PathBuf {
        let relative = PathBuf::from(format!(
            "{space_id}/{index_id}/generation-{}/shard-{shard_id}",
            generation.get()
        ));
        match self.index_root.as_ref() {
            Some(root) => root.join(relative),
            None => PathBuf::from("memory-index").join(relative),
        }
    }
}
