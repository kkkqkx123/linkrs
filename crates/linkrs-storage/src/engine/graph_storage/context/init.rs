use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::engine::background_freeze::BackgroundFreezeManager;
use crate::engine::PersistenceConfig;
use crate::index::IndexGcConfig;
use crate::vertex::VertexGcConfig;
use linkrs_core::StorageResult;
use linkrs_metrics::{CheckpointTriggerReason, StatsManager};

use super::{GraphStorageContext, GraphStoragePersistent, GraphStorageRuntime};

impl GraphStorageContext {
    pub fn new() -> Self {
        let ctx = Self {
            persistent: GraphStoragePersistent::new(),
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
            idle_maintenance: Arc::new(Mutex::new(super::freeze::IdleMaintenanceDriver::new())),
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
        ctx.start_idle_maintenance();
        ctx
    }

    pub fn new_with_path(path: PathBuf) -> StorageResult<Self> {
        let config = crate::engine::PersistenceConfig::for_work_dir(&path);
        let ctx = Self::new_with_persistence(path, config)?;
        ctx.ensure_checkpoint_scheduler();
        Ok(ctx)
    }

    pub fn new_with_persistence(path: PathBuf, config: PersistenceConfig) -> StorageResult<Self> {
        GraphStoragePersistent::new_with_persistence(path, config).map(|persistent| {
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
                idle_maintenance: Arc::new(Mutex::new(super::freeze::IdleMaintenanceDriver::new())),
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
            ctx
        })
    }

    /// Assemble the index GC manager with the configured safety margin and
    /// per-pass compaction budget. Callers that manage GC themselves can
    /// replace this via [`with_index_gc`](Self::with_index_gc).
    pub(super) fn with_default_index_gc(self) -> Self {
        let mut config = IndexGcConfig::default();
        config.timestamp_margin = self.persistent.config.gc_safety_margin;
        config.batch_size = self.persistent.config.resources.index_gc_batch;
        self.with_index_gc(config)
    }

    /// Enable the background freeze decision manager by default so freeze
    /// thresholds, deletion ratio and freeze statistics are active in
    /// production paths.
    pub(super) fn with_default_background_freeze(self) -> Self {
        let freeze_config = self.persistent.config.freeze.clone();
        let manager = Arc::new(BackgroundFreezeManager::from_config(freeze_config));
        self.with_background_freeze(manager)
    }

    /// Assemble the vertex GC manager with the configured safety margin.
    /// Callers that manage GC themselves can replace this via
    /// [`with_vertex_gc`](Self::with_vertex_gc).
    pub(super) fn with_default_vertex_gc(self) -> Self {
        let mut config = VertexGcConfig::default();
        config.timestamp_margin = self.persistent.config.gc_safety_margin;
        self.with_vertex_gc(config)
    }

    pub fn with_index_gc(mut self, config: IndexGcConfig) -> Self {
        let runtime = self.runtime.with_index_gc(
            &self.persistent.index_data_manager,
            &self.persistent.version_manager,
            config,
        );
        self.runtime = runtime;
        // Keep the opportunistic overrun report aligned with the storage
        // operation timeout instead of the manager default.
        if let Some(gc) = self.runtime.index_gc_manager.as_ref() {
            gc.maintenance_task()
                .set_timeout(self.persistent.config.resources.operation_timeout);
        }
        self.forward_gc_events_to_persistence();
        self
    }

    pub fn with_vertex_gc(mut self, config: VertexGcConfig) -> Self {
        let runtime = self.runtime.with_vertex_gc(
            &self.persistent.data_store,
            &self.persistent.version_manager,
            config,
        );
        self.runtime = runtime;
        // GC passes re-densify internal IDs; hand the manager the record
        // cache so it can invalidate remapped labels (forward-compatible
        // cache hits would otherwise serve relocated rows).
        if let (Some(gc), Some(cache)) = (
            self.runtime.vertex_gc_manager.clone(),
            self.persistent.cache_manager.record_cache.clone(),
        ) {
            gc.set_record_cache(cache);
        }
        self.forward_gc_events_to_persistence();
        self
    }

    /// Forward index/vertex GC reclamation counts to the persistence
    /// coordinator so `StorageEvent::GcRun` observers are notified from
    /// both opportunistic and background GC passes.
    fn forward_gc_events_to_persistence(&self) {
        let Some(persistence) = self.persistent.persistence.clone() else {
            return;
        };
        if let Some(gc) = self.runtime.index_gc_manager.clone() {
            let forward = persistence.clone();
            gc.set_gc_event_sink(Arc::new(move |reclaimed| {
                forward.read().notify_gc_run(reclaimed);
            }));
        }
        if let Some(gc) = self.runtime.vertex_gc_manager.clone() {
            let forward = persistence.clone();
            gc.set_gc_event_sink(Arc::new(move |reclaimed| {
                forward.read().notify_gc_run(reclaimed);
            }));
        }
    }

    pub fn with_background_freeze(&self, manager: Arc<BackgroundFreezeManager>) -> Self {
        let runtime = self.runtime.with_background_freeze(manager);
        Self {
            persistent: self.persistent.clone(),
            runtime,
            operation_context: self.operation_context.clone(),
            write_timestamp_lease: self.write_timestamp_lease.clone(),
            write_gate_lease: self.write_gate_lease.clone(),
            auto_commit_undo: self.auto_commit_undo.clone(),
            auto_commit_write_set: self.auto_commit_write_set.clone(),
            auto_commit_window: self.auto_commit_window.clone(),
            checkpoint_scheduler: self.checkpoint_scheduler.clone(),
            txn_checkpoint_gate: self.txn_checkpoint_gate.clone(),
            ttl_purge_scheduler: self.ttl_purge_scheduler.clone(),
            idle_maintenance: self.idle_maintenance.clone(),
            admission_check_no: self.admission_check_no.clone(),
            memory_window_bytes: self.memory_window_bytes.clone(),
            memory_window_remaining: self.memory_window_remaining.clone(),
            memory_window_struct: self.memory_window_struct.clone(),
            soft_relief_last_ms: self.soft_relief_last_ms.clone(),
            bulk_admit_seq: self.bulk_admit_seq.clone(),
            version_chain_cached_bytes: self.version_chain_cached_bytes.clone(),
            resident_cached_bytes: self.resident_cached_bytes.clone(),
            resident_cached_at_ms: self.resident_cached_at_ms.clone(),
        }
    }

    /// Set the StatsManager for recording MVCC metrics to EdgeTable instances.
    ///
    /// This should be called once after creating the GraphStorageContext,
    /// typically at startup time. The stats manager will be injected into all
    /// EdgeTable instances for automatic metrics recording.
    /// Wire the transaction manager's checkpoint gate so storage
    /// checkpoint quiesce can pause explicit-transaction admission.
    /// Interior-shared: every context clone observes the wiring.
    pub fn set_txn_checkpoint_gate(&self, gate: Arc<linkrs_transaction::CheckpointGate>) {
        *self.txn_checkpoint_gate.lock() = Some(gate);
    }

    pub(crate) fn txn_checkpoint_gate(&self) -> Option<Arc<linkrs_transaction::CheckpointGate>> {
        self.txn_checkpoint_gate.lock().clone()
    }

    pub fn set_stats_manager(&mut self, stats: Arc<StatsManager>) {
        self.persistent.stats_manager = Some(stats.clone());
        self.persistent
            .index_data_manager
            .write()
            .set_stats_manager(stats.clone());
        // Propagate to checkpoint scheduler if already initialized
        if let Some(scheduler) = self.checkpoint_scheduler.lock().as_ref() {
            scheduler.set_stats(Some(stats.clone()));
        }
        self.ensure_checkpoint_scheduler();
    }

    pub(crate) fn ensure_checkpoint_scheduler(&self) {
        let persistence_opt = self.persistent.persistence.clone();
        let Some(persistence) = persistence_opt else {
            return;
        };
        let (enabled, poll_interval, execution_threads, execution_timeout) = {
            let cfg = &persistence.read().config;
            (
                cfg.async_checkpoint_enabled,
                cfg.async_checkpoint_poll_interval,
                cfg.async_checkpoint_executor_threads,
                cfg.property_graph_config.resources.operation_timeout,
            )
        };
        if !enabled {
            return;
        }
        let mut guard = self.checkpoint_scheduler.lock();
        if guard.is_some() {
            return;
        }
        // The scheduler starts only once initialization has produced a
        // consistent baseline; any checkpoint age accumulated during a
        // long open (checkpoint load, recovery, serial seeding) must not
        // fire an immediate checkpoint on the first poll. Re-anchor the
        // baseline clock at scheduler start, keeping the loaded LSN.
        {
            let coord = persistence.read();
            let lsn = *coord.last_checkpoint_lsn.read();
            coord.mark_checkpointed(lsn);
        }
        // The executor is stored inside the scheduler, which itself lives in
        // `checkpoint_scheduler`. A captured context must therefore not retain
        // that same `Arc`, or executor and scheduler form a reference cycle
        // that outlives the last storage handle and keeps background
        // checkpoints writing to a directory the next `open` recovers.
        let mut ctx_clone = self.clone();
        ctx_clone.checkpoint_scheduler = Arc::new(Mutex::new(None));
        let executor: std::sync::Arc<
            dyn Fn(
                    crate::engine::persistence_coordinator::PersistenceStateGuard,
                    CheckpointTriggerReason,
                ) -> StorageResult<crate::CheckpointStats>
                + Send
                + Sync,
        > = std::sync::Arc::new(move |guard, reason| {
            crate::engine::graph_storage::persistence::create_checkpoint_with_guard(
                &ctx_clone, guard, reason,
            )
            .and_then(|opt| {
                opt.ok_or_else(|| {
                    linkrs_core::StorageError::db_error(
                        "checkpoint not available (no persistence)".to_string(),
                    )
                })
            })
        });
        let mut scheduler =
            crate::engine::persistence_coordinator::CheckpointScheduler::new_with_execution(
                persistence,
                self.runtime.thread_pool.clone(),
                self.persistent.stats_manager.clone(),
                poll_interval,
                enabled,
                executor,
                execution_timeout,
                execution_threads,
            );
        scheduler.start();
        *guard = Some(scheduler);
    }

    pub(crate) fn request_async_checkpoint(&self, reason: CheckpointTriggerReason) {
        // Bulk-load suspension: threshold/time-based async requests are
        // suppressed for the whole session; the final checkpoint is run by
        // `BulkLoadSession::finish`.
        if self
            .persistent
            .persistence
            .as_ref()
            .is_some_and(|persistence| persistence.read().bulk_load_active())
        {
            return;
        }
        self.ensure_checkpoint_scheduler();
        if let Some(scheduler) = self.checkpoint_scheduler.lock().as_ref() {
            scheduler.request_checkpoint(reason);
        }
    }

    pub fn is_checkpoint_scheduler_running(&self) -> bool {
        self.checkpoint_scheduler
            .lock()
            .as_ref()
            .map(|s| s.is_running())
            .unwrap_or(false)
    }

    pub fn checkpoint_diagnostics(
        &self,
    ) -> Option<crate::engine::persistence_coordinator::CheckpointDiagnostics> {
        let persistence = self.persistent.persistence.as_ref()?.read();
        let pending = self
            .checkpoint_scheduler
            .lock()
            .as_ref()
            .map(|s| s.pending())
            .unwrap_or(false);
        Some(persistence.checkpoint_diagnostics(pending))
    }
}
