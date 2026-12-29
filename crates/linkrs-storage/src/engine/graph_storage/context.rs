use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use crate::engine::background_freeze::BackgroundFreezeManager;
use crate::engine::config::PropertyGraphConfig;
use crate::engine::data_store::GraphDataStore;
use crate::engine::paths::StoragePaths;
use crate::index::{IndexDataManagerImpl, IndexGcConfig, IndexGcManager};
use crate::maintenance_scheduler::{MaintenanceTask, MaintenanceTaskConfig};
use crate::vertex::gc_manager::VertexGcManager;
use crate::StorageOperationContext;
use linkrs_core::types::Timestamp;
use linkrs_transaction::undo_log::UndoLogManager;
use linkrs_transaction::VersionManager;

pub mod autocommit;
pub mod evidence;
pub mod persistent;
pub(crate) mod txn_staging;

pub(crate) use autocommit::{
    AutoCommitAllLease, AutoCommitMutationRecorder, AutoCommitWriteLease, CheckpointQuiesceGuard,
};
pub use autocommit::{AutoCommitBatchWindow, WriteGateStats};
pub(crate) use persistence::CheckpointTableLists;
pub(crate) use persistent::GraphStoragePersistent;
pub(crate) use txn_staging::TxnStaging;

#[derive(Clone)]
pub(crate) struct GraphStorageLayout {
    work_dir: Option<PathBuf>,
    db_path: String,
}

impl GraphStorageLayout {
    fn new() -> Self {
        Self {
            work_dir: None,
            db_path: String::new(),
        }
    }

    fn new_with_path(path: PathBuf) -> Self {
        Self {
            work_dir: Some(path.clone()),
            db_path: path.to_string_lossy().to_string(),
        }
    }

    fn work_dir(&self) -> &Option<PathBuf> {
        &self.work_dir
    }

    fn storage_paths(&self) -> Option<StoragePaths> {
        self.work_dir.as_ref().cloned().map(StoragePaths::new)
    }

    fn spill_dir(&self) -> PathBuf {
        self.work_dir
            .as_ref()
            .map(|p| p.join("spill"))
            .unwrap_or_else(|| PathBuf::from("/tmp/linkrs_spill"))
    }

    fn db_path(&self) -> &str {
        &self.db_path
    }
}

#[derive(Clone)]
/// Deferred WAL operations for two-phase recovery.
/// Used to handle edge operations that depend on vertex existence.
struct DeferredWalOps {
    /// Deferred edge insertions (InsertEdgeRedo, Timestamp)
    edges: Arc<Mutex<Vec<(linkrs_core::wal::redo::InsertEdgeRedo, Timestamp)>>>,
    /// Deferred edge deletions (DeleteEdgeRedo, Timestamp)
    deletes: Arc<Mutex<Vec<(linkrs_core::wal::redo::DeleteEdgeRedo, Timestamp)>>>,
}

impl DeferredWalOps {
    fn new() -> Self {
        Self {
            edges: Arc::new(Mutex::new(Vec::new())),
            deletes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn push_edge(&self, edge: linkrs_core::wal::redo::InsertEdgeRedo, ts: Timestamp) {
        self.edges.lock().push((edge, ts));
    }

    fn push_delete(&self, delete: linkrs_core::wal::redo::DeleteEdgeRedo, ts: Timestamp) {
        self.deletes.lock().push((delete, ts));
    }

    fn drain_edges(&self) -> Vec<(linkrs_core::wal::redo::InsertEdgeRedo, Timestamp)> {
        self.edges.lock().drain(..).collect()
    }

    fn drain_deletes(&self) -> Vec<(linkrs_core::wal::redo::DeleteEdgeRedo, Timestamp)> {
        self.deletes.lock().drain(..).collect()
    }
}

#[derive(Clone)]
struct GraphStorageRuntime {
    index_gc_manager: Option<Arc<IndexGcManager>>,
    vertex_gc_manager: Option<Arc<VertexGcManager>>,
    background_freeze_manager: Option<Arc<BackgroundFreezeManager>>,
    deferred_wal_ops: DeferredWalOps,
    /// Shared rayon-backed pool for background maintenance work (freeze,
    /// vertex/index GC loops). See [`crate::thread_pool`].
    thread_pool: Arc<crate::thread_pool::StorageThreadPool>,
    /// Dedicated rayon pool for checkpoint/flush table fan-out. Isolating
    /// flush workers from [`Self::thread_pool`] keeps a slow checkpoint's
    /// parallel table rewrites from starving the foreground insert path,
    /// which shares `thread_pool` with GC and maintenance loops. Sized to a
    /// small fixed clamp (2..=4): flush work is I/O-bound and bounded by the
    /// table count, not by available parallelism.
    checkpoint_flush_pool: Arc<crate::thread_pool::StorageThreadPool>,
    /// Unified scheduling state for CSR background maintenance: single-flight,
    /// completion-time cooldown, exponential no-progress backoff, panic-safe
    /// execution. Shared across context clones.
    background_maintenance_task: Arc<MaintenanceTask>,
    /// Last automatic vertex compaction time, for cooldown checks
    last_auto_compact: Arc<Mutex<Option<std::time::Instant>>>,
    /// Explicit gate for self-starting GC loops on sustained pressure.
    /// Off by default; observability warnings fire regardless of the gate.
    background_auto_start: Arc<std::sync::atomic::AtomicBool>,
    /// Consecutive pressured observations while the corresponding loop stays
    /// idle. Reset on relief or on loop start.
    background_pressure_streak: Arc<std::sync::atomic::AtomicU64>,
    /// Whether the loop was started automatically (diagnostics).
    index_gc_auto_started: Arc<std::sync::atomic::AtomicBool>,
    vertex_gc_auto_started: Arc<std::sync::atomic::AtomicBool>,
    /// Manual stops suppress future auto-starts, respecting operator intent.
    index_gc_user_stopped: Arc<std::sync::atomic::AtomicBool>,
    vertex_gc_user_stopped: Arc<std::sync::atomic::AtomicBool>,
    /// Per-instance batch-write maintenance deferral state.
    batch_write_defer: Arc<freeze::BatchWriteDeferState>,
    /// Throttle state for the TTL hint: schema walk cadence and one-shot
    /// warning latch, shared across context clones.
    ttl_hint_checks: Arc<std::sync::atomic::AtomicU64>,
    ttl_hint_warned: Arc<std::sync::atomic::AtomicBool>,
    /// Vertex GC blocked-pass count observed at the previous pressure
    /// check, so sustained pressure reflects new blockages rather than
    /// the cumulative historical total.
    vertex_gc_blocked_seen: Arc<std::sync::atomic::AtomicU64>,
}

struct WriteTimestampLease {
    version_manager: Arc<VersionManager>,
    timestamp: Timestamp,
    finalized: AtomicBool,
}

impl Drop for WriteTimestampLease {
    fn drop(&mut self) {
        if !self.finalized.swap(true, Ordering::SeqCst) {
            self.version_manager.abort_write_timestamp(self.timestamp);
        }
    }
}

impl WriteTimestampLease {
    fn abort(&self) {
        if !self.finalized.swap(true, Ordering::SeqCst) {
            self.version_manager.abort_write_timestamp(self.timestamp);
        }
    }
}

impl GraphStorageRuntime {
    fn new() -> Self {
        crate::engine::allocator::tune_allocator();
        let thread_pool = Arc::new(crate::thread_pool::StorageThreadPool::new().unwrap_or_else(
            |e| {
                log::error!("Failed to build storage thread pool: {}", e);
                crate::thread_pool::StorageThreadPool::default()
            },
        ));
        let checkpoint_flush_pool = Arc::new(
            crate::thread_pool::StorageThreadPool::with_threads(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2)
                    .clamp(2, 4),
            )
            .unwrap_or_else(|e| {
                log::error!("Failed to build checkpoint flush pool: {}", e);
                crate::thread_pool::StorageThreadPool::default()
            }),
        );
        // Defaults mirror `ResourceConfig::default()`; every schedule call
        // refreshes cooldown and timeout from the live configuration.
        let background_maintenance_task = Arc::new(MaintenanceTask::new(
            thread_pool.clone(),
            MaintenanceTaskConfig::new(
                "background-maintenance",
                Duration::from_millis(250),
                Duration::from_secs(30),
            ),
        ));
        Self {
            index_gc_manager: None,
            vertex_gc_manager: None,
            background_freeze_manager: None,
            deferred_wal_ops: DeferredWalOps::new(),
            thread_pool,
            checkpoint_flush_pool,
            background_maintenance_task,
            last_auto_compact: Arc::new(Mutex::new(None)),
            background_auto_start: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            background_pressure_streak: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            index_gc_auto_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vertex_gc_auto_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            index_gc_user_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vertex_gc_user_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            batch_write_defer: Arc::new(freeze::BatchWriteDeferState::new()),
            ttl_hint_checks: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ttl_hint_warned: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vertex_gc_blocked_seen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn with_index_gc(
        &self,
        index_data_manager: &Arc<RwLock<IndexDataManagerImpl>>,
        version_manager: &Arc<VersionManager>,
        config: IndexGcConfig,
    ) -> Self {
        let index_data = index_data_manager.read().clone();
        let gc_manager = IndexGcManager::new(
            index_data,
            version_manager.clone(),
            config,
            self.thread_pool.clone(),
        );

        Self {
            index_gc_manager: Some(Arc::new(gc_manager)),
            vertex_gc_manager: self.vertex_gc_manager.clone(),
            batch_write_defer: self.batch_write_defer.clone(),
            ttl_hint_checks: self.ttl_hint_checks.clone(),
            ttl_hint_warned: self.ttl_hint_warned.clone(),
            vertex_gc_blocked_seen: self.vertex_gc_blocked_seen.clone(),
            background_freeze_manager: self.background_freeze_manager.clone(),
            deferred_wal_ops: self.deferred_wal_ops.clone(),
            thread_pool: self.thread_pool.clone(),
            checkpoint_flush_pool: self.checkpoint_flush_pool.clone(),
            background_maintenance_task: self.background_maintenance_task.clone(),
            last_auto_compact: self.last_auto_compact.clone(),
            background_auto_start: self.background_auto_start.clone(),
            background_pressure_streak: self.background_pressure_streak.clone(),
            index_gc_auto_started: self.index_gc_auto_started.clone(),
            vertex_gc_auto_started: self.vertex_gc_auto_started.clone(),
            index_gc_user_stopped: self.index_gc_user_stopped.clone(),
            vertex_gc_user_stopped: self.vertex_gc_user_stopped.clone(),
        }
    }

    fn with_vertex_gc(
        &self,
        data_store: &Arc<GraphDataStore>,
        version_manager: &Arc<VersionManager>,
        config: crate::vertex::VertexGcConfig,
    ) -> Self {
        let gc_manager = VertexGcManager::new(
            data_store.clone(),
            version_manager.clone(),
            config,
            self.thread_pool.clone(),
        );

        Self {
            index_gc_manager: self.index_gc_manager.clone(),
            vertex_gc_manager: Some(Arc::new(gc_manager)),
            background_freeze_manager: self.background_freeze_manager.clone(),
            batch_write_defer: self.batch_write_defer.clone(),
            ttl_hint_checks: self.ttl_hint_checks.clone(),
            ttl_hint_warned: self.ttl_hint_warned.clone(),
            vertex_gc_blocked_seen: self.vertex_gc_blocked_seen.clone(),
            deferred_wal_ops: self.deferred_wal_ops.clone(),
            thread_pool: self.thread_pool.clone(),
            checkpoint_flush_pool: self.checkpoint_flush_pool.clone(),
            background_maintenance_task: self.background_maintenance_task.clone(),
            last_auto_compact: self.last_auto_compact.clone(),
            background_auto_start: self.background_auto_start.clone(),
            background_pressure_streak: self.background_pressure_streak.clone(),
            index_gc_auto_started: self.index_gc_auto_started.clone(),
            vertex_gc_auto_started: self.vertex_gc_auto_started.clone(),
            index_gc_user_stopped: self.index_gc_user_stopped.clone(),
            vertex_gc_user_stopped: self.vertex_gc_user_stopped.clone(),
        }
    }

    fn with_background_freeze(&self, manager: Arc<BackgroundFreezeManager>) -> Self {
        Self {
            index_gc_manager: self.index_gc_manager.clone(),
            vertex_gc_manager: self.vertex_gc_manager.clone(),
            background_freeze_manager: Some(manager),
            deferred_wal_ops: self.deferred_wal_ops.clone(),
            batch_write_defer: self.batch_write_defer.clone(),
            ttl_hint_checks: self.ttl_hint_checks.clone(),
            ttl_hint_warned: self.ttl_hint_warned.clone(),
            vertex_gc_blocked_seen: self.vertex_gc_blocked_seen.clone(),
            thread_pool: self.thread_pool.clone(),
            checkpoint_flush_pool: self.checkpoint_flush_pool.clone(),
            background_maintenance_task: self.background_maintenance_task.clone(),
            last_auto_compact: self.last_auto_compact.clone(),
            background_auto_start: self.background_auto_start.clone(),
            background_pressure_streak: self.background_pressure_streak.clone(),
            index_gc_auto_started: self.index_gc_auto_started.clone(),
            vertex_gc_auto_started: self.vertex_gc_auto_started.clone(),
            index_gc_user_stopped: self.index_gc_user_stopped.clone(),
            vertex_gc_user_stopped: self.vertex_gc_user_stopped.clone(),
        }
    }

    fn start_index_gc(&self) -> Option<crate::thread_pool::BackgroundTaskHandle> {
        self.index_gc_manager
            .as_ref()
            .map(|gc: &Arc<IndexGcManager>| gc.start_background_gc())
    }

    fn stop_index_gc(&self) {
        if let Some(ref gc) = self.index_gc_manager {
            gc.stop();
        }
    }

    fn is_index_gc_running(&self) -> bool {
        self.index_gc_manager
            .as_ref()
            .map(|g: &Arc<IndexGcManager>| g.is_running())
            .unwrap_or(false)
    }

    fn maybe_run_index_gc(&self) -> bool {
        let Some(gc) = self.index_gc_manager.as_ref() else {
            return false;
        };
        gc.schedule_opportunistic_gc()
    }

    fn start_vertex_gc(&self) -> Option<crate::thread_pool::BackgroundTaskHandle> {
        self.vertex_gc_manager
            .as_ref()
            .map(|gc: &Arc<VertexGcManager>| gc.start_background_gc())
    }

    fn stop_vertex_gc(&self) {
        if let Some(ref gc) = self.vertex_gc_manager {
            gc.stop();
        }
    }

    fn is_vertex_gc_running(&self) -> bool {
        self.vertex_gc_manager
            .as_ref()
            .map(|g: &Arc<VertexGcManager>| g.is_running())
            .unwrap_or(false)
    }
}

#[derive(Clone)]
pub struct GraphStorageContext {
    persistent: GraphStoragePersistent,
    runtime: GraphStorageRuntime,
    operation_context: Option<Arc<StorageOperationContext>>,
    write_timestamp_lease: Option<Arc<WriteTimestampLease>>,
    /// Held while an auto-commit DML statement executes (see
    /// [`AutoCommitWriteGate`]); released on finalize or Drop.
    write_gate_lease: Option<Arc<AutoCommitWriteLease>>,
    /// Before-image undo log for the active auto-commit statement; applied on
    /// finalize(false) to roll back partial writes (see
    /// [`AutoCommitMutationRecorder`]).
    auto_commit_undo: Option<Arc<Mutex<UndoLogManager>>>,
    /// Write set of the active auto-commit statement, shared with its
    /// [`AutoCommitMutationRecorder`]; certified at commit against recently
    /// committed write sets.
    auto_commit_write_set: Option<Arc<parking_lot::Mutex<linkrs_transaction::types::WriteSet>>>,
    /// When `Some`, this context is bound inside an [`AutoCommitBatchWindow`]
    /// MVCC snapshots and the write-gate lease are owned by the window
    /// and shared across all statements of the batch. `finalize_operation`
    /// therefore skips per-statement snapshot unregistration and never
    /// releases the window's write gate.
    auto_commit_window: Option<Arc<AutoCommitBatchWindow>>,
    checkpoint_scheduler:
        Arc<Mutex<Option<crate::engine::persistence_coordinator::CheckpointScheduler>>>,
    /// Transaction-manager checkpoint gate wired after both sides exist
    /// (embedded open, server startup). Storage checkpoint quiesce pauses
    /// this gate alongside its own write gate so explicit transactions
    /// cannot begin or slip past a checkpoint flush. Shared across clones.
    txn_checkpoint_gate: Arc<Mutex<Option<Arc<linkrs_transaction::CheckpointGate>>>>,
    /// Opt-in background TTL purge sweep. Created on the first
    /// `start_ttl_purge` call and kept here so `stop_ttl_purge` can always
    /// join the loop; the sweep itself runs on a scheduler-free context
    /// clone to avoid a reference cycle.
    ttl_purge_scheduler:
        Arc<Mutex<Option<crate::engine::graph_storage::ttl_purge::TtlPurgeScheduler>>>,
    /// Idle fallback driver for CSR background maintenance. Shared across
    /// context clones; auto-started from
    /// `ResourceConfig::background_idle_maintenance_interval` during
    /// construction. The dispatch clone carries no driver, so dropping the
    /// last context drops the driver, which signals the loop to exit.
    idle_maintenance: Arc<Mutex<freeze::IdleMaintenanceDriver>>,
    /// Counts write-admission check invocations for the decimation gate
    /// (`ResourceConfig::write_admission_check_interval`). Shared across
    /// context clones so batched statements observe a single cadence.
    admission_check_no: Arc<AtomicU64>,
    /// Cached table-bytes total for the memory window
    /// (`ResourceConfig::memory_window_cache_statements`), with the number
    /// of snapshots that may still reuse it. Zero remaining means no
    /// cached reading is held. Shared across clones; races only cause an
    /// extra walk, never a wrong limit.
    memory_window_bytes: Arc<AtomicU64>,
    memory_window_remaining: Arc<AtomicU64>,
    /// Structural generation fenced with the cached reading: background
    /// maintenance progress plus the bulk flag. A mismatch forces a fresh
    /// walk even when the statement window has not expired.
    memory_window_struct: Arc<AtomicU64>,
    /// Last soft-limit relief pass in millis since the Unix epoch, for the
    /// `soft_relief_min_interval` throttle. Shared across context clones;
    /// races only cause an extra relief pass, never a wrong limit.
    soft_relief_last_ms: Arc<AtomicU64>,
    /// Bulk-session sequence whose admission verdict is cached. One COPY
    /// statement commits in many pieces inside one bulk session; pieces
    /// after the first reuse the cached verdict because bulk heap stays
    /// bounded by chunk rotation and staging spill within a statement.
    /// Shared across context clones; zero means no verdict cached.
    bulk_admit_seq: Arc<AtomicU64>,
    /// Last exact version-chain byte total. The bulk admission snapshot
    /// reuses it instead of re-walking every vertex table per check; the
    /// public snapshot always recomputes and refreshes it.
    version_chain_cached_bytes: Arc<AtomicU64>,
    /// Last mapped-resident estimate (data-directory bytes). Refreshed by
    /// the public snapshot like the version-chain total; the admission
    /// snapshot reuses it instead of re-walking the directory per check.
    resident_cached_bytes: Arc<AtomicU64>,
    /// Millisecond timestamp of the last mapped-resident estimate
    /// refresh. The estimate walks the whole data directory, so
    /// fresh snapshots reuse it inside a one-second window; the
    /// field is diagnostic only and never gates admission.
    resident_cached_at_ms: Arc<AtomicU64>,
}

// ──────────────────────────────────────────────────────────────────────────────
// Module organization: split into logical groups
// ──────────────────────────────────────────────────────────────────────────────

mod accessors;
mod cache_index;
pub(crate) mod conflict;
mod edge_ops;
pub(crate) use edge_ops::probe_phase_stats;
pub(crate) mod freeze;
pub(crate) mod helpers;
mod init;
mod maintenance;
mod migration_history;
mod persistence;
mod query;
mod resource_admission;
mod schema;
pub(crate) mod vertex_ops;
mod wal_coordination;

impl std::fmt::Debug for GraphStorageContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStorageContext").finish()
    }
}

impl GraphStorageContext {
    pub fn new_with_config(config: PropertyGraphConfig) -> linkrs_core::StorageResult<Self> {
        let persistent = GraphStoragePersistent::new_with_config(config)?;
        if let Err(e) = persistent.spiller.cleanup_stale_files() {
            log::warn!("Failed to clean up stale spill files: {}", e);
        }
        crate::vertex::column::chunk_residency::cleanup_stale_spill_dirs();
        let ctx = Self {
            persistent,
            runtime: GraphStorageRuntime::new(),
            operation_context: None,
            write_timestamp_lease: None,
            write_gate_lease: None,
            auto_commit_undo: None,
            auto_commit_write_set: None,
            auto_commit_window: None,
            checkpoint_scheduler: Arc::new(Mutex::new(None)),
            txn_checkpoint_gate: Arc::new(Mutex::new(None)),
            ttl_purge_scheduler: Arc::new(Mutex::new(None)),
            idle_maintenance: Arc::new(Mutex::new(freeze::IdleMaintenanceDriver::new())),
            admission_check_no: Arc::new(AtomicU64::new(0)),
            memory_window_bytes: Arc::new(AtomicU64::new(0)),
            memory_window_remaining: Arc::new(AtomicU64::new(0)),
            memory_window_struct: Arc::new(AtomicU64::new(0)),
            soft_relief_last_ms: Arc::new(AtomicU64::new(0)),
            bulk_admit_seq: Arc::new(AtomicU64::new(0)),
            version_chain_cached_bytes: Arc::new(AtomicU64::new(0)),
            resident_cached_bytes: Arc::new(AtomicU64::new(0)),
            resident_cached_at_ms: Arc::new(AtomicU64::new(0)),
        }
        .with_default_index_gc()
        .with_default_background_freeze()
        .with_default_vertex_gc();
        ctx.apply_background_gate_from_config();
        ctx.start_idle_maintenance();
        Ok(ctx)
    }

    /// Cumulative auto-commit write-gate admission statistics. Used by
    /// benchmarks (B2) to attribute write-path time to gate contention.
    pub fn write_gate_stats(&self) -> WriteGateStats {
        self.persistent.auto_commit_write_gate.stats()
    }

    /// Current outbox pending depth (staged + durable) for backpressure
    /// observability. Returns `0` when no stats manager is configured.
    pub fn outbox_pending(&self) -> u64 {
        self.persistent
            .stats_manager
            .as_ref()
            .and_then(|m| m.get_value(linkrs_metrics::MetricType::OutboxPending))
            .unwrap_or(0)
    }

    /// Lazily register a vertex label snapshot if not already registered.
    /// Returns the snapshot handle if registration succeeded.
    ///
    /// Read-only statement contexts (see `with_read_operation_context`) pin
    /// their read timestamp the same way auto-commit writes pin their write
    /// timestamp, so a long-running read cannot be unterminated by GC while
    /// the statement still observes the snapshot.
    pub(crate) fn record_cache_eligible(&self, ts: Timestamp) -> bool {
        // The record cache holds one entry per key: the value current at
        // `cached_at_ts`, served to every reader at or past it. Only
        // snapshots at the committed frontier observe current values, so
        // only they may consult or populate the cache. Older snapshots
        // must use the version chain: caching a historical value would
        // poison later frontier readers with stale data.
        ts >= self.persistent.version_manager.read_timestamp()
    }

    /// Build the per-pass GC coordinator with checkpoint bounds attached.
    ///
    /// Fresh checkpoint values come from the persistence watermark cell.
    /// After a restart the cell starts empty: the first builder claims the
    /// shared single self-heal load slot, loads the latest published
    /// manifest once, and writes the result back to the shared cell, so
    /// later passes never re-read the manifest from disk. The coordinator
    /// itself is rebuilt per pass, which is why the attempt marker lives
    /// on the persistence coordinator rather than on the ephemeral
    /// `GcCoordinator` instance.
    pub(crate) fn gc_coordinator(&self) -> crate::engine::gc_coordinator::GcCoordinator {
        let mut gc = crate::engine::gc_coordinator::GcCoordinator::new(
            self.persistent.version_manager.clone(),
        );
        if let Some(persistence) = self.persistent.persistence.as_ref() {
            let guard = persistence.read();
            gc = gc.with_manifest_dir(guard.checkpoint_dir().join("manifests"));
            let (mut snapshot, mut reclaim_lsn) = guard.checkpoint_watermark();
            if snapshot.is_none() && guard.try_claim_watermark_load() {
                if let Ok(Some(manifest)) = guard.manifest_manager.load_latest() {
                    if let Some(snapshot_ts) = manifest.snapshot_timestamp {
                        guard.refresh_checkpoint_watermark(snapshot_ts, manifest.safe_lsn);
                        snapshot = Some(snapshot_ts);
                        reclaim_lsn = manifest.safe_lsn;
                    }
                }
            }
            if let Some(snapshot) = snapshot {
                gc.refresh_checkpoint_watermark(snapshot, reclaim_lsn);
            }
        }
        gc
    }
}

impl Default for GraphStorageContext {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::thread;

    use linkrs_core::types::EdgeIdentifier;
    use linkrs_transaction::TransactionMutationRecorder;
    use linkrs_transaction::{MutationEntityKey, MutationResult, VertexId};

    use super::autocommit::AutoCommitWriteGate;

    #[test]
    fn test_auto_commit_write_gate_mutual_exclusion() {
        let gate = AutoCommitWriteGate::new();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let gate = gate.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            handles.push(thread::spawn(move || {
                let _lease = gate.acquire_for_key(0);
                let cur = active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                max_active.fetch_max(cur, AtomicOrdering::SeqCst);
                thread::sleep(std::time::Duration::from_millis(5));
                active.fetch_sub(1, AtomicOrdering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            max_active.load(AtomicOrdering::SeqCst),
            1,
            "same-shard gate admissions must never overlap"
        );
    }

    #[test]
    fn test_auto_commit_write_gate_shards_admit_concurrently() {
        let gate = AutoCommitWriteGate::new();
        let holder_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let holder_ready_clone = holder_ready.clone();
        let second_admitted_clone = second_admitted.clone();
        let gate_holder = gate.clone();
        let holder = thread::spawn(move || {
            let _lease = gate_holder.acquire_for_key(0);
            holder_ready_clone.store(true, AtomicOrdering::SeqCst);
            thread::sleep(std::time::Duration::from_millis(100));
        });
        while !holder_ready.load(AtomicOrdering::SeqCst) {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let gate_second = gate.clone();
        let second = thread::spawn(move || {
            let _lease = gate_second.acquire_for_key(1);
            second_admitted_clone.store(true, AtomicOrdering::SeqCst);
        });
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            second_admitted.load(AtomicOrdering::SeqCst),
            "different shards must admit concurrently while the first shard is held"
        );
        second.join().unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn test_auto_commit_write_gate_acquire_all_blocks_shards() {
        let gate = AutoCommitWriteGate::new();
        let shard_lease = gate.acquire_for_key(7);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_clone = done.clone();
        let spawned = thread::spawn({
            let gate = gate.clone();
            move || {
                let lease = gate.acquire_all();
                done_clone.store(true, AtomicOrdering::SeqCst);
                drop(lease);
            }
        });
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !done.load(AtomicOrdering::SeqCst),
            "acquire_all must wait while any shard is held"
        );
        drop(shard_lease);
        spawned.join().unwrap();
        assert!(done.load(AtomicOrdering::SeqCst));
    }

    #[test]
    fn test_auto_commit_write_gate_checkpoint_pause_blocks_newer_applies() {
        let gate = AutoCommitWriteGate::new();
        assert!(gate.begin_checkpoint_pause(100, std::time::Duration::from_secs(1)));
        assert!(gate.is_checkpoint_paused());
        assert!(
            !gate.begin_checkpoint_pause(200, std::time::Duration::from_millis(20)),
            "a second checkpoint pause must time out while the first is active"
        );
        // Stamps at or before the snapshot pass immediately.
        gate.wait_checkpoint_pause_after(100);
        gate.wait_checkpoint_pause_after(50);
        let admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admitted_clone = admitted.clone();
        let spawned = thread::spawn({
            let gate = gate.clone();
            move || {
                gate.wait_checkpoint_pause_after(101);
                admitted_clone.store(true, AtomicOrdering::SeqCst);
            }
        });
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !admitted.load(AtomicOrdering::SeqCst),
            "a newer commit apply must wait out the checkpoint pause"
        );
        gate.end_checkpoint_pause();
        spawned.join().unwrap();
        assert!(admitted.load(AtomicOrdering::SeqCst));
        assert!(!gate.is_checkpoint_paused());
    }

    #[test]
    fn test_auto_commit_write_gate_release_is_idempotent() {
        let gate = AutoCommitWriteGate::new();
        let lease = gate.acquire();
        lease.release();
        // Releasing twice (release + Drop) must not panic or double-notify.
        drop(lease);
        // The gate must accept a new writer after release.
        let next = gate.acquire();
        drop(next);
    }

    #[test]
    fn test_auto_commit_write_gate_is_reentrant_per_thread() {
        // Regression: a statement-level auto-commit binding holds the gate
        // while a nested gated operation on the same thread (COPY FROM group
        // window) acquires it again. Non-reentrant admission self-deadlocked.
        // Re-entrancy holds within one shard.
        let gate = AutoCommitWriteGate::new();
        let outer = gate.acquire_for_key(3);
        {
            // Same-thread re-acquisition must not block.
            let inner = gate.acquire_for_key(3);
            let innermost = gate.acquire_for_key(3);
            drop(inner);
            drop(innermost);
        }
        // Depth still 1 after the nested leases dropped: another thread must
        // stay excluded until `outer` releases.
        let spawned = thread::spawn({
            let gate = gate.clone();
            move || {
                let lease = gate.acquire_for_key(3);
                drop(lease);
                true
            }
        });
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !spawned.is_finished(),
            "gate admitted a second holder while leased"
        );
        drop(outer);
        assert!(
            spawned.join().unwrap(),
            "waiter must acquire after outer release"
        );
    }

    #[test]
    fn test_auto_commit_recorder_forwards_entity_keys_to_write_set() {
        let recorder = AutoCommitMutationRecorder {
            undo: Arc::new(Mutex::new(UndoLogManager::new())),
            write_set: Arc::new(Mutex::new(linkrs_transaction::types::WriteSet::new())),
        };

        let vertex_id = VertexId::try_from_int64(42).expect("test vertex id");
        let edge = EdgeIdentifier {
            src_label: 3,
            src_vid: VertexId::try_from_int64(1).expect("test vertex id"),
            dst_label: 4,
            dst_vid: VertexId::try_from_int64(2).expect("test vertex id"),
            edge_label: 5,
            rank: 0,
        };

        recorder
            .record_mutation(MutationResult {
                entity_keys: vec![
                    MutationEntityKey::Vertex(vertex_id),
                    MutationEntityKey::Edge(edge),
                ],
                ..MutationResult::default()
            })
            .unwrap();

        let write_set = recorder.write_set.lock();
        assert!(write_set.vertices.contains(&vertex_id));
        assert!(write_set.edges.contains(&edge));
    }

    #[test]
    fn background_auto_start_defaults_off_and_suppresses_after_manual_stop() {
        let ctx = GraphStorageContext::new();
        assert!(!ctx.is_background_auto_start_enabled());
        assert!(!ctx.is_index_gc_auto_started());
        assert!(!ctx.is_vertex_gc_auto_started());
        ctx.set_background_auto_start(true);
        assert!(ctx.is_background_auto_start_enabled());
        ctx.stop_index_gc();
        ctx.stop_vertex_gc();
        use std::sync::atomic::Ordering;
        assert!(ctx.runtime.index_gc_user_stopped.load(Ordering::Acquire));
        assert!(ctx.runtime.vertex_gc_user_stopped.load(Ordering::Acquire));
        ctx.set_background_auto_start(true);
        assert!(!ctx.runtime.index_gc_user_stopped.load(Ordering::Acquire));
    }

    #[test]
    fn background_gate_flows_from_storage_config() {
        let mut config = PropertyGraphConfig::default();
        config.resources.background_gc_auto_start_enabled = true;
        let ctx = GraphStorageContext::new_with_config(config).expect("config");
        assert!(ctx.is_background_auto_start_enabled());
    }
}
