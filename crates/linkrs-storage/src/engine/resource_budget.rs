//! Resource budgets and memory accounting for the storage engine.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use linkrs_core::error::storage::StorageErrorKind;
use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};

/// Memory ownership categories used by the storage engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MemoryCategory {
    Data = 0,
    Index = 1,
    Mvcc = 2,
    Cache = 3,
    Background = 4,
    /// Sampled resident pages of locked file mappings (page-frame
    /// ledger). Cold mapped pages sample zero; heap categories exclude
    /// mapping payloads by construction, so this never double-counts.
    PinnedMapped = 5,
}

impl MemoryCategory {
    const COUNT: usize = 6;

    /// Return all categories in a stable order for diagnostics.
    pub const fn all() -> [Self; Self::COUNT] {
        [
            Self::Data,
            Self::Index,
            Self::Mvcc,
            Self::Cache,
            Self::Background,
            Self::PinnedMapped,
        ]
    }

    /// Return the metric-friendly category name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Index => "index",
            Self::Mvcc => "mvcc",
            Self::Cache => "cache",
            Self::Background => "background",
            Self::PinnedMapped => "pinned_mapped",
        }
    }
}

/// Validated memory limits for one storage instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    pub max_memory_bytes: u64,
    pub index_memory_bytes: u64,
    pub soft_limit_bytes: u64,
    pub hard_limit_bytes: u64,
}

impl MemoryBudget {
    /// Build a budget from a total limit and soft/hard ratios.
    pub fn new(
        max_memory_bytes: u64,
        index_memory_bytes: u64,
        soft_ratio: f64,
        hard_ratio: f64,
    ) -> StorageResult<Self> {
        if max_memory_bytes == 0 {
            return Err(StorageError::new(
                StorageErrorKind::InvalidInput,
                "max_memory_bytes must be greater than 0",
            ));
        }
        if index_memory_bytes == 0 || index_memory_bytes > max_memory_bytes {
            return Err(StorageError::new(
                StorageErrorKind::InvalidInput,
                "index_memory_bytes must be greater than 0 and no greater than max_memory_bytes",
            ));
        }
        if !soft_ratio.is_finite()
            || !hard_ratio.is_finite()
            || !(0.0..=1.0).contains(&soft_ratio)
            || !(0.0..=1.0).contains(&hard_ratio)
            || soft_ratio == 0.0
            || soft_ratio >= hard_ratio
        {
            return Err(StorageError::new(
                StorageErrorKind::InvalidInput,
                "memory ratios must satisfy 0 < soft_ratio < hard_ratio <= 1",
            ));
        }

        let soft_limit_bytes = (max_memory_bytes as f64 * soft_ratio).round() as u64;
        let hard_limit_bytes = (max_memory_bytes as f64 * hard_ratio).round() as u64;
        if soft_limit_bytes == 0 || hard_limit_bytes <= soft_limit_bytes {
            return Err(StorageError::new(
                StorageErrorKind::InvalidInput,
                "memory ratios produce invalid byte limits",
            ));
        }

        Ok(Self {
            max_memory_bytes,
            index_memory_bytes,
            soft_limit_bytes,
            hard_limit_bytes,
        })
    }

    pub(crate) fn from_validated(
        max_memory_bytes: u64,
        index_memory_bytes: u64,
        soft_ratio: f64,
        hard_ratio: f64,
    ) -> Self {
        Self {
            max_memory_bytes,
            index_memory_bytes,
            soft_limit_bytes: (max_memory_bytes as f64 * soft_ratio).round() as u64,
            hard_limit_bytes: (max_memory_bytes as f64 * hard_ratio).round() as u64,
        }
    }

    fn category_limit(self, category: MemoryCategory) -> u64 {
        match category {
            MemoryCategory::Index => self.index_memory_bytes,
            _ => self.max_memory_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryUsage {
    pub current_bytes: u64,
    pub peak_bytes: u64,
}

/// Unified memory pressure level derived from one aggregate snapshot.
/// Reuses the instance soft/hard ratios; no additional thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryPressureLevel {
    #[default]
    Normal,
    Elevated,
    Critical,
}

impl MemoryPressureLevel {
    pub fn is_elevated(self) -> bool {
        matches!(self, Self::Elevated | Self::Critical)
    }
}

/// Point-in-time resource information suitable for logs and metrics exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub budget: MemoryBudget,
    pub categories: [MemoryUsage; MemoryCategory::COUNT],
    pub total_current_bytes: u64,
    pub total_peak_bytes: u64,
    pub soft_limit_events: u64,
    pub hard_limit_rejections: u64,
    pub active_snapshots: usize,
    pub oldest_snapshot_ts: Timestamp,
    pub tombstone_count: usize,
    pub tombstone_memory_bytes: u64,
    pub vertex_shard_count: usize,
    /// Unified pressure level for this snapshot.
    pub pressure_level: MemoryPressureLevel,
    /// Per-evictor freed bytes since process start, kept distinguishable so
    /// one pressured round attributes work without double counting.
    /// `spill` tracks cache-shrink work done through the spiller,
    /// `cache` tracks expired-trim work, `index` tracks cold-chunk eviction,
    /// `compaction` tracks generation retirement/compaction work.
    pub spill_relief_bytes: u64,
    pub spill_relief_triggers: u64,
    pub index_relief_bytes: u64,
    pub index_relief_triggers: u64,
    pub cache_relief_bytes: u64,
    pub cache_relief_triggers: u64,
    pub compaction_relief_bytes: u64,
    pub compaction_relief_triggers: u64,
    pub column_relief_bytes: u64,
    pub column_relief_triggers: u64,
    /// Upper-bound estimate of mapped resident bytes (live data files
    /// behind mmap containers and frozen snapshots). Filled by the
    /// storage context snapshot; the accounting-level snapshot reports
    /// zero because it owns no mappings. Observability only: admission
    /// continues to gate on heap categories, never on this estimate.
    pub resident_estimate_bytes: u64,
    /// Page-frame ledger reading: file-backed resident bytes, live frame
    /// count, pinned frames (leak signal), and monotonic eviction,
    /// writeback and pin-failure counters.
    pub page_frame_resident_bytes: u64,
    pub page_frame_count: usize,
    pub page_frame_pinned: usize,
    pub page_frame_pinned_bytes: u64,
    pub page_frame_evictions: u64,
    pub page_frame_writebacks: u64,
    pub page_frame_pin_failures: u64,
    /// Sampled resident bytes of registered mappings at snapshot time;
    /// the same reading charges the `PinnedMapped` category.
    pub mapped_sampled_bytes: u64,
    /// Clean-page discard relief (page-frame `DontNeed` step).
    pub clean_relief_bytes: u64,
    pub clean_relief_triggers: u64,
    /// Resident bytes not attributed to any accounted category
    /// (`VmRSS - total_current_bytes`, clamped at zero). Observability and
    /// trim-trigger input only; admission keeps gating on live categories
    /// so process baseline (code, stacks, allocator metadata) never
    /// consumes a small test budget.
    pub unaccounted_resident_bytes: u64,
    /// Allocator trim relief (glibc `malloc_trim` step).
    pub allocator_relief_bytes: u64,
    pub allocator_relief_triggers: u64,
}

impl ResourceSnapshot {
    pub fn usage(self, category: MemoryCategory) -> MemoryUsage {
        self.categories[category as usize]
    }

    pub fn soft_limit_exceeded(self) -> bool {
        self.total_current_bytes >= self.budget.soft_limit_bytes
    }

    pub fn hard_limit_exceeded(self) -> bool {
        self.total_current_bytes >= self.budget.hard_limit_bytes
    }

    /// Monotonic pressure mapping: totals only move the level upward through
    /// soft then hard, reusing the existing budget ratios.
    pub fn pressure_level(self) -> MemoryPressureLevel {
        self.pressure_level
    }

    /// One-line current/peak split per category plus totals, in
    /// `MemoryCategory::all` order. Diagnostic surface shared by
    /// stage profiling and watch tools so every reading of the same
    /// snapshot prints the same categories.
    pub fn category_summary(self) -> String {
        let parts: Vec<String> = MemoryCategory::all()
            .iter()
            .map(|category| {
                let usage = self.usage(*category);
                format!(
                    "{}={}/{}",
                    category.name(),
                    usage.current_bytes,
                    usage.peak_bytes
                )
            })
            .collect();
        format!(
            "categories=[{}] total_current={} total_peak={} hard_rejections={}",
            parts.join(" "),
            self.total_current_bytes,
            self.total_peak_bytes,
            self.hard_limit_rejections
        )
    }
}

/// Structural attribution of one admission snapshot. Heap fields
/// partition the category currents: the edge fields sum to the edge
/// tables contribution of Data, the vertex fields to the vertex
/// tables contribution, and the category fields repeat the snapshot
/// currents they were read from. Three readings sit outside the heap
/// partition by construction and are labelled as attribution:
/// dense authority file length and its sampled resident pages
/// (file-backed, sampled pages feed the pinned-mapped total),
/// shell-cache bytes (subset of the topology legs), and evicted
/// column snapshot payloads (file-backed mappings). Summing every
/// field therefore double-counts; summing the partition fields
/// reconciles to the Data current.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResidencyBreakdown {
    pub edge_out_bytes: u64,
    pub edge_in_bytes: u64,
    pub edge_authority_overlay_bytes: u64,
    pub edge_authority_dense_file_bytes: u64,
    pub edge_authority_dense_sampled_bytes: u64,
    pub edge_owner_bytes: u64,
    pub edge_property_clean_bytes: u64,
    pub edge_property_dirty_bytes: u64,
    pub edge_property_inline_bytes: u64,
    pub edge_property_index_bytes: u64,
    pub edge_shell_cache_bytes: u64,
    pub edge_used_total_bytes: u64,
    pub vertex_column_raw_resident_bytes: u64,
    pub vertex_column_encoded_resident_bytes: u64,
    pub vertex_column_evicted_retained_bytes: u64,
    pub vertex_column_evicted_snapshot_bytes: u64,
    pub vertex_column_overflow_store_bytes: u64,
    pub vertex_column_other_bytes: u64,
    pub vertex_id_indexer_bytes: u64,
    pub vertex_timestamps_bytes: u64,
    pub vertex_other_bytes: u64,
    pub vertex_used_total_bytes: u64,
    pub vertex_resident_chunks: u64,
    pub vertex_evicted_chunks: u64,
    pub index_category_bytes: u64,
    pub mvcc_category_bytes: u64,
    pub mvcc_tombstone_bytes: u64,
    pub mvcc_version_chain_bytes: u64,
    pub cache_category_bytes: u64,
    pub background_category_bytes: u64,
    pub pinned_mapped_sampled_bytes: u64,
    pub sampled_column_chunk_bytes: u64,
    pub sampled_pk_disk_bytes: u64,
    pub sampled_edge_mapped_bytes: u64,
    pub sampled_version_chain_bytes: u64,
    pub page_frame_resident_bytes: u64,
    pub data_category_bytes: u64,
    pub total_current_bytes: u64,
    pub total_peak_bytes: u64,
    pub unaccounted_bytes: u64,
}

impl ResidencyBreakdown {
    /// Heap partition of the Data category: edge plus vertex used
    /// totals as walked from the tables themselves.
    pub fn data_partition_bytes(&self) -> u64 {
        self.edge_used_total_bytes
            .saturating_add(self.vertex_used_total_bytes)
    }

    /// One-line structural split in stable field order, closing with
    /// the partition-versus-category reconciliation diff.
    pub fn summary_line(&self) -> String {
        format!(
            "edge_out={} edge_in={} authority_overlay={} authority_dense_file={} authority_dense_sampled={} owner={} prop_clean={} prop_dirty={} prop_inline={} prop_index={} shell_cache_subset={} edge_used={} vcol_raw={} vcol_encoded={} vcol_evicted_retained={} vcol_evicted_snapshot={} vcol_overflow={} vcol_other={} vid_indexer={} vtimestamps={} vother={} vertex_used={} resident_chunks={} evicted_chunks={} index_cat={} mvcc_cat={} mvcc_tombstone={} mvcc_vchain={} cache_cat={} background_cat={} pinned_sampled={} sampled_by_kind=[{},{},{},{}] page_frame_resident={} data_cat={} data_partition={} data_diff={} total_current={} total_peak={} unaccounted={}",
            self.edge_out_bytes,
            self.edge_in_bytes,
            self.edge_authority_overlay_bytes,
            self.edge_authority_dense_file_bytes,
            self.edge_authority_dense_sampled_bytes,
            self.edge_owner_bytes,
            self.edge_property_clean_bytes,
            self.edge_property_dirty_bytes,
            self.edge_property_inline_bytes,
            self.edge_property_index_bytes,
            self.edge_shell_cache_bytes,
            self.edge_used_total_bytes,
            self.vertex_column_raw_resident_bytes,
            self.vertex_column_encoded_resident_bytes,
            self.vertex_column_evicted_retained_bytes,
            self.vertex_column_evicted_snapshot_bytes,
            self.vertex_column_overflow_store_bytes,
            self.vertex_column_other_bytes,
            self.vertex_id_indexer_bytes,
            self.vertex_timestamps_bytes,
            self.vertex_other_bytes,
            self.vertex_used_total_bytes,
            self.vertex_resident_chunks,
            self.vertex_evicted_chunks,
            self.index_category_bytes,
            self.mvcc_category_bytes,
            self.mvcc_tombstone_bytes,
            self.mvcc_version_chain_bytes,
            self.cache_category_bytes,
            self.background_category_bytes,
            self.pinned_mapped_sampled_bytes,
            self.sampled_column_chunk_bytes,
            self.sampled_pk_disk_bytes,
            self.sampled_edge_mapped_bytes,
            self.sampled_version_chain_bytes,
            self.page_frame_resident_bytes,
            self.data_category_bytes,
            self.data_partition_bytes(),
            self.data_partition_bytes() as i128 - self.data_category_bytes as i128,
            self.total_current_bytes,
            self.total_peak_bytes,
            self.unaccounted_bytes,
        )
    }
}

/// Relief step identity for the fixed priority chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReliefStep {
    ExpiredTrim,
    ColumnEvict,
    IndexEvict,
    CacheShrink,
    Compaction,
    /// Drop clean pages of registered read-only mappings.
    CleanDiscard,
    /// Hand allocator-retained free pages back to the OS.
    AllocatorTrim,
}

impl ReliefStep {
    pub const ALL: [Self; 7] = [
        Self::ExpiredTrim,
        Self::ColumnEvict,
        Self::IndexEvict,
        Self::CacheShrink,
        Self::Compaction,
        Self::CleanDiscard,
        Self::AllocatorTrim,
    ];
}

/// Thread-safe accounting shared by storage components.
pub struct MemoryAccounting {
    budget: MemoryBudget,
    current: [AtomicU64; MemoryCategory::COUNT],
    peaks: [AtomicU64; MemoryCategory::COUNT],
    total_peak: AtomicU64,
    /// Serializes reservation admission so the total derived from category
    /// counters cannot race with a concurrent reservation.
    reserve_lock: parking_lot::Mutex<()>,
    soft_limit_events: AtomicU64,
    hard_limit_rejections: AtomicU64,
    spill_relief_bytes: AtomicU64,
    spill_relief_triggers: AtomicU64,
    index_relief_bytes: AtomicU64,
    index_relief_triggers: AtomicU64,
    cache_relief_bytes: AtomicU64,
    cache_relief_triggers: AtomicU64,
    compaction_relief_bytes: AtomicU64,
    compaction_relief_triggers: AtomicU64,
    column_relief_bytes: AtomicU64,
    column_relief_triggers: AtomicU64,
    clean_relief_bytes: AtomicU64,
    clean_relief_triggers: AtomicU64,
    allocator_relief_bytes: AtomicU64,
    allocator_relief_triggers: AtomicU64,
}

impl std::fmt::Debug for MemoryAccounting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryAccounting")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl MemoryAccounting {
    pub fn new(budget: MemoryBudget) -> Self {
        Self {
            budget,
            current: std::array::from_fn(|_| AtomicU64::new(0)),
            peaks: std::array::from_fn(|_| AtomicU64::new(0)),
            total_peak: AtomicU64::new(0),
            reserve_lock: parking_lot::Mutex::new(()),
            soft_limit_events: AtomicU64::new(0),
            hard_limit_rejections: AtomicU64::new(0),
            spill_relief_bytes: AtomicU64::new(0),
            spill_relief_triggers: AtomicU64::new(0),
            index_relief_bytes: AtomicU64::new(0),
            index_relief_triggers: AtomicU64::new(0),
            cache_relief_bytes: AtomicU64::new(0),
            cache_relief_triggers: AtomicU64::new(0),
            compaction_relief_bytes: AtomicU64::new(0),
            compaction_relief_triggers: AtomicU64::new(0),
            column_relief_bytes: AtomicU64::new(0),
            column_relief_triggers: AtomicU64::new(0),
            clean_relief_bytes: AtomicU64::new(0),
            clean_relief_triggers: AtomicU64::new(0),
            allocator_relief_bytes: AtomicU64::new(0),
            allocator_relief_triggers: AtomicU64::new(0),
        }
    }

    pub fn budget(&self) -> MemoryBudget {
        self.budget
    }

    /// Publish the current storage total into the shared process budget.
    fn publish_storage_usage(&self) {
        crate::memory_watermark::set_storage_usage(self.total_current());
    }

    /// Sum of all category readings; the single source of truth for total usage.
    pub(crate) fn total_current(&self) -> u64 {
        self.current.iter().fold(0u64, |sum, slot| {
            sum.saturating_add(slot.load(Ordering::Relaxed))
        })
    }

    /// Replace an observed usage value for a category.
    pub fn report_usage(&self, category: MemoryCategory, bytes: u64) {
        let before = self.total_current();
        self.current[category as usize].store(bytes, Ordering::Relaxed);
        let total = self.total_current();
        self.update_peak(&self.peaks[category as usize], bytes);
        self.update_peak(&self.total_peak, total);
        self.record_soft_crossing(before, total);
        self.publish_storage_usage();
    }

    /// Reserve temporary memory for a background operation.
    pub fn try_reserve(
        self: &Arc<Self>,
        category: MemoryCategory,
        bytes: u64,
    ) -> StorageResult<MemoryReservation> {
        let _guard = self.reserve_lock.lock();
        let category_current = self.current[category as usize].load(Ordering::Relaxed);
        if category_current.saturating_add(bytes) > self.budget.category_limit(category) {
            self.hard_limit_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(StorageError::new(
                StorageErrorKind::CapacityExceeded,
                format!(
                    "{} memory budget exceeded: requested {} bytes",
                    category.name(),
                    bytes
                ),
            ));
        }

        let current = self.total_current();
        let next = current.saturating_add(bytes);
        if next > self.budget.hard_limit_bytes {
            self.hard_limit_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(StorageError::new(
                StorageErrorKind::CapacityExceeded,
                format!(
                    "total memory hard limit exceeded: current {} bytes + requested {} bytes > hard limit {} bytes (soft {} bytes)",
                    current,
                    bytes,
                    self.budget.hard_limit_bytes,
                    self.budget.soft_limit_bytes,
                ),
            ));
        }
        self.current[category as usize].fetch_add(bytes, Ordering::Relaxed);
        self.update_peak(&self.peaks[category as usize], category_current + bytes);
        self.update_peak(&self.total_peak, next);
        self.record_soft_crossing(current, next);
        self.publish_storage_usage();
        Ok(MemoryReservation {
            accounting: Arc::clone(self),
            category,
            bytes,
        })
    }

    /// Reserve memory with automatic spilling on hard-limit failure.
    ///
    /// If `try_reserve` fails with `CapacityExceeded`, invokes `spill_fn` to
    /// free memory, then retries the reservation. If the spill fails or the
    /// retry also fails, the original error is returned.
    pub fn try_reserve_with_spill<F>(
        self: &Arc<Self>,
        category: MemoryCategory,
        bytes: u64,
        spill_fn: F,
    ) -> StorageResult<MemoryReservation>
    where
        F: Fn() -> Option<u64>,
    {
        match self.try_reserve(category, bytes) {
            Ok(reservation) => Ok(reservation),
            Err(original_err) => {
                if let Some(freed) = spill_fn() {
                    if freed > 0 {
                        return self.try_reserve(category, bytes);
                    }
                }
                Err(original_err)
            }
        }
    }

    /// Release memory from a category. Called by MemoryReservation::Drop
    /// and by eviction listeners. Saturating so a stale double report can
    /// never wrap the category counter; the total derives from the sum of
    /// categories and therefore stays consistent by construction.
    pub(crate) fn release(&self, category: MemoryCategory, bytes: u64) {
        let slot = &self.current[category as usize];
        let mut prev = slot.load(Ordering::Relaxed);
        loop {
            let decrement = bytes.min(prev);
            if decrement == 0 {
                return;
            }
            match slot.compare_exchange_weak(
                prev,
                prev - decrement,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.publish_storage_usage();
                    return;
                }
                Err(observed) => prev = observed,
            }
        }
    }

    /// Release memory from a category (public wrapper for eviction callbacks).
    ///
    /// This is the public interface for components like the cache eviction
    /// listener to report memory that was freed outside the reservation system.
    pub fn release_category(&self, category: MemoryCategory, bytes: u64) {
        self.release(category, bytes);
    }

    /// Record freed bytes for one relief-chain step. Contributions stay
    /// distinguishable per evictor in the snapshot.
    /// Count one write-admission refusal decided by the admission
    /// gate itself (as opposed to a failed reservation). Keeps the
    /// hard-limit rejection ledger complete for diagnostics.
    pub fn record_admission_refusal(&self) {
        self.hard_limit_rejections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_relief(&self, step: ReliefStep, freed_bytes: u64) {
        if freed_bytes == 0 {
            return;
        }
        match step {
            ReliefStep::ExpiredTrim => {
                self.cache_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.cache_relief_triggers.fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::CacheShrink => {
                // Cache shrink runs through the spiller; the spiller already
                // records under the spill identity, so this path is only for
                // direct cache work outside the spiller.
                self.cache_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.cache_relief_triggers.fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::IndexEvict => {
                self.index_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.index_relief_triggers.fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::Compaction => {
                self.compaction_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.compaction_relief_triggers
                    .fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::ColumnEvict => {
                self.column_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.column_relief_triggers.fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::CleanDiscard => {
                self.clean_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.clean_relief_triggers.fetch_add(1, Ordering::Relaxed);
            }
            ReliefStep::AllocatorTrim => {
                self.allocator_relief_bytes
                    .fetch_add(freed_bytes, Ordering::Relaxed);
                self.allocator_relief_triggers
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Record spiller freed bytes under its own identity so spill, index,
    /// cache, and compaction contributions never alias in the snapshot.
    pub fn record_spill_relief(&self, freed_bytes: u64) {
        if freed_bytes == 0 {
            return;
        }
        self.spill_relief_bytes
            .fetch_add(freed_bytes, Ordering::Relaxed);
        self.spill_relief_triggers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ResourceSnapshot {
        let total_current_bytes = self.total_current();
        let pressure_level = if total_current_bytes >= self.budget.hard_limit_bytes {
            MemoryPressureLevel::Critical
        } else if total_current_bytes >= self.budget.soft_limit_bytes {
            MemoryPressureLevel::Elevated
        } else {
            MemoryPressureLevel::Normal
        };
        ResourceSnapshot {
            budget: self.budget,
            categories: std::array::from_fn(|index| MemoryUsage {
                current_bytes: self.current[index].load(Ordering::Relaxed),
                peak_bytes: self.peaks[index].load(Ordering::Relaxed),
            }),
            total_current_bytes,
            total_peak_bytes: self.total_peak.load(Ordering::Relaxed),
            soft_limit_events: self.soft_limit_events.load(Ordering::Relaxed),
            hard_limit_rejections: self.hard_limit_rejections.load(Ordering::Relaxed),
            active_snapshots: 0,
            oldest_snapshot_ts: Timestamp::MAX,
            tombstone_count: 0,
            tombstone_memory_bytes: 0,
            vertex_shard_count: 0,
            pressure_level,
            spill_relief_bytes: self.spill_relief_bytes.load(Ordering::Relaxed),
            spill_relief_triggers: self.spill_relief_triggers.load(Ordering::Relaxed),
            index_relief_bytes: self.index_relief_bytes.load(Ordering::Relaxed),
            index_relief_triggers: self.index_relief_triggers.load(Ordering::Relaxed),
            cache_relief_bytes: self.cache_relief_bytes.load(Ordering::Relaxed),
            cache_relief_triggers: self.cache_relief_triggers.load(Ordering::Relaxed),
            compaction_relief_bytes: self.compaction_relief_bytes.load(Ordering::Relaxed),
            resident_estimate_bytes: 0,
            page_frame_resident_bytes: 0,
            page_frame_count: 0,
            page_frame_pinned: 0,
            page_frame_pinned_bytes: 0,
            column_relief_bytes: self.column_relief_bytes.load(Ordering::Relaxed),
            column_relief_triggers: self.column_relief_triggers.load(Ordering::Relaxed),
            mapped_sampled_bytes: 0,
            clean_relief_bytes: self.clean_relief_bytes.load(Ordering::Relaxed),
            clean_relief_triggers: self.clean_relief_triggers.load(Ordering::Relaxed),
            unaccounted_resident_bytes: 0,
            allocator_relief_bytes: self.allocator_relief_bytes.load(Ordering::Relaxed),
            allocator_relief_triggers: self.allocator_relief_triggers.load(Ordering::Relaxed),
            page_frame_evictions: 0,
            page_frame_writebacks: 0,
            page_frame_pin_failures: 0,
            compaction_relief_triggers: self.compaction_relief_triggers.load(Ordering::Relaxed),
        }
    }

    fn update_peak(&self, peak: &AtomicU64, value: u64) {
        let mut previous = peak.load(Ordering::Relaxed);
        while value > previous {
            match peak.compare_exchange_weak(previous, value, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(observed) => previous = observed,
            }
        }
    }

    fn record_soft_crossing(&self, previous: u64, current: u64) {
        if previous < self.budget.soft_limit_bytes && current >= self.budget.soft_limit_bytes {
            self.soft_limit_events.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// RAII handle for temporary background memory.
pub struct MemoryReservation {
    accounting: Arc<MemoryAccounting>,
    category: MemoryCategory,
    bytes: u64,
}

impl std::fmt::Debug for MemoryReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryReservation")
            .field("category", &self.category)
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        self.accounting.release(self.category, self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_rejects_invalid_limits() {
        assert!(MemoryBudget::new(0, 1, 0.8, 0.95).is_err());
        assert!(MemoryBudget::new(100, 101, 0.8, 0.95).is_err());
        assert!(MemoryBudget::new(100, 20, 0.95, 0.8).is_err());
    }

    #[test]
    fn accounting_tracks_pressure_and_releases_reservations() {
        let budget = MemoryBudget::new(100, 20, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));

        let reservation = accounting
            .try_reserve(MemoryCategory::Background, 90)
            .expect("reservation below hard limit");
        let snapshot = accounting.snapshot();
        assert_eq!(snapshot.total_current_bytes, 90);
        assert!(snapshot.soft_limit_exceeded());
        assert_eq!(snapshot.soft_limit_events, 1);

        assert!(accounting
            .try_reserve(MemoryCategory::Background, 6)
            .is_err());
        assert_eq!(accounting.snapshot().hard_limit_rejections, 1);

        drop(reservation);
        assert_eq!(accounting.snapshot().total_current_bytes, 0);
    }

    #[test]
    fn index_budget_is_independent_from_total_budget() {
        let budget = MemoryBudget::new(100, 20, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        assert!(accounting.try_reserve(MemoryCategory::Index, 21).is_err());
        assert!(accounting.try_reserve(MemoryCategory::Data, 20).is_ok());
    }

    #[test]
    fn pressure_level_moves_monotonically_with_usage() {
        let budget = MemoryBudget::new(100, 20, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        assert_eq!(
            accounting.snapshot().pressure_level,
            MemoryPressureLevel::Normal
        );
        let _guard = accounting
            .try_reserve(MemoryCategory::Background, 85)
            .expect("below hard");
        assert_eq!(
            accounting.snapshot().pressure_level,
            MemoryPressureLevel::Elevated
        );
        let _guard2 = accounting
            .try_reserve(MemoryCategory::Background, 10)
            .expect("at hard");
        assert_eq!(
            accounting.snapshot().pressure_level,
            MemoryPressureLevel::Critical
        );
    }

    #[test]
    fn relief_stays_attributed_to_originating_step() {
        let budget = MemoryBudget::new(1000, 200, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        accounting.record_relief(ReliefStep::CacheShrink, 40);
        accounting.record_relief(ReliefStep::IndexEvict, 25);
        accounting.record_spill_relief(15);
        accounting.record_relief(ReliefStep::Compaction, 7);
        let snapshot = accounting.snapshot();
        assert_eq!(snapshot.cache_relief_bytes, 40);
        assert_eq!(snapshot.cache_relief_triggers, 1);
        assert_eq!(snapshot.index_relief_bytes, 25);
        assert_eq!(snapshot.index_relief_triggers, 1);
        assert_eq!(snapshot.spill_relief_bytes, 15);
        assert_eq!(snapshot.spill_relief_triggers, 1);
        assert_eq!(snapshot.compaction_relief_bytes, 7);
        assert_eq!(snapshot.compaction_relief_triggers, 1);
    }

    #[test]
    fn category_summary_lists_every_category_current_and_peak() {
        let budget = MemoryBudget::new(1000, 200, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        accounting.report_usage(MemoryCategory::Data, 120);
        accounting.report_usage(MemoryCategory::Data, 70);
        accounting.report_usage(MemoryCategory::PinnedMapped, 30);
        let summary = accounting.snapshot().category_summary();
        assert!(summary.contains("data=70/120"), "summary: {summary}");
        assert!(
            summary.contains("pinned_mapped=30/30"),
            "summary: {summary}"
        );
        assert!(summary.contains("index=0/0"), "summary: {summary}");
        assert!(summary.contains("total_current=100"), "summary: {summary}");
        assert!(summary.contains("total_peak=120"), "summary: {summary}");
    }

    #[test]
    fn release_never_wraps_below_zero() {
        let budget = MemoryBudget::new(100, 20, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        accounting.release(MemoryCategory::Cache, 50);
        let snapshot = accounting.snapshot();
        assert_eq!(
            snapshot.categories[MemoryCategory::Cache as usize].current_bytes,
            0
        );
        assert_eq!(snapshot.total_current_bytes, 0);
    }

    #[test]
    fn storage_accounting_participates_in_process_budget() {
        let _guard = crate::memory_watermark::test_guard();
        crate::memory_watermark::set_process_budget(1000);
        crate::memory_watermark::release(crate::memory_watermark::reserved());
        crate::memory_watermark::set_storage_usage(0);
        let budget = MemoryBudget::new(1000, 200, 0.8, 0.95).expect("valid budget");
        let accounting = MemoryAccounting::new(budget);

        accounting.report_usage(MemoryCategory::Data, 800);
        assert_eq!(crate::memory_watermark::storage_usage(), 800);
        assert_eq!(
            crate::memory_watermark::pressure(),
            crate::memory_watermark::Pressure::High
        );
        assert!(!crate::memory_watermark::try_reserve(300));
        assert!(crate::memory_watermark::try_reserve(150));
        assert_eq!(crate::memory_watermark::total_reserved(), 950);

        accounting.report_usage(MemoryCategory::Data, 0);
        crate::memory_watermark::release(150);
        crate::memory_watermark::set_process_budget(
            crate::memory_watermark::DEFAULT_PROCESS_BUDGET_BYTES,
        );
    }

    #[test]
    fn concurrent_reports_and_reservations_keep_totals_conserved() {
        let _guard = crate::memory_watermark::test_guard();
        crate::memory_watermark::set_process_budget(1_000_000);
        crate::memory_watermark::release(crate::memory_watermark::reserved());
        crate::memory_watermark::set_storage_usage(0);
        let budget = MemoryBudget::new(1_000_000, 200_000, 0.8, 0.95).expect("valid budget");
        let accounting = Arc::new(MemoryAccounting::new(budget));
        let mut handles = Vec::new();
        for worker in 0..4u64 {
            let acc = Arc::clone(&accounting);
            handles.push(std::thread::spawn(move || {
                for step in 1..=100u64 {
                    let category = MemoryCategory::all()[(worker as usize + step as usize) % 6];
                    acc.report_usage(category, step * 17);
                    if let Ok(reservation) = acc.try_reserve(MemoryCategory::Background, 8) {
                        drop(reservation);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread completes");
        }
        accounting.publish_storage_usage();
        let snapshot = accounting.snapshot();
        let category_sum: u64 = MemoryCategory::all()
            .iter()
            .map(|category| snapshot.usage(*category).current_bytes)
            .sum();
        assert_eq!(snapshot.total_current_bytes, category_sum);
        assert_eq!(crate::memory_watermark::storage_usage(), category_sum);

        for category in MemoryCategory::all() {
            accounting.report_usage(category, 0);
        }
        crate::memory_watermark::set_process_budget(
            crate::memory_watermark::DEFAULT_PROCESS_BUDGET_BYTES,
        );
    }
}
