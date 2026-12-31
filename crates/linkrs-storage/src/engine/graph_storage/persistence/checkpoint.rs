//! Checkpoint creation, snapshot diagnostics and auto-flush thresholds.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};

use crate::engine::graph_storage::context::{CheckpointQuiesceGuard, CheckpointTableLists};

use crate::engine::paths::StoragePaths;
use crate::engine::persistence_coordinator::{
    CheckpointData, CheckpointInfo, CheckpointStats, PersistenceCoordinator, PersistenceState,
};
use linkrs_core::types::{CompactConfig, CompactTarget, Timestamp};
use linkrs_core::{StorageError, StorageResult};
use linkrs_transaction::wal::Lsn;

use super::GraphStorageContext;

/// Quiesce for one checkpoint, allocating its timestamp inside the
/// pause on unbound contexts. Bound contexts reuse their operation
/// lease timestamp, which the shard leases and gate drain settle
/// before the flush. On failure the caller aborts nothing: bound
/// allocation is aborted here, unbound allocation was aborted inside
/// the quiesce before returning.
fn begin_checkpoint_quiesce(
    ctx: &GraphStorageContext,
) -> StorageResult<(Timestamp, CheckpointQuiesceGuard)> {
    if ctx.operation_context().is_some() {
        let ts = ctx.get_write_timestamp()?;
        match ctx.quiesce_for_checkpoint(ts) {
            Ok(guard) => Ok((ts, guard)),
            Err(error) => {
                ctx.abort_write_timestamp(ts);
                Err(error)
            }
        }
    } else {
        ctx.quiesce_for_checkpoint_allocating()
    }
}

/// Complete a checkpoint guard after the coordinator returned, waking
/// any queued checkpoint or save.
fn complete_checkpoint_guard(slot: &Arc<Mutex<Option<CheckpointQuiesceGuard>>>) {
    let mut held = slot.lock();
    if let Some(mut guard) = held.take() {
        guard.complete();
    }
}

/// Wait until no persistence operation is active before quiescing.
/// The synchronous path takes its pause before entering the coordinator
/// state machine, while the scheduler path enters the state first; this
/// pre-wait keeps that acquisition order from failing both sides.
fn wait_for_persistence_idle(ctx: &GraphStorageContext) -> StorageResult<()> {
    let Some(persistence) = ctx.persistence().as_ref() else {
        return Ok(());
    };
    let timeout = persistence
        .read()
        .config
        .property_graph_config
        .resources
        .operation_timeout
        .max(Duration::from_secs(1));
    let deadline = Instant::now() + timeout;
    loop {
        let state = *persistence.read().state.read();
        if state == PersistenceState::Idle {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(StorageError::invalid_operation(format!(
                "persistence operation is already active: {state:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Background maintenance and version folding that used to run inside
/// the flush — and therefore inside the write stall. Runs before
/// quiesce; failures follow the previous in-flush semantics (warn only
/// for maintenance), never fail the checkpoint.
fn pre_checkpoint_maintenance(ctx: &GraphStorageContext) {
    match ctx.trigger_background_maintenance() {
        Ok(_) => {
            if let Some(stats) = ctx.get_freeze_stats() {
                if stats.freeze_count > 0 {
                    log::info!(
                        "Pre-flush freeze: {} edges frozen in {} operations",
                        stats.total_frozen_edges,
                        stats.freeze_count
                    );
                }
            }
        }
        Err(error) => log::warn!("Pre-flush freeze failed: {error}"),
    }
    if let Err(error) = ctx.fold_vertex_version_chains_for_checkpoint() {
        log::warn!("Pre-flush vertex fold failed: {error}");
    }
}

/// Snapshot copy and retention for a published checkpoint, executed by
/// the graph layer after the write quiesce is released so neither cost
/// extends the stall.
fn finish_checkpoint_post_publish(
    persistence: &Arc<RwLock<PersistenceCoordinator>>,
    stats: &mut CheckpointStats,
) {
    let checkpoint_dir = persistence
        .read()
        .config
        .checkpoint_dir
        .join(format!("checkpoint_{}", stats.checkpoint_seq));
    let snapshot_created = persistence.read().create_snapshot_for_checkpoint(
        stats.checkpoint_seq,
        &checkpoint_dir,
        stats.vertex_count,
        stats.edge_count,
        Lsn::new(stats.wal_truncated),
    );
    if snapshot_created {
        stats.snapshot_created = true;
        *persistence.read().last_checkpoint_stats.write() = Some(stats.clone());
    }
    persistence.read().finish_checkpoint_retention();
}

/// Zero-dirty checkpoint short-circuit: when no write or maintenance
/// progress landed since the last completed flush and the latest
/// published manifest covers the durable WAL frontier, publishing a new
/// snapshot would only re-walk and re-sync the same tree. Returns the
/// skip stats to report instead of running the publish flow.
fn zero_dirty_checkpoint_skip(
    ctx: &GraphStorageContext,
    persistence: &Arc<parking_lot::RwLock<crate::engine::persistence_coordinator::PersistenceCoordinator>>,
    reason: linkrs_metrics::CheckpointTriggerReason,
    started: std::time::Instant,
) -> Option<CheckpointStats> {
    if !ctx.checkpoint_data_clean() {
        return None;
    }
    let seq = persistence.read().published_checkpoint_seq_covering_wal()?;
    log::info!("Checkpoint skipped (zero-dirty since last flush): seq={seq}");
    Some(CheckpointStats {
        checkpoint_id: seq,
        data_flushed: 0,
        wal_truncated: 0,
        duration: started.elapsed(),
        snapshot_created: false,
        checkpoint_seq: seq,
        data_files_created: 0,
        bytes_flushed: 0,
        wal_files_truncated: 0,
        trigger_reason: reason,
        vertex_count: 0,
        edge_count: 0,
        snapshot_timestamp: ctx.version_manager().write_timestamp(),
    })
}

pub(crate) fn create_checkpoint(
    ctx: &GraphStorageContext,
) -> StorageResult<Option<CheckpointStats>> {
    create_checkpoint_with_reason(ctx, linkrs_metrics::CheckpointTriggerReason::Explicit)
}

pub(crate) fn create_checkpoint_with_reason(
    ctx: &GraphStorageContext,
    reason: linkrs_metrics::CheckpointTriggerReason,
) -> StorageResult<Option<CheckpointStats>> {
    let persistence = match ctx.persistence().as_ref() {
        Some(p) => p,
        None => return Ok(None),
    };

    let started = std::time::Instant::now();
    if let Some(stats) = zero_dirty_checkpoint_skip(ctx, persistence, reason, started) {
        return Ok(Some(stats));
    }
    let graph = ctx.clone();
    if let Some(mgr) = ctx.stats_manager().cloned() {
        let age = persistence.read().last_checkpoint_time.read().elapsed();
        mgr.record_checkpoint_trigger(reason, age);
    }

    // Dirt generations captured before the flush: the success path
    // forgets only dirt at or before these generations.
    let tracking_snapshot = ctx.checkpoint_tracking_snapshot();
    if let Err(error) = wait_for_persistence_idle(ctx) {
        if let Some(mgr) = ctx.stats_manager().cloned() {
            mgr.record_checkpoint_failure();
        }
        return Err(error);
    }
    pre_checkpoint_maintenance(ctx);
    // Freeze: pause plus drain settles every in-flight write older
    // than the checkpoint timestamp (allocated inside the pause on
    // unbound contexts), then the frozen table inventory gets its
    // write fences. The payload releases the pause once its
    // frozen-state files land; writers resume per table as fences
    // clear during the flush.
    let (ts, quiesce) = match begin_checkpoint_quiesce(ctx) {
        Ok(pair) => pair,
        Err(error) => {
            if let Some(mgr) = ctx.stats_manager().cloned() {
                mgr.record_checkpoint_failure();
            }
            return Err(error);
        }
    };
    let lists = ctx.checkpoint_table_lists();
    ctx.install_checkpoint_fences(&lists);
    let slot = Arc::new(Mutex::new(Some(quiesce)));
    let payload_slot = slot.clone();
    let result = persistence.read().create_checkpoint_with_reason(
        |checkpoint_dir, timestamp| {
            write_checkpoint_payload(&graph, checkpoint_dir, timestamp, &lists, &payload_slot)
        },
        ts,
        reason,
    );
    ctx.clear_checkpoint_fences(&lists);
    complete_checkpoint_guard(&slot);

    let stats = match result {
        Ok(mut stats) => {
            // The checkpoint is already published; a failure to publish
            // its own timestamp must not turn the durable checkpoint
            // into a reported failure. Abort the slot and warn instead.
            if let Err(error) = ctx.commit_write_timestamp_ordered(ts) {
                log::warn!(
                    "checkpoint {} published but its timestamp {ts} failed to publish: {error}",
                    stats.checkpoint_seq
                );
                ctx.abort_write_timestamp(ts);
            } else {
                ctx.note_data_flush_completed(ts);
            }
            // The published snapshot now anchors every table: later
            // checkpoints may carry over tables untouched since here.
            ctx.clear_checkpoint_tracking(&tracking_snapshot);
            ctx.clear_live_flush_pending_marks();
            finish_checkpoint_post_publish(persistence, &mut stats);
            if let Some(mgr) = ctx.stats_manager().cloned() {
                mgr.record_checkpoint_success(
                    stats.duration,
                    stats.bytes_flushed,
                    stats.wal_files_truncated as u64,
                );
            }
            stats
        }
        Err(error) => {
            ctx.abort_write_timestamp(ts);
            if let Some(mgr) = ctx.stats_manager().cloned() {
                mgr.record_checkpoint_failure();
            }
            return Err(error);
        }
    };

    Ok(Some(stats))
}

pub(crate) fn create_checkpoint_with_guard(
    ctx: &GraphStorageContext,
    guard: crate::engine::persistence_coordinator::PersistenceStateGuard,
    reason: linkrs_metrics::CheckpointTriggerReason,
) -> StorageResult<Option<CheckpointStats>> {
    let persistence = match ctx.persistence().as_ref() {
        Some(p) => p.clone(),
        None => return Ok(None),
    };
    let started = std::time::Instant::now();
    if let Some(stats) = zero_dirty_checkpoint_skip(ctx, &persistence, reason, started) {
        return Ok(Some(stats));
    }
    let graph = ctx.clone();
    let tracking_snapshot = ctx.checkpoint_tracking_snapshot();
    pre_checkpoint_maintenance(ctx);
    let (ts, quiesce) = begin_checkpoint_quiesce(ctx)?;
    let lists = ctx.checkpoint_table_lists();
    ctx.install_checkpoint_fences(&lists);
    let slot = Arc::new(Mutex::new(Some(quiesce)));
    let payload_slot = slot.clone();
    let result = persistence.read().create_checkpoint_with_guard(
        guard,
        |checkpoint_dir, timestamp| {
            write_checkpoint_payload(&graph, checkpoint_dir, timestamp, &lists, &payload_slot)
        },
        ts,
        reason,
    );
    ctx.clear_checkpoint_fences(&lists);
    complete_checkpoint_guard(&slot);
    match result {
        Ok(mut stats) => {
            if let Err(error) = ctx.commit_write_timestamp_ordered(ts) {
                log::warn!(
                    "checkpoint {} published but its timestamp {ts} failed to publish: {error}",
                    stats.checkpoint_seq
                );
                ctx.abort_write_timestamp(ts);
            } else {
                ctx.note_data_flush_completed(ts);
            }
            ctx.clear_checkpoint_tracking(&tracking_snapshot);
            ctx.clear_live_flush_pending_marks();
            finish_checkpoint_post_publish(&persistence, &mut stats);
            crate::engine::allocator::release_free_pages();
            Ok(Some(stats))
        }
        Err(error) => {
            ctx.abort_write_timestamp(ts);
            Err(error)
        }
    }
}

/// Shared payload collector for the checkpoint variants; persists schema,
/// index metadata, migration history and table data into the checkpoint dir.
///
/// Runs in two phases: the frozen-state files (schema, index metadata,
/// migration history, user storage, statistics) land under the write
/// pause, then the checkpoint timestamp settles and the pause releases
/// early — writers resume under the per-table fences while the table
/// flush serializes the frozen state.
fn write_checkpoint_payload(
    graph: &GraphStorageContext,
    checkpoint_dir: &Path,
    timestamp: Timestamp,
    lists: &CheckpointTableLists,
    slot: &Arc<Mutex<Option<CheckpointQuiesceGuard>>>,
) -> StorageResult<CheckpointData> {
    let checkpoint_paths = StoragePaths::new(checkpoint_dir);
    std::fs::create_dir_all(checkpoint_paths.schema_dir())?;
    graph
        .schema_manager()
        .set_serial_next(super::super::serial::serial_next_snapshot(graph));
    graph
        .schema_manager()
        .save_schema(&checkpoint_paths.schema_file())?;
    std::fs::create_dir_all(checkpoint_paths.index_meta_dir())?;
    graph
        .index_metadata_manager()
        .save_indexes(&checkpoint_paths.index_meta_file())?;
    // Persist migration history alongside schema.
    let migration_file = checkpoint_paths.migration_history_file();
    if let Some(parent) = migration_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    graph
        .migration_history()
        .read()
        .save_to_file(&migration_file)?;

    let data_dir = StoragePaths::new(checkpoint_dir).data_dir();
    std::fs::create_dir_all(&data_dir)?;

    graph.user_storage().save_to_dir(&data_dir)?;

    // Statistics are part of the frozen snapshot: count before the
    // early release lets post-snapshot writes inflate them.
    let vertex_count = graph.total_vertex_count() as u64;
    let edge_count = graph.total_edge_count() as u64;

    // Settle the checkpoint timestamp while the pause still excludes
    // newer writers, then release early: writers resume subject to
    // the per-table fences installed at freeze time.
    if let Err(error) = graph.commit_write_timestamp_ordered(timestamp) {
        log::warn!("checkpoint timestamp {timestamp} failed to settle before release: {error}");
    }
    {
        let mut held = slot.lock();
        if let Some(mut guard) = held.take() {
            guard.release_early();
        }
    }

    graph.flush_tables_to_checkpoint(&data_dir, lists)?;

    // The coordinator overwrites this with the byte total from its
    // collection pass, which walks the finished tree once.
    Ok(CheckpointData {
        vertex_count,
        edge_count,
        data_size: 0,
    })
}

pub(crate) fn verify_snapshot(ctx: &GraphStorageContext, snapshot_id: u64) -> StorageResult<bool> {
    let persistence = ctx
        .persistence()
        .as_ref()
        .ok_or_else(|| StorageError::not_supported("Snapshots are not available"))?;

    persistence.read().verify_snapshot(snapshot_id)
}

pub(crate) fn cleanup_snapshots(ctx: &GraphStorageContext) -> StorageResult<usize> {
    let persistence = ctx
        .persistence()
        .as_ref()
        .ok_or_else(|| StorageError::not_supported("Snapshots are not available"))?;

    persistence.read().cleanup_old_snapshots()
}

pub(crate) fn snapshot_stats(ctx: &GraphStorageContext) -> crate::SnapshotStats {
    ctx.persistence()
        .as_ref()
        .map(|persistence| persistence.read().snapshot_stats())
        .unwrap_or_default()
}

pub(crate) fn persistence_diagnostics(
    ctx: &GraphStorageContext,
) -> Option<crate::PersistenceDiagnostics> {
    // Ensure checkpoint scheduler state is observable via diagnostics;
    // this wires CheckpointScheduler::pending/is_running and
    // PersistenceCoordinator::checkpoint_diagnostics into the main path.
    let _checkpoint_diag = ctx.checkpoint_diagnostics();
    let _scheduler_running = ctx.is_checkpoint_scheduler_running();
    ctx.persistence().as_ref().map(|persistence| {
        let mut diagnostics = persistence.read().diagnostics();
        let catalog = ctx.data_store().lock_metrics();
        diagnostics.catalog_lock_acquisitions = catalog.acquisitions;
        diagnostics.catalog_lock_wait_nanos = catalog.wait_nanos;
        diagnostics.catalog_lock_hold_nanos = catalog.hold_nanos;
        diagnostics.catalog_lock_contentions = catalog.contended;
        diagnostics.catalog_lock_by_operation =
            crate::engine::data_store::CatalogLockOperation::all()
                .into_iter()
                .enumerate()
                .map(|(index, operation)| {
                    let metric = catalog.by_operation[index];
                    crate::engine::persistence_coordinator::CatalogLockDiagnostic {
                        operation: operation.name().to_string(),
                        acquisitions: metric.acquisitions,
                        wait_nanos: metric.wait_nanos,
                        hold_nanos: metric.hold_nanos,
                        contentions: metric.contended,
                    }
                })
                .collect();
        let table_locks = ctx.data_store().table_lock_metrics();
        diagnostics.table_lock_read_acquisitions = table_locks.read_acquisitions;
        diagnostics.table_lock_read_wait_nanos = table_locks.read_wait_nanos;
        diagnostics.table_lock_read_contentions = table_locks.read_contended;
        diagnostics.table_lock_write_acquisitions = table_locks.write_acquisitions;
        diagnostics.table_lock_write_wait_nanos = table_locks.write_wait_nanos;
        diagnostics.table_lock_write_contentions = table_locks.write_contended;
        diagnostics
    })
}

pub(crate) fn load_latest_checkpoint(
    ctx: &GraphStorageContext,
) -> StorageResult<Option<CheckpointInfo>> {
    let persistence = match &ctx.persistence() {
        Some(p) => p,
        None => return Ok(None),
    };

    let graph = ctx.clone();
    let user_storage = ctx.user_storage().clone();

    persistence
        .read()
        .load_latest_checkpoint(|checkpoint_dir| {
            graph.restore_from_checkpoint(checkpoint_dir)?;
            user_storage.load_from_dir(StoragePaths::new(checkpoint_dir).data_dir())
        })
        .map(|result| {
            if let Some(ref info) = result {
                persistence.read().mark_checkpointed(info.lsn);
            }
            result
        })
}

pub(crate) fn should_flush(ctx: &GraphStorageContext) -> bool {
    if let Some(persistence) = ctx.persistence().as_ref() {
        persistence.read().should_flush()
    } else {
        false
    }
}

pub(crate) fn should_checkpoint(ctx: &GraphStorageContext) -> bool {
    if let Some(persistence) = ctx.persistence().as_ref() {
        persistence.read().should_checkpoint()
    } else {
        false
    }
}

pub(crate) fn auto_flush_if_needed(ctx: &GraphStorageContext) -> StorageResult<bool> {
    if should_flush(ctx) {
        super::flush(ctx)?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn auto_checkpoint_if_needed(
    ctx: &GraphStorageContext,
) -> StorageResult<Option<CheckpointStats>> {
    if !should_checkpoint(ctx) {
        return Ok(None);
    }
    let persistence = match ctx.persistence().as_ref() {
        Some(p) => p.clone(),
        None => return Ok(None),
    };
    let config = persistence.read().config.clone();
    if config.async_checkpoint_enabled {
        let wal_bytes = {
            let coord = persistence.read();
            let lsn = *coord.last_checkpoint_lsn.read();
            coord.wal_bytes_since(lsn)
        };
        if wal_bytes >= config.max_wal_size {
            // Hard limit: fallback to synchronous checkpoint to prevent WAL explosion
            let stats = create_checkpoint(ctx)?;
            return Ok(stats);
        }
        let reason = persistence
            .read()
            .checkpoint_trigger_reason()
            .unwrap_or(linkrs_metrics::CheckpointTriggerReason::Explicit);
        ctx.request_async_checkpoint(reason);
        return Ok(None);
    }
    let stats = create_checkpoint(ctx)?;
    Ok(stats)
}

pub(crate) fn compact_transactional(
    ctx: &GraphStorageContext,
    config: &CompactConfig,
) -> StorageResult<()> {
    let persistence = ctx.persistence().as_ref().ok_or_else(|| {
        StorageError::db_error("Persistence not available for transactional compaction".to_string())
    })?;

    let version_manager = ctx.version_manager().as_ref();

    let timestamp = version_manager.acquire_insert_timestamp().map_err(|e| {
        StorageError::db_error(format!("Failed to acquire compaction timestamp: {}", e))
    })?;

    // Transactional compaction is global across spaces, so observers see the
    // global-compaction sentinel space id.
    persistence
        .read()
        .notify_compaction_started(crate::engine::storage_events::GLOBAL_COMPACTION_SPACE_ID);

    let before_stats = ctx.get_compact_stats();
    let result = {
        log::info!(
            "Starting transactional compaction: enable_structure_compaction={}, size={}/{}",
            config.enable_structure_compaction,
            before_stats.used_size,
            before_stats.total_size
        );

        {
            let coordinator = persistence.read();
            let wal_mgr = coordinator.wal_manager();
            let wal_guard = wal_mgr
                .as_ref()
                .ok_or_else(|| StorageError::db_error("WAL not enabled".to_string()))?
                .read();

            wal_guard
                .append_entry(linkrs_core::wal::types::WalOpType::Compact, timestamp, &[])
                .map_err(|e| {
                    StorageError::wal_error(format!("Failed to append compact WAL: {}", e))
                })?;
        }

        ctx.compact(config, timestamp)
            .map_err(|e| StorageError::db_error(format!("Compaction failed: {}", e)))
    };

    match result {
        Ok(()) => {
            version_manager
                .commit_ordered(timestamp)
                .map_err(|error| StorageError::db_error(error.to_string()))?;

            let after_stats = ctx.get_compact_stats();
            let reclaimed_bytes = before_stats
                .total_size
                .saturating_sub(after_stats.total_size) as u64;
            log::info!(
                "Compaction completed: size={}/{} (freed {} bytes)",
                after_stats.used_size,
                after_stats.total_size,
                ctx.get_compact_stats()
                    .total_size
                    .saturating_sub(after_stats.used_size)
            );
            persistence.read().notify_compaction_completed(
                crate::engine::storage_events::GLOBAL_COMPACTION_SPACE_ID,
                reclaimed_bytes,
            );
            crate::engine::allocator::release_free_pages();

            Ok(())
        }
        Err(e) => {
            version_manager.abort_write_timestamp(timestamp);
            Err(e)
        }
    }
}
