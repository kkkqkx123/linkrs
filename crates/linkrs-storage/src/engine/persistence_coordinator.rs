//! Persistence Coordinator
//!
//! Unified coordinator for the persistence responsibility chain:
//!
//! ```text
//! Write Operations
//!     ↓
//! WAL (Write-Ahead Log) - Guarantees durability
//!     ↓
//! Memory (RAM) - Provides fast access
//!     ↓
//! Flush (Periodic) - Writes memory data to disk
//!     ↓
//! Checkpoint (Periodic) - Creates consistent snapshots
//!     ↓
//! Snapshot (Manual) - User-triggered full backup
//! ```
//!
//! Responsibilities:
//! - WalManager: WAL log management, ensures write-ahead logging
//! - PropertyGraph::flush_to_disk(): Memory-to-disk flushing (triggered by coordinator)
//! - CheckpointManager: Checkpoint creation and recovery
//! - SnapshotManager: Full backup management
//!
//! Usage:
//! 1. Write operations go through WAL first
//! 2. Periodic flush is triggered by the coordinator based on thresholds
//! 3. Checkpoints are created periodically or on demand
//! 4. Snapshots are user-triggered for full backups

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;

use linkrs_sync::checkpoint_manifest::CheckpointManifestManager;

use crate::engine::snapshot_manager::{RetentionPolicy, SnapshotManager};
use crate::engine::WalManager;
use crate::index::shard_runtime::IndexBarrierRegistry;
use linkrs_core::event_dispatch::{EventFilter, EventSubscriptions, SubscriptionId};
use linkrs_core::types::{CommitLsn, Timestamp};
use linkrs_core::{StorageError, StorageResult};
use linkrs_transaction::wal::{CheckpointManager, Lsn, WalConfig};

#[path = "persistence/checkpoint.rs"]
pub mod checkpoint;
#[path = "persistence/checkpoint_meta.rs"]
pub mod checkpoint_meta;
#[path = "persistence/checkpoint_scheduler.rs"]
pub mod checkpoint_scheduler;
#[path = "persistence/config.rs"]
pub mod config;
#[path = "persistence/diagnostics.rs"]
pub mod diagnostics;
#[path = "persistence/fs_util.rs"]
pub mod fs_util;

pub use checkpoint::{
    CheckpointData, CheckpointInfo, CheckpointStats, CHECKPOINT_FORMAT_VERSION,
    INCREMENTAL_CHECKPOINT_FORMAT_VERSION,
};
pub use checkpoint_scheduler::CheckpointScheduler;
pub use config::PersistenceConfig;
pub use diagnostics::{
    CatalogLockDiagnostic, CheckpointDiagnostics, PersistenceDiagnostics, SnapshotStats,
};

/// Type alias for the outbox frontier provider callback.
type OutboxFrontierProvider =
    Arc<dyn Fn() -> StorageResult<Option<linkrs_core::types::CommitLsn>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceState {
    Idle,
    Checkpointing,
    Snapshotting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PersistenceFaultPoint {
    /// Fail before the checkpoint's durable data is written.
    CheckpointRedoBefore,
    /// Fail after data flush and before checkpoint metadata is written.
    CheckpointIntentMid,
    /// Fail after metadata write and before the checkpoint directory is committed.
    CheckpointCommitMid,
    /// Fail after the checkpoint directory has been fsynced.
    CheckpointFsyncAfter,
    /// Fail immediately before the combined checkpoint manifest becomes visible.
    CheckpointVisibilityPublish,
    RecoveryScan,
}

pub(crate) struct PersistenceStateGuard {
    pub(crate) state: Arc<RwLock<PersistenceState>>,
}

impl Drop for PersistenceStateGuard {
    fn drop(&mut self) {
        *self.state.write() = PersistenceState::Idle;
    }
}

pub use crate::engine::storage_events::{GcEventSink, StorageEvent, StorageEventCallback};

pub struct PersistenceCoordinator {
    pub(crate) config: PersistenceConfig,
    pub(crate) wal_manager: Option<Arc<RwLock<WalManager>>>,
    pub(crate) checkpoint_manager: RwLock<CheckpointManager>,
    pub(crate) snapshot_manager: Option<Arc<SnapshotManager>>,
    pub(crate) manifest_manager: CheckpointManifestManager,
    pub(crate) last_checkpoint_time: RwLock<Instant>,
    /// Whether a checkpoint has actually completed since the coordinator
    /// opened. `last_checkpoint_time` starts at open time only to avoid a
    /// spurious time-based trigger on a fresh database.
    pub(crate) has_checkpointed: AtomicBool,
    pub(crate) last_flush_time: RwLock<Instant>,
    pub(crate) last_checkpoint_lsn: RwLock<Lsn>,
    pub(crate) last_flush_lsn: RwLock<Lsn>,
    pub(crate) last_snapshot_time: RwLock<Option<SystemTime>>,
    pub(crate) last_checkpoint_error: RwLock<Option<String>>,
    pub(crate) last_snapshot_error: RwLock<Option<String>>,
    pub(crate) last_checkpoint_stats: RwLock<Option<CheckpointStats>>,
    pub(crate) state: Arc<RwLock<PersistenceState>>,
    pub(crate) fault_points: Arc<RwLock<HashSet<PersistenceFaultPoint>>>,
    pub(crate) outbox_frontier_provider: RwLock<Option<OutboxFrontierProvider>>,
    storage_callbacks: Arc<EventSubscriptions<StorageEvent>>,
    /// Latest published checkpoint watermark: MVCC snapshot timestamp plus
    /// WAL reclaim LSN. Written once per checkpoint completion, read by GC
    /// passes; a restart starts empty and self-heals via lazy manifest load
    /// in `GcCoordinator`.
    checkpoint_watermark: RwLock<(Option<Timestamp>, CommitLsn)>,
    /// Whether the restart self-heal manifest load has already been
    /// attempted for the currently empty watermark cell. The GC
    /// coordinator is rebuilt per pass, so this shared flag is what
    /// bounds disk manifest reads to one attempt per empty period;
    /// publishing a checkpoint clears it via
    /// [`Self::refresh_checkpoint_watermark`].
    watermark_load_attempted: AtomicBool,
    /// Bulk-load suspension reference count: while at least one bulk-load
    /// session is active, threshold/time-based checkpoint and flush triggers
    /// are suppressed so a large ingest does not pay a full-dataset flush per
    /// `checkpoint_threshold` window (amortized O(n²) total flush cost). The
    /// hard `max_wal_size` safety valve in
    /// [`PersistenceCoordinator::should_checkpoint`] stays active. Overlapping
    /// sessions each hold one reference; suppression persists until the last
    /// session exits. Entered/exited by
    /// [`crate::engine::graph_storage::bulk_load::BulkLoadSession`].
    bulk_load_sessions: AtomicUsize,
    /// Monotone sequence bumped on every bulk-session entry. Write
    /// admission keys its per-statement bulk verdict cache on this value:
    /// one COPY statement runs inside one session and commits in many
    /// pieces, so pieces after the first reuse the statement verdict.
    /// Overlapping sessions bump the sequence again, which only costs an
    /// extra full check, never a wrong verdict.
    bulk_session_seq: AtomicU64,
    /// End of the most recent bulk-load session (set when the last
    /// overlapping session exits). The idle maintenance driver suppresses
    /// dispatches for a multiple of its own period after this instant, so
    /// statement gaps inside a multi-statement import script do not trigger
    /// full-table maintenance. Write-path scheduling is unaffected and
    /// resumes on the first post-bulk write.
    last_bulk_exit: RwLock<Option<Instant>>,
    /// Failed retention/reclaim passes. Durability wins over disk space, so
    /// failures are logged instead of failing a checkpoint; this counter makes
    /// them observable without log scraping.
    reclaim_failures: AtomicU64,
}

impl PersistenceCoordinator {
    pub fn new(config: PersistenceConfig) -> StorageResult<Self> {
        std::fs::create_dir_all(&config.data_dir).map_err(|error| {
            StorageError::from(error).with_context(format!(
                "Failed to create data directory {}",
                config.data_dir.display()
            ))
        })?;
        std::fs::create_dir_all(&config.checkpoint_dir).map_err(|error| {
            StorageError::from(error).with_context(format!(
                "Failed to create checkpoint directory {}",
                config.checkpoint_dir.display()
            ))
        })?;

        let wal_manager = if config.enable_wal {
            std::fs::create_dir_all(&config.wal_dir).map_err(|error| {
                StorageError::from(error).with_context(format!(
                    "Failed to create WAL directory {}",
                    config.wal_dir.display()
                ))
            })?;
            let mut wal_cfg = WalConfig::default();
            if let Some(ref sp) = config.sync_policy {
                wal_cfg.sync_policy = *sp;
            }
            wal_cfg.buffer_size = config.wal_buffer_size;
            wal_cfg.flush_interval_ms = config.wal_flush_interval_ms;
            wal_cfg.enable_async_flush = config.wal_enable_async_flush;
            let mut wal_manager = WalManager::with_config(wal_cfg);
            wal_manager.open(&config.wal_dir, 0).map_err(|error| {
                error.with_context(format!(
                    "Failed to open WAL at {}",
                    config.wal_dir.display()
                ))
            })?;
            log::info!(
                "WAL opened at {} (async_flush={})",
                config.wal_dir.display(),
                wal_manager.is_async_enabled(),
            );
            Some(Arc::new(RwLock::new(wal_manager)))
        } else {
            None
        };

        // Open-time checkpoint cleanup and the manifest read share the
        // process-wide checkpoint lock with checkpoint execution: a second
        // checkpoint (or a background one outliving a dropped handle) must
        // not lose its temp tree to this cleanup mid-flight.
        let (manifest_manager, published_sequence) =
            crate::compression::with_checkpoint_dir_lock(&config.checkpoint_dir, || {
                Self::cleanup_temporary_checkpoints(&config.checkpoint_dir).map_err(|error| {
                    error.with_context(format!(
                        "Failed to clean up temporary checkpoints in {}",
                        config.checkpoint_dir.display()
                    ))
                })?;
                let manifest_dir = config.checkpoint_dir.join("manifests");
                let manifest_manager = CheckpointManifestManager::new(&manifest_dir);
                manifest_manager.init().map_err(|error| {
                    StorageError::db_error(format!("Failed to init manifest manager: {error}"))
                })?;
                let published_sequence = Self::latest_published_sequence(&manifest_manager)
                    .map_err(|error| {
                        error.with_context("Failed to read the latest published manifest")
                    })?;
                Self::cleanup_unpublished_checkpoints(&config.checkpoint_dir, published_sequence)
                    .map_err(|error| {
                    error.with_context(format!(
                        "Failed to clean up unpublished checkpoints in {}",
                        config.checkpoint_dir.display()
                    ))
                })?;
                Ok::<_, StorageError>((manifest_manager, published_sequence))
            })?;

        let mut checkpoint_manager =
            CheckpointManager::new(&config.wal_dir, &config.checkpoint_dir, None);
        checkpoint_manager.init().map_err(|e| {
            linkrs_core::StorageError::db_error(format!("Failed to init checkpoint manager: {}", e))
        })?;
        checkpoint_manager
            .adopt_published_sequence(published_sequence)
            .map_err(|error| {
                StorageError::db_error(format!(
                    "Failed to reconcile published checkpoints: {}",
                    error
                ))
            })?;

        if let Some(ref wal) = wal_manager {
            wal.read()
                .set_checkpoint_seq(checkpoint_manager.current_seq())
                .map_err(|error| {
                    error.with_context("Failed to publish the checkpoint sequence to the WAL")
                })?;
        }

        let snapshot_manager = if config.enable_snapshots {
            std::fs::create_dir_all(&config.snapshot_dir).map_err(|error| {
                StorageError::from(error).with_context(format!(
                    "Failed to create snapshot directory {}",
                    config.snapshot_dir.display()
                ))
            })?;
            let retention_policy = RetentionPolicy {
                max_snapshots: config.snapshot_retention_count.max(1),
                ..RetentionPolicy::default()
            };
            let manager = SnapshotManager::with_retention_policy(
                config.snapshot_dir.clone(),
                config.data_dir.join("snapshot_work"),
                retention_policy,
            )
            .map_err(|error| {
                error.with_context(format!(
                    "Failed to initialize snapshot manager at {}",
                    config.snapshot_dir.display()
                ))
            })?;
            // Seed the snapshot throttle clock from the latest durable
            // snapshot so the first checkpoint after an open does not
            // force an immediate whole-tree snapshot copy.
            let last_snapshot_time = manager.get_latest_snapshot().map(|info| {
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(info.created_at)
            });
            Some((Arc::new(manager), last_snapshot_time))
        } else {
            None
        };
        let (snapshot_manager, last_snapshot_time) = match snapshot_manager {
            Some((manager, last_snapshot_time)) => (Some(manager), last_snapshot_time),
            None => (None, None),
        };

        Ok(Self {
            config,
            wal_manager,
            checkpoint_manager: RwLock::new(checkpoint_manager),
            snapshot_manager,
            manifest_manager,
            last_checkpoint_time: RwLock::new(Instant::now()),
            has_checkpointed: AtomicBool::new(false),
            last_flush_time: RwLock::new(Instant::now()),
            last_checkpoint_lsn: RwLock::new(Lsn::ZERO),
            last_flush_lsn: RwLock::new(Lsn::ZERO),
            last_snapshot_time: RwLock::new(last_snapshot_time),
            last_checkpoint_error: RwLock::new(None),
            last_snapshot_error: RwLock::new(None),
            last_checkpoint_stats: RwLock::new(None),
            state: Arc::new(RwLock::new(PersistenceState::Idle)),
            fault_points: Arc::new(RwLock::new(HashSet::new())),
            outbox_frontier_provider: RwLock::new(None),
            storage_callbacks: Arc::new(EventSubscriptions::new()),
            checkpoint_watermark: RwLock::new((None, CommitLsn::ZERO)),
            watermark_load_attempted: AtomicBool::new(false),
            bulk_load_sessions: AtomicUsize::new(0),
            bulk_session_seq: AtomicU64::new(0),
            last_bulk_exit: RwLock::new(None),
            reclaim_failures: AtomicU64::new(0),
        })
    }

    /// Whether at least one bulk-load session is currently suspending
    /// threshold/time-based checkpoint and flush triggers.
    pub(crate) fn bulk_load_active(&self) -> bool {
        self.bulk_load_sessions.load(Ordering::Acquire) > 0
    }

    /// Register one bulk-load session: increments the suspension reference
    /// count so checkpoint/flush suppression stays engaged until the
    /// matching [`PersistenceCoordinator::exit_bulk_load`].
    pub(crate) fn enter_bulk_load(&self) {
        self.bulk_load_sessions.fetch_add(1, Ordering::AcqRel);
        self.bulk_session_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Sequence of the most recently entered bulk session; zero before
    /// the first session. Admission compares it against its cached
    /// verdict to tell pieces of one statement from a new statement.
    pub(crate) fn bulk_session_seq(&self) -> u64 {
        self.bulk_session_seq.load(Ordering::Acquire)
    }

    /// Unregister one bulk-load session: decrements the suspension reference
    /// count. Suppression lifts only when the count reaches zero.
    /// The gap-suppression clock starts only on the last exit; overlapping
    /// sessions keep the suspension engaged without refreshing the gap.
    pub(crate) fn exit_bulk_load(&self) {
        let previous = self.bulk_load_sessions.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "bulk-load session count underflow");
        if previous == 1 {
            *self.last_bulk_exit.write() = Some(Instant::now());
        }
    }

    /// Time since the last bulk-load session exited, if any session ever ran
    /// in this process lifetime. Restarts start with no history and no
    /// suppression.
    pub(crate) fn last_bulk_exit_elapsed(&self) -> Option<Duration> {
        self.last_bulk_exit.read().map(|at| at.elapsed())
    }

    /// Shared storage-event registry for the central `HookBus`.
    pub fn shared_storage_callbacks(&self) -> Arc<EventSubscriptions<StorageEvent>> {
        Arc::clone(&self.storage_callbacks)
    }

    /// Register a runtime observer for storage lifecycle events.
    pub fn register_storage_callback(&self, callback: StorageEventCallback) -> SubscriptionId {
        let id = self.storage_callbacks.add(callback);
        log::debug!(
            "registered storage callback (total={})",
            self.storage_callback_count()
        );
        id
    }

    /// Register a filtered observer invoked only when `filter` returns true.
    pub fn register_storage_callback_filtered(
        &self,
        callback: StorageEventCallback,
        filter: EventFilter<StorageEvent>,
    ) -> SubscriptionId {
        self.storage_callbacks.add_filtered(callback, Some(filter))
    }

    /// Remove a previously registered observer. Returns true if present.
    pub fn unregister_storage_callback(&self, id: SubscriptionId) -> bool {
        self.storage_callbacks.remove(id)
    }

    /// Number of registered storage observers.
    pub fn storage_callback_count(&self) -> usize {
        self.storage_callbacks.len()
    }

    fn emit_storage_event(&self, event: StorageEvent) {
        if self.storage_callbacks.is_empty() {
            return;
        }
        self.storage_callbacks.dispatch("storage", &event);
    }

    /// Notify observers that WAL was truncated (call after `WalManager::truncate`).
    pub fn notify_wal_truncated(&self, up_to_lsn: u64) {
        self.emit_storage_event(StorageEvent::WalTruncated { up_to_lsn });
    }

    /// Refresh entry for the checkpoint watermark (explicit setter).
    ///
    /// Called once by the checkpoint completion path after the manifest is
    /// published. In-memory only and infallible, so it can never fail the
    /// checkpoint it reports on. GC passes read the cell through
    /// [`Self::checkpoint_watermark`]; after a restart the cell starts empty
    /// and `GcCoordinator` self-heals with one lazy manifest load.
    pub(crate) fn refresh_checkpoint_watermark(&self, snapshot: Timestamp, reclaim_lsn: CommitLsn) {
        *self.checkpoint_watermark.write() = (Some(snapshot), reclaim_lsn);
        self.watermark_load_attempted
            .store(false, Ordering::Release);
    }

    /// Claim the single restart self-heal load slot for the empty
    /// watermark cell. Returns true exactly once per empty period.
    pub(crate) fn try_claim_watermark_load(&self) -> bool {
        !self.watermark_load_attempted.swap(true, Ordering::AcqRel)
    }

    /// Latest published checkpoint watermark, if any checkpoint completed in
    /// this process lifetime.
    pub(crate) fn checkpoint_watermark(&self) -> (Option<Timestamp>, CommitLsn) {
        *self.checkpoint_watermark.read()
    }

    /// Count a failed retention/reclaim pass. The error is still propagated
    /// to the caller so it can log the cause; this counter makes the failure
    /// visible to diagnostics.
    pub fn record_reclaim_failure(&self) {
        self.reclaim_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn reclaim_failures(&self) -> u64 {
        self.reclaim_failures.load(Ordering::Relaxed)
    }

    /// Notify observers that a GC pass reclaimed entries.
    pub fn notify_gc_run(&self, reclaimed_entries: u64) {
        self.emit_storage_event(StorageEvent::GcRun { reclaimed_entries });
    }

    /// Notify observers of a compaction lifecycle for a space.
    pub fn notify_compaction_started(&self, space_id: u64) {
        self.emit_storage_event(StorageEvent::CompactionStarted { space_id });
    }

    /// Notify observers that a compaction completed for a space.
    pub fn notify_compaction_completed(&self, space_id: u64, reclaimed_bytes: u64) {
        self.emit_storage_event(StorageEvent::CompactionCompleted {
            space_id,
            reclaimed_bytes,
        });
    }

    /// Enable a deterministic failure at a persistence boundary.
    #[cfg(test)]
    pub fn inject_failure(&self, point: PersistenceFaultPoint) {
        self.fault_points.write().insert(point);
    }

    pub(crate) fn fail_if_injected(&self, point: PersistenceFaultPoint) -> StorageResult<()> {
        if self.fault_points.read().contains(&point) {
            return Err(StorageError::io_error(format!(
                "injected persistence failure at {:?}",
                point
            )));
        }
        Ok(())
    }

    pub fn wal_manager(&self) -> Option<Arc<RwLock<WalManager>>> {
        self.wal_manager.clone()
    }

    pub(crate) fn set_index_barrier_registry(&mut self, registry: IndexBarrierRegistry) {
        if let Some(wal) = &self.wal_manager {
            wal.write().set_index_barrier_registry(registry);
        }
    }

    pub fn wal_dir(&self) -> PathBuf {
        self.config.wal_dir.clone()
    }

    pub fn checkpoint_dir(&self) -> PathBuf {
        self.config.checkpoint_dir.clone()
    }

    pub fn data_dir(&self) -> PathBuf {
        self.config.data_dir.clone()
    }

    pub(crate) fn enter_state(
        &self,
        state: PersistenceState,
    ) -> StorageResult<PersistenceStateGuard> {
        let mut current = self.state.write();
        if *current != PersistenceState::Idle {
            return Err(StorageError::invalid_operation(format!(
                "persistence operation is already active: {:?}",
                *current
            )));
        }
        *current = state;
        drop(current);
        Ok(PersistenceStateGuard {
            state: Arc::clone(&self.state),
        })
    }

    /// Non-blocking attempt to enter checkpoint state.
    pub(crate) fn try_enter_checkpoint(&self) -> StorageResult<PersistenceStateGuard> {
        let mut current = self.state.try_write().ok_or_else(|| {
            StorageError::invalid_operation(
                "persistence operation is already active (lock contention)".to_string(),
            )
        })?;
        if *current != PersistenceState::Idle {
            return Err(StorageError::invalid_operation(format!(
                "persistence operation is already active: {:?}",
                *current
            )));
        }
        *current = PersistenceState::Checkpointing;
        drop(current);
        Ok(PersistenceStateGuard {
            state: Arc::clone(&self.state),
        })
    }

    pub fn set_outbox_materialized_lsn_provider(&self, provider: OutboxFrontierProvider) {
        *self.outbox_frontier_provider.write() = Some(provider);
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;

    use crate::engine::config::PropertyGraphConfig;
    use linkrs_transaction::wal::SyncPolicy;

    #[test]
    fn test_persistence_config_default() {
        let config = PersistenceConfig::default();
        assert_eq!(config.data_dir, PathBuf::from("data"));
        assert_eq!(config.auto_flush_interval, Duration::from_secs(60));
    }

    #[test]
    fn storage_callbacks_dispatch_with_panic_isolation() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig::for_work_dir(temp_dir.path());
        let coordinator = PersistenceCoordinator::new(config).expect("coordinator");
        assert_eq!(coordinator.storage_callback_count(), 0);

        let received = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let probe = received.clone();
        coordinator.register_storage_callback(Arc::new(move |event| {
            if matches!(event, StorageEvent::GcRun { .. }) {
                probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        coordinator.register_storage_callback(Arc::new(|_| panic!("observer boom")));
        assert_eq!(coordinator.storage_callback_count(), 2);

        coordinator.notify_gc_run(7);
        assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn storage_filtered_subscription_and_unsubscribe() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig::for_work_dir(temp_dir.path());
        let coordinator = PersistenceCoordinator::new(config).expect("coordinator");
        assert_eq!(coordinator.storage_callback_count(), 0);

        let gc_hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let wal_hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gc_probe = gc_hits.clone();
        let wal_probe = wal_hits.clone();
        // Filtered: only GcRun passes.
        let filtered_id = coordinator.register_storage_callback_filtered(
            Arc::new(move |_| {
                gc_probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            Arc::new(|event| matches!(event, StorageEvent::GcRun { .. })),
        );
        let wal_id = coordinator.register_storage_callback(Arc::new(move |_| {
            wal_probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(coordinator.storage_callback_count(), 2);

        coordinator.notify_gc_run(3);
        coordinator.notify_wal_truncated(9);
        assert_eq!(gc_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Unfiltered observer receives both events.
        assert_eq!(wal_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        assert!(coordinator.unregister_storage_callback(filtered_id));
        assert!(!coordinator.unregister_storage_callback(filtered_id));
        assert_eq!(coordinator.storage_callback_count(), 1);
        coordinator.notify_gc_run(5);
        assert_eq!(gc_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(wal_hits.load(std::sync::atomic::Ordering::SeqCst), 3);

        assert!(coordinator.unregister_storage_callback(wal_id));
        assert_eq!(coordinator.storage_callback_count(), 0);
    }

    #[test]
    fn test_should_flush_and_checkpoint_track_lsn_progress() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            data_dir: temp_dir.path().join("data"),
            wal_dir: temp_dir.path().join("wal"),
            checkpoint_dir: temp_dir.path().join("checkpoint"),
            snapshot_dir: temp_dir.path().join("snapshots"),
            auto_flush_interval: Duration::from_secs(3600),
            auto_checkpoint_interval: Duration::from_secs(3600),
            checkpoint_threshold: 8,
            max_wal_size: 16,
            enable_snapshots: false,
            snapshot_interval: Duration::from_secs(3600),
            enable_wal: true,
            sync_policy: Some(SyncPolicy::EveryWrite),
            property_graph_config: PropertyGraphConfig::default(),
            ..Default::default()
        };

        let coordinator =
            PersistenceCoordinator::new(config).expect("Failed to create coordinator");
        assert!(!coordinator.should_flush());
        assert!(!coordinator.should_checkpoint());

        {
            let wal = coordinator.wal_manager().expect("WAL should be enabled");
            wal.write()
                .append_entry(
                    linkrs_core::wal::types::WalOpType::InsertVertex,
                    0 as linkrs_core::types::Timestamp,
                    &[],
                )
                .expect("test WAL append should succeed");
        }

        assert!(coordinator.should_flush());
        assert!(coordinator.should_checkpoint());

        coordinator.mark_checkpointed(Lsn::new(40));
        assert!(!coordinator.should_flush());
        assert!(!coordinator.should_checkpoint());
    }

    #[test]
    fn test_time_triggers_require_new_wal_bytes() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            data_dir: temp_dir.path().join("data"),
            wal_dir: temp_dir.path().join("wal"),
            checkpoint_dir: temp_dir.path().join("checkpoint"),
            snapshot_dir: temp_dir.path().join("snapshots"),
            auto_flush_interval: Duration::from_secs(3600),
            auto_checkpoint_interval: Duration::from_secs(3600),
            checkpoint_threshold: u64::MAX,
            max_wal_size: u64::MAX,
            enable_snapshots: false,
            snapshot_interval: Duration::from_secs(3600),
            enable_wal: true,
            sync_policy: Some(SyncPolicy::EveryWrite),
            property_graph_config: PropertyGraphConfig::default(),
            ..Default::default()
        };
        let coordinator =
            PersistenceCoordinator::new(config).expect("Failed to create coordinator");
        let append_entry = |coordinator: &PersistenceCoordinator| {
            let wal = coordinator.wal_manager().expect("WAL should be enabled");
            wal.write()
                .append_entry(
                    linkrs_core::wal::types::WalOpType::InsertVertex,
                    0 as linkrs_core::types::Timestamp,
                    &[],
                )
                .expect("test WAL append should succeed");
            let current = wal.read().current_lsn();
            current
        };
        let current = append_entry(&coordinator);
        coordinator.mark_checkpointed(current);
        // Backdate both baselines far past their intervals with zero new
        // WAL bytes: an idle database must not trigger either path.
        *coordinator.last_checkpoint_time.write() = Instant::now() - Duration::from_secs(7200);
        *coordinator.last_flush_time.write() = Instant::now() - Duration::from_secs(7200);
        assert!(!coordinator.should_checkpoint());
        assert!(!coordinator.should_flush());
        append_entry(&coordinator);
        assert!(coordinator.should_checkpoint());
        assert!(coordinator.should_flush());
    }

    #[test]
    fn test_mark_checkpointed_updates_wal_lsn() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            data_dir: temp_dir.path().join("data"),
            wal_dir: temp_dir.path().join("wal"),
            checkpoint_dir: temp_dir.path().join("checkpoint"),
            snapshot_dir: temp_dir.path().join("snapshots"),
            auto_flush_interval: Duration::from_secs(3600),
            auto_checkpoint_interval: Duration::from_secs(3600),
            checkpoint_threshold: 8,
            max_wal_size: 16,
            enable_snapshots: false,
            snapshot_interval: Duration::from_secs(3600),
            enable_wal: true,
            sync_policy: Some(SyncPolicy::EveryWrite),
            property_graph_config: PropertyGraphConfig::default(),
            ..Default::default()
        };

        let coordinator =
            PersistenceCoordinator::new(config).expect("Failed to create coordinator");

        let lsn_before;
        {
            let wal = coordinator.wal_manager().expect("WAL should be enabled");
            wal.write()
                .append_entry(
                    linkrs_core::wal::types::WalOpType::InsertVertex,
                    0 as linkrs_core::types::Timestamp,
                    &[],
                )
                .expect("test WAL append should succeed");
            lsn_before = wal.read().current_lsn();
        }

        coordinator.mark_checkpointed(Lsn::new(24));

        assert_eq!(
            coordinator
                .wal_manager()
                .expect("WAL should be enabled")
                .read()
                .current_lsn(),
            lsn_before
        );
        assert_eq!(*coordinator.last_checkpoint_lsn.read(), Lsn::new(24));
    }

    #[test]
    fn checkpoint_stats_report_the_manifest_safe_lsn() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: true,
            sync_policy: Some(SyncPolicy::EveryWrite),
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let coordinator = PersistenceCoordinator::new(config).expect("coordinator");

        let wal = coordinator.wal_manager().expect("WAL should be enabled");
        wal.read()
            .append_redo(linkrs_core::wal::types::WalOpType::Compact, 1, &())
            .expect("WAL entry should append");
        wal.read().sync().expect("WAL should be durable");
        let checkpoint_lsn = wal.read().durable_lsn();
        assert!(checkpoint_lsn > Lsn::ZERO);

        let snapshot_dir = temp_dir.path().join("outbox_snapshots");
        std::fs::create_dir_all(&snapshot_dir).expect("snapshot directory should exist");
        let snapshot_path = snapshot_dir.join("outbox_snapshot_0.sqlite");
        let snapshot_bytes = b"valid checksum fixture";
        std::fs::write(&snapshot_path, snapshot_bytes).expect("snapshot should be written");
        std::fs::write(
            snapshot_path.with_extension("checksum"),
            crc32fast::hash(snapshot_bytes).to_string(),
        )
        .expect("snapshot checksum should be written");

        let stats = coordinator
            .create_checkpoint(
                |temporary_dir, _| {
                    std::fs::write(temporary_dir.join("table.data"), b"data")?;
                    Ok(CheckpointData {
                        vertex_count: 1,
                        edge_count: 0,
                        data_size: 4,
                    })
                },
                1,
            )
            .expect("checkpoint should succeed");

        assert_eq!(stats.wal_truncated, 0);
        assert!(stats.wal_truncated < checkpoint_lsn.into());
    }

    #[test]
    fn wal_truncation_retains_previous_checkpoint_interval() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: true,
            sync_policy: Some(SyncPolicy::EveryWrite),
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let coordinator = PersistenceCoordinator::new(config).expect("coordinator");
        let wal = coordinator.wal_manager().expect("WAL should be enabled");
        let flush_checkpoint = |coordinator: &PersistenceCoordinator| {
            coordinator
                .create_checkpoint(
                    |temporary_dir, _| {
                        std::fs::write(temporary_dir.join("table.data"), b"data")?;
                        Ok(CheckpointData {
                            vertex_count: 1,
                            edge_count: 0,
                            data_size: 4,
                        })
                    },
                    1,
                )
                .expect("checkpoint should succeed")
        };
        wal.read()
            .append_redo(linkrs_core::wal::types::WalOpType::Compact, 1, &())
            .expect("append");
        wal.read().sync().expect("sync");
        let first_lsn = wal.read().durable_lsn();
        let first = flush_checkpoint(&coordinator);
        assert_eq!(first.wal_truncated, first_lsn.as_u64());
        wal.read()
            .append_redo(linkrs_core::wal::types::WalOpType::Compact, 2, &())
            .expect("append");
        wal.read().sync().expect("sync");
        let second = flush_checkpoint(&coordinator);
        assert_eq!(
            second.wal_truncated,
            first_lsn.as_u64(),
            "second checkpoint must retain WAL back to the first checkpoint for fallback replay"
        );
    }

    #[test]
    fn snapshot_uses_the_completed_checkpoint_as_its_only_source() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            data_dir: temp_dir.path().join("data"),
            wal_dir: temp_dir.path().join("wal"),
            checkpoint_dir: temp_dir.path().join("checkpoint"),
            snapshot_dir: temp_dir.path().join("snapshots"),
            auto_flush_interval: Duration::from_secs(3600),
            auto_checkpoint_interval: Duration::from_secs(3600),
            checkpoint_threshold: 8,
            max_wal_size: 16,
            enable_snapshots: true,
            snapshot_interval: Duration::ZERO,
            enable_wal: false,
            sync_policy: None,
            property_graph_config: PropertyGraphConfig::default(),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("Failed to create main data dir");
        std::fs::write(config.data_dir.join("stale.txt"), b"stale")
            .expect("Failed to write stale main data");

        let snapshots_dir = config.snapshot_dir.clone();
        let coordinator =
            PersistenceCoordinator::new(config).expect("Failed to create coordinator");
        let stats = coordinator
            .create_checkpoint(
                |checkpoint_dir, _| {
                    let checkpoint_data = checkpoint_dir.join("data");
                    std::fs::create_dir_all(&checkpoint_data)?;
                    std::fs::write(checkpoint_data.join("fresh.txt"), b"fresh")?;
                    Ok(CheckpointData {
                        vertex_count: 1,
                        edge_count: 1,
                        data_size: 5,
                    })
                },
                7,
            )
            .expect("Failed to create checkpoint");

        // Snapshot copying is a separate post-quiesce step; the durable
        // checkpoint itself reports no snapshot.
        assert!(!stats.snapshot_created);
        let checkpoint_path = coordinator
            .checkpoint_dir()
            .join(format!("checkpoint_{}", stats.checkpoint_id));
        assert!(coordinator.create_snapshot_for_checkpoint(
            stats.checkpoint_id,
            &checkpoint_path,
            1,
            1,
            linkrs_transaction::wal::Lsn::ZERO,
        ));
        let snapshot_dir = snapshots_dir.join(format!("snapshot_{:010}", stats.checkpoint_id));
        assert_eq!(
            std::fs::read(snapshot_dir.join("data/fresh.txt"))
                .expect("Snapshot should contain checkpoint data"),
            b"fresh"
        );
        assert!(!snapshot_dir.join("stale.txt").exists());
        assert!(snapshot_dir.join("checkpoint.meta").exists());

        let info = coordinator
            .snapshot_manager
            .as_ref()
            .and_then(|manager| manager.get_snapshot(stats.checkpoint_id))
            .expect("Snapshot metadata should exist");
        assert_eq!(info.checkpoint_seq, stats.checkpoint_id);
        assert_eq!(info.wal_lsn, 0);
        assert_eq!(info.vertex_count, 1);
        assert_eq!(info.edge_count, 1);
    }

    #[test]
    fn failed_checkpoint_is_not_published_and_state_returns_to_idle() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let checkpoint_dir = config.checkpoint_dir.clone();
        let coordinator =
            PersistenceCoordinator::new(config.clone()).expect("Failed to create coordinator");

        let result = coordinator.create_checkpoint(
            |temporary_dir, _| {
                std::fs::write(temporary_dir.join("partial.data"), b"partial")?;
                Err(StorageError::db_error("injected flush failure"))
            },
            11,
        );

        assert!(result.is_err());
        assert_eq!(*coordinator.state.read(), PersistenceState::Idle);
        assert_eq!(coordinator.checkpoint_manager.read().current_seq(), 0);
        assert!(!checkpoint_dir.join("checkpoint_1").exists());
        assert!(checkpoint_dir.join("checkpoint_1.tmp").exists());

        drop(coordinator);
        let reopened = PersistenceCoordinator::new(config).expect("Failed to reopen coordinator");
        assert!(!checkpoint_dir.join("checkpoint_1.tmp").exists());
        assert_eq!(reopened.checkpoint_manager.read().current_seq(), 0);
    }

    #[test]
    fn published_checkpoint_manifest_detects_file_corruption() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let checkpoint_dir = config.checkpoint_dir.clone();
        let coordinator =
            PersistenceCoordinator::new(config).expect("Failed to create coordinator");
        coordinator
            .create_checkpoint(
                |temporary_dir, _| {
                    let data_dir = temporary_dir.join("data");
                    std::fs::create_dir(&data_dir)?;
                    std::fs::write(data_dir.join("table.data"), b"valid")?;
                    Ok(CheckpointData {
                        vertex_count: 1,
                        edge_count: 0,
                        data_size: 5,
                    })
                },
                12,
            )
            .expect("Checkpoint should be published");

        std::fs::write(
            checkpoint_dir.join("checkpoint_1/data/table.data"),
            b"corrupt",
        )
        .expect("Failed to corrupt checkpoint file");
        let result = coordinator.load_latest_checkpoint(|_| Ok(()));
        assert!(result.is_err());
    }

    #[test]
    fn startup_removes_checkpoint_directories_without_a_published_manifest() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        std::fs::create_dir_all(config.checkpoint_dir.join("checkpoint_7.tmp"))
            .expect("Failed to create temporary checkpoint");
        std::fs::create_dir_all(config.checkpoint_dir.join("checkpoint_6"))
            .expect("Failed to create unpublished checkpoint placeholder");

        let _coordinator =
            PersistenceCoordinator::new(config.clone()).expect("Failed to create coordinator");

        assert!(!config.checkpoint_dir.join("checkpoint_7.tmp").exists());
        assert!(!config.checkpoint_dir.join("checkpoint_6").exists());
    }

    #[test]
    fn checkpoint_retention_keeps_the_latest_published_point() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            checkpoint_retention_count: usize::MAX,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let coordinator = PersistenceCoordinator::new(config.clone()).expect("coordinator");
        for sequence in 1..=3 {
            coordinator
                .create_checkpoint(
                    |temporary_dir, _| {
                        std::fs::write(
                            temporary_dir.join("table.data"),
                            sequence.to_string().as_bytes(),
                        )?;
                        Ok(CheckpointData {
                            vertex_count: sequence,
                            edge_count: 0,
                            data_size: 1,
                        })
                    },
                    sequence,
                )
                .expect("checkpoint should publish");
        }
        assert_eq!(coordinator.cleanup_old_checkpoints(1).expect("cleanup"), 2);
        assert!(!config.checkpoint_dir.join("checkpoint_1").exists());
        assert!(!config.checkpoint_dir.join("checkpoint_2").exists());
        assert!(config.checkpoint_dir.join("checkpoint_3").exists());
        assert_eq!(coordinator.diagnostics().reclaim_failures, 0);
        coordinator.record_reclaim_failure();
        assert_eq!(coordinator.diagnostics().reclaim_failures, 1);
    }

    #[test]
    fn checkpoint_retention_keeps_latest() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            checkpoint_retention_count: usize::MAX,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let coordinator = PersistenceCoordinator::new(config.clone()).expect("coordinator");
        for sequence in 1..=3 {
            coordinator
                .create_checkpoint(
                    |temporary_dir, _| {
                        std::fs::write(temporary_dir.join("table.data"), b"data")?;
                        Ok(CheckpointData {
                            vertex_count: sequence,
                            edge_count: 0,
                            data_size: 4,
                        })
                    },
                    sequence,
                )
                .expect("checkpoint should publish");
        }

        assert_eq!(coordinator.cleanup_old_checkpoints(1).expect("cleanup"), 2);
        assert!(config.checkpoint_dir.join("checkpoint_3").exists());
    }

    #[test]
    fn completed_checkpoints_apply_retention_limit() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let config = PersistenceConfig {
            enable_snapshots: false,
            enable_wal: false,
            ..PersistenceConfig::for_work_dir(temp_dir.path())
        };
        let coordinator = PersistenceCoordinator::new(config.clone()).expect("coordinator");
        for sequence in 1..=4 {
            coordinator
                .create_checkpoint(
                    |temporary_dir, _| {
                        std::fs::write(temporary_dir.join("table.data"), b"data")?;
                        Ok(CheckpointData {
                            vertex_count: sequence,
                            edge_count: 0,
                            data_size: 4,
                        })
                    },
                    sequence,
                )
                .expect("checkpoint should publish");
        }

        // Retention is a post-publish step the graph layer drives after
        // releasing its write quiesce.
        coordinator.finish_checkpoint_retention();
        assert!(!config.checkpoint_dir.join("checkpoint_1").exists());
        assert!(!config.checkpoint_dir.join("checkpoint_2").exists());
        assert!(config.checkpoint_dir.join("checkpoint_3").exists());
        assert!(config.checkpoint_dir.join("checkpoint_4").exists());
    }

    #[test]
    fn unpublished_cleanup_preserves_trees_when_no_manifest_validates() {
        // Sequence zero with manifest files present means every
        // manifest failed validation, not that nothing published.
        // Cleanup must preserve the trees so recovery can fall back
        // to them; with a real published sequence it removes only
        // the unpublished tail above it.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let checkpoint_dir = temp_dir.path().join("checkpoint");
        std::fs::create_dir_all(checkpoint_dir.join("manifests")).unwrap();
        std::fs::write(
            checkpoint_dir
                .join("manifests")
                .join("manifest_00000000000000000003.postcard"),
            b"not a valid manifest",
        )
        .unwrap();
        for seq in [1u64, 3] {
            let dir = checkpoint_dir.join(format!("checkpoint_{seq}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("table.data"), b"data").unwrap();
        }
        PersistenceCoordinator::cleanup_unpublished_checkpoints(&checkpoint_dir, 0)
            .expect("cleanup with no valid manifest");
        assert!(checkpoint_dir.join("checkpoint_1").exists());
        assert!(checkpoint_dir.join("checkpoint_3").exists());
        PersistenceCoordinator::cleanup_unpublished_checkpoints(&checkpoint_dir, 1)
            .expect("cleanup above published sequence");
        assert!(checkpoint_dir.join("checkpoint_1").exists());
        assert!(!checkpoint_dir.join("checkpoint_3").exists());
    }

    #[test]
    fn every_checkpoint_crash_boundary_recovers_without_publishing_partial_state() {
        let fault_points = [
            PersistenceFaultPoint::CheckpointRedoBefore,
            PersistenceFaultPoint::CheckpointIntentMid,
            PersistenceFaultPoint::CheckpointCommitMid,
            PersistenceFaultPoint::CheckpointFsyncAfter,
            PersistenceFaultPoint::CheckpointVisibilityPublish,
        ];
        for point in fault_points {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let config = PersistenceConfig {
                enable_snapshots: false,
                enable_wal: false,
                ..PersistenceConfig::for_work_dir(temp_dir.path())
            };
            let coordinator = PersistenceCoordinator::new(config.clone()).expect("coordinator");
            coordinator.inject_failure(point);
            let result = coordinator.create_checkpoint(
                |temporary_dir, _| {
                    std::fs::write(temporary_dir.join("table.data"), b"data")?;
                    Ok(CheckpointData {
                        vertex_count: 1,
                        edge_count: 0,
                        data_size: 4,
                    })
                },
                1,
            );
            assert!(result.is_err(), "fault point {point:?} should fail");
            assert_eq!(*coordinator.state.read(), PersistenceState::Idle);
            assert!(coordinator.diagnostics().last_checkpoint_error.is_some());
            assert!(
                coordinator
                    .manifest_manager
                    .load_latest()
                    .expect("manifest lookup should succeed")
                    .is_none(),
                "fault point {point:?} must not publish a checkpoint"
            );
            drop(coordinator);

            let recovered = PersistenceCoordinator::new(config.clone())
                .expect("recovery should discard unpublished checkpoint state");
            assert!(
                !config.checkpoint_dir.join("checkpoint_1").exists(),
                "recovery should remove the unpublished checkpoint for {point:?}"
            );
            recovered
                .create_checkpoint(
                    |temporary_dir, _| {
                        std::fs::write(temporary_dir.join("table.data"), b"data")?;
                        Ok(CheckpointData {
                            vertex_count: 1,
                            edge_count: 0,
                            data_size: 4,
                        })
                    },
                    2,
                )
                .expect("a checkpoint should succeed after recovery");
            assert!(
                recovered
                    .manifest_manager
                    .load_latest()
                    .expect("manifest lookup should succeed")
                    .is_some(),
                "recovered checkpoint should be visible for {point:?}"
            );
        }
    }
}
