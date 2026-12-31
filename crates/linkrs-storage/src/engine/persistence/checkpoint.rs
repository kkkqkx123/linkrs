use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};
use linkrs_metrics::CheckpointTriggerReason;
use linkrs_sync::checkpoint_manifest::{
    CheckpointManifest, CheckpointManifestManager, IndexManifestRef,
};
use linkrs_transaction::wal::Lsn;

use crate::engine::snapshot_manager::SnapshotOptions;
use crate::persistence::dirty_page::IncrementalCheckpointMeta;

use super::fs_util::sync_directory;

// Keep the codec symbols re-exported under the established `checkpoint::` path.
pub use super::checkpoint_meta::{
    CheckpointInfo, CHECKPOINT_FORMAT_VERSION, INCREMENTAL_CHECKPOINT_FORMAT_VERSION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointStats {
    pub checkpoint_id: u64,
    pub data_flushed: u64,
    pub wal_truncated: u64,
    pub duration: Duration,
    pub snapshot_created: bool,
    pub checkpoint_seq: u64,
    pub data_files_created: usize,
    pub bytes_flushed: u64,
    pub wal_files_truncated: usize,
    pub trigger_reason: CheckpointTriggerReason,
    /// Live vertex/edge counts captured by the flush, carried so the
    /// caller can build snapshot parameters after releasing the write
    /// quiesce.
    pub vertex_count: u64,
    pub edge_count: u64,
    /// MVCC snapshot timestamp the checkpoint flushed (the input timestamp).
    /// Feeds the checkpoint watermark (`GcCoordinator`) so WAL-reclaim and
    /// GC decisions can observe how fresh the last checkpoint is.
    pub snapshot_timestamp: Timestamp,
}

#[derive(Debug, Clone)]
pub struct CheckpointData {
    /// Allocated vertex slots including deleted-but-unreclaimed entries:
    /// storage scale, not a live count.
    pub vertex_count: u64,
    /// Live edge count on the stored leg.
    pub edge_count: u64,
    pub data_size: u64,
}

impl crate::engine::persistence_coordinator::PersistenceCoordinator {
    pub(crate) fn cleanup_temporary_checkpoints(checkpoint_dir: &Path) -> StorageResult<()> {
        for entry in std::fs::read_dir(checkpoint_dir)? {
            let entry = entry?;
            let path = entry.path();
            let is_temporary = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("checkpoint_") && name.ends_with(".tmp"));
            if is_temporary {
                if path.is_dir() {
                    std::fs::remove_dir_all(path)?;
                } else {
                    std::fs::remove_file(path)?;
                }
            }
        }
        Ok(())
    }

    /// Published checkpoint sequence when the latest manifest's safe LSN
    /// covers the durable WAL frontier, i.e. a zero-dirty checkpoint may
    /// skip publishing a new snapshot. `None` forces a full publish.
    pub(crate) fn published_checkpoint_seq_covering_wal(&self) -> Option<u64> {
        let wal_lsn = self
            .wal_manager
            .as_ref()
            .map(|wal| wal.read().durable_lsn().0)
            .unwrap_or(0);
        let safe_lsn = self.manifest_manager.latest_safe_lsn().ok()?;
        if safe_lsn.get() >= wal_lsn {
            Self::latest_published_sequence(&self.manifest_manager).ok()
        } else {
            None
        }
    }

    pub(crate) fn latest_published_sequence(
        manifest_manager: &CheckpointManifestManager,
    ) -> StorageResult<u64> {
        manifest_manager
            .load_latest()
            .map_err(StorageError::db_error)
            .map(|manifest| manifest.map_or(0, |manifest| manifest.checkpoint_id))
    }

    /// A checkpoint directory is recoverable only after its combined manifest
    /// is visible. Remove directories left behind by a crash after rename but
    /// before that final publication fence.
    pub(crate) fn cleanup_unpublished_checkpoints(
        checkpoint_dir: &Path,
        latest_published_sequence: u64,
    ) -> StorageResult<()> {
        // Sequence zero with manifest files present means every
        // manifest failed validation — not that nothing was ever
        // published. Deleting every checkpoint directory here would
        // destroy the only recovery substrate (trees plus WAL)
        // before the loader gets its chance to fall back. Preserve
        // the trees and let the load path decide.
        if latest_published_sequence == 0 {
            let manifest_dir = checkpoint_dir.join("manifests");
            if let Ok(mut entries) = std::fs::read_dir(&manifest_dir) {
                if entries.any(|entry| entry.is_ok()) {
                    return Ok(());
                }
            }
        }
        for entry in std::fs::read_dir(checkpoint_dir)? {
            let path = entry?.path();
            if !path.is_dir() {
                continue;
            }
            let Some(sequence) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("checkpoint_"))
                .and_then(|value| value.parse::<u64>().ok())
            else {
                continue;
            };
            if sequence > latest_published_sequence {
                std::fs::remove_dir_all(path)?;
            }
        }
        Ok(())
    }

    /// Safe LSN of the newest published manifest older than `current_seq`.
    /// WAL truncation stops at this frontier so falling back to that older
    /// checkpoint can replay the complete interval up to the current one.
    /// `None` means no older manifest exists (no constraint); an older
    /// manifest that cannot be read constrains to zero, retaining the WAL
    /// until a later checkpoint can truncate normally again.
    fn previous_checkpoint_safe_lsn(
        &self,
        current_seq: u64,
    ) -> StorageResult<Option<linkrs_core::types::CommitLsn>> {
        let mut ids = self
            .manifest_manager
            .list_manifests()
            .map_err(StorageError::db_error)?;
        ids.retain(|id| *id < current_seq);
        let Some(previous_id) = ids.into_iter().max() else {
            return Ok(None);
        };
        match self.manifest_manager.load(previous_id) {
            Ok(Some(manifest)) => Ok(Some(manifest.safe_lsn)),
            Ok(None) => Ok(Some(linkrs_core::types::CommitLsn::ZERO)),
            Err(error) => {
                log::warn!(
                    "previous checkpoint manifest {} unreadable ({error}); retaining WAL",
                    previous_id
                );
                Ok(Some(linkrs_core::types::CommitLsn::ZERO))
            }
        }
    }

    pub(crate) fn current_lsn(&self) -> Lsn {
        match &self.wal_manager {
            Some(wal) => wal.read().current_lsn(),
            None => Lsn::ZERO,
        }
    }

    pub(crate) fn wal_bytes_since(&self, base_lsn: Lsn) -> u64 {
        self.current_lsn().offset_in_file(base_lsn)
    }

    pub fn should_flush(&self) -> bool {
        // Bulk-load suspension: data flush is deferred to the single final
        // checkpoint performed by `BulkLoadSession::finish`, so a large
        // ingest does not pay repeated table rewrites mid-load.
        if self.bulk_load_active() {
            return false;
        }
        let last_flush_lsn = *self.last_flush_lsn.read();
        let last_flush = *self.last_flush_time.read();
        let wal_bytes = self.wal_bytes_since(last_flush_lsn);

        wal_bytes >= self.config.checkpoint_threshold
            || (wal_bytes > 0 && last_flush.elapsed() >= self.config.auto_flush_interval)
    }

    pub fn should_checkpoint(&self) -> bool {
        // Bulk-load suspension: threshold/time-based triggers are suppressed
        // for the whole session. The hard `max_wal_size` safety valve stays
        // active so a very large ingest still cannot grow the WAL without
        // bound; `BulkLoadSession::finish` runs exactly one final checkpoint.
        if self.bulk_load_active() {
            let last_checkpoint_lsn = *self.last_checkpoint_lsn.read();
            return self.wal_bytes_since(last_checkpoint_lsn) >= self.config.max_wal_size;
        }
        let last_checkpoint_lsn = *self.last_checkpoint_lsn.read();
        let last_checkpoint = *self.last_checkpoint_time.read();
        let wal_bytes_since_checkpoint = self.wal_bytes_since(last_checkpoint_lsn);

        wal_bytes_since_checkpoint >= self.config.checkpoint_threshold
            || wal_bytes_since_checkpoint >= self.config.max_wal_size
            || (wal_bytes_since_checkpoint > 0
                && last_checkpoint.elapsed() >= self.config.auto_checkpoint_interval)
    }

    pub fn checkpoint_trigger_reason(&self) -> Option<CheckpointTriggerReason> {
        let last_checkpoint_lsn = *self.last_checkpoint_lsn.read();
        let last_checkpoint = *self.last_checkpoint_time.read();
        let wal_bytes_since_checkpoint = self.wal_bytes_since(last_checkpoint_lsn);
        if wal_bytes_since_checkpoint >= self.config.max_wal_size
            || wal_bytes_since_checkpoint >= self.config.checkpoint_threshold
        {
            Some(CheckpointTriggerReason::WalSizeExceeded)
        } else if wal_bytes_since_checkpoint > 0
            && last_checkpoint.elapsed() >= self.config.auto_checkpoint_interval
        {
            Some(CheckpointTriggerReason::TimeSinceLastCheckpoint)
        } else {
            None
        }
    }

    pub fn should_snapshot(&self) -> bool {
        if !self.config.enable_snapshots {
            return false;
        }

        if let Some(last_snapshot) = *self.last_snapshot_time.read() {
            if let Ok(elapsed) = last_snapshot.elapsed() {
                return elapsed >= self.config.snapshot_interval;
            }
        }

        true
    }

    /// Copy a published checkpoint tree into a snapshot when the
    /// snapshot cadence is due. Runs best-effort at the caller's pace:
    /// the graph layer calls it after releasing the checkpoint write
    /// quiesce, so the copy cost never extends the write stall. Any
    /// failure is recorded and reported as `false`; an already durable
    /// checkpoint is never failed by its optional snapshot.
    pub(crate) fn create_snapshot_for_checkpoint(
        &self,
        checkpoint_seq: u64,
        checkpoint_dir: &Path,
        vertex_count: u64,
        edge_count: u64,
        wal_lsn: Lsn,
    ) -> bool {
        if !self.should_snapshot() {
            return false;
        }
        let Some(snapshot_manager) = self.snapshot_manager.as_ref() else {
            return false;
        };
        let guard = match self
            .enter_state(crate::engine::persistence_coordinator::PersistenceState::Snapshotting)
        {
            Ok(guard) => guard,
            Err(error) => {
                log::warn!("checkpoint snapshot skipped: {error}");
                return false;
            }
        };
        let created = match snapshot_manager.create_snapshot(
            crate::engine::snapshot_manager::CreateSnapshotParams {
                source_dir: checkpoint_dir.to_path_buf(),
                snapshot_id: checkpoint_seq,
                vertex_count,
                edge_count,
                checkpoint_seq,
                wal_lsn: wal_lsn.into(),
                options: SnapshotOptions::default(),
            },
        ) {
            Ok(_) => {
                *self.last_snapshot_time.write() = Some(SystemTime::now());
                *self.last_snapshot_error.write() = None;
                true
            }
            Err(error) => {
                log::error!("Failed to create snapshot: {error}");
                *self.last_snapshot_error.write() = Some(error.to_string());
                false
            }
        };
        drop(guard);
        if created {
            self.emit_storage_event(
                crate::engine::storage_events::StorageEvent::SnapshotCreated {
                    sequence: checkpoint_seq,
                },
            );
        }
        created
    }

    /// Retention and stale-temp sweep for a finished checkpoint. Runs
    /// after the new checkpoint and its manifest are durable; failures
    /// are logged and counted, never propagated, so reclamation trouble
    /// cannot fail an otherwise complete checkpoint.
    pub(crate) fn finish_checkpoint_retention(&self) {
        if let Err(error) = self.cleanup_old_checkpoints(self.config.checkpoint_retention_count) {
            self.record_reclaim_failure();
            log::warn!("Checkpoint retention failed: {error}");
        }
        // Checkpoint creation is serialized by the checkpoint-dir lock,
        // so any .tmp tree present now belongs to a dead attempt.
        if let Err(error) = Self::cleanup_temporary_checkpoints(&self.config.checkpoint_dir) {
            log::warn!("Stale checkpoint temp cleanup failed: {error}");
        }
    }

    #[cfg(test)]
    pub(crate) fn create_checkpoint(
        &self,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
    ) -> StorageResult<CheckpointStats> {
        self.create_checkpoint_with_reason(flush_data, timestamp, CheckpointTriggerReason::Explicit)
    }

    pub fn create_checkpoint_with_reason(
        &self,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
        reason: CheckpointTriggerReason,
    ) -> StorageResult<CheckpointStats> {
        let result = self.create_checkpoint_inner(flush_data, timestamp, reason);
        match &result {
            Ok(stats) => {
                *self.last_checkpoint_error.write() = None;
                self.emit_storage_event(
                    crate::engine::storage_events::StorageEvent::CheckpointCompleted {
                        sequence: stats.checkpoint_seq,
                        duration_ms: stats.duration.as_millis() as u64,
                        data_flushed: stats.data_flushed,
                        wal_truncated: stats.wal_truncated,
                        snapshot_created: stats.snapshot_created,
                    },
                );
            }
            Err(error) => {
                *self.last_checkpoint_error.write() = Some(error.to_string());
                self.emit_storage_event(
                    crate::engine::storage_events::StorageEvent::CheckpointFailed {
                        sequence: None,
                        error: error.to_string(),
                    },
                );
            }
        }
        result
    }

    pub(crate) fn create_checkpoint_with_guard(
        &self,
        guard: crate::engine::persistence_coordinator::PersistenceStateGuard,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
        reason: CheckpointTriggerReason,
    ) -> StorageResult<CheckpointStats> {
        let result = self.create_checkpoint_inner_with_guard(guard, flush_data, timestamp, reason);
        match &result {
            Ok(stats) => {
                *self.last_checkpoint_error.write() = None;
                self.emit_storage_event(
                    crate::engine::storage_events::StorageEvent::CheckpointCompleted {
                        sequence: stats.checkpoint_seq,
                        duration_ms: stats.duration.as_millis() as u64,
                        data_flushed: stats.data_flushed,
                        wal_truncated: stats.wal_truncated,
                        snapshot_created: stats.snapshot_created,
                    },
                );
            }
            Err(error) => {
                *self.last_checkpoint_error.write() = Some(error.to_string());
                self.emit_storage_event(
                    crate::engine::storage_events::StorageEvent::CheckpointFailed {
                        sequence: None,
                        error: error.to_string(),
                    },
                );
            }
        }
        result
    }

    fn create_checkpoint_inner(
        &self,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
        trigger_reason: CheckpointTriggerReason,
    ) -> StorageResult<CheckpointStats> {
        // Synchronous callers wait for an in-flight checkpoint to settle
        // (bounded by the operation timeout) instead of failing on the
        // transient overlap; the scheduler path keeps its non-blocking
        // try-enter through `create_checkpoint_with_guard`.
        let timeout = self
            .config
            .property_graph_config
            .resources
            .operation_timeout
            .max(Duration::from_secs(1));
        let deadline = Instant::now() + timeout;
        let guard = loop {
            match self.enter_state(
                crate::engine::persistence_coordinator::PersistenceState::Checkpointing,
            ) {
                Ok(guard) => break guard,
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        self.create_checkpoint_inner_with_guard(guard, flush_data, timestamp, trigger_reason)
    }

    fn create_checkpoint_inner_with_guard(
        &self,
        guard: crate::engine::persistence_coordinator::PersistenceStateGuard,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
        trigger_reason: CheckpointTriggerReason,
    ) -> StorageResult<CheckpointStats> {
        let dir = self.config.checkpoint_dir.clone();
        crate::compression::with_checkpoint_dir_lock(&dir, || {
            self.create_checkpoint_inner_with_guard_unsynchronized(
                guard,
                flush_data,
                timestamp,
                trigger_reason,
            )
        })
    }

    fn create_checkpoint_inner_with_guard_unsynchronized(
        &self,
        _guard: crate::engine::persistence_coordinator::PersistenceStateGuard,
        flush_data: impl FnOnce(&Path, Timestamp) -> StorageResult<CheckpointData>,
        timestamp: Timestamp,
        trigger_reason: CheckpointTriggerReason,
    ) -> StorageResult<CheckpointStats> {
        let start = Instant::now();

        let wal_lsn = {
            match &self.wal_manager {
                Some(wal) => {
                    wal.read().sync()?;
                    wal.read().durable_lsn()
                }
                None => Lsn::ZERO,
            }
        };

        log::info!(
            "Creating checkpoint at timestamp {}, LSN {}",
            timestamp,
            wal_lsn
        );

        let checkpoint = {
            let published_sequence = Self::latest_published_sequence(&self.manifest_manager)?;
            let mut cm = self.checkpoint_manager.write();
            cm.adopt_published_sequence(published_sequence)
                .map_err(|error| {
                    StorageError::db_error(format!(
                        "Failed to reconcile published checkpoints: {}",
                        error
                    ))
                })?;
            cm.prepare_checkpoint(timestamp, wal_lsn).map_err(|e| {
                linkrs_core::StorageError::db_error(format!("Failed to create checkpoint: {}", e))
            })?
        };

        self.emit_storage_event(
            crate::engine::storage_events::StorageEvent::CheckpointStarted {
                sequence: checkpoint.seq,
            },
        );

        let checkpoint_dir = self
            .config
            .checkpoint_dir
            .join(format!("checkpoint_{}", checkpoint.seq));
        let temporary_dir = self
            .config
            .checkpoint_dir
            .join(format!("checkpoint_{}.tmp", checkpoint.seq));
        if temporary_dir.exists() {
            std::fs::remove_dir_all(&temporary_dir)?;
        }
        if checkpoint_dir.exists() {
            let is_published = self
                .manifest_manager
                .load(checkpoint.seq)
                .map_err(|error| {
                    StorageError::db_error(format!(
                        "Failed to inspect existing checkpoint {}: {}",
                        checkpoint.seq, error
                    ))
                })?
                .is_some();
            if is_published {
                return Err(StorageError::invalid_operation(format!(
                    "checkpoint {} already exists",
                    checkpoint.seq
                )));
            }

            std::fs::remove_dir_all(&checkpoint_dir)?;
            sync_directory(&self.config.checkpoint_dir)?;
        }
        std::fs::create_dir(&temporary_dir)?;

        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::CheckpointRedoBefore,
        )?;
        let flush_start = Instant::now();
        let mut data = flush_data(&temporary_dir, timestamp)?;
        let flush_ms = flush_start.elapsed().as_millis();
        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::CheckpointIntentMid,
        )?;
        let collect_start = Instant::now();
        // Collection inventories, checksums, syncs and measures the tree
        // in one parallel pass; the collected byte total is authoritative
        // for metadata and stats.
        let (files, collected_data_bytes) =
            self.collect_checkpoint_files_for_new_checkpoint(&temporary_dir)?;
        data.data_size = collected_data_bytes;
        let collect_ms = collect_start.elapsed().as_millis();
        // Check if incremental checkpoint meta was produced by flush (Shadow Page CoW)
        let incremental_meta_path = temporary_dir.join("incremental.meta");
        if incremental_meta_path.exists() {
            if let Ok(bytes) = std::fs::read(&incremental_meta_path) {
                if let Ok(meta) = serde_json::from_slice::<IncrementalCheckpointMeta>(&bytes) {
                    self.save_checkpoint_metadata_extended(
                        &temporary_dir,
                        &checkpoint,
                        &data,
                        &files,
                        Some(&meta),
                    )?;
                    // Also keep incremental.meta file for load_incremental_checkpoint_metadata (already there)
                } else {
                    self.save_checkpoint_metadata(&temporary_dir, &checkpoint, &data, &files)?;
                }
            } else {
                self.save_checkpoint_metadata(&temporary_dir, &checkpoint, &data, &files)?;
            }
        } else {
            self.save_checkpoint_metadata(&temporary_dir, &checkpoint, &data, &files)?;
        }
        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::CheckpointCommitMid,
        )?;
        if std::env::var("LINKRS_COPY_PHASES").is_ok() {
            eprintln!(
                "CKPT-PHASE seq={} flush={}ms collect+sync={}ms files={} total={}ms",
                checkpoint.seq,
                flush_ms,
                collect_ms,
                files.len(),
                start.elapsed().as_millis(),
            );
        }
        std::fs::rename(&temporary_dir, &checkpoint_dir)?;
        sync_directory(&self.config.checkpoint_dir)?;
        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::CheckpointFsyncAfter,
        )?;

        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::CheckpointVisibilityPublish,
        )?;
        match self.publish_checkpoint_manifest(&checkpoint, &data, &checkpoint_dir, wal_lsn) {
            Ok((snapshot_ts, safe_lsn)) => {
                // Refresh the checkpoint watermark observed by GC passes.
                // In-memory only, so it cannot fail the checkpoint: the
                // durable twin of the same values is the published manifest,
                // which passes lazily reload after a restart.
                self.refresh_checkpoint_watermark(snapshot_ts, safe_lsn);
            }
            Err(error) => return Err(error),
        }

        // The combined manifest above is the durable commit point. The
        // remaining registrations only reconcile in-memory and WAL-side
        // sequence state, which the next checkpoint prepare and the next
        // open both re-adopt from the manifest, so their failure warns
        // instead of reporting a durable checkpoint as failed.
        {
            let mut cm = self.checkpoint_manager.write();
            if let Err(error) = cm.publish_checkpoint(&checkpoint) {
                log::warn!(
                    "checkpoint {} manifest published but sequence registration failed (reconciled on next checkpoint): {error}",
                    checkpoint.seq
                );
            }
        }

        if let Some(ref wal) = self.wal_manager {
            if let Err(error) = wal.read().set_checkpoint_seq(checkpoint.seq) {
                log::warn!(
                    "checkpoint {} manifest published but WAL sequence registration failed: {error}",
                    checkpoint.seq
                );
            }
        }

        self.mark_checkpointed(wal_lsn);

        let safe_wal_lsn = if let Some(ref wal) = self.wal_manager {
            let manifest_safe_lsn = self.manifest_manager.latest_safe_lsn().map_err(|error| {
                StorageError::db_error(format!("Failed to get safe LSN: {}", error))
            })?;
            let outbox_safe_lsn = self
                .outbox_frontier_provider
                .read()
                .as_ref()
                .map(|provider| provider())
                .transpose()?
                .flatten()
                .map(|lsn| lsn.get());
            let mut safe_lsn = manifest_safe_lsn.get();
            if let Some(outbox) = outbox_safe_lsn {
                safe_lsn = safe_lsn.min(outbox);
            }
            // Keep one generation of WAL so a fallback to the previous
            // published checkpoint can replay the whole interval instead
            // of splicing the older tree onto a newer tail.
            if let Some(floor) = self.previous_checkpoint_safe_lsn(checkpoint.seq)? {
                safe_lsn = safe_lsn.min(floor.get());
            }
            let safe_wal_lsn = Lsn::new(safe_lsn);
            wal.read().truncate(safe_wal_lsn)?;
            if safe_wal_lsn != Lsn::ZERO {
                self.notify_wal_truncated(safe_wal_lsn.into());
            }
            safe_wal_lsn
        } else {
            wal_lsn
        };

        // Snapshot copying and retention run after the caller releases
        // its write quiesce (see `create_snapshot_for_checkpoint` and
        // `finish_checkpoint_retention`), so their duration is not part
        // of the checkpoint write stall or its reported duration.
        let stats = CheckpointStats {
            checkpoint_id: checkpoint.seq,
            data_flushed: data.data_size,
            wal_truncated: safe_wal_lsn.into(),
            duration: start.elapsed(),
            snapshot_created: false,
            checkpoint_seq: checkpoint.seq,
            data_files_created: files.len(),
            bytes_flushed: data.data_size,
            wal_files_truncated: if safe_wal_lsn != Lsn::ZERO { 1 } else { 0 },
            trigger_reason,
            snapshot_timestamp: timestamp,
            vertex_count: data.vertex_count,
            edge_count: data.edge_count,
        };
        *self.last_checkpoint_stats.write() = Some(stats.clone());

        log::info!(
            "Checkpoint {} completed in {:?}",
            checkpoint.seq,
            stats.duration
        );

        Ok(stats)
    }

    /// Whether every native index bundle under the checkpoint's
    /// `data/indexes` tree is present and complete. Trees without a
    /// native manifest directory carry no indexes and pass.
    fn checkpoint_index_bundles_complete(checkpoint_dir: &Path) -> bool {
        let indexes_root = checkpoint_dir.join("data/indexes");
        let native_dir = indexes_root.join("native_index_manifests");
        if !native_dir.is_dir() {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(&native_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("bin") {
                continue;
            }
            match crate::index::manifest::IndexManifest::load_with_root(&path, &indexes_root) {
                Ok(manifest) => {
                    if !crate::index::index_data_manager::manifest_access::registration::manifest_bundle_complete(
                        &manifest,
                    ) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
        true
    }

    /// Published manifests newest-first whose index bundles are
    /// complete. Bundle-incomplete checkpoints (for example
    /// pre-bundle-format trees whose live generation directories were
    /// reclaimed) are excluded so recovery never opens with an empty
    /// index; tree-level validation happens per candidate in
    /// `load_latest_checkpoint`, which falls back to older candidates
    /// when a newer tree is corrupt.
    fn published_manifest_candidates(&self) -> StorageResult<Vec<CheckpointManifest>> {
        let ids = self
            .manifest_manager
            .list_manifests()
            .map_err(StorageError::db_error)?;
        let mut candidates = Vec::new();
        for id in ids.into_iter().rev() {
            match self.manifest_manager.load(id) {
                Ok(Some(manifest)) => {
                    if Self::checkpoint_index_bundles_complete(&manifest.storage_snapshot.path) {
                        candidates.push(manifest);
                    } else {
                        log::warn!(
                            "Skipping checkpoint manifest {} with incomplete index bundles",
                            id
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("Skipping invalid checkpoint manifest {}: {}", id, error);
                }
            }
        }
        Ok(candidates)
    }

    pub fn load_latest_checkpoint(
        &self,
        mut load_data: impl FnMut(&Path) -> StorageResult<()>,
    ) -> StorageResult<Option<CheckpointInfo>> {
        self.fail_if_injected(
            crate::engine::persistence_coordinator::PersistenceFaultPoint::RecoveryScan,
        )?;
        let checkpoints_dir = &self.config.checkpoint_dir;

        if !checkpoints_dir.exists() {
            return Ok(None);
        }

        // Reclaim manifests whose checkpoint tree retention (or a
        // crash inside retention) already removed. `load_latest`
        // would skip them and fall back to the newest surviving tree
        // either way; sweeping keeps that fallback from re-validating
        // dead references on every open and surfaces the loss once.
        match self.manifest_manager.sweep_dangling() {
            Ok(0) => {}
            Ok(swept) => {
                log::warn!("swept {swept} dangling checkpoint manifest(s) with missing trees");
            }
            Err(error) => {
                log::warn!("dangling checkpoint manifest sweep failed: {error}");
            }
        }

        let published_candidates = self.published_manifest_candidates()?;
        if published_candidates.is_empty() {
            // No manifest validates. Before failing closed, fall back
            // to the newest checkpoint directory carrying readable,
            // checksum-verified metadata: the trees plus retained WAL
            // still reconstruct the database, and bricking the open
            // (or letting startup cleanup delete the trees) would
            // turn a manifest-only loss into total data loss.
            let manifest_dir = self.config.checkpoint_dir.join("manifests");
            let manifests_exist = manifest_dir.exists()
                && std::fs::read_dir(&manifest_dir)
                    .map(|mut entries| entries.any(|e| e.is_ok()))
                    .unwrap_or(false);
            if manifests_exist {
                let mut candidates: Vec<(u64, PathBuf)> = std::fs::read_dir(checkpoints_dir)?
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| {
                        let path = entry.path();
                        if !path.is_dir() || !path.join("checkpoint.meta").is_file() {
                            return None;
                        }
                        let name = path.file_name()?.to_string_lossy();
                        let id: u64 = name.strip_prefix("checkpoint_")?.parse().ok()?;
                        Some((id, path))
                    })
                    .collect();
                candidates.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
                for (_, checkpoint_path) in &candidates {
                    let (info, files) = match self.load_checkpoint_metadata(checkpoint_path) {
                        Ok(pair) => pair,
                        Err(error) => {
                            log::warn!(
                                "Skipping checkpoint {} with unreadable metadata: {}",
                                checkpoint_path.display(),
                                error
                            );
                            continue;
                        }
                    };
                    if let Err(error) = Self::verify_checkpoint_files(checkpoint_path, &files) {
                        log::warn!(
                            "Skipping checkpoint {} failing file verification: {}",
                            checkpoint_path.display(),
                            error
                        );
                        continue;
                    }
                    if !Self::checkpoint_index_bundles_complete(checkpoint_path) {
                        log::warn!(
                            "Skipping checkpoint {} with incomplete index bundles",
                            checkpoint_path.display()
                        );
                        continue;
                    }
                    load_data(checkpoint_path)?;
                    if let Some(ref wal) = self.wal_manager {
                        wal.read().set_checkpoint_seq(info.checkpoint_id)?;
                        wal.read().set_recovery_baseline_lsn(info.lsn)?;
                    }
                    return Ok(Some(info));
                }
                return Err(StorageError::deserialize_error(
                    "Published manifest exists but failed validation. \
                     Checkpoint files or manifests may be corrupted."
                        .to_string(),
                ));
            }
            return Ok(None);
        };
        // Newest-first: a corrupt newest tree (unreadable metadata,
        // failed file verification, or a restore failure) falls back to
        // the next older published checkpoint plus retained WAL instead
        // of bricking the open over a single damaged tree.
        let mut last_error: Option<String> = None;
        for manifest in &published_candidates {
            let checkpoint_path = manifest.storage_snapshot.path.clone();
            let (info, files) = match self.load_checkpoint_metadata(&checkpoint_path) {
                Ok(pair) => pair,
                Err(error) => {
                    log::warn!(
                        "Skipping checkpoint {} with unreadable metadata: {}",
                        checkpoint_path.display(),
                        error
                    );
                    last_error = Some(error.to_string());
                    continue;
                }
            };
            if let Err(error) = Self::verify_checkpoint_files(&checkpoint_path, &files) {
                log::warn!(
                    "Skipping checkpoint {} failing file verification: {}",
                    checkpoint_path.display(),
                    error
                );
                last_error = Some(error.to_string());
                continue;
            }
            if let Err(error) = load_data(&checkpoint_path) {
                log::warn!(
                    "Skipping checkpoint {} failing restore: {}",
                    checkpoint_path.display(),
                    error
                );
                last_error = Some(error.to_string());
                continue;
            }
            if let Some(ref wal) = self.wal_manager {
                wal.read().set_checkpoint_seq(info.checkpoint_id)?;
                wal.read().set_recovery_baseline_lsn(info.lsn)?;
            }
            return Ok(Some(info));
        }

        // Keep the newest failure's reason in the error: when no older
        // candidate exists the caller must still see why the newest tree
        // was rejected, not just that all candidates failed.
        Err(StorageError::deserialize_error(match last_error {
            Some(error) => format!(
                "Published checkpoint manifests exist but every candidate tree failed validation. \
                 Checkpoint files or manifests may be corrupted. Last failure: {error}"
            ),
            None => {
                "Published checkpoint manifests exist but every candidate tree failed validation. \
                     Checkpoint files or manifests may be corrupted."
                    .to_string()
            }
        }))
    }

    /// Publish a combined checkpoint manifest that atomically references the
    /// storage snapshot, outbox snapshot (if provided), and index manifests.
    ///
    /// Returns the published watermark pair `(snapshot_ts, safe_lsn)` so the
    /// caller can refresh the checkpoint watermark observed by
    /// `GcCoordinator`. The snapshot timestamp is the checkpoint input: the
    /// storage checkpoint path is the authoritative producer of checkpoint
    /// snapshots. It quiesces write admission and drains in-flight writes
    /// older than the timestamp before flushing (see
    /// `GraphStorageContext::quiesce_for_checkpoint`), so the flushed tree
    /// is the committed state at that timestamp; the gated
    /// transaction-layer checkpoint transaction remains a separate path
    /// used by online migration fences.
    fn publish_checkpoint_manifest(
        &self,
        checkpoint: &linkrs_transaction::wal::Checkpoint,
        data: &CheckpointData,
        checkpoint_dir: &Path,
        wal_lsn: Lsn,
    ) -> StorageResult<(Timestamp, linkrs_core::types::CommitLsn)> {
        let storage_snapshot_ref = CheckpointManifest::storage_snapshot_from_directory(
            checkpoint_dir,
            checkpoint.seq,
            data.vertex_count,
            data.edge_count,
        )
        .map_err(|error| {
            StorageError::db_error(format!(
                "Failed to build storage snapshot reference: {}",
                error
            ))
        })?;

        let storage_lsn = linkrs_core::types::CommitLsn::new(wal_lsn.into());
        let work_dir = self
            .config
            .data_dir
            .parent()
            .unwrap_or(&self.config.data_dir);
        let outbox_snapshot = linkrs_sync::find_latest_snapshot_at_or_before(
            &work_dir.join("outbox_snapshots"),
            storage_lsn.get(),
        )
        .map(|snapshot| CheckpointManifest::outbox_snapshot_from(&snapshot));
        let index_manifests = Self::collect_index_manifest_refs(checkpoint_dir)?;

        let outbox_enabled = work_dir.join("outbox/outbox.sqlite").exists()
            || work_dir.join("outbox_snapshots").is_dir();

        let manifest = if outbox_enabled {
            CheckpointManifest::new_with_outbox(
                checkpoint.seq,
                storage_lsn,
                storage_snapshot_ref,
                outbox_snapshot,
                index_manifests,
            )
            .map_err(StorageError::db_error)?
        } else {
            CheckpointManifest::new(
                checkpoint.seq,
                storage_lsn,
                storage_snapshot_ref,
                outbox_snapshot,
                index_manifests,
            )
            .map_err(StorageError::db_error)?
        };
        let manifest = manifest
            .with_snapshot_timestamp(checkpoint.timestamp)
            .map_err(StorageError::db_error)?;

        self.manifest_manager.publish(&manifest).map_err(|error| {
            StorageError::db_error(format!("Failed to publish manifest: {}", error))
        })?;

        log::info!(
            "Published checkpoint manifest {} with safe LSN {}",
            checkpoint.seq,
            manifest.safe_lsn
        );

        Ok((checkpoint.timestamp, manifest.safe_lsn))
    }

    fn collect_index_manifest_refs(root: &Path) -> StorageResult<Vec<IndexManifestRef>> {
        fn visit(directory: &Path, refs: &mut Vec<IndexManifestRef>) -> StorageResult<()> {
            for entry in std::fs::read_dir(directory)? {
                let path = entry?.path();
                if path.is_dir() {
                    visit(&path, refs)?;
                    continue;
                }
                // Index manifests are stored in the versioned binary
                // format; accept that extension (and the legacy text one
                // defensively) instead of silently collecting none.
                let extension = path.extension().and_then(|ext| ext.to_str());
                if path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    != Some("native_index_manifests")
                    || !matches!(extension, Some("bin") | Some("json"))
                {
                    continue;
                }
                let indexes_root = path
                    .parent()
                    .and_then(|native_dir| native_dir.parent())
                    .unwrap_or(path.as_path());
                let manifest =
                    crate::index::manifest::IndexManifest::load_with_root(&path, indexes_root)?;
                let bytes = std::fs::read(&path)?;
                refs.push(IndexManifestRef {
                    space_id: manifest.space_id,
                    index_id: manifest.index_id,
                    generation: manifest.generation,
                    path,
                    size_bytes: bytes.len() as u64,
                    checksum: crc32fast::hash(&bytes),
                });
            }
            Ok(())
        }

        let mut refs = Vec::new();
        visit(root, &mut refs)?;
        refs.sort_by_key(|reference| reference.index_id);
        Ok(refs)
    }
}
