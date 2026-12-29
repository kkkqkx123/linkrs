use std::sync::atomic::Ordering;

use linkrs_core::{StorageError, StorageResult};
use linkrs_transaction::wal::Lsn;

use crate::engine::persistence_coordinator::{CheckpointStats, PersistenceState};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotStats {
    pub snapshot_count: usize,
    pub total_size_bytes: u64,
    pub latest_snapshot_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceDiagnostics {
    pub state: PersistenceState,
    pub checkpoint_sequence: u64,
    pub safe_lsn: Lsn,
    pub last_checkpoint_error: Option<String>,
    pub last_snapshot_error: Option<String>,
    pub temporary_checkpoint_count: usize,
    /// Failed checkpoint/snapshot/WAL reclaim passes observed by the engine.
    pub reclaim_failures: u64,
    pub last_checkpoint_stats: Option<CheckpointStats>,
    /// Number of catalog lock acquisitions observed by the storage engine.
    pub catalog_lock_acquisitions: u64,
    /// Total time spent waiting for catalog locks, in nanoseconds.
    pub catalog_lock_wait_nanos: u64,
    /// Total time catalog guards were held, in nanoseconds.
    pub catalog_lock_hold_nanos: u64,
    /// Number of catalog acquisitions that observed measurable contention.
    pub catalog_lock_contentions: u64,
    /// Lock metrics split by catalog operation type.
    pub catalog_lock_by_operation: Vec<CatalogLockDiagnostic>,
    /// Edge-table read lock acquisitions across all partitions.
    pub table_lock_read_acquisitions: u64,
    /// Total time spent waiting for edge-table read locks, in nanoseconds.
    pub table_lock_read_wait_nanos: u64,
    /// Edge-table read acquisitions that observed measurable contention.
    pub table_lock_read_contentions: u64,
    /// Edge-table write lock acquisitions across all partitions.
    pub table_lock_write_acquisitions: u64,
    /// Total time spent waiting for edge-table write locks, in nanoseconds.
    pub table_lock_write_wait_nanos: u64,
    /// Edge-table write acquisitions that observed measurable contention.
    pub table_lock_write_contentions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointDiagnostics {
    pub last_stats: Option<CheckpointStats>,
    pub pending_checkpoint: bool,
    pub last_trigger_age_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogLockDiagnostic {
    pub operation: String,
    pub acquisitions: u64,
    pub wait_nanos: u64,
    pub hold_nanos: u64,
    pub contentions: u64,
}

impl crate::engine::persistence_coordinator::PersistenceCoordinator {
    pub fn verify_snapshot(&self, snapshot_id: u64) -> StorageResult<bool> {
        let snapshot_manager = self
            .snapshot_manager
            .as_ref()
            .ok_or_else(|| StorageError::not_supported("Snapshots are not enabled"))?;

        snapshot_manager.verify_snapshot(snapshot_id)
    }

    pub fn cleanup_old_snapshots(&self) -> StorageResult<usize> {
        let snapshot_manager = self
            .snapshot_manager
            .as_ref()
            .ok_or_else(|| StorageError::not_supported("Snapshots are not enabled"))?;

        snapshot_manager.cleanup_old_snapshots()
    }

    /// Sequences pinned by the latest checkpoint's incremental ancestry.
    /// Every base on the delta-replay path must survive retention: deleting
    /// one fails the newest recovery point closed on open. A full
    /// checkpoint carries no `base_checkpoint_id` line and ends the walk;
    /// an unreadable meta also ends it (recovery would already fail closed
    /// there, so retention gains nothing by pinning blindly). A corrupt
    /// self-cycle ends the walk instead of looping.
    fn incremental_ancestry(
        checkpoint_dir: &std::path::Path,
        latest: u64,
    ) -> std::collections::HashSet<u64> {
        let mut pinned = std::collections::HashSet::new();
        let mut cursor = latest;
        loop {
            let meta = checkpoint_dir
                .join(format!("checkpoint_{cursor}"))
                .join("checkpoint.meta");
            let text = match std::fs::read_to_string(&meta) {
                Ok(text) => text,
                Err(_) => break,
            };
            let base = text.lines().find_map(|line| {
                line.strip_prefix("base_checkpoint_id=")
                    .and_then(|value| value.trim().parse::<u64>().ok())
            });
            match base {
                Some(sequence) => {
                    if !pinned.insert(sequence) {
                        break;
                    }
                    cursor = sequence;
                }
                None => break,
            }
        }
        pinned
    }

    /// Remove published checkpoints older than the retention limit while
    /// keeping the newest valid recovery points. Checkpoints on the latest
    /// checkpoint's incremental ancestry are pinned: the retention budget
    /// only reclaims checkpoints outside the delta-replay path, so a long
    /// incremental chain survives even when it exceeds the budget (the next
    /// full baseline releases the whole ancestry at once).
    pub fn cleanup_old_checkpoints(&self, max_checkpoints: usize) -> StorageResult<usize> {
        let keep = max_checkpoints.max(1);
        // The published manifest is the authoritative current checkpoint
        // (recovery selects by it); the transaction-layer sequence can
        // lag it after a registration failure, so prefer the manifest
        // and fall back to the sequence only when no manifest loads.
        let current_sequence = self
            .manifest_manager
            .load_latest()
            .ok()
            .flatten()
            .map(|manifest| manifest.checkpoint_id)
            .unwrap_or_else(|| self.checkpoint_manager.read().current_seq());
        let retained_by_snapshot = self
            .snapshot_manager
            .as_ref()
            .map(|manager| manager.retained_checkpoint_sequences())
            .unwrap_or_default();
        let mut checkpoints: Vec<(u64, std::path::PathBuf)> =
            std::fs::read_dir(&self.config.checkpoint_dir)?
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let path = entry.path();
                    let name = path.file_name()?.to_str()?;
                    let sequence = name.strip_prefix("checkpoint_")?.parse::<u64>().ok()?;
                    path.is_dir().then_some((sequence, path))
                })
                .collect();
        checkpoints.sort_by_key(|(sequence, _)| *sequence);
        let ancestry = Self::incremental_ancestry(&self.config.checkpoint_dir, current_sequence);
        let remove_count = checkpoints.len().saturating_sub(keep);
        let mut removed = 0;
        for (sequence, path) in checkpoints.into_iter().filter(|(sequence, _)| {
            *sequence != current_sequence
                && !retained_by_snapshot.contains(sequence)
                && !ancestry.contains(sequence)
        }) {
            if removed >= remove_count {
                break;
            }
            std::fs::remove_dir_all(&path)?;
            // The successor manifest is already published (retention
            // runs last in checkpoint creation), so the removed
            // tree's manifest goes with it. A crash between the two
            // removals leaves a dangling manifest that load-time
            // sweeping reclaims; the reverse order could strand a
            // tree with no manifest at all.
            let manifest_path = self.manifest_manager.manifest_path(sequence);
            if let Err(error) = std::fs::remove_file(&manifest_path) {
                log::warn!(
                    "retention removed checkpoint {} but not its manifest {}: {error}",
                    sequence,
                    manifest_path.display()
                );
            }
            removed += 1;
        }
        if removed > 0 {
            super::fs_util::sync_directory(&self.config.checkpoint_dir)?;
            if let Some(manifests_dir) = self.manifest_manager.manifest_path(0).parent() {
                super::fs_util::sync_directory(manifests_dir)?;
            }
        }
        Ok(removed)
    }

    pub fn snapshot_stats(&self) -> SnapshotStats {
        if let Some(snapshot_manager) = self.snapshot_manager.as_ref() {
            SnapshotStats {
                snapshot_count: snapshot_manager.snapshot_count(),
                total_size_bytes: snapshot_manager.total_snapshot_size(),
                latest_snapshot_id: snapshot_manager.get_latest_snapshot().map(|info| info.id),
            }
        } else {
            SnapshotStats::default()
        }
    }

    pub fn diagnostics(&self) -> PersistenceDiagnostics {
        let temporary_checkpoint_count = std::fs::read_dir(&self.config.checkpoint_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.ends_with(".tmp"))
                    })
                    .count()
            })
            .unwrap_or(0);
        let manifest_safe_lsn = self
            .manifest_manager
            .latest_safe_lsn()
            .map(|lsn| Lsn::new(lsn.get()))
            .unwrap_or_else(|_| *self.last_checkpoint_lsn.read());
        PersistenceDiagnostics {
            state: *self.state.read(),
            checkpoint_sequence: self.checkpoint_manager.read().current_seq(),
            safe_lsn: manifest_safe_lsn,
            last_checkpoint_error: self.last_checkpoint_error.read().clone(),
            last_snapshot_error: self.last_snapshot_error.read().clone(),
            temporary_checkpoint_count,
            reclaim_failures: self.reclaim_failures(),
            last_checkpoint_stats: self.last_checkpoint_stats.read().clone(),
            catalog_lock_acquisitions: 0,
            catalog_lock_wait_nanos: 0,
            catalog_lock_hold_nanos: 0,
            catalog_lock_contentions: 0,
            catalog_lock_by_operation: Vec::new(),
            table_lock_read_acquisitions: 0,
            table_lock_read_wait_nanos: 0,
            table_lock_read_contentions: 0,
            table_lock_write_acquisitions: 0,
            table_lock_write_wait_nanos: 0,
            table_lock_write_contentions: 0,
        }
    }

    pub fn mark_flushed(&self, lsn: Lsn) {
        *self.last_flush_lsn.write() = lsn;
        *self.last_flush_time.write() = std::time::Instant::now();
    }

    pub fn mark_checkpointed(&self, lsn: Lsn) {
        *self.last_checkpoint_lsn.write() = lsn;
        *self.last_checkpoint_time.write() = std::time::Instant::now();
        self.has_checkpointed.store(true, Ordering::Release);
        *self.last_flush_lsn.write() = lsn;
        *self.last_flush_time.write() = std::time::Instant::now();
    }

    pub fn checkpoint_diagnostics(&self, pending_checkpoint: bool) -> CheckpointDiagnostics {
        CheckpointDiagnostics {
            last_stats: self.last_checkpoint_stats.read().clone(),
            pending_checkpoint,
            last_trigger_age_secs: Some(self.last_checkpoint_time.read().elapsed().as_secs()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::diagnostics::*;
    use crate::engine::persistence_coordinator::PersistenceCoordinator;

    fn write_meta(dir: &std::path::Path, sequence: u64, base: Option<u64>) {
        let checkpoint_dir = dir.join(format!("checkpoint_{sequence}"));
        std::fs::create_dir_all(&checkpoint_dir).expect("checkpoint dir");
        let mut text = format!("format_version=2\ncheckpoint_id={sequence}\n");
        if let Some(base) = base {
            text.push_str(&format!("base_checkpoint_id={base}\n"));
        }
        std::fs::write(checkpoint_dir.join("checkpoint.meta"), text).expect("meta");
    }

    #[test]
    fn retention_pins_the_incremental_ancestry() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        // Chain 1 (full) <- 2 <- 3 (incremental); an unrelated full 4.
        write_meta(temp.path(), 1, None);
        write_meta(temp.path(), 2, Some(1));
        write_meta(temp.path(), 3, Some(2));
        write_meta(temp.path(), 4, None);
        let ancestry = PersistenceCoordinator::incremental_ancestry(temp.path(), 3);
        assert!(ancestry.contains(&1));
        assert!(ancestry.contains(&2));
        assert!(!ancestry.contains(&3));
        assert!(!ancestry.contains(&4));
        // A corrupt self-cycle ends the walk instead of looping.
        write_meta(temp.path(), 5, Some(5));
        let cyclic = PersistenceCoordinator::incremental_ancestry(temp.path(), 5);
        assert!(cyclic.contains(&5));
    }
}
