//! Core EdgeStore table definition with per-responsibility operation modules.
//!
//! Node-group sharded edge table: one sharded CSR per direction plus
//! centralized row-level timestamps. There are no frozen segments, no
//! merges, and no cross-segment deduplication.
//!
//! Organization (`core/`):
//! - `store`: construction and identity accessors
//! - `owner`: owner-group shard routing
//! - `reads`: visibility, adjacency, point lookups and scans
//! - `writes`: staging commit, insert, delete and undo
//! - `index`: secondary property index maintenance
//! - `query`: predicate pushdown and segment pruning statistics
//! - `schema_ops`: schema evolution and column maintenance
//! - `maintenance`: resource accounting, backpressure and upkeep
//! - `recovery`: checkpoint wrappers, audit and WAL replay
//!
//! Concurrency: the table serializes writers and adds no locks around the
//! CSR stack; the canonical discipline lives in `edge::mutable_csr` and is
//! not restated here. The `version_history` mutex guards label history
//! metadata only, never topology.

use super::super::{CsrShardSet, EdgeSchema};
use super::mvcc::MVCCManager;
use super::property_store::ShardedPropertyStore;
use super::schema_add_column::PendingAddColumn;
use super::schema_drop_column::PendingDropColumn;
use super::stats::GroupSegmentStats;
use crate::edge::IndexConsistency;
use crate::index::edge_index_manager::EdgePropertyIndex;
use crate::schema::LabelVersionHistory;
use linkrs_core::types::{EdgeId, LabelId, Timestamp};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use super::config::{AutoMaintenanceConfig, EdgeTableConfig, UpdateEdgePropertyByKeyParams};
pub use super::iterator::EdgeTableScanIterator;
pub use index::EdgeIndexStatus;
pub use writes::IncidentDeletedEdge;

/// Node-group sharded edge store: one sharded CSR per direction with MVCC
/// row timestamps.
pub struct EdgeStore {
    pub label: LabelId,
    pub label_name: String,
    pub src_label: LabelId,
    pub dst_label: LabelId,
    pub schema: EdgeSchema,
    pub out_csr: CsrShardSet,
    pub in_csr: CsrShardSet,
    pub mvcc: MVCCManager,
    /// Columnar property rows sharded by owner group: checkpoint
    /// shards stay shelled until touched, so opening a table never
    /// materializes property rows for groups nobody reads.
    pub properties: ShardedPropertyStore,
    /// Whether property columns changed since the last checkpoint.
    pub properties_dirty: bool,
    /// Dirty property columns by owner group, keyed by the same owner id
    /// that names the `props_g{gid}` shards. Narrows the incremental
    /// property patch to the columns each group actually touched; groups
    /// without an entry fall back to the table-wide dirty set. Cleared per
    /// group by the flush that persists it, and fully on load or rebuild.
    pub(crate) property_column_dirt: HashMap<u32, HashSet<Arc<str>>>,
    pub is_open: bool,
    pub next_edge_id: EdgeId,
    pub config: EdgeTableConfig,
    pub stats_manager: Option<std::sync::Arc<linkrs_metrics::StatsManager>>,
    /// Version history tracking for schema changes
    pub version_history: Arc<Mutex<LabelVersionHistory>>,
    /// Cache for property name → schema index mapping to avoid O(n) linear lookups.
    /// Invalidated whenever schema changes.
    pub property_index_cache: HashMap<std::sync::Arc<str>, usize>,

    /// Edge property index for efficient property-based filtering.
    ///
    /// Best-effort asynchronous secondary structure, not a synchronous part
    /// of the write: insert/delete failures are counted in
    /// `index_write_failures` and reported to the metrics registry, never
    /// failing the primary write. Primary data stays authoritative while the
    /// index may lag; operators rebuild via `build_property_index` (or
    /// `rebuild_property_index_on_failures`) once failures cross a chosen
    /// threshold. A full streaming rebuild resets the lag baseline.
    pub property_index: Option<EdgePropertyIndex>,
    /// Secondary index write failures since the last rebuild or reset.
    /// Observability only; primary data stays authoritative.
    pub index_write_failures: u64,
    /// Consistency contract of the secondary index. Best-effort counts
    /// failures as lag; Strong fails the primary write on index error.
    pub index_consistency: IndexConsistency,
    /// Lag watermark: failure count at the last successful rebuild or reset.
    /// Queries compare the current counter against this baseline to decide
    /// whether the index is safe to use.
    pub index_lag_baseline: u64,
    /// Pool capacity the secondary index was built with, reused by automatic
    /// rebuilds so maintenance needs no caller-provided capacity.
    pub(crate) index_pool_capacity: u64,
    /// Wall-clock moment the index first lagged since the last rebuild or
    /// reset. Drives the max-staleness rebuild trigger; cleared on rebuild.
    pub(crate) index_stale_since: Option<std::time::Instant>,
    /// Committed write counts by owner group for hotspot observability.
    /// Bounded by the group count; the write-hot path only increments.
    pub(crate) group_write_counts: HashMap<u32, u64>,
    /// Cached write-backpressure verdict plus the committed-write total
    /// it was measured at; the write path re-measures sparsely.
    pub(crate) cached_mutable_pressure: bool,
    pub(crate) last_pressure_check_writes: u64,
    /// Relaxed width and access profile for record-form decisions.
    ///
    /// Totals only, merged with relaxed atomics so the write path pays one
    /// add per commit and reads pay one add per scan batch. Group hotspot
    /// detail reuses `group_write_counts`; no per-edge state is kept.
    pub(crate) form_width_bytes: AtomicU64,
    pub(crate) form_width_samples: AtomicU64,
    pub(crate) form_reads: AtomicU64,
    pub(crate) form_writes: AtomicU64,
    /// Per-direction read counters for direction-narrowing audits.
    ///
    /// Memory-only observability: incremented on out-leg and in-leg adjacency
    /// and point reads, never persisted. A `Both` table whose one direction
    /// stays at zero while the other serves traffic pays double topology
    /// writes for an unused leg and should narrow to `OutOnly`/`InOnly`.
    pub(crate) form_out_reads: AtomicU64,
    pub(crate) form_in_reads: AtomicU64,
    /// Last automatically migrated target for hysteresis. Automatic
    /// migration only moves columnar to bundled; a bundled table never
    /// auto-reverses until an operator migrates manually, so a single
    /// migration cannot ping-pong on threshold noise.
    pub(crate) last_auto_migrated_to_bundled: bool,

    /// In-flight staged add-column change. Memory-only: a crash before
    /// publishing is equivalent to aborting, because reload rebuilds the
    /// property store from the published schema.
    pub(crate) pending_add_column: Option<PendingAddColumn>,
    /// In-flight staged drop-column change. Memory-only, same crash contract
    /// as the staged add: at most one schema change is pending at a time.
    pub(crate) pending_drop_column: Option<PendingDropColumn>,
    /// Owner group for timestamp and property sharding, keyed by edge id.
    /// The owner is the out group when out edges exist, otherwise the in
    /// group. Shard files follow the owner groups with the same dirt, so
    /// small writes rewrite only dirty owners. Rebuilt on load, remap and
    /// reshard; orphan timestamps without topology converge to the first
    /// existing group and are counted as relocated orphans.
    pub(crate) edge_owner: owner::EdgeOwnerMap,
    /// Per-group segment statistics for scan pruning, collected at each
    /// checkpoint and restored on load. Bounds widen monotonically so pruning
    /// stays conservative for every snapshot; counts are exact-current for
    /// observability.
    pub(crate) segment_stats: HashMap<u32, GroupSegmentStats>,
    /// Reusable commit working buffers, cleared and recycled every commit so
    /// small batches pay no per-commit allocation for bookkeeping.
    pub(crate) commit_scratch: super::staging::CommitScratch,
    /// Watermark bound of the last executed reclaim pass. The write-path
    /// reclaim pass is skipped while the bound is unchanged and the tombstone
    /// heap stays below threshold, so insert-heavy commits pay no scan.
    /// Source: the skip is purely an optimization over the watermark-driven
    /// pass in `core/maintenance.rs`; correctness never depends on it because
    /// any tombstone growth re-arms the pass via the baseline below.
    pub(crate) last_reclaim_bound: Timestamp,
    /// Tombstone count seen by the last executed reclaim pass. Growth past
    /// this baseline re-arms the pass even when the watermark stands still.
    pub(crate) last_reclaim_tombstones: usize,
    /// Directory of the last checkpoint or load, owning the write-ahead log.
    /// Commits append logical redo here before returning success; checkpoints
    /// truncate it after the new snapshot is durable. `None` before the first
    /// checkpoint, when redo has no home yet.
    pub(crate) wal_dir: Option<std::path::PathBuf>,
    /// Whether recovery replay currently owns this table: dirty-group
    /// spilling to derived spill files is armed only inside this window.
    pub(crate) recovery_spill_active: bool,
    /// Directory recorded at load for spill files written while
    /// `wal_dir` is still unset (checkpoint load replays table WAL
    /// with the log appends suppressed, hence no wal directory yet).
    pub(crate) spill_dir: Option<std::path::PathBuf>,
    /// Spill files written by the current recovery window. Derived
    /// state: swept after the checkpoint flush that absorbs them and
    /// on the next load, never part of a published manifest.
    pub(crate) spilled_files: Vec<std::path::PathBuf>,
    /// Throttle counter for spill-limit checks on the insert path.
    pub(crate) spill_check_counter: u64,
    /// Committed deletes deferred because an endpoint group was not
    /// heap-resident at apply time. Drained by merges at batch end,
    /// ordinary commit points and checkpoint flush; dropped by
    /// rollback. Never spans a public read boundary outside the
    /// recovery window, which the post-replay flush closes.
    pub(crate) pending_delete_deltas: Vec<super::staging::PendingDeleteDelta>,
    /// Table-level property fallback rewrites since creation.
    ///
    /// Counts checkpoints where property dirt carried no group trace and every
    /// owner rewrote as insurance. The regular path always carries a trace,
    /// so this counter stays flat under normal load and any growth points at
    /// a missing write-time mark.
    pub(crate) property_fallback_rewrites: u64,
    /// In-flight staged rename-column change. Memory-only, same crash contract
    /// as the staged add and drop: at most one schema change is pending at a
    /// time and a crash before publishing is equivalent to aborting.
    pub(crate) pending_rename_column: Option<super::schema_rename_column::PendingRenameColumn>,
    /// A record-form switch completed since the last checkpoint. Pre-switch
    /// WAL redo is fenced at switch time and must never replay onto the new
    /// form, so the next checkpoint is mandatory, not advisory. Memory-only.
    pub(crate) migration_pending_checkpoint: bool,
    /// A live-directory flush (save_data/flush) persisted this table's
    /// state outside any checkpoint tree, consuming its local dirt
    /// marks. Until a checkpoint publishes, per-group carryover from
    /// the previous checkpoint tree would resurrect pre-flush contents
    /// for groups whose dirt the live flush cleared. Memory-only.
    pub(crate) live_flush_pending: bool,
    /// Checkpoint write fence: while set, partition mutations wait
    /// before taking this table's write lock. Installed under the
    /// global write pause; cleared by the flush that serializes the
    /// frozen state (incremental flush or whole-table carryover).
    pub(crate) checkpoint_fenced: bool,
    /// Maintenance skip counters for observability. Reclaim skips count audit
    /// refusals; migrate skips count guard failures; index skips are logged
    /// with the reason. Retried on the next watermark-driven pass.
    pub(crate) maintenance_reclaim_skips: u64,
    pub(crate) maintenance_migrate_skips: u64,
    pub(crate) maintenance_index_skips: u64,
}

impl std::fmt::Debug for EdgeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeStore")
            .field("label", &self.label)
            .field("label_name", &self.label_name)
            .field("out_csr", &self.out_csr)
            .field("in_csr", &self.in_csr)
            .field("is_open", &self.is_open)
            .field("next_edge_id", &self.next_edge_id)
            .field("config", &self.config)
            .finish()
    }
}

impl EdgeStore {
    /// Single write-path observation entry: relaxed width sample plus write
    /// counters. Called once per committed insert batch entry, never blocks.
    pub(crate) fn observe_form_write(&self, props: &[(std::sync::Arc<str>, linkrs_core::Value)]) {
        use super::stats::estimate_props_bytes;
        let bytes = estimate_props_bytes(props);
        self.observe_form_width(bytes);
    }

    /// Indexed counterpart of [`Self::observe_form_write`] for the commit
    /// path that already moved staged values into column positions: width
    /// estimation only reads values, so positions replace names losslessly.
    pub(crate) fn observe_form_write_indexed(&self, props: &[(usize, linkrs_core::Value)]) {
        use super::stats::estimate_value_bytes;
        let bytes: u64 = props.iter().map(|(_, v)| estimate_value_bytes(v)).sum();
        self.observe_form_width(bytes);
    }

    fn observe_form_width(&self, bytes: u64) {
        self.form_width_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.form_width_samples.fetch_add(1, Ordering::Relaxed);
        self.form_writes.fetch_add(1, Ordering::Relaxed);
    }

    /// Single read-path observation entry: relaxed read counter. Called once
    /// per scan batch or point read, never blocks.
    pub(crate) fn observe_form_read(&self, rows: u64) {
        self.form_reads.fetch_add(rows.max(1), Ordering::Relaxed);
    }

    /// Per-direction read observation for direction-narrowing audits.
    ///
    /// Called alongside `observe_form_read` on adjacency reads serving a
    /// known leg. Point lookups (`get_edge`, `has_edge`, `edge_id_of`) are
    /// excluded: the write path reuses them for existence checks, which
    /// would pollute the traversal signal. Memory-only; checkpoints never
    /// persist these counters, so a freshly loaded table reports zero until
    /// it serves traffic again and audits must require minimum samples.
    pub(crate) fn observe_direction_read(&self, outgoing: bool, rows: u64) {
        let rows = rows.max(1);
        if outgoing {
            self.form_out_reads.fetch_add(rows, Ordering::Relaxed);
        } else {
            self.form_in_reads.fetch_add(rows, Ordering::Relaxed);
        }
    }

    /// Current per-direction read counts for direction-narrowing audits.
    pub fn direction_usage_snapshot(&self) -> maintenance::DirectionUsageSnapshot {
        maintenance::DirectionUsageSnapshot {
            out_reads: self.form_out_reads.load(Ordering::Relaxed),
            in_reads: self.form_in_reads.load(Ordering::Relaxed),
        }
    }

    /// Current width and access snapshot for record-form decisions.
    pub fn form_profile_snapshot(&self) -> super::stats::FormProfileSnapshot {
        super::stats::FormProfileSnapshot {
            width_bytes: self.form_width_bytes.load(Ordering::Relaxed),
            width_samples: self.form_width_samples.load(Ordering::Relaxed),
            reads: self.form_reads.load(Ordering::Relaxed),
            writes: self.form_writes.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn restore_form_profile(&self, snapshot: super::stats::FormProfileSnapshot) {
        self.form_width_bytes
            .store(snapshot.width_bytes, Ordering::Relaxed);
        self.form_width_samples
            .store(snapshot.width_samples, Ordering::Relaxed);
        self.form_reads.store(snapshot.reads, Ordering::Relaxed);
        self.form_writes.store(snapshot.writes, Ordering::Relaxed);
    }
}

pub(crate) mod index;
mod maintenance;
pub(crate) mod spill;
pub use maintenance::{
    DirectionMigrationStats, DirectionNarrowingSuggestion, DirectionUsageSnapshot,
    EdgeStorageBreakdown,
};
pub(crate) mod owner;
mod query;
mod reads;
mod recovery;
pub use recovery::EdgeWalRecoveryMode;
mod schema_ops;
mod store;
mod writes;

#[cfg(test)]
mod tests;
