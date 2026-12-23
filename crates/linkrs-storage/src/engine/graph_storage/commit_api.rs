use linkrs_core::{StorageError, StorageResult};

use super::GraphStorage;

impl crate::StorageCommitOps for GraphStorage {
    fn commit_staged_writes(
        &self,
        transaction_id: linkrs_core::types::TransactionId,
        intents: &[linkrs_core::wal::OutboxIntent],
    ) -> StorageResult<linkrs_core::types::CommitLsn> {
        self.ctx.commit_staged_writes(transaction_id, intents)
    }

    fn abort_staged_writes(
        &self,
        transaction_id: linkrs_core::types::TransactionId,
    ) -> StorageResult<()> {
        self.ctx.abort_staged_writes(transaction_id);
        Ok(())
    }

    fn commit_staged_writes_with_durability(
        &self,
        transaction_id: linkrs_core::types::TransactionId,
        intents: &[linkrs_core::wal::OutboxIntent],
        durability: linkrs_core::types::DurabilityLevel,
    ) -> StorageResult<linkrs_core::types::CommitLsn> {
        self.ctx
            .commit_staged_writes_with_durability(transaction_id, intents, durability)
    }

    fn recover_outbox_projection(
        &self,
        sync_manager: &linkrs_sync::SyncManager,
    ) -> StorageResult<usize> {
        use linkrs_transaction::wal::{
            stream_committed_batches, ParallelWalParser, WalRecoveryMode,
        };
        let Some(paths) = self.ctx.storage_paths() else {
            return Ok(0);
        };
        if !paths.wal_dir().exists() {
            return Ok(0);
        }

        let snapshot_lsn = sync_manager.outbox_materialized_lsn().map_err(|error| {
            StorageError::db_error(format!(
                "Failed to read outbox materialization frontier: {}",
                error
            ))
        })?;

        let parser = ParallelWalParser::new()
            .with_recovery_mode(WalRecoveryMode::SkipCorruption)
            .with_verify_checksum(true);
        // Fast path: the materialization frontier already covers the
        // whole WAL, so there is nothing to project. Without this, a
        // clean reopen would re-scan every segment.
        if let Some(snapshot_lsn) = snapshot_lsn {
            let last_lsn = parser.last_lsn_in_dir(&paths.wal_dir()).map_err(|error| {
                StorageError::wal_error(format!(
                    "Failed to parse WAL for outbox recovery: {}",
                    error
                ))
            })?;
            if snapshot_lsn.get() >= last_lsn.as_u64() {
                return Ok(0);
            }
        }

        // Stream validated batches: redo entries are folded and
        // dropped by the scanner, so peak memory is one batch's
        // intents, not the whole WAL (a single COPY batch can carry
        // tens of millions of redo entries). Materialization is
        // frontier-idempotent, so batches materialized before a later
        // invalid batch are safe to replay again on retry.
        let mut recovered = 0usize;
        let mut failure: Option<StorageError> = None;
        let stream_result = stream_committed_batches(
            &paths.wal_dir(),
            WalRecoveryMode::SkipCorruption,
            true,
            &mut |batch| {
                if batch.intents.is_empty() {
                    return true;
                }
                if let Some(snapshot_lsn) = snapshot_lsn {
                    if batch.commit_lsn <= snapshot_lsn {
                        return true;
                    }
                }
                match sync_manager.materialize_committed_transaction(
                    batch.transaction_id,
                    batch.commit_lsn,
                    &batch.intents,
                ) {
                    Ok(()) => {
                        recovered = recovered.saturating_add(batch.intents.len());
                        true
                    }
                    Err(error) => {
                        failure = Some(StorageError::db_error(format!(
                            "Failed to recover outbox transaction {}: {}",
                            batch.transaction_id, error
                        )));
                        false
                    }
                }
            },
        );
        if let Some(error) = failure {
            return Err(error);
        }
        stream_result.map_err(|error| {
            StorageError::wal_error(format!(
                "Failed to parse WAL for outbox recovery: {}",
                error
            ))
        })?;

        log::info!(
            "Outbox projection recovery complete: {} intents replayed (snapshot_lsn={:?})",
            recovered,
            snapshot_lsn
        );

        Ok(recovered)
    }
}
