use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::engine::resource_budget::{
    MemoryCategory, MemoryPressureLevel, ReliefStep, ResidencyBreakdown, ResourceSnapshot,
};

use super::GraphStorageContext;

impl GraphStorageContext {
    pub(crate) fn storage_size(&self) -> usize {
        let vertices = self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .values()
                .map(|table| table.memory_size())
                .sum::<usize>()
        });
        let edges = self.persistent.data_store.with_edge_tables(|tables| {
            tables
                .values()
                .map(|arc| arc.read().memory_size())
                .sum::<usize>()
        });
        vertices + edges
    }

    /// Total MVCC version-chain bytes pinned across vertex tables.
    ///
    /// Tombstones alone miss history retained for long-lived snapshots, so
    /// the Mvcc category must include both to keep pressure accounting
    /// honest.
    pub(crate) fn version_chain_memory_bytes(&self) -> u64 {
        self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .values()
                .map(|table| table.version_chain_memory_bytes() as u64)
                .sum()
        })
    }

    /// Upper-bound mapped-resident estimate: total bytes of regular files
    /// under the live data directory (mmap container files and frozen
    /// snapshots the read path maps). The estimate only ever overstates
    /// resident bytes (untouched mapped pages are included), matching the
    /// ledger discipline that errors must inflate, never hide. A missing
    /// directory or persistence coordinator reads as zero.
    pub(crate) fn mapped_resident_estimate_bytes(&self) -> u64 {
        let Some(coordinator) = self.persistent.persistence.as_ref() else {
            return 0;
        };
        let data_dir = coordinator.read().config.data_dir.clone();
        let mut total: u64 = 0;
        let mut stack = vec![data_dir];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(entry.path());
                } else if file_type.is_file() {
                    if let Ok(metadata) = entry.metadata() {
                        total = total.saturating_add(metadata.len());
                    }
                }
            }
        }
        total
    }

    pub(crate) fn used_storage_size(&self) -> usize {
        let vertices = self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .values()
                .map(|table| table.used_memory_size())
                .sum::<usize>()
        });
        let edges = self.persistent.data_store.with_edge_tables(|tables| {
            tables
                .values()
                .map(|arc| arc.read().used_memory_size())
                .sum::<usize>()
        });
        vertices + edges
    }

    pub fn resource_snapshot(&self) -> ResourceSnapshot {
        self.resource_snapshot_inner(true, false)
    }

    /// Structural attribution of the current admission snapshot:
    /// category currents from a fresh snapshot, table partitions
    /// walked from the live tables. Pure measurement: the walks
    /// never mutate residency, so a reading cannot relieve the
    /// pressure it reports.
    pub fn residency_breakdown(&self) -> ResidencyBreakdown {
        let snapshot = self.resource_snapshot();
        let sampled_by_kind = crate::engine::page_frames::sampled_by_kind();
        let mut breakdown = ResidencyBreakdown {
            index_category_bytes: snapshot.usage(MemoryCategory::Index).current_bytes,
            mvcc_category_bytes: snapshot.usage(MemoryCategory::Mvcc).current_bytes,
            mvcc_tombstone_bytes: snapshot.tombstone_memory_bytes,
            cache_category_bytes: snapshot.usage(MemoryCategory::Cache).current_bytes,
            background_category_bytes: snapshot.usage(MemoryCategory::Background).current_bytes,
            pinned_mapped_sampled_bytes: snapshot.mapped_sampled_bytes,
            sampled_column_chunk_bytes: sampled_by_kind[0],
            sampled_pk_disk_bytes: sampled_by_kind[1],
            sampled_edge_mapped_bytes: sampled_by_kind[2],
            sampled_version_chain_bytes: sampled_by_kind[3],
            page_frame_resident_bytes: snapshot.page_frame_resident_bytes,
            data_category_bytes: snapshot.usage(MemoryCategory::Data).current_bytes,
            total_current_bytes: snapshot.total_current_bytes,
            total_peak_bytes: snapshot.total_peak_bytes,
            unaccounted_bytes: snapshot.unaccounted_resident_bytes,
            ..Default::default()
        };
        breakdown.mvcc_version_chain_bytes = breakdown
            .mvcc_category_bytes
            .saturating_sub(breakdown.mvcc_tombstone_bytes);
        self.persistent.data_store.with_edge_tables(|tables| {
            for table in tables.values() {
                let part = table.read().residency_breakdown();
                breakdown.edge_out_bytes = breakdown
                    .edge_out_bytes
                    .saturating_add(part.out_bytes as u64);
                breakdown.edge_in_bytes =
                    breakdown.edge_in_bytes.saturating_add(part.in_bytes as u64);
                breakdown.edge_authority_overlay_bytes = breakdown
                    .edge_authority_overlay_bytes
                    .saturating_add(part.authority_overlay_bytes as u64);
                breakdown.edge_authority_dense_file_bytes = breakdown
                    .edge_authority_dense_file_bytes
                    .saturating_add(part.authority_dense_file_bytes as u64);
                breakdown.edge_authority_dense_sampled_bytes = breakdown
                    .edge_authority_dense_sampled_bytes
                    .saturating_add(part.authority_dense_sampled_bytes);
                breakdown.edge_owner_bytes = breakdown
                    .edge_owner_bytes
                    .saturating_add(part.owner_bytes as u64);
                breakdown.edge_property_clean_bytes = breakdown
                    .edge_property_clean_bytes
                    .saturating_add(part.property_clean_bytes as u64);
                breakdown.edge_property_dirty_bytes = breakdown
                    .edge_property_dirty_bytes
                    .saturating_add(part.property_dirty_bytes as u64);
                breakdown.edge_property_inline_bytes = breakdown
                    .edge_property_inline_bytes
                    .saturating_add(part.property_inline_bytes as u64);
                breakdown.edge_property_index_bytes = breakdown
                    .edge_property_index_bytes
                    .saturating_add(part.property_index_bytes as u64);
                breakdown.edge_shell_cache_bytes = breakdown
                    .edge_shell_cache_bytes
                    .saturating_add(part.shell_cache_bytes as u64);
                breakdown.edge_used_total_bytes = breakdown
                    .edge_used_total_bytes
                    .saturating_add(part.total_bytes as u64);
            }
        });
        self.persistent.data_store.with_vertex_tables(|tables| {
            for table in tables.values() {
                let (id_indexer_bytes, timestamp_bytes, partition, total) =
                    table.used_partition_parts();
                breakdown.vertex_id_indexer_bytes = breakdown
                    .vertex_id_indexer_bytes
                    .saturating_add(id_indexer_bytes as u64);
                breakdown.vertex_timestamps_bytes = breakdown
                    .vertex_timestamps_bytes
                    .saturating_add(timestamp_bytes as u64);
                breakdown.vertex_column_raw_resident_bytes = breakdown
                    .vertex_column_raw_resident_bytes
                    .saturating_add(partition.raw_resident_bytes as u64);
                breakdown.vertex_column_encoded_resident_bytes = breakdown
                    .vertex_column_encoded_resident_bytes
                    .saturating_add(partition.encoded_resident_bytes as u64);
                breakdown.vertex_column_evicted_retained_bytes = breakdown
                    .vertex_column_evicted_retained_bytes
                    .saturating_add(partition.evicted_retained_bytes as u64);
                breakdown.vertex_column_evicted_snapshot_bytes = breakdown
                    .vertex_column_evicted_snapshot_bytes
                    .saturating_add(partition.evicted_snapshot_bytes as u64);
                breakdown.vertex_column_overflow_store_bytes = breakdown
                    .vertex_column_overflow_store_bytes
                    .saturating_add(partition.overflow_store_bytes as u64);
                breakdown.vertex_column_other_bytes = breakdown
                    .vertex_column_other_bytes
                    .saturating_add(partition.other_bytes as u64);
                breakdown.vertex_resident_chunks = breakdown
                    .vertex_resident_chunks
                    .saturating_add(partition.resident_chunks as u64);
                breakdown.vertex_evicted_chunks = breakdown
                    .vertex_evicted_chunks
                    .saturating_add(partition.evicted_chunks as u64);
                breakdown.vertex_used_total_bytes = breakdown
                    .vertex_used_total_bytes
                    .saturating_add(total as u64);
            }
        });
        breakdown.vertex_other_bytes = breakdown.vertex_used_total_bytes.saturating_sub(
            breakdown.vertex_column_raw_resident_bytes
                + breakdown.vertex_column_encoded_resident_bytes
                + breakdown.vertex_column_evicted_retained_bytes
                + breakdown.vertex_column_overflow_store_bytes
                + breakdown.vertex_column_other_bytes
                + breakdown.vertex_id_indexer_bytes
                + breakdown.vertex_timestamps_bytes,
        );
        breakdown
    }

    /// Admission variant: skips the table-bytes walk while a bulk session is
    /// active. Walking every table per batch costs hundreds of milliseconds
    /// at 10M+ rows, yet bulk admission ignores table bytes by design (only
    /// the non-table categories gate bulk writes), so the walk buys nothing
    /// there. Skipping leaves the last reported Data total in place while
    /// all other categories still report fresh, keeping the non-table math
    /// exact. The first post-bulk snapshot walks again; the public
    /// [`Self::resource_snapshot`] stays exact at all times.
    pub(crate) fn resource_snapshot_for_admission(&self, bulk_window: bool) -> ResourceSnapshot {
        self.resource_snapshot_inner(!bulk_window, true)
    }

    /// Admission checks served from the maintained per-table counters
    /// between exact refreshes. The age bound keeps the stale reading
    /// from outliving a bounded number of admission checks.
    const TABLE_BYTES_ADMISSION_REFRESH_INTERVAL: u64 = 256;

    /// Walk every table's used bytes into the per-table atomics and
    /// return the total to report. Exact mode stores the walked values;
    /// reconcile mode keeps the high-water mark per table (only ever
    /// overestimates) for public snapshots. Dropped tables lose their
    /// counters so the total never retains dead tables.
    fn refresh_table_bytes_counters(&self, exact: bool) -> u64 {
        let mut total: u64 = 0;
        let mut seen_vertex: Vec<linkrs_core::types::LabelId> = Vec::new();
        self.persistent.data_store.with_vertex_tables(|tables| {
            for (label, table) in tables.iter() {
                seen_vertex.push(*label);
                let walked = table.used_memory_size() as u64;
                let counter = self
                    .persistent
                    .table_bytes_vertex
                    .entry(*label)
                    .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)));
                let stored = if exact {
                    counter.store(walked, Ordering::Relaxed);
                    walked
                } else {
                    counter.fetch_max(walked, Ordering::Relaxed).max(walked)
                };
                total = total.saturating_add(stored);
            }
        });
        self.persistent
            .table_bytes_vertex
            .retain(|label, _| seen_vertex.contains(label));
        let mut seen_edge: Vec<crate::engine::data_store::EdgeTableKey> = Vec::new();
        self.persistent.data_store.with_edge_tables(|tables| {
            for (key, table) in tables.iter() {
                seen_edge.push(*key);
                let walked = table.read().used_memory_size() as u64;
                let counter = self
                    .persistent
                    .table_bytes_edge
                    .entry(*key)
                    .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)));
                let stored = if exact {
                    counter.store(walked, Ordering::Relaxed);
                    walked
                } else {
                    counter.fetch_max(walked, Ordering::Relaxed).max(walked)
                };
                total = total.saturating_add(stored);
            }
        });
        self.persistent
            .table_bytes_edge
            .retain(|key, _| seen_edge.contains(key));
        self.persistent
            .table_bytes_total
            .store(total, Ordering::Relaxed);
        self.persistent
            .table_bytes_initialized
            .store(true, Ordering::Relaxed);
        self.persistent
            .table_bytes_admission_age
            .store(0, Ordering::Relaxed);
        total
    }

    /// Whether the `call_no`-th admission invocation (1-based) runs its
    /// check. Interval 1 checks every statement; larger intervals check
    /// one statement in N. Pure function so the cadence is unit-testable
    /// without storage.
    pub(crate) fn admission_check_due(call_no: u64, interval: u64) -> bool {
        interval <= 1 || call_no % interval == 1
    }

    /// Whether an invocation carrying `entities` runs its check. Statements
    /// at or above `large_threshold` always check (a single giant batch
    /// must not slip through a decimation gap); `0` disables the override
    /// and smaller statements follow the plain cadence. Pure function so
    /// the override is unit-testable without storage.
    pub(crate) fn admission_check_due_weighted(
        call_no: u64,
        interval: u64,
        entities: u64,
        large_threshold: u64,
    ) -> bool {
        if large_threshold > 0 && entities >= large_threshold {
            return true;
        }
        Self::admission_check_due(call_no, interval)
    }

    /// Structural generation fencing the memory-window cache: background
    /// maintenance progress (freeze/compaction physically reshapes tables)
    /// in the high bits, the bulk-load flag in the low bit. Per-statement
    /// inserts only move the byte count by kilobytes against megabyte
    /// budgets, so they reuse the cached reading; structural events force
    /// a fresh walk. Saturated so the shift never wraps. Reads the progress
    /// atomic directly: the full diagnostics snapshot takes locks and would
    /// cost more per statement than the walk it saves.
    fn memory_window_structural_key(&self) -> u64 {
        let progress = self
            .runtime
            .background_maintenance_task
            .progress_runs()
            .min(u64::MAX >> 1);
        let bulk = self
            .persistent
            .persistence
            .as_ref()
            .is_some_and(|coordinator| coordinator.read().bulk_load_active());
        (progress << 1) | u64::from(bulk)
    }

    /// Reuse the cached table-bytes reading when the memory window still
    /// holds snapshots and no structural change landed since the store,
    /// recording it under the Data category. Returns `true` when the
    /// caller may skip the full table walk.
    fn memory_window_lookup(&self, window: u64) -> bool {
        if window == 0 {
            return false;
        }
        if self.memory_window_struct.load(Ordering::Relaxed) != self.memory_window_structural_key()
        {
            return false;
        }
        loop {
            let remaining = self.memory_window_remaining.load(Ordering::Relaxed);
            if remaining == 0 {
                return false;
            }
            if self
                .memory_window_remaining
                .compare_exchange_weak(
                    remaining,
                    remaining - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                let cached = self.memory_window_bytes.load(Ordering::Relaxed);
                self.persistent
                    .resource_accounting
                    .report_usage(MemoryCategory::Data, cached);
                return true;
            }
        }
    }

    /// Store a fresh table-bytes reading for the next `window` snapshots.
    fn memory_window_store(&self, window: u64, bytes: u64) {
        if window == 0 {
            return;
        }
        let key = self.memory_window_structural_key();
        self.memory_window_bytes.store(bytes, Ordering::Relaxed);
        self.memory_window_struct.store(key, Ordering::Relaxed);
        self.memory_window_remaining
            .store(window, Ordering::Relaxed);
    }

    fn resource_snapshot_inner(
        &self,
        include_tables: bool,
        admission: bool,
    ) -> ResourceSnapshot {
        if include_tables {
            let window = self
                .persistent
                .config
                .resources
                .memory_window_cache_statements;
            // Admission reads the maintained per-table counters between
            // exact refreshes: no table walk on the check path. The age
            // bound forces a periodic exact refresh so growth cannot hide
            // behind a stale total indefinitely.
            let served_by_counters = admission
                && self
                    .persistent
                    .table_bytes_initialized
                    .load(Ordering::Relaxed)
                && self
                    .persistent
                    .table_bytes_admission_age
                    .fetch_add(1, Ordering::Relaxed)
                    < Self::TABLE_BYTES_ADMISSION_REFRESH_INTERVAL;
            if served_by_counters {
                let total = self.persistent.table_bytes_total.load(Ordering::Relaxed);
                self.persistent
                    .resource_accounting
                    .report_usage(MemoryCategory::Data, total);
            } else if admission {
                let fresh = self.refresh_table_bytes_counters(true);
                self.persistent
                    .resource_accounting
                    .report_usage(MemoryCategory::Data, fresh);
                self.memory_window_store(window, fresh);
            } else if !self.memory_window_lookup(window) {
                let fresh = self.refresh_table_bytes_counters(false);
                self.persistent
                    .resource_accounting
                    .report_usage(MemoryCategory::Data, fresh);
                self.memory_window_store(window, fresh);
            }
        }
        let index_bytes = self
            .persistent
            .index_data_manager
            .read()
            .cached_memory_usage_bytes();
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Index, index_bytes);
        let tombstone_count = self
            .persistent
            .index_data_manager
            .read()
            .cached_tombstone_count() as usize;
        let tombstone_memory_bytes = (tombstone_count as u64).saturating_mul(64);
        // The version-chain total walks every vertex table; the bulk
        // admission variant (include_tables=false) reuses the last exact
        // total instead of re-walking per check. The public snapshot
        // always recomputes and refreshes the cache.
        let version_chain_bytes = if include_tables && !admission {
            let fresh = self.version_chain_memory_bytes();
            self.version_chain_cached_bytes
                .store(fresh, Ordering::Relaxed);
            fresh
        } else {
            let cached = self.version_chain_cached_bytes.load(Ordering::Relaxed);
            if cached > 0 {
                cached
            } else {
                let fresh = self.version_chain_memory_bytes();
                self.version_chain_cached_bytes
                    .store(fresh, Ordering::Relaxed);
                fresh
            }
        };
        // Resident estimate follows the version-chain caching discipline:
        // the public snapshot recomputes and refreshes, admission reuses.
        // The estimate walks the whole data directory, so fresh snapshots
        // reuse it inside a one-second window; it is diagnostic only and
        // never gates admission.
        let resident_estimate_bytes = if include_tables {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let cached = self.resident_cached_bytes.load(Ordering::Relaxed);
            let cached_at = self.resident_cached_at_ms.load(Ordering::Relaxed);
            if cached > 0 && now_ms.saturating_sub(cached_at) < 1000 {
                cached
            } else {
                let fresh = self.mapped_resident_estimate_bytes();
                self.resident_cached_bytes.store(fresh, Ordering::Relaxed);
                self.resident_cached_at_ms.store(now_ms, Ordering::Relaxed);
                fresh
            }
        } else {
            let cached = self.resident_cached_bytes.load(Ordering::Relaxed);
            if cached > 0 {
                cached
            } else {
                let fresh = self.mapped_resident_estimate_bytes();
                self.resident_cached_bytes.store(fresh, Ordering::Relaxed);
                fresh
            }
        };
        let mvcc_memory_bytes = tombstone_memory_bytes.saturating_add(version_chain_bytes);
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Mvcc, mvcc_memory_bytes);
        // Staging buffers (vertex writes and staged WAL redo) live until
        // commit or rollback, so they belong to the background category and
        // must gate pressure before they reach the tables.
        let staging_bytes = self
            .total_staging_bytes()
            .saturating_add(self.total_staged_wal_bytes());
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Background, staging_bytes);
        // Locked-mapping pricing: sampled resident pages of registered
        // mappings join the admission total as their own category. Heap
        // categories exclude mapping payloads, so cold pages (sampled
        // zero) never refuse a write and hot pages price honestly.
        let frames = crate::engine::page_frames::snapshot();
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::PinnedMapped, frames.sampled_resident_bytes);
        if admission {
            let _ = self.persistent.cache_manager.refresh_memory_usage_no_prune();
        } else {
            let _ = self.persistent.cache_manager.refresh_memory_usage();
        }
        // Periodic export point: push collected bloom pre-check counters to
        // the StatsManager alongside the other resource metrics.
        self.persistent
            .index_data_manager
            .read()
            .export_bloom_stats();
        let mut snapshot = self.persistent.resource_accounting.snapshot();
        snapshot.active_snapshots = self
            .persistent
            .version_manager
            .snapshot_tracker()
            .active_count();
        snapshot.oldest_snapshot_ts = self
            .persistent
            .version_manager
            .snapshot_tracker()
            .cleanup_threshold();
        snapshot.resident_estimate_bytes = resident_estimate_bytes;
        snapshot.unaccounted_resident_bytes = crate::engine::allocator::process_rss_bytes()
            .saturating_sub(snapshot.total_current_bytes);
        snapshot.mapped_sampled_bytes = frames.sampled_resident_bytes;
        snapshot.page_frame_resident_bytes = frames.resident_bytes;
        snapshot.page_frame_count = frames.frame_count;
        snapshot.page_frame_pinned = frames.pinned_frames;
        snapshot.page_frame_pinned_bytes = frames.pinned_bytes;
        snapshot.page_frame_evictions = frames.evictions;
        snapshot.page_frame_writebacks = frames.writebacks;
        snapshot.page_frame_pin_failures = frames.pin_failures;
        snapshot.tombstone_count = tombstone_count;
        snapshot.tombstone_memory_bytes = tombstone_memory_bytes;
        snapshot.vertex_shard_count = self
            .persistent
            .data_store
            .with_vertex_tables(|tables| tables.values().map(|table| table.num_shards()).sum());
        // Keep spiller/cache/GC observability exercised without idle thresholds.
        let _spill_dir = self.spiller().spill_dir();
        // Exercise try_reserve_with_spill with a zero-byte probe to keep
        // the full reservation-with-spill path compiled and tested.
        let _probe = self.try_reserve_with_spill(MemoryCategory::Data, 0);
        // Keep vertex GC stats exercised.
        if let Some(ref gc) = self.runtime.vertex_gc_manager {
            let _total = gc.total_removed();
            let _passes = gc.pass_count();
            let _mitigations = gc.pressure_mitigations();
            let _blocked = gc.blocked_passes();
            let _invalidations = gc.cache_invalidations();
        }
        // Keep index GC and unified maintenance scheduling state exercised.
        if let Some(ref gc) = self.runtime.index_gc_manager {
            let _total = gc.total_removed();
            let _passes = gc.pass_count();
        }
        // Pressure observability: warn while loops idle, advance the
        // auto-start streak, and surface TTL hints. No behavior change when
        // the gate is off and pressure is absent.
        self.observe_background_pressure(&snapshot);
        self.ttl_purge_hint();
        if log::log_enabled!(log::Level::Debug) {
            log::debug!(
                "Background maintenance overview: {}",
                self.maintenance_overview().summary()
            );
        }
        snapshot
    }

    /// Fixed relief priority chain. One pressured round walks the chain in
    /// order and stops as soon as the snapshot falls back below the hard
    /// limit, so concurrent evictors never duplicate work. Each step reports
    /// freed bytes under its own identity.
    pub(crate) fn relieve_memory_pressure(&self, snapshot: &ResourceSnapshot) -> ResourceSnapshot {
        if !snapshot.hard_limit_exceeded() {
            return *snapshot;
        }
        let mut current = *snapshot;
        // Step 1: expired trim (record-cache TTL/TTI sweep).
        current = self.relief_step_expired_trim(current);
        if !current.hard_limit_exceeded() {
            return current;
        }
        // Step 2: vertex column cold-chunk eviction to disk snapshots.
        current = self.relief_step_column_evict(current);
        if !current.hard_limit_exceeded() {
            return current;
        }
        // Step 2b: drop clean pages of registered read-only mappings;
        // sampled locked residency falls immediately, cold pages free
        // nothing and cost one madvise walk.
        current = self.relief_step_clean_discard(current);
        // Step 3: index cold-chunk eviction toward the low-water target.
        current = self.relief_step_index_evict(current);
        if !current.hard_limit_exceeded() {
            return current;
        }
        // Step 4: cache shrink via the spiller.
        current = self.relief_step_cache_shrink(current);
        if !current.hard_limit_exceeded() {
            return current;
        }
        // Step 4b: edge clean-cache eviction. Decoded shells and
        // clean property groups are pure cache residency (reloadable
        // from persisted bases), so under hard pressure they empty
        // completely before any write is refused.
        current = self.relief_step_edge_clean(current, true);
        if !current.hard_limit_exceeded() {
            return current;
        }
        // Step 5: compaction and generation retirement.
        current = self.relief_step_compaction(current);
        if current.hard_limit_exceeded() {
            current = self.relief_step_allocator_trim(current);
        }
        current
    }

    /// Proactive relief for the soft band. Runs the evictable-only steps
    /// (expired trim, column and index cold-chunk eviction, cache shrink) and stops
    /// as soon as usage falls back below the soft limit. Compaction and
    /// write rejection stay on the hard path. Each step reports freed
    /// bytes under its existing identity, so soft-triggered work never
    /// aliases hard-triggered work in the snapshot.
    pub(crate) fn relieve_soft_pressure(&self, snapshot: &ResourceSnapshot) -> ResourceSnapshot {
        if !snapshot.soft_limit_exceeded() {
            return *snapshot;
        }
        let mut current = *snapshot;
        current = self.relief_step_expired_trim(current);
        if !current.soft_limit_exceeded() {
            return current;
        }
        current = self.relief_step_column_evict(current);
        if !current.soft_limit_exceeded() {
            return current;
        }
        current = self.relief_step_index_evict(current);
        if !current.soft_limit_exceeded() {
            return current;
        }
        current = self.relief_step_cache_shrink(current);
        if !current.soft_limit_exceeded() {
            return current;
        }
        // Shrink decoded edge caches toward their process-wide share
        // instead of emptying them: soft pressure keeps the working
        // set the share affords.
        current = self.relief_step_edge_clean(current, false);
        if !current.soft_limit_exceeded() {
            return current;
        }
        current = self.relief_step_clean_discard_soft(current);
        if current.soft_limit_exceeded() {
            current = self.relief_step_allocator_trim(current);
        }
        current
    }

    /// Idle-path pressure relief.
    ///
    /// Write admission is the only other trigger, so a read-only workload
    /// that keeps warming caches (or background growth) would otherwise sit
    /// above the soft limit indefinitely. The idle driver calls this once per
    /// period; the shared interval throttle keeps it cheap.
    pub(crate) fn idle_soft_relief(&self) {
        let snapshot = self.resource_snapshot();
        if snapshot.hard_limit_exceeded() {
            let _ = self.relieve_memory_pressure(&snapshot);
        } else if snapshot.soft_limit_exceeded() {
            let relieved = self.relieve_soft_pressure_throttled(&snapshot);
            log::debug!(
                "Idle memory relief: {} -> {} bytes (soft {} / hard {})",
                snapshot.total_current_bytes,
                relieved.total_current_bytes,
                snapshot.budget.soft_limit_bytes,
                snapshot.budget.hard_limit_bytes,
            );
        }
    }

    /// Throttled entry to soft relief for the write path. Sustained soft
    /// pressure must not pay a full table walk on every admission check,
    /// so passes are spaced by `soft_relief_min_interval`; a skipped pass
    /// returns the input snapshot unchanged. Zero interval disables the
    /// throttle.
    fn relieve_soft_pressure_throttled(&self, snapshot: &ResourceSnapshot) -> ResourceSnapshot {
        if !snapshot.soft_limit_exceeded() || snapshot.hard_limit_exceeded() {
            return *snapshot;
        }
        let interval_ms = self
            .persistent
            .config
            .resources
            .soft_relief_min_interval
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0);
        let last_ms = self.soft_relief_last_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last_ms) < interval_ms {
            return *snapshot;
        }
        self.soft_relief_last_ms.store(now_ms, Ordering::Relaxed);
        self.relieve_soft_pressure(snapshot)
    }

    fn relief_step_expired_trim(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        self.persistent.cache_manager.prune_expired_cache();
        let _ = self.persistent.cache_manager.refresh_memory_usage();
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::ExpiredTrim, freed);
        self.merge_relief_counters(after)
    }

    /// Evict resident vertex column chunks oldest-first until usage
    /// falls back to the soft limit. Only chunks without overlay writes
    /// or live version chains are externalized, so readers keep serving
    /// from snapshots after the pass.
    fn relief_step_column_evict(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        let overage = before
            .total_current_bytes
            .saturating_sub(before.budget.soft_limit_bytes);
        if overage > 0 {
            let mut remaining = overage;
            self.persistent.data_store.with_vertex_tables(|tables| {
                for table in tables.values() {
                    if remaining == 0 {
                        break;
                    }
                    let (_, freed) = table.evict_cold_chunks(remaining);
                    remaining = remaining.saturating_sub(freed);
                }
            });
        }
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::ColumnEvict, freed);
        self.merge_relief_counters(after)
    }

    fn relief_step_index_evict(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        let resources = &self.persistent.config.resources;
        let limit = resources.index_memory_bytes;
        if resources.index_eviction_enabled && limit > 0 {
            let _ = self
                .persistent
                .index_data_manager
                .read()
                .evict_cold_chunks_for_pressure(
                    limit,
                    resources.index_eviction_high_ratio,
                    resources.index_eviction_low_ratio,
                );
            self.persistent
                .index_data_manager
                .read()
                .sync_memory_usage();
        }
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::IndexEvict, freed);
        self.merge_relief_counters(after)
    }

    /// Bytes the spiller should try to free under the active pressure band:
    /// the excess above the hard limit on the hard chain, or above the soft
    /// limit on the soft chain, plus a small floor for a marginal crossing.
    pub(crate) fn cache_shrink_overage(total: u64, hard_limit: u64, soft_limit: u64) -> u64 {
        let target = if total >= hard_limit {
            hard_limit
        } else {
            soft_limit
        };
        total.saturating_sub(target).saturating_add(1024 * 1024)
    }

    fn relief_step_cache_shrink(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        let overage = Self::cache_shrink_overage(
            before.total_current_bytes,
            before.budget.hard_limit_bytes,
            before.budget.soft_limit_bytes,
        );
        // The spiller records under the spill identity; no extra cache record
        // here so the same freed bytes are never counted twice.
        let _ = self.spiller().spill_cold_data(overage);
        let after = self.refresh_snapshot_totals();
        self.merge_relief_counters(after)
    }

    /// Edge clean-residency eviction shared by the hard and soft
    /// chains. Hard pressure empties the decoded shell caches and
    /// property clean groups; soft pressure only shrinks them to
    /// their configured shares. Freed bytes record under the cache
    /// identity: this is cache shrink by another mechanism.
    fn relief_step_edge_clean(
        &self,
        before: ResourceSnapshot,
        empty_caches: bool,
    ) -> ResourceSnapshot {
        self.persistent.data_store.with_edge_tables(|tables| {
            for table in tables.values() {
                let _ = table.write().relieve_clean_caches(empty_caches);
            }
        });
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::CacheShrink, freed);
        self.merge_relief_counters(after)
    }

    /// Open-completion relief: fold the open transient into the
    /// accounting peak, then run the pressure chain appropriate to
    /// the landing snapshot so the database accepts writes
    /// immediately instead of refusing them until idle relief runs.
    pub(crate) fn relieve_after_open(&self) {
        let snapshot = self.refresh_snapshot_totals();
        if snapshot.hard_limit_exceeded() {
            let relieved = self.relieve_memory_pressure(&snapshot);
            log::debug!(
                "open-completion relief: {} -> {} bytes under hard pressure",
                snapshot.total_current_bytes,
                relieved.total_current_bytes
            );
        } else if snapshot.soft_limit_exceeded() {
            let relieved = self.relieve_soft_pressure(&snapshot);
            log::debug!(
                "open-completion relief: {} -> {} bytes under soft pressure",
                snapshot.total_current_bytes,
                relieved.total_current_bytes
            );
        }
    }

    /// Snapshot refresh for open-stage profiling: folds current
    /// registered usage into the accounting peak and returns it.
    pub(crate) fn refresh_snapshot_totals_for_open(&self) -> ResourceSnapshot {
        self.refresh_snapshot_totals()
    }

    fn relief_step_compaction(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        let safe_ts = self.gc_coordinator().safe_gc_timestamp();
        let manager = self.persistent.index_data_manager.read();
        let gate = manager.rebuild_gate();
        drop(manager);
        let _guard = gate.write();
        let retired = self
            .persistent
            .index_data_manager
            .read()
            .retire_generations(safe_ts);
        let _ = retired;
        let manager = self.persistent.index_data_manager.read();
        manager.sync_memory_usage();
        manager.resync_counts();
        drop(manager);
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::Compaction, freed);
        self.merge_relief_counters(after)
    }

    /// Clean-page discard step (hard chain): advise the kernel to drop
    /// resident pages of registered read-only mappings, then re-sample
    /// so the `PinnedMapped` category falls before any write refusal.
    fn relief_step_clean_discard(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        crate::engine::page_frames::discard_clean_pages();
        let after = self.refresh_snapshot_totals();
        let freed = before
            .total_current_bytes
            .saturating_sub(after.total_current_bytes);
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::CleanDiscard, freed);
        self.merge_relief_counters(after)
    }

    fn relief_step_clean_discard_soft(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        self.relief_step_clean_discard(before)
    }

    /// Final hard/soft chain step: return allocator-retained free pages to
    /// the operating system. Freed bytes use the process RSS delta because
    /// deleted-but-retained heap never appears in a tracked category.
    fn relief_step_allocator_trim(&self, before: ResourceSnapshot) -> ResourceSnapshot {
        let rss_before = crate::engine::allocator::process_rss_bytes();
        crate::engine::allocator::release_free_pages();
        let rss_after = crate::engine::allocator::process_rss_bytes();
        let after = self.refresh_snapshot_totals();
        let freed = rss_before.saturating_sub(rss_after).max(
            before
                .total_current_bytes
                .saturating_sub(after.total_current_bytes),
        );
        self.persistent
            .resource_accounting
            .record_relief(ReliefStep::AllocatorTrim, freed);
        self.merge_relief_counters(after)
    }

    fn refresh_snapshot_totals(&self) -> ResourceSnapshot {
        let table_bytes = self.refresh_table_bytes_counters(true);
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Data, table_bytes);
        let index_bytes = self
            .persistent
            .index_data_manager
            .read()
            .cached_memory_usage_bytes();
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Index, index_bytes);
        let tombstone_count = self
            .persistent
            .index_data_manager
            .read()
            .cached_tombstone_count() as u64;
        let mvcc_bytes = tombstone_count
            .saturating_mul(64)
            .saturating_add(self.version_chain_memory_bytes());
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Mvcc, mvcc_bytes);
        let staging_bytes = self
            .total_staging_bytes()
            .saturating_add(self.total_staged_wal_bytes());
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::Background, staging_bytes);
        let frames = crate::engine::page_frames::snapshot();
        self.persistent
            .resource_accounting
            .report_usage(MemoryCategory::PinnedMapped, frames.sampled_resident_bytes);
        let _ = self.persistent.cache_manager.refresh_memory_usage();
        let mut snapshot = self.persistent.resource_accounting.snapshot();
        snapshot.unaccounted_resident_bytes = crate::engine::allocator::process_rss_bytes()
            .saturating_sub(snapshot.total_current_bytes);
        snapshot.mapped_sampled_bytes = frames.sampled_resident_bytes;
        snapshot.page_frame_resident_bytes = frames.resident_bytes;
        snapshot.page_frame_count = frames.frame_count;
        snapshot.page_frame_pinned = frames.pinned_frames;
        snapshot.page_frame_pinned_bytes = frames.pinned_bytes;
        snapshot.page_frame_evictions = frames.evictions;
        snapshot.page_frame_writebacks = frames.writebacks;
        snapshot.page_frame_pin_failures = frames.pin_failures;
        snapshot
    }

    fn merge_relief_counters(&self, mut snapshot: ResourceSnapshot) -> ResourceSnapshot {
        let live = self.persistent.resource_accounting.snapshot();
        snapshot.spill_relief_bytes = live.spill_relief_bytes;
        snapshot.spill_relief_triggers = live.spill_relief_triggers;
        snapshot.index_relief_bytes = live.index_relief_bytes;
        snapshot.index_relief_triggers = live.index_relief_triggers;
        snapshot.cache_relief_bytes = live.cache_relief_bytes;
        snapshot.cache_relief_triggers = live.cache_relief_triggers;
        snapshot.compaction_relief_bytes = live.compaction_relief_bytes;
        snapshot.compaction_relief_triggers = live.compaction_relief_triggers;
        snapshot.column_relief_bytes = live.column_relief_bytes;
        snapshot.column_relief_triggers = live.column_relief_triggers;
        snapshot.clean_relief_bytes = live.clean_relief_bytes;
        snapshot.clean_relief_triggers = live.clean_relief_triggers;
        snapshot.allocator_relief_bytes = live.allocator_relief_bytes;
        snapshot.allocator_relief_triggers = live.allocator_relief_triggers;
        snapshot.mapped_sampled_bytes =
            live.mapped_sampled_bytes.max(snapshot.mapped_sampled_bytes);
        let total = live.total_current_bytes;
        snapshot.pressure_level = if total >= snapshot.budget.hard_limit_bytes {
            MemoryPressureLevel::Critical
        } else if total >= snapshot.budget.soft_limit_bytes {
            MemoryPressureLevel::Elevated
        } else {
            MemoryPressureLevel::Normal
        };
        snapshot.total_current_bytes = total;
        snapshot
    }

    pub fn check_write_admission(&self) -> linkrs_core::StorageResult<()> {
        if self.write_admission_read_only_violated() {
            return Err(linkrs_core::StorageError::invalid_operation(
                "Read-only transaction cannot perform writes",
            ));
        }
        // Decimated admission: the read-only gate above always runs (it is
        // free and load-bearing); the resource walk below runs one
        // statement in N. Interval 1 preserves per-statement behaviour.
        let call_no = self
            .admission_check_no
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if !Self::admission_check_due(
            call_no,
            self.persistent
                .config
                .resources
                .write_admission_check_interval,
        ) {
            return Ok(());
        }
        self.check_write_admission_inner()
    }

    /// Admission check carrying the statement weight in entities. Giant
    /// statements run the full check regardless of cadence (the decimation
    /// counter is untouched: forced checks are extra, cadence stays
    /// approximate by design).
    pub fn check_write_admission_weighted(&self, entities: u64) -> linkrs_core::StorageResult<()> {
        if self.write_admission_read_only_violated() {
            return Err(linkrs_core::StorageError::invalid_operation(
                "Read-only transaction cannot perform writes",
            ));
        }
        // Bulk pieces of one statement share a single admission verdict:
        // the bulk session sequence changes once per COPY statement, so
        // only its first piece runs the full walk and later pieces reuse
        // the verdict. Bulk heap inside a statement stays bounded by
        // chunk rotation and staging spill, so the reuse cannot hide a
        // mid-statement breach; a refused verdict is never cached.
        let bulk_seq = self
            .persistent
            .persistence
            .as_ref()
            .map(|coordinator| {
                let guard = coordinator.read();
                if guard.bulk_load_active() {
                    guard.bulk_session_seq()
                } else {
                    0
                }
            })
            .unwrap_or(0);
        if bulk_seq > 0 {
            if self.bulk_admit_seq.load(Ordering::Relaxed) == bulk_seq {
                return Ok(());
            }
            let verdict = self.check_write_admission_inner();
            if verdict.is_ok() {
                self.bulk_admit_seq.store(bulk_seq, Ordering::Relaxed);
            }
            return verdict;
        }
        let resources = &self.persistent.config.resources;
        if resources.write_admission_large_statement_entities > 0
            && entities >= resources.write_admission_large_statement_entities
        {
            // A giant statement is a structural-scale change on its own:
            // drop any cached window reading so this check walks fresh
            // instead of reusing pre-growth bytes. The walk re-arms the
            // window for the statements that follow.
            self.memory_window_remaining.store(0, Ordering::Relaxed);
            return self.check_write_admission_inner();
        }
        self.check_write_admission()
    }

    /// Bucket-boundary admission for batch write loops: forces a
    /// fresh table-bytes walk (no decimation, no window reuse, no
    /// bulk-sequence verdict reuse) so residency materialized by
    /// earlier buckets is priced before the next bucket starts.
    /// Soft excess runs the read-only relief steps and hard excess
    /// refuses, exactly like statement-start admission; buckets
    /// already applied keep their committed semantics.
    pub(crate) fn check_write_admission_between_buckets(&self) -> linkrs_core::StorageResult<()> {
        if self.write_admission_read_only_violated() {
            return Err(linkrs_core::StorageError::invalid_operation(
                "Read-only transaction cannot perform writes",
            ));
        }
        // Let any in-flight background pass finish first: it
        // materializes groups wholesale, and spilling underneath it
        // would be undone before the snapshot below. Batch loops
        // defer new passes, so at most the pass already running at
        // batch entry can still be in flight here.
        let _ = self
            .runtime
            .background_maintenance_task
            .wait_until_idle(std::time::Duration::from_secs(2));
        // Spill committed dirty groups out of heap before pricing
        // the next bucket: the staging-level gate excludes the
        // groups its own commit just touched, which for a fan-out
        // bucket (one out-group plus its in-leg groups) is nearly
        // every dirty group, so residency would otherwise carry
        // across buckets unbounded. Spilled groups stay dirty over
        // their spill images; the next checkpoint flush absorbs
        // them exactly like replay spilling.
        let tables: Vec<std::sync::Arc<parking_lot::RwLock<crate::edge::EdgeStore>>> = self
            .persistent
            .data_store
            .catalog_read_snapshot()
            .with_edge_tables(|tables| tables.values().cloned().collect());
        for table in tables {
            table.write().spill_all_dirty_groups()?;
        }
        self.memory_window_remaining.store(0, Ordering::Relaxed);
        self.check_write_admission_inner()
    }

    fn write_admission_read_only_violated(&self) -> bool {
        self.operation_context
            .as_ref()
            .is_some_and(|context| context.read_only)
    }

    fn check_write_admission_inner(&self) -> linkrs_core::StorageResult<()> {
        // Bulk loads grow the committed tables past any heap budget by
        // design: table bytes live in mmap and page cache, while heap is
        // bounded separately by chunk rotation, staging spill and commit
        // pieces. Rejecting bulk writes on committed-table size would cap
        // every import at the budget, so bulk windows are admitted on the
        // non-table categories only. OLTP keeps the full check.
        let bulk_window = self
            .persistent
            .persistence
            .as_ref()
            .is_some_and(|coordinator| coordinator.read().bulk_load_active());
        // The table-bytes walk scales with database size; bulk admission
        // ignores that category, so bulk batches use the walk-free variant.
        let snapshot = self.resource_snapshot_for_admission(bulk_window);
        let mut verdict_snapshot = snapshot;
        if snapshot.hard_limit_exceeded() {
            // Fixed priority chain: expired trim, index eviction, cache
            // shrink, compaction/retirement, then write rejection. Stops at
            // the first step that brings usage back below the hard limit.
            let relieved = self.relieve_memory_pressure(&snapshot);
            if relieved.hard_limit_exceeded() {
                let non_table = relieved.total_current_bytes.saturating_sub(
                    relieved.categories[MemoryCategory::Data as usize].current_bytes,
                );
                if !bulk_window || non_table >= relieved.budget.hard_limit_bytes {
                    let category_summary: Vec<String> = MemoryCategory::all()
                        .iter()
                        .map(|category| {
                            format!(
                                "{}={}",
                                category.name(),
                                relieved.categories[*category as usize].current_bytes
                            )
                        })
                        .collect();
                    self.persistent
                        .resource_accounting
                        .record_admission_refusal();
                    return Err(linkrs_core::StorageError::new(
                        linkrs_core::error::storage::StorageErrorKind::CapacityExceeded,
                        format!(
                            "write admission refused: total {} bytes (non-table {} bytes) over hard limit {} bytes; bulk window {}; categories=[{}]; mapped_sampled={} bytes; page_frames={} pinned_frames={}",
                            relieved.total_current_bytes,
                            non_table,
                            relieved.budget.hard_limit_bytes,
                            bulk_window,
                            category_summary.join(", "),
                            relieved.mapped_sampled_bytes,
                            relieved.page_frame_count,
                            relieved.page_frame_pinned,
                        ),
                    ));
                }
            }
            verdict_snapshot = relieved;
        }
        let resources = &self.persistent.config.resources;
        if verdict_snapshot.tombstone_count >= resources.max_tombstones
            || verdict_snapshot.tombstone_memory_bytes >= resources.max_tombstone_bytes
        {
            self.persistent
                .resource_accounting
                .record_admission_refusal();
            return Err(linkrs_core::StorageError::new(
                linkrs_core::error::storage::StorageErrorKind::CapacityExceeded,
                format!(
                    "write admission refused: {} tombstones ({} bytes) over limits {} / {} bytes",
                    verdict_snapshot.tombstone_count,
                    verdict_snapshot.tombstone_memory_bytes,
                    resources.max_tombstones,
                    resources.max_tombstone_bytes,
                ),
            ));
        }
        if verdict_snapshot.soft_limit_exceeded() {
            if bulk_window {
                // Soft relief walks tables and caches; in a bulk window
                // that reintroduces the per-piece full scan admission
                // exists to avoid, and committed-table bytes (mmap/page
                // cache) are not heap the relief could reclaim. The hard
                // limit path above still gates bulk writes.
                log::debug!(
                    "Storage memory is above the soft limit during bulk load: {} / {} bytes (soft relief skipped in bulk window)",
                    verdict_snapshot.total_current_bytes,
                    verdict_snapshot.budget.max_memory_bytes,
                );
            } else {
                let relieved = self.relieve_soft_pressure_throttled(&verdict_snapshot);
                log::debug!(
                    "Storage memory is above the soft limit: {} / {} bytes (relieved to {} bytes)",
                    verdict_snapshot.total_current_bytes,
                    verdict_snapshot.budget.max_memory_bytes,
                    relieved.total_current_bytes,
                );
            }
        }
        // Version-chain memory diagnostic and long-transaction backpressure.
        // Long-lived snapshots pin history; we warn and surface
        // blocked bytes but do not force the safe GC frontier forward.
        {
            let coordinator = crate::engine::gc_coordinator::GcCoordinator::new(
                self.persistent.version_manager.clone(),
            );
            let diag = coordinator.diagnostics();
            if diag.is_blocked() {
                let version_bytes: usize =
                    self.persistent.data_store.with_vertex_tables(|tables| {
                        tables
                            .values()
                            .map(|t| t.version_chain_memory_bytes())
                            .sum()
                    });
                if version_bytes > 64 * 1024 * 1024 {
                    log::warn!(
                        "write admission: long transaction blocks GC ({} bytes version chains, {} snapshots)",
                        version_bytes,
                        diag.active_snapshot_count
                    );
                }
            }
        }
        Ok(())
    }

    pub fn check_snapshot_admission(&self) -> linkrs_core::StorageResult<()> {
        let tracker = self.persistent.version_manager.snapshot_tracker();
        let active = tracker.active_count();
        if active >= self.persistent.config.resources.max_active_snapshots {
            return Err(linkrs_core::StorageError::new(
                linkrs_core::error::storage::StorageErrorKind::CapacityExceeded,
                format!(
                    "snapshot admission refused: {} active snapshots over limit {}",
                    active, self.persistent.config.resources.max_active_snapshots,
                ),
            ));
        }
        if let Some(age) = tracker.oldest_age() {
            if age >= self.persistent.config.resources.max_snapshot_age {
                return Err(linkrs_core::StorageError::invalid_operation(
                    "Oldest active snapshot exceeded max_snapshot_age",
                ));
            }
            // Long-transaction diagnostic: warn when oldest snapshot
            // ages past 30s and blocks GC. Does not force watermark forward;
            // caller may retry or apply backpressure upstream.
            if age.as_secs() > 30 {
                let coordinator = crate::engine::gc_coordinator::GcCoordinator::new(
                    self.persistent.version_manager.clone(),
                );
                let diag = coordinator.diagnostics();
                if let Some(warn) = diag.long_transaction_warning {
                    log::warn!("snapshot admission blocked by long transaction: {}", warn);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::GraphStorageContext;
    use crate::engine::config::PropertyGraphConfig;

    #[test]
    fn admission_cadence_interval_one_checks_every_statement() {
        for call_no in 1..=10u64 {
            assert!(
                GraphStorageContext::admission_check_due(call_no, 1),
                "interval 1 must preserve per-statement behaviour at call {call_no}"
            );
        }
    }

    #[test]
    fn admission_cadence_interval_three_checks_one_in_three() {
        let due: Vec<u64> = (1..=9u64)
            .filter(|call_no| GraphStorageContext::admission_check_due(*call_no, 3))
            .collect();
        assert_eq!(
            due,
            vec![1, 4, 7],
            "interval 3 must check the first of every three statements"
        );
    }

    #[test]
    fn admission_cadence_degenerate_interval_checks_everything() {
        // Zero is rejected by config validation; the helper still fails
        // safe (check everything) rather than skipping everything.
        for call_no in 1..=5u64 {
            assert!(GraphStorageContext::admission_check_due(call_no, 0));
        }
    }

    #[test]
    fn admission_weighted_small_statements_follow_cadence() {
        for call_no in [2u64, 3, 5, 6, 7, 8] {
            assert!(
                !GraphStorageContext::admission_check_due_weighted(call_no, 8, 9_999, 10_000),
                "below-threshold statements must follow the cadence at call {call_no}"
            );
        }
        assert!(GraphStorageContext::admission_check_due_weighted(
            1, 8, 0, 10_000
        ));
    }

    #[test]
    fn admission_weighted_giant_statements_always_check() {
        for call_no in [2u64, 3, 5, 6, 7, 8] {
            assert!(
                GraphStorageContext::admission_check_due_weighted(call_no, 8, 10_000, 10_000),
                "threshold-sized statements must always check at call {call_no}"
            );
            assert!(
                GraphStorageContext::admission_check_due_weighted(call_no, 8, 1_000_000, 10_000),
                "giant statements must always check at call {call_no}"
            );
        }
    }

    #[test]
    fn admission_weighted_disabled_threshold_follows_cadence() {
        assert!(!GraphStorageContext::admission_check_due_weighted(
            2, 8, 1_000_000, 0
        ));
        assert!(GraphStorageContext::admission_check_due_weighted(
            1, 8, 1_000_000, 0
        ));
    }

    #[test]
    fn memory_window_reuses_reading_without_structural_change() {
        use std::sync::atomic::Ordering;
        let mut config = PropertyGraphConfig::test();
        config.resources.memory_window_cache_statements = 4;
        let ctx = GraphStorageContext::new_with_config(config).expect("storage context");
        // Hermetic test config runs no idle maintenance, so the structural
        // key (maintenance progress plus bulk flag) stays put.
        let key = ctx.memory_window_structural_key();
        assert_eq!(key, ctx.memory_window_structural_key());
        ctx.memory_window_store(4, 12345);
        assert_eq!(
            ctx.memory_window_remaining.load(Ordering::Relaxed),
            4,
            "store arms the full statement window"
        );
        assert!(
            ctx.memory_window_lookup(4),
            "unchanged structure must reuse the cached reading"
        );
        assert_eq!(ctx.memory_window_remaining.load(Ordering::Relaxed), 3);
        // A structural change (maintenance progress, bulk transition)
        // forces a fresh walk even inside the statement window.
        ctx.memory_window_struct
            .store(key.wrapping_add(2), Ordering::Relaxed);
        assert!(
            !ctx.memory_window_lookup(4),
            "structural change must invalidate the cached reading"
        );
        assert_eq!(
            ctx.memory_window_remaining.load(Ordering::Relaxed),
            3,
            "invalidation must not consume window budget"
        );
    }

    #[test]
    fn table_bytes_counters_serve_admission_between_refreshes() {
        use std::sync::atomic::Ordering;
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        assert!(
            !ctx.persistent
                .table_bytes_initialized
                .load(Ordering::Relaxed)
        );
        let _ = ctx.resource_snapshot_for_admission(false);
        assert!(
            ctx.persistent
                .table_bytes_initialized
                .load(Ordering::Relaxed),
            "first admission snapshot must initialize the counters"
        );
        assert_eq!(
            ctx.persistent
                .table_bytes_admission_age
                .load(Ordering::Relaxed),
            0
        );
        let _ = ctx.resource_snapshot_for_admission(false);
        assert_eq!(
            ctx.persistent
                .table_bytes_admission_age
                .load(Ordering::Relaxed),
            1,
            "second admission snapshot must serve from the counters"
        );
        ctx.persistent
            .table_bytes_admission_age
            .store(256, Ordering::Relaxed);
        let _ = ctx.resource_snapshot_for_admission(false);
        assert_eq!(
            ctx.persistent
                .table_bytes_admission_age
                .load(Ordering::Relaxed),
            0,
            "reaching the age bound must force an exact refresh"
        );
    }

    #[test]
    fn memory_window_disabled_walks_every_snapshot() {
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        assert!(!ctx.memory_window_lookup(0));
        ctx.memory_window_store(0, 999);
        assert!(!ctx.memory_window_lookup(0));
    }

    #[test]
    fn memory_window_giant_statement_forces_fresh_walk() {
        use std::sync::atomic::Ordering;
        let mut config = PropertyGraphConfig::test();
        config.resources.memory_window_cache_statements = 4;
        let ctx = GraphStorageContext::new_with_config(config).expect("storage context");
        ctx.memory_window_store(4, 12345);
        assert_eq!(ctx.memory_window_remaining.load(Ordering::Relaxed), 4);
        // A giant statement drops the window so its check walks fresh;
        // the walk re-arms the full window instead of consuming it.
        ctx.check_write_admission_weighted(10_000)
            .expect("empty storage admits");
        assert_eq!(
            ctx.memory_window_remaining.load(Ordering::Relaxed),
            4,
            "giant check must re-arm the window, not consume it"
        );
    }

    fn soft_relief_snapshot(
        total_current_bytes: u64,
    ) -> crate::engine::resource_budget::ResourceSnapshot {
        use crate::engine::resource_budget::{MemoryBudget, ResourceSnapshot};
        use linkrs_core::types::Timestamp;
        ResourceSnapshot {
            budget: MemoryBudget::new(100_000_000, 20_000_000, 0.8, 0.95).expect("valid budget"),
            categories: Default::default(),
            total_current_bytes,
            total_peak_bytes: total_current_bytes,
            soft_limit_events: 0,
            hard_limit_rejections: 0,
            active_snapshots: 0,
            oldest_snapshot_ts: Timestamp::MAX,
            tombstone_count: 0,
            tombstone_memory_bytes: 0,
            vertex_shard_count: 0,
            pressure_level: Default::default(),
            spill_relief_bytes: 0,
            spill_relief_triggers: 0,
            index_relief_bytes: 0,
            index_relief_triggers: 0,
            cache_relief_bytes: 0,
            cache_relief_triggers: 0,
            compaction_relief_bytes: 0,
            compaction_relief_triggers: 0,
            column_relief_bytes: 0,
            column_relief_triggers: 0,
            resident_estimate_bytes: 0,
            page_frame_resident_bytes: 0,
            page_frame_count: 0,
            page_frame_pinned: 0,
            page_frame_pinned_bytes: 0,
            page_frame_evictions: 0,
            page_frame_writebacks: 0,
            page_frame_pin_failures: 0,
            mapped_sampled_bytes: 0,
            clean_relief_bytes: 0,
            clean_relief_triggers: 0,
            unaccounted_resident_bytes: 0,
            allocator_relief_bytes: 0,
            allocator_relief_triggers: 0,
        }
    }

    #[test]
    fn soft_relief_below_soft_returns_input_unchanged() {
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        let calm = soft_relief_snapshot(10_000_000);
        let relieved = ctx.relieve_soft_pressure(&calm);
        assert_eq!(relieved.total_current_bytes, 10_000_000);
        assert_eq!(relieved.spill_relief_triggers, 0);
        assert_eq!(relieved.index_relief_triggers, 0);
        assert_eq!(relieved.cache_relief_triggers, 0);
    }

    #[test]
    fn soft_relief_releases_nothing_evictable_on_empty_storage() {
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        // 85 sits between soft (80) and hard (95); empty storage holds
        // nothing evictable, so the pass can only refresh totals downward.
        let pressured = soft_relief_snapshot(85_000_000);
        let relieved = ctx.relieve_soft_pressure(&pressured);
        assert!(
            relieved.total_current_bytes < 80_000_000,
            "empty storage must refresh below the soft limit, got {}",
            relieved.total_current_bytes
        );
    }

    #[test]
    fn soft_relief_throttle_skips_back_to_back_passes() {
        use std::time::Duration;
        let mut config = PropertyGraphConfig::test();
        config.resources.soft_relief_min_interval = Duration::from_secs(3600);
        let ctx = GraphStorageContext::new_with_config(config).expect("storage context");
        let pressured = soft_relief_snapshot(85_000_000);
        let first = ctx.relieve_soft_pressure_throttled(&pressured);
        assert!(
            first.total_current_bytes < 80_000_000,
            "first pass must run and refresh below soft, got {}",
            first.total_current_bytes
        );
        let second = ctx.relieve_soft_pressure_throttled(&pressured);
        assert_eq!(
            second.total_current_bytes, 85_000_000,
            "throttled pass must return the input unchanged"
        );
    }

    #[test]
    fn soft_relief_zero_interval_disables_throttle() {
        use std::time::Duration;
        let mut config = PropertyGraphConfig::test();
        config.resources.soft_relief_min_interval = Duration::ZERO;
        let ctx = GraphStorageContext::new_with_config(config).expect("storage context");
        let pressured = soft_relief_snapshot(85_000_000);
        for _ in 0..2 {
            let relieved = ctx.relieve_soft_pressure_throttled(&pressured);
            assert!(
                relieved.total_current_bytes < 80_000_000,
                "unthrottled pass must run, got {}",
                relieved.total_current_bytes
            );
        }
    }

    #[test]
    fn resident_estimate_sums_data_dir_files_and_snapshot_carries_it() {
        let work = tempfile::TempDir::new().expect("test work dir");
        let ctx =
            GraphStorageContext::new_with_path(work.path().to_path_buf()).expect("storage context");
        let data_dir = work.path().join("data");
        std::fs::create_dir_all(data_dir.join("edges")).expect("data dir");
        std::fs::write(data_dir.join("edges").join("a.bin"), vec![0u8; 100]).expect("write file");
        std::fs::write(data_dir.join("b.bin"), vec![0u8; 23]).expect("write file");
        assert_eq!(ctx.mapped_resident_estimate_bytes(), 123);
        let snapshot = ctx.resource_snapshot();
        assert_eq!(snapshot.resident_estimate_bytes, 123);
    }

    #[test]
    fn soft_relief_throttle_leaves_hard_pressure_to_the_hard_path() {
        use std::time::Duration;
        let mut config = PropertyGraphConfig::test();
        config.resources.soft_relief_min_interval = Duration::ZERO;
        let ctx = GraphStorageContext::new_with_config(config).expect("storage context");
        let critical = soft_relief_snapshot(96_000_000);
        let passed = ctx.relieve_soft_pressure_throttled(&critical);
        assert_eq!(
            passed.total_current_bytes, 96_000_000,
            "hard pressure must pass through to the hard path untouched"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_prices_sampled_locked_residency_without_double_counting() {
        use crate::engine::resource_budget::MemoryCategory;
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        // Register a touched mapping and force a fresh sample so the
        // snapshot cadence cache already carries it.
        let work = tempfile::TempDir::new().expect("test work dir");
        let path = work.path().join("locked.bin");
        std::fs::write(&path, vec![3u8; 16 * 1024]).expect("write");
        let file = std::fs::File::open(&path).expect("open");
        let map = unsafe { memmap2::Mmap::map(&file) }.expect("map");
        assert_eq!(map[0], 3);
        let _guard = crate::engine::page_frames::register_frame_at(
            crate::engine::page_frames::FrameKind::PkDiskBucket,
            map.len() as u64,
            true,
            map.as_ptr() as usize,
            map.len() as u64,
        );
        crate::engine::page_frames::refresh_sampled_resident_bytes();
        assert_eq!(map[0], 3);
        let snapshot = ctx.resource_snapshot();
        let pinned = snapshot.usage(MemoryCategory::PinnedMapped).current_bytes;
        assert_eq!(
            pinned, snapshot.mapped_sampled_bytes,
            "snapshot sampled total and priced category must agree"
        );
        assert!(
            pinned >= 4096,
            "touched locked mapping must price into admission, got {pinned}"
        );
        let category_total: u64 = snapshot
            .categories
            .iter()
            .map(|usage| usage.current_bytes)
            .sum();
        assert_eq!(
            category_total, snapshot.total_current_bytes,
            "category ledger and total must reconcile exactly (no double count)"
        );
    }

    #[test]
    fn cache_shrink_overage_targets_active_watermark() {
        let mib = 1024 * 1024;
        let soft = 800 * mib;
        let hard = 950 * mib;
        assert_eq!(
            GraphStorageContext::cache_shrink_overage(hard + 20 * mib, hard, soft),
            21 * mib,
            "hard chain must target the hard limit"
        );
        assert_eq!(
            GraphStorageContext::cache_shrink_overage(soft + 50 * mib, hard, soft),
            51 * mib,
            "soft chain must target the soft limit"
        );
        assert_eq!(
            GraphStorageContext::cache_shrink_overage(soft, hard, soft),
            mib,
            "a marginal crossing still frees the floor"
        );
    }
}
