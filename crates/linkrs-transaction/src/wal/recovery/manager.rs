//! Recovery orchestration skeleton and lifecycle interface
//!
//! Recovery streams the WAL twice instead of materializing every parsed
//! entry: a validation pass folds commit-batch checksums and boundaries
//! (retaining nothing per entry), then a replay pass re-streams the
//! consistent prefix. Peak memory is one transaction batch plus the
//! applier's own state, independent of WAL size.

use crate::wal::{Lsn, ParallelWalParser, ParsedWalEntry, RecoveryResult, WalOpType};
use linkrs_core::wal::types::WalRecoveryMode;
use linkrs_core::{StorageError, StorageResult};

use super::config::{RecoveryConfig, RecoveryStats};
use crate::wal::commit::CommitBatchScanner;
use super::RecoveryApplier;

pub struct RecoveryManager {
    pub(super) config: RecoveryConfig,
    pub(super) stats: RecoveryStats,
}

/// Replay shape decided by the validation pass.
enum ReplayMode {
    /// No sync envelope in the stream: replay every entry in order.
    Direct,
    /// Envelope stream: replay committed batches up to this LSN.
    PerTransaction(Lsn),
    /// Envelope stream without a single valid commit: replay nothing.
    Empty,
}

impl RecoveryManager {
    pub fn new(config: RecoveryConfig) -> Self {
        Self {
            config,
            stats: RecoveryStats::default(),
        }
    }

    pub fn recover_with_applier(
        &mut self,
        applier: &dyn RecoveryApplier,
    ) -> StorageResult<RecoveryStats> {
        let start = std::time::Instant::now();

        self.stats = RecoveryStats::default();
        self.stats.last_lsn = self.config.start_lsn.unwrap_or(Lsn::ZERO);

        // Record-level corruption is skipped, never fatal here: the
        // commit-batch scanner below is the integrity gate (checksum,
        // counts, contiguity per batch). Aborting the stream on the
        // first torn record would reject recoverable tails left by a
        // writer killed mid-write, which the scanner classification
        // distinguishes from mid-stream corruption.
        let parser = ParallelWalParser::new()
            .with_recovery_mode(WalRecoveryMode::SkipCorruption)
            .with_verify_checksum(self.config.verify_checksum);

        // Pass 1: validate commit batches and fold watermarks without
        // retaining entries.
        let parse_start = std::time::Instant::now();
        let mut scan = CommitBatchScanner::new();
        let stream_stats = parser
            .for_each_entry(&self.config.wal_dir, true, &mut |entry| {
                let _ = scan.observe(entry);
                true
            })
            .map_err(|e| StorageError::db_error(format!("WAL parse error: {}", e)))?;
        self.stats.parse_time_ms = parse_start.elapsed().as_millis() as u64;
        self.stats.filter_time_ms = self.stats.parse_time_ms;
        self.stats.errors_encountered = stream_stats.corrupted_count;
        self.stats.max_transaction_id = scan.max_transaction_id;

        if let Some(reason) = &scan.first_invalid {
            if scan.valid_commits_after_invalid > 0 {
                return Err(StorageError::wal_error(format!(
                    "Failed to validate committed WAL batches: {}",
                    reason
                )));
            }
            // Torn tail: a writer killed mid-batch (or power loss
            // under a relaxed sync policy) can leave a final batch
            // whose commit record does not fold cleanly while every
            // earlier batch is intact. No valid commit follows the
            // invalid one, so replay stops at the last valid commit
            // (mode selection below) and the garbage tail is simply
            // never applied; the writer resumes in a fresh segment.
            log::warn!(
                "WAL tail torn at LSN {:?}: {}; replaying {} valid commits up to LSN {:?}",
                scan.first_invalid_lsn,
                reason,
                scan.valid_commits,
                scan.last_valid_commit_lsn
            );
            self.stats.errors_encountered += 1;
        }
        let mode = if !scan.has_envelope {
            ReplayMode::Direct
        } else if scan.valid_commits == 0 {
            ReplayMode::Empty
        } else {
            ReplayMode::PerTransaction(scan.last_valid_commit_lsn)
        };
        self.stats.max_timestamp = match &mode {
            ReplayMode::Direct => stream_stats.last_timestamp,
            ReplayMode::PerTransaction(_) | ReplayMode::Empty => scan.consistent_max_ts,
        };

        let restore_start = std::time::Instant::now();
        self.restore_from_checkpoint(&RecoveryResult::default())?;
        self.stats.restore_time_ms = restore_start.elapsed().as_millis() as u64;

        // Pass 2: replay the consistent prefix.
        let apply_start = std::time::Instant::now();
        let wal_dir = self.config.wal_dir.clone();
        match mode {
            ReplayMode::Empty => {}
            ReplayMode::Direct => {
                let mut apply_error: Option<linkrs_core::StorageError> = None;
                let stream_result =
                    parser.for_each_entry(&wal_dir, true, &mut |entry| {
                        if apply_error.is_some() {
                            return false;
                        }
                        if let Err(error) =
                            self.replay_parsed_entries(std::slice::from_ref(entry), applier)
                        {
                            apply_error = Some(error);
                            return false;
                        }
                        true
                    });
                if let Some(error) = apply_error {
                    return Err(error);
                }
                stream_result
                    .map_err(|e| StorageError::db_error(format!("WAL parse error: {}", e)))?;
                self.stats.last_lsn = stream_stats.last_lsn;
            }
            ReplayMode::PerTransaction(consistent_end) => {
                let mut pending: Vec<ParsedWalEntry> = Vec::new();
                let mut apply_error: Option<linkrs_core::StorageError> = None;
                let skip_lsn = self.config.start_lsn.unwrap_or(Lsn::ZERO);
                let stream_result =
                    parser.for_each_entry(&wal_dir, true, &mut |entry| {
                    if apply_error.is_some() || entry.lsn > consistent_end {
                        return false;
                    }
                    // Entries at or below the checkpoint frontier are
                    // already durable in the baseline and the replay
                    // filter would skip them; retaining them would
                    // clone an entire pre-checkpoint mega-batch (one
                    // COPY statement) into `pending` for nothing.
                    if entry.lsn <= skip_lsn {
                        if matches!(
                            WalOpType::try_from(entry.header.op_type),
                            Ok(WalOpType::TransactionCommit)
                        ) {
                            self.stats.last_lsn = Lsn::new(entry.lsn.as_u64());
                        }
                        return true;
                    }
                    let op = WalOpType::try_from(entry.header.op_type);
                    match op {
                        Ok(WalOpType::TransactionAbort) => pending.clear(),
                        Ok(WalOpType::TransactionCommit) => {
                            let redo: Vec<ParsedWalEntry> = pending
                                .drain(..)
                                .filter(|pending_entry| {
                                    !matches!(
                                        WalOpType::try_from(pending_entry.header.op_type),
                                        Ok(WalOpType::OutboxIntent)
                                    )
                                })
                                .collect();
                            if let Err(error) =
                                self.replay_parsed_entries(&redo, applier)
                            {
                                apply_error = Some(error);
                                return false;
                            }
                            self.stats.last_lsn = Lsn::new(entry.lsn.as_u64());
                        }
                        _ => pending.push(entry.clone()),
                    }
                    true
                    });
                if let Some(error) = apply_error {
                    return Err(error);
                }
                stream_result
                    .map_err(|e| StorageError::db_error(format!("WAL parse error: {}", e)))?;
            }
        }
        self.stats.apply_time_ms = apply_start.elapsed().as_millis() as u64;
        self.stats.recovery_time_ms = start.elapsed().as_millis() as u64;

        Ok(self.stats.clone())
    }

    fn restore_from_checkpoint(&mut self, _wal_result: &RecoveryResult) -> StorageResult<()> {
        if !self.config.data_dir.exists() {
            std::fs::create_dir_all(&self.config.data_dir)?;
            return Ok(());
        }
        self.stats.checkpoints_processed = 1;
        Ok(())
    }

    pub fn stats(&self) -> &RecoveryStats {
        &self.stats
    }

    pub fn needs_recovery(&self) -> bool {
        self.config.wal_dir.exists()
            && std::fs::read_dir(&self.config.wal_dir)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false)
    }

    pub fn clear_wal_files(&self) -> StorageResult<()> {
        if !self.config.wal_dir.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(&self.config.wal_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "wal") {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

impl Default for RecoveryManager {
    fn default() -> Self {
        Self::new(RecoveryConfig::default())
    }
}
