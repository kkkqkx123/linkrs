//! Dry-replay consistency filtering entry point.
//!
//! Committed-batch validation for the streaming recovery passes lives
//! in [`crate::wal::commit::CommitBatchScanner`]; this module keeps the
//! explicit whole-stream dry-replay API.

use linkrs_core::{StorageError, StorageResult};

use super::manager::RecoveryManager;

impl RecoveryManager {
    /// Run a dry replay scan without applying mutations, returning the
    /// last consistent commit boundary. Mirrors Ladybug's
    /// `WALReplayer::dryReplay`.
    pub fn dry_replay(&self) -> StorageResult<crate::wal::dry_replay::DryReplayResult> {
        crate::wal::dry_replay::dry_replay(
            &self.config.wal_dir,
            self.config.verify_checksum,
            self.config.throw_on_wal_replay_failure,
        )
        .map_err(|e| StorageError::wal_error(format!("Dry replay failed: {}", e)))
    }
}
