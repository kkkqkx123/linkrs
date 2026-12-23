use std::path::Path;

use crc32fast::Hasher;

use linkrs_core::types::{CommitLsn, Timestamp, TransactionId};
use linkrs_core::wal::types::{Lsn, WalRecoveryMode};
use linkrs_core::wal::{
    OutboxIntent, TransactionAbort, TransactionCommit, WalError, WalOpType, WalResult,
};

use super::parser::{ParallelWalParser, ParsedWalEntry, StreamScanStats};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionWalEntry {
    pub op_type: WalOpType,
    pub timestamp: Timestamp,
    pub payload: Vec<u8>,
    pub transaction_id: Option<TransactionId>,
    pub mutation_sequence: Option<u64>,
}

impl TransactionWalEntry {
    pub fn new(op_type: WalOpType, timestamp: Timestamp, payload: Vec<u8>) -> Self {
        Self {
            op_type,
            timestamp,
            payload,
            transaction_id: None,
            mutation_sequence: None,
        }
    }
    pub fn with_transaction(mut self, tx: TransactionId, seq: u64) -> Self {
        self.transaction_id = Some(tx);
        self.mutation_sequence = Some(seq);
        self
    }
}

#[derive(Debug, Clone)]
pub struct CommittedWalTransaction {
    pub transaction_id: TransactionId,
    pub commit_lsn: CommitLsn,
    pub redo_entries: Vec<ParsedWalEntry>,
    pub intents: Vec<OutboxIntent>,
}

pub fn batch_checksum(entries: &[TransactionWalEntry]) -> u32 {
    let mut hasher = Hasher::new();
    for entry in entries {
        checksum_entry(&mut hasher, entry.op_type, entry.timestamp, &entry.payload);
    }
    hasher.finalize()
}

fn parsed_batch_checksum(entries: &[ParsedWalEntry]) -> WalResult<u32> {
    let mut hasher = Hasher::new();
    for entry in entries {
        let op_type = WalOpType::try_from(entry.header.op_type)?;
        checksum_entry(&mut hasher, op_type, entry.header.timestamp, &entry.payload);
    }
    Ok(hasher.finalize())
}

fn checksum_entry(hasher: &mut Hasher, op_type: WalOpType, timestamp: Timestamp, payload: &[u8]) {
    hasher.update(&[op_type as u8]);
    hasher.update(&timestamp.to_le_bytes());
    hasher.update(&(payload.len() as u64).to_le_bytes());
    hasher.update(payload);
}

pub fn collect_committed_transactions(
    entries: &[ParsedWalEntry],
) -> WalResult<Vec<CommittedWalTransaction>> {
    let mut committed = Vec::new();
    let mut pending = Vec::new();

    for entry in entries {
        match WalOpType::try_from(entry.header.op_type)? {
            WalOpType::TransactionAbort => {
                let abort: TransactionAbort = postcard::from_bytes(&entry.payload)?;
                abort.validate().map_err(WalError::InvalidOperation)?;
                pending.clear();
            }
            WalOpType::TransactionCommit => {
                let commit: TransactionCommit = postcard::from_bytes(&entry.payload)?;
                commit.validate().map_err(WalError::InvalidOperation)?;
                let actual_checksum = parsed_batch_checksum(&pending).unwrap_or_default();
                if actual_checksum != commit.batch_checksum {
                    return Err(WalError::ChecksumMismatch {
                        expected: commit.batch_checksum,
                        actual: actual_checksum,
                    });
                }
                let batch = std::mem::take(&mut pending);
                let mut redo_entries = Vec::new();
                let mut intents = Vec::new();
                for pending_entry in batch {
                    if WalOpType::try_from(pending_entry.header.op_type)? == WalOpType::OutboxIntent
                    {
                        let intent: OutboxIntent = postcard::from_bytes(&pending_entry.payload)?;
                        intent.validate().map_err(WalError::InvalidOperation)?;
                        if intent.transaction_id != commit.transaction_id {
                            return Err(WalError::InvalidOperation(format!(
                                "Intent transaction {} does not match commit transaction {}",
                                intent.transaction_id, commit.transaction_id
                            )));
                        }
                        intents.push(intent);
                    } else {
                        redo_entries.push(pending_entry);
                    }
                }
                intents.sort_by_key(|intent| intent.intent_sequence);
                if intents.len() != commit.intent_count as usize {
                    return Err(WalError::InvalidOperation(format!(
                        "Commit expected {} intents, recovered {}",
                        commit.intent_count,
                        intents.len()
                    )));
                }
                for (expected, intent) in intents.iter().enumerate() {
                    if intent.intent_sequence as usize != expected {
                        return Err(WalError::InvalidOperation(format!(
                            "Intent sequence is not contiguous: expected {}, got {}",
                            expected, intent.intent_sequence
                        )));
                    }
                }
                if redo_entries.len() as u32 != commit.entry_count {
                    return Err(WalError::InvalidOperation(format!(
                        "Commit expected {} redo entries, recovered {}",
                        commit.entry_count,
                        redo_entries.len()
                    )));
                }
                committed.push(CommittedWalTransaction {
                    transaction_id: commit.transaction_id,
                    commit_lsn: CommitLsn::new(entry.lsn.as_u64()),
                    redo_entries,
                    intents,
                });
            }
            _ => pending.push(entry.clone()),
        }
    }

    Ok(committed)
}

/// One validated committed batch from streaming scans. Redo payloads
/// are not retained: the scanner folds their checksum and drops each
/// entry, so peak memory is one batch's intents, not the whole WAL.
#[derive(Debug, Clone)]
pub struct CommittedBatch {
    pub transaction_id: TransactionId,
    pub commit_lsn: CommitLsn,
    pub intents: Vec<OutboxIntent>,
}

/// Streaming committed-batch validator. Folds each pending batch into
/// a rolling checksum plus counters (redo count, intent sequences),
/// retaining only intent records. Semantics mirror
/// [`collect_committed_transactions`]: an abort clears the pending
/// batch, a commit validates checksum, entry count and intent
/// sequence contiguity, and the first invalid commit is reported once
/// via `first_invalid`.
pub(crate) struct CommitBatchScanner {
    pub(crate) has_envelope: bool,
    pub(crate) valid_commits: usize,
    pub(crate) last_valid_commit_lsn: Lsn,
    pub(crate) first_invalid: Option<String>,
    /// LSN of the entry that first marked the stream invalid.
    pub(crate) first_invalid_lsn: Option<Lsn>,
    /// Valid commits folded after the first invalid batch. Zero means
    /// the invalid batch sits at the tail (torn last write), which
    /// recovery tolerates by replaying only the consistent prefix.
    pub(crate) valid_commits_after_invalid: usize,
    pub(crate) max_transaction_id: u64,
    pub(crate) consistent_max_ts: Timestamp,
    hasher: Hasher,
    redo_count: u32,
    intent_seqs: Vec<u32>,
    intents: Vec<OutboxIntent>,
    intent_txn: Option<TransactionId>,
    retain_intents: bool,
    batch_invalid: Option<String>,
    pending_max_ts: Timestamp,
}

impl CommitBatchScanner {
    pub(crate) fn new() -> Self {
        Self {
            has_envelope: false,
            valid_commits: 0,
            last_valid_commit_lsn: Lsn::ZERO,
            first_invalid: None,
            first_invalid_lsn: None,
            valid_commits_after_invalid: 0,
            max_transaction_id: 0,
            consistent_max_ts: 0,
            hasher: Hasher::new(),
            redo_count: 0,
            intent_seqs: Vec::new(),
            intents: Vec::new(),
            intent_txn: None,
            retain_intents: false,
            batch_invalid: None,
            pending_max_ts: 0,
        }
    }

    /// Retain intent payloads for `CommittedBatch` outcomes. Off by
    /// default: recovery validation only folds counters, and a giant
    /// single-statement batch (one COPY) can carry tens of millions
    /// of intents whose payloads would otherwise accumulate.
    pub(crate) fn set_retain_intents(&mut self, retain: bool) {
        self.retain_intents = retain;
    }

    fn mark_invalid(&mut self, reason: String, lsn: Lsn) {
        if self.first_invalid.is_none() {
            self.first_invalid = Some(reason);
            self.first_invalid_lsn = Some(lsn);
        }
    }

    fn reset_pending(&mut self) {
        self.hasher = Hasher::new();
        self.redo_count = 0;
        self.intent_seqs.clear();
        self.intents.clear();
        self.intent_txn = None;
        self.batch_invalid = None;
        self.pending_max_ts = 0;
    }

    /// Fold one entry. Returns the validated batch when the entry is a
    /// valid commit; intents arrive sorted by sequence, matching the
    /// collector. Recovery pass-one folds ignore the return value and
    /// read the watermark fields instead.
    pub(crate) fn observe(&mut self, entry: &ParsedWalEntry) -> Option<CommittedBatch> {
        self.pending_max_ts = self.pending_max_ts.max(entry.header.timestamp);
        let op = match WalOpType::try_from(entry.header.op_type) {
            Ok(op) => op,
            Err(error) => {
                self.mark_invalid(format!("invalid WAL operation: {}", error), entry.lsn);
                self.reset_pending();
                return None;
            }
        };
        if matches!(
            op,
            WalOpType::OutboxIntent | WalOpType::TransactionCommit | WalOpType::TransactionAbort
        ) {
            self.has_envelope = true;
        }
        match op {
            WalOpType::TransactionAbort => {
                match postcard::from_bytes::<TransactionAbort>(&entry.payload) {
                    Ok(abort) => {
                        self.max_transaction_id =
                            self.max_transaction_id.max(abort.transaction_id.as_u64());
                        if let Err(error) = abort.validate() {
                            self.mark_invalid(
                                format!("invalid transaction abort: {}", error),
                                entry.lsn,
                            );
                        }
                    }
                    Err(error) => {
                        self.mark_invalid(
                            format!("invalid transaction abort: {}", error),
                            entry.lsn,
                        );
                    }
                }
                self.reset_pending();
                None
            }
            WalOpType::TransactionCommit => {
                let mut outcome = None;
                match postcard::from_bytes::<TransactionCommit>(&entry.payload) {
                    Ok(commit) => {
                        self.max_transaction_id =
                            self.max_transaction_id.max(commit.transaction_id.as_u64());
                        let mut invalid = self.batch_invalid.take();
                        if invalid.is_none() {
                            if let Err(error) = commit.validate() {
                                invalid = Some(format!("invalid transaction commit: {}", error));
                            } else if self.hasher.clone().finalize() != commit.batch_checksum {
                                invalid = Some("batch checksum mismatch".to_string());
                            } else if self.redo_count != commit.entry_count {
                                invalid = Some(format!(
                                    "commit expected {} redo entries, recovered {}",
                                    commit.entry_count, self.redo_count
                                ));
                            } else if self.intent_seqs.len() as u32 != commit.intent_count {
                                invalid = Some(format!(
                                    "commit expected {} intents, recovered {}",
                                    commit.intent_count,
                                    self.intent_seqs.len()
                                ));
                            } else if self
                                .intent_txn
                                .is_some_and(|txn| txn != commit.transaction_id)
                            {
                                invalid = Some(
                                    "intent transaction does not match commit transaction"
                                        .to_string(),
                                );
                            } else {
                                let mut seqs = self.intent_seqs.clone();
                                seqs.sort_unstable();
                                let contiguous = seqs
                                    .iter()
                                    .enumerate()
                                    .all(|(expected, seq)| *seq as usize == expected);
                                if !contiguous {
                                    invalid =
                                        Some("intent sequence is not contiguous".to_string());
                                }
                            }
                        }
                        match invalid {
                            None => {
                                self.valid_commits += 1;
                                if self.first_invalid.is_some() {
                                    self.valid_commits_after_invalid += 1;
                                }
                                self.last_valid_commit_lsn = entry.lsn;
                                self.consistent_max_ts =
                                    self.consistent_max_ts.max(self.pending_max_ts);
                                let mut intents = std::mem::take(&mut self.intents);
                                intents.sort_by_key(|intent| intent.intent_sequence);
                                outcome = Some(CommittedBatch {
                                    transaction_id: commit.transaction_id,
                                    commit_lsn: CommitLsn::new(entry.lsn.as_u64()),
                                    intents,
                                });
                            }
                            Some(reason) => self.mark_invalid(reason, entry.lsn),
                        }
                    }
                    Err(error) => {
                        self.mark_invalid(
                            format!("invalid transaction commit: {}", error),
                            entry.lsn,
                        );
                    }
                }
                self.reset_pending();
                outcome
            }
            WalOpType::OutboxIntent => {
                checksum_entry(
                    &mut self.hasher,
                    op,
                    entry.header.timestamp,
                    &entry.payload,
                );
                match postcard::from_bytes::<OutboxIntent>(&entry.payload) {
                    Ok(intent) => {
                        self.max_transaction_id =
                            self.max_transaction_id.max(intent.transaction_id.as_u64());
                        if let Err(error) = intent.validate() {
                            self.batch_invalid
                                .get_or_insert_with(|| format!("invalid intent: {}", error));
                        } else {
                            if self.intent_txn.is_none() {
                                self.intent_txn = Some(intent.transaction_id);
                            }
                            self.intent_seqs.push(intent.intent_sequence);
                            if self.retain_intents {
                                self.intents.push(intent);
                            }
                        }
                    }
                    Err(error) => {
                        self.batch_invalid
                            .get_or_insert_with(|| format!("invalid intent: {}", error));
                    }
                }
                None
            }
            _ => {
                checksum_entry(
                    &mut self.hasher,
                    op,
                    entry.header.timestamp,
                    &entry.payload,
                );
                self.redo_count = self.redo_count.saturating_add(1);
                None
            }
        }
    }
}

/// Stream validated committed batches from a WAL directory without
/// retaining redo entries. The callback receives each valid batch
/// (intents sorted by sequence) and may stop the stream by returning
/// false. The first invalid batch fails the stream, matching the
/// collector's whole-stream error — unless `recovery_mode` is
/// [`WalRecoveryMode::SkipCorruption`], where the stream stops at the
/// invalid batch and returns success with the validated prefix: the
/// callback has already received every batch before it, which is
/// exactly the consistent prefix recovery replays.
pub fn stream_committed_batches(
    wal_dir: &Path,
    recovery_mode: WalRecoveryMode,
    verify_checksum: bool,
    on_batch: &mut dyn FnMut(&CommittedBatch) -> bool,
) -> WalResult<StreamScanStats> {
    let parser = ParallelWalParser::new()
        .with_recovery_mode(recovery_mode)
        .with_verify_checksum(verify_checksum);
    let mut scanner = CommitBatchScanner::new();
    scanner.set_retain_intents(true);
    let mut invalid: Option<String> = None;
    let stats = parser.for_each_entry(wal_dir, true, &mut |entry| {
        if let Some(batch) = scanner.observe(entry) {
            if !on_batch(&batch) {
                return false;
            }
        }
        if let Some(reason) = &scanner.first_invalid {
            invalid = Some(reason.clone());
            return false;
        }
        true
    });
    match invalid {
        Some(reason) if recovery_mode != WalRecoveryMode::SkipCorruption => {
            Err(WalError::Corrupted(format!(
                "invalid committed WAL batch: {}",
                reason
            )))
        }
        _ => stats,
    }
}

#[cfg(test)]
mod tests {
    use super::{batch_checksum, CommitBatchScanner, TransactionWalEntry};
    use crate::wal::parser::ParsedWalEntry;
    use linkrs_core::types::TransactionId;
    use linkrs_core::wal::types::{Lsn, RecordType, WalHeader};
    use linkrs_core::wal::{TransactionCommit, WalOpType, WAL_SYNC_WIRE_VERSION};

    #[test]
    fn checksum_covers_operation_timestamp_and_payload() {
        let entry = TransactionWalEntry {
            op_type: WalOpType::InsertVertex,
            timestamp: 10,
            payload: vec![1, 2, 3],
            transaction_id: None,
            mutation_sequence: None,
        };
        let checksum = batch_checksum(std::slice::from_ref(&entry));
        let mut changed = entry;
        changed.timestamp = 11;
        assert_ne!(checksum, batch_checksum(&[changed]));
    }

    fn parsed_entry(op: WalOpType, timestamp: u64, payload: Vec<u8>, lsn: u64) -> ParsedWalEntry {
        ParsedWalEntry {
            header: WalHeader {
                length: payload.len() as u32,
                op_type: op as u8,
                is_update: false,
                record_type: RecordType::Full,
                flags: 0,
                timestamp,
                lsn,
                prev_lsn: 0,
                checksum: 0,
            },
            payload,
            checksum_valid: true,
            offset: 0,
            lsn: Lsn::new(lsn),
            prev_lsn: Lsn::ZERO,
            file_start_lsn: Lsn::ZERO,
        }
    }

    fn commit_entry(tx: u64, checksum: u32, entry_count: u32, lsn: u64) -> ParsedWalEntry {
        let commit = TransactionCommit {
            wire_version: WAL_SYNC_WIRE_VERSION,
            transaction_id: TransactionId::from(tx),
            intent_count: 0,
            batch_checksum: checksum,
            first_sequence: 0,
            entry_count,
        };
        let payload = postcard::to_allocvec(&commit).expect("commit payload encodes");
        parsed_entry(WalOpType::TransactionCommit, 15, payload, lsn)
    }

    fn valid_batch(
        scanner: &mut CommitBatchScanner,
        tx: u64,
        redo_payload: &[u8],
        redo_lsn: u64,
        commit_lsn: u64,
    ) {
        let redo = TransactionWalEntry::new(WalOpType::InsertVertex, 10, redo_payload.to_vec());
        let checksum = batch_checksum(std::slice::from_ref(&redo));
        scanner.observe(&parsed_entry(
            WalOpType::InsertVertex,
            10,
            redo_payload.to_vec(),
            redo_lsn,
        ));
        let outcome = scanner.observe(&commit_entry(tx, checksum, 1, commit_lsn));
        assert!(outcome.is_some(), "batch must fold as a valid commit");
    }

    #[test]
    fn torn_tail_batch_is_classified_at_tail() {
        let mut scanner = CommitBatchScanner::new();
        valid_batch(&mut scanner, 1, &[1, 2, 3], 100, 200);
        assert_eq!(scanner.valid_commits, 1);
        assert!(scanner.first_invalid.is_none());

        // Torn tail: redo present, commit folds with a wrong checksum
        // and nothing valid follows.
        scanner.observe(&parsed_entry(WalOpType::InsertVertex, 20, vec![9], 300));
        let outcome = scanner.observe(&commit_entry(2, 0xdead_beef, 1, 400));
        assert!(outcome.is_none());
        assert!(scanner.first_invalid.is_some());
        assert_eq!(scanner.first_invalid_lsn, Some(Lsn::new(400)));
        assert_eq!(scanner.valid_commits_after_invalid, 0);
        assert_eq!(scanner.last_valid_commit_lsn, Lsn::new(200));
    }

    #[test]
    fn invalid_batch_followed_by_valid_commit_is_mid_stream() {
        let mut scanner = CommitBatchScanner::new();
        scanner.observe(&parsed_entry(WalOpType::InsertVertex, 20, vec![9], 100));
        scanner.observe(&commit_entry(1, 0xdead_beef, 1, 200));
        assert!(scanner.first_invalid.is_some());

        valid_batch(&mut scanner, 2, &[4, 5], 300, 400);
        assert_eq!(scanner.valid_commits, 1);
        assert_eq!(scanner.valid_commits_after_invalid, 1);
    }
}
