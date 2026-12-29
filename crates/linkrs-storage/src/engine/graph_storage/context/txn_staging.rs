//! Transaction-level vertex write staging.
//!
//! Online vertex writes accumulate in a per-transaction buffer until the
//! transaction's commit apply installs them into the main tables. The
//! buffer shares the lifecycle of the per-transaction staged WAL: created
//! lazily on first stage, dropped together with the staged WAL at commit
//! publish or rollback, and never persisted (a crash discards it).
//!
//! `WriteScope` stays the single-request staging shape (primary-key dedup
//! and one-timestamp constraint inside one call); at statement end its rows
//! are merged into this buffer under the cross-statement overwrite rules:
//! insert-then-delete cancels both, delete-then-insert folds into a
//! whole-row update of the existing row, updates fold into a staged insert
//! row, and a delete swallows earlier updates. All merging lives here; the
//! main tables never see an uncommitted byte.
//!
//! Rows are keyed by external [`IdKey`] so a staged insert (which has no
//! internal id yet) can be targeted by a later update or delete of the same
//! transaction. External-key resolutions are cached at stage time from a
//! read-only snapshot; the cache is valid only inside this transaction.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use linkrs_core::error::storage::StorageErrorKind;
use linkrs_core::types::{LabelId, Timestamp, TransactionId};
use linkrs_core::{StorageError, StorageResult, Value};

use crate::types::{PropertyRow, PropertyRowList};
use crate::vertex::{IdKey, ShardedVertexTable, WriteScope};

/// Upper bound for staged rows held by one transaction.
///
/// The count wall is the backstop; the primary bound is byte-based
/// ([`TxnStaging::spill_threshold_bytes`]): insert-only buffers spill
/// whole labels to disk runs past the byte threshold, so bulk loads are
/// bounded by budget instead of row count. The per-request bound in
/// [`crate::vertex::MAX_WRITE_SCOPE_KEYS`] still applies inside a single
/// statement.
pub const MAX_TXN_STAGING_KEYS: usize = 1 << 20;

/// Approximate in-memory bytes of one staged value. Overestimates on
/// purpose: the byte bound is a trigger, and overshooting early only
/// spills sooner, never later.
pub(crate) fn estimated_value_bytes(value: &Value) -> u64 {
    match value {
        Value::Empty | Value::Null(_) | Value::Bool(_) => 8,
        Value::SmallInt(_) => 8,
        Value::Int(_) | Value::Float(_) => 16,
        Value::BigInt(_) | Value::Double(_) => 16,
        Value::Decimal128(_) => 24,
        Value::String(s) => 32 + s.len() as u64,
        Value::FixedString(s) => 32 + s.len() as u64,
        Value::Blob(b) => 32 + b.len() as u64,
        Value::Date(_) | Value::Time(_) => 16,
        Value::DateTime(_) => 24,
        Value::Vertex(_) | Value::Edge(_) | Value::Path(_) => 256,
        Value::EdgeHeader(_) | Value::VertexId(_) | Value::EdgeId(_) => 48,
        Value::List(_) | Value::Array(_) => 128,
        Value::Map(_) | Value::Set(_) | Value::Struct(_) => 256,
        Value::Geography(_) | Value::Vector(_) | Value::DataSet(_) => 256,
        Value::Json(_) | Value::JsonB(_) => 256,
        Value::Uuid(_) | Value::Interval(_) => 32,
    }
}

/// Approximate in-memory bytes of one staged property row.
pub(crate) fn estimated_row_bytes(row: &PropertyRowList) -> u64 {
    row.iter()
        .map(|(name, value)| 40 + name.len() as u64 + estimated_value_bytes(value))
        .sum::<u64>()
        .saturating_add(64)
}

type StagedKey = (LabelId, IdKey);
type StagedInsertRow = (u32, PropertyRowList);
type StagedUpdateRow = PropertyRowList;

/// Cross-statement vertex write staging owned by one transaction.
///
/// Staged insert rows carry the reserved global vertex id obtained at
/// stage time, so dependent writes (edge endpoints) can reference the row
/// before the main table binds the key. Statement boundaries take a
/// [`TxnStagingMark`]; [`Self::rollback_to`] restores the buffer to a mark
/// and reports the reservations that left or re-entered the buffer so the
/// caller can settle them against the shard id managers.
#[derive(Debug)]
pub(crate) struct TxnStaging {
    write_ts: Timestamp,
    inserts: HashMap<StagedKey, StagedInsertRow>,
    updates: HashMap<StagedKey, StagedUpdateRow>,
    deletes: HashSet<StagedKey>,
    property_deletes: HashMap<StagedKey, Vec<Arc<str>>>,
    resolved: HashMap<StagedKey, u32>,
    journal: Vec<UndoOp>,
    index_ops: Vec<StagedIndexOp>,
    staged_bytes: u64,
    spill_threshold_bytes: u64,
    commit_piece_bytes: u64,
    spilled_runs: Vec<SpilledRun>,
    spill_dir: Option<PathBuf>,
    spilled_int_ranges: HashMap<LabelId, Vec<(i64, i64)>>,
}

/// In-memory handle for one label's inserts evicted to disk, in spill
/// order. Replay order is the spill order followed by the in-memory
/// maps, which preserves folding for everything that stayed in memory.
///
/// Only insert-only labels spill: an update or delete touching a
/// spilled-but-uncommitted key cannot fold, so mixed buffers keep the
/// old count wall instead of silently misbehaving.
#[derive(Debug)]
pub(crate) struct SpilledRun {
    label: LabelId,
    path: PathBuf,
    rows: usize,
    bytes: u64,
}

/// On-disk form of one spill run: the rows plus every index op pending
/// at spill time, so global replay order survives across runs.
#[derive(Debug, Serialize, Deserialize)]
struct SpilledRunFile {
    label: LabelId,
    rows: Vec<SpilledInsertRow>,
    index_ops: Vec<StagedIndexOp>,
}

/// One spilled insert row: external key, reserved id, properties.
type SpilledInsertRow = (IdKey, u32, PropertyRowList);

/// Index maintenance recorded by an online writer and executed at commit
/// apply, after the row bytes land. Replay in stage order reproduces exactly
/// what statement-time maintenance would have written, so a rolled-back
/// transaction leaves no index residue: its operations never ran.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum StagedIndexOp {
    Insert {
        space_id: u64,
        vid: Value,
        tag: String,
        properties: PropertyRowList,
    },
    Update {
        space_id: u64,
        vid: Value,
        tag: String,
        properties: PropertyRowList,
    },
    Delete {
        space_id: u64,
        vid: Value,
        tag: String,
    },
}

/// Journal position marking the start of one statement's buffer mutations.
/// The key-resolution cache is monotonic inside the transaction (the main
/// tables see no uncommitted binding changes) and never rolls back.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TxnStagingMark {
    journal_len: usize,
    index_len: usize,
}

impl TxnStagingMark {
    /// Flat form for storage on the operation context.
    pub(crate) fn to_lengths(self) -> (usize, usize) {
        (self.journal_len, self.index_len)
    }

    pub(crate) fn from_lengths(journal_len: usize, index_len: usize) -> Self {
        Self {
            journal_len,
            index_len,
        }
    }
}

/// One journalled buffer map mutation and its prior entry.
#[derive(Debug)]
enum UndoOp {
    Inserts {
        pair: (LabelId, IdKey),
        prev: Option<(u32, PropertyRowList)>,
    },
    Updates {
        pair: (LabelId, IdKey),
        prev: Option<PropertyRowList>,
    },
    Deletes {
        pair: (LabelId, IdKey),
        prev_present: bool,
    },
    PropertyDeletes {
        pair: (LabelId, IdKey),
        prev: Option<Vec<Arc<str>>>,
    },
}

/// Outcome of [`TxnStaging::rollback_to`]: `(label, reserved id)` pairs the
/// buffer no longer holds (caller releases them) and re-entries of restated
/// rows (label, key, id) whose reservation must be claimed again by the
/// caller, re-reserving through the owning table when the slot was meanwhile
/// taken. Ids are label-paired because global ids are unique only inside
/// one label's table.
#[derive(Debug, Default)]
pub(crate) struct StagingRollback {
    pub(crate) released: Vec<(LabelId, u32)>,
    pub(crate) reclaimed: Vec<(LabelId, IdKey, u32)>,
}

impl TxnStaging {
    pub(crate) fn new(write_ts: Timestamp) -> Self {
        Self::new_with_memory(write_ts, u64::MAX, 64 << 20)
    }

    /// Create with memory bounds: spill past `spill_threshold_bytes`,
    /// commit in pieces of at most `commit_piece_bytes`. Buffers created
    /// without accounting keep spill disabled and a fixed piece size.
    pub(crate) fn new_with_memory(
        write_ts: Timestamp,
        spill_threshold_bytes: u64,
        commit_piece_bytes: u64,
    ) -> Self {
        Self {
            write_ts,
            inserts: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashSet::new(),
            property_deletes: HashMap::new(),
            resolved: HashMap::new(),
            journal: Vec::new(),
            index_ops: Vec::new(),
            staged_bytes: 0,
            spill_threshold_bytes,
            commit_piece_bytes: commit_piece_bytes.max(1 << 20),
            spilled_runs: Vec::new(),
            spill_dir: None,
            spilled_int_ranges: HashMap::new(),
        }
    }

    /// Approximate staged bytes, including spilled runs already on disk.
    pub(crate) fn staged_bytes(&self) -> u64 {
        self.staged_bytes + self.spilled_runs.iter().map(|run| run.bytes).sum::<u64>()
    }

    /// Piece budget for one commit apply step.
    pub(crate) fn commit_piece_bytes(&self) -> u64 {
        self.commit_piece_bytes
    }

    /// Disk paths of one label's spill runs, in spill order.
    pub(crate) fn spilled_run_paths(&self, label: LabelId) -> Vec<PathBuf> {
        self.spilled_runs
            .iter()
            .filter(|run| run.label == label)
            .map(|run| run.path.clone())
            .collect()
    }

    /// Drop the in-memory handle of a replayed run. The file itself is
    /// deleted by the replayer right after a successful piece commit.
    pub(crate) fn forget_spilled_run(&mut self, path: &Path) {
        if let Some(index) = self.spilled_runs.iter().position(|run| run.path == path) {
            self.spilled_runs.remove(index);
        }
    }

    /// The single write timestamp every row of this staging will land with.
    pub(crate) fn write_ts(&self) -> Timestamp {
        self.write_ts
    }

    /// Reject staging under a different timestamp.
    pub(crate) fn ensure_same_write_ts(&self, ts: Timestamp) -> StorageResult<()> {
        if self.write_ts != ts {
            return Err(StorageError::invalid_operation(format!(
                "transaction staging created for ts={} cannot serve ts={}",
                self.write_ts, ts
            )));
        }
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.inserts.len() + self.updates.len() + self.deletes.len() + self.property_deletes.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inserts.is_empty()
            && self.updates.is_empty()
            && self.deletes.is_empty()
            && self.property_deletes.is_empty()
            && self.spilled_runs.is_empty()
    }

    // ── key resolution cache ──────────────────────────────────────────────

    /// Cache an external-key to internal-id resolution taken from a
    /// read-only snapshot at stage time.
    pub(crate) fn cache_resolution(&mut self, label: LabelId, key: IdKey, id: u32) {
        self.resolved.insert((label, key), id);
    }

    pub(crate) fn resolve(&self, label: LabelId, key: &IdKey) -> Option<u32> {
        self.resolved.get(&(label, key.clone())).copied()
    }

    fn counts_as_new(&self, label: LabelId, key: &IdKey) -> bool {
        !self.inserts.contains_key(&(label, key.clone()))
            && !self.updates.contains_key(&(label, key.clone()))
            && !self.deletes.contains(&(label, key.clone()))
            && !self.property_deletes.contains_key(&(label, key.clone()))
    }

    fn ensure_capacity(&self) -> StorageResult<()> {
        if self.len() >= MAX_TXN_STAGING_KEYS {
            return Err(StorageError::new(
                StorageErrorKind::CapacityExceeded,
                format!(
                    "transaction staging holds {} rows at the limit {}: commit or split the batch by label into smaller statements instead of growing one transaction",
                    self.len(),
                    MAX_TXN_STAGING_KEYS,
                ),
            ));
        }
        Ok(())
    }

    // ── staging merges ────────────────────────────────────────────────────

    fn record_inserts(&mut self, pair: (LabelId, IdKey)) {
        let prev = self.inserts.get(&pair).cloned();
        self.journal.push(UndoOp::Inserts { pair, prev });
    }

    fn record_updates(&mut self, pair: (LabelId, IdKey)) {
        let prev = self.updates.get(&pair).cloned();
        self.journal.push(UndoOp::Updates { pair, prev });
    }

    fn record_deletes(&mut self, pair: (LabelId, IdKey)) {
        let prev_present = self.deletes.contains(&pair);
        self.journal.push(UndoOp::Deletes { pair, prev_present });
    }

    fn record_property_deletes(&mut self, pair: (LabelId, IdKey)) {
        let prev = self.property_deletes.get(&pair).cloned();
        self.journal.push(UndoOp::PropertyDeletes { pair, prev });
    }

    /// Fold one staged insert row and its reserved global id into the
    /// transaction buffer. Returns a reserved id the buffer does not hold
    /// (a superseded reservation or an unused one on the delete-fold path)
    /// for the caller to release.
    pub(crate) fn stage_insert(
        &mut self,
        label: LabelId,
        key: IdKey,
        reserved: u32,
        properties: PropertyRowList,
    ) -> StorageResult<Option<u32>> {
        let pair = (label, key.clone());
        if self.counts_as_new(label, &key) {
            self.ensure_capacity()?;
        }
        if self.deletes.contains(&pair) {
            // delete-then-insert folds into a whole-row update of the
            // existing row; the incoming reservation names that already
            // bound row, so the buffer never holds it.
            self.record_deletes(pair.clone());
            self.deletes.remove(&pair);
            if self.property_deletes.contains_key(&pair) {
                self.record_property_deletes(pair.clone());
                self.property_deletes.remove(&pair);
            }
            self.record_updates(pair.clone());
            self.updates.insert(pair, properties);
            return Ok(Some(reserved));
        }
        let superseded = self
            .inserts
            .get(&pair)
            .filter(|(held, _)| *held != reserved)
            .map(|(held, _)| *held);
        self.record_inserts(pair.clone());
        self.staged_bytes =
            self.staged_bytes
                .saturating_add(estimated_row_bytes(&properties).saturating_add(match &key {
                    IdKey::Int(_) => 16,
                    IdKey::Text(s) => 40 + s.len() as u64,
                }));
        self.inserts.insert(pair, (reserved, properties));
        self.spill_if_needed()?;
        Ok(superseded)
    }

    /// True when an integer key falls inside a range already spilled for
    /// the label: the row lives on disk, uncommitted, and no in-memory
    /// fold can reach it.
    fn spilled_uncommitted(&self, label: LabelId, key: &IdKey) -> bool {
        let IdKey::Int(n) = key else {
            return false;
        };
        self.spilled_int_ranges
            .get(&label)
            .is_some_and(|ranges| ranges.iter().any(|(lo, hi)| *lo <= *n && *n <= *hi))
    }

    /// Updates, deletes and column deletions of a spilled-but-uncommitted
    /// key cannot fold: fail loudly with the memory error instead of
    /// applying against the wrong base row.
    fn reject_spilled_key_mutation(&self, label: LabelId, key: &IdKey) -> StorageResult<()> {
        if self.inserts.contains_key(&(label, key.clone())) {
            return Ok(());
        }
        if self.spilled_uncommitted(label, key) {
            return Err(StorageError::new(
                StorageErrorKind::CapacityExceeded,
                format!(
                    "transaction staging spilled label {label} to disk: a mutation of \
                     the spilled-but-uncommitted key {key:?} cannot fold; split the transaction",
                ),
            ));
        }
        Ok(())
    }

    /// Spill whole integer-keyed labels to disk runs while the staged
    /// bytes exceed the threshold. Only insert-only labels spill: any
    /// pending update, delete or column deletion of the same label stays
    /// in memory, and mixed buffers keep the count wall.
    fn spill_if_needed(&mut self) -> StorageResult<()> {
        while self.staged_bytes > self.spill_threshold_bytes {
            let spelled = self
                .inserts
                .keys()
                .map(|(label, _)| *label)
                .collect::<HashSet<_>>();
            let mut candidate: Option<LabelId> = None;
            for label in spelled {
                if self.updates.keys().any(|(l, _)| *l == label)
                    || self.deletes.iter().any(|(l, _)| *l == label)
                    || self.property_deletes.keys().any(|(l, _)| *l == label)
                {
                    continue;
                }
                candidate = Some(label);
                break;
            }
            let Some(label) = candidate else {
                return Ok(());
            };
            if !self.spill_label_to_disk(label)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Lazily created directory holding this buffer's spill runs.
    fn spill_dir(&mut self) -> StorageResult<PathBuf> {
        if let Some(dir) = self.spill_dir.clone() {
            return Ok(dir);
        }
        let dir = std::env::temp_dir().join(format!(
            "linkrs-spill-{}-{:x}",
            std::process::id(),
            self as *const Self as usize,
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| StorageError::io_error(format!("staging spill dir failed: {e}")))?;
        self.spill_dir = Some(dir.clone());
        Ok(dir)
    }

    /// Move one integer-keyed label's inserts plus every pending index op
    /// to a disk run. Index ops move wholesale per spill so global replay
    /// order survives across runs. Returns false when the label cannot
    /// spill (non-integer keys).
    fn spill_label_to_disk(&mut self, label: LabelId) -> StorageResult<bool> {
        let keys: Vec<IdKey> = self
            .inserts
            .keys()
            .filter(|(l, _)| *l == label)
            .map(|(_, k)| k.clone())
            .collect();
        if keys.is_empty() || keys.iter().any(|k| !matches!(k, IdKey::Int(_))) {
            return Ok(false);
        }
        let mut rows: Vec<SpilledInsertRow> = Vec::with_capacity(keys.len());
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        let mut run_bytes = 0u64;
        for key in keys {
            let IdKey::Int(n) = key else {
                return Ok(false);
            };
            lo = lo.min(n);
            hi = hi.max(n);
            let pair = (label, IdKey::Int(n));
            let Some((reserved, properties)) = self.inserts.remove(&pair) else {
                continue;
            };
            run_bytes =
                run_bytes.saturating_add(estimated_row_bytes(&properties).saturating_add(16));
            // Resolutions of spilled keys are dead weight: any later
            // mutation of them is rejected, and apply replays the run
            // with its own reserved ids.
            self.resolved.remove(&pair);
            rows.push((IdKey::Int(n), reserved, properties));
        }
        if rows.is_empty() {
            return Ok(false);
        }
        rows.sort_by_key(|(key, _, _)| match key {
            IdKey::Int(n) => *n,
            IdKey::Text(_) => 0,
        });
        let index_ops = std::mem::take(&mut self.index_ops);
        let file = SpilledRunFile {
            label,
            rows,
            index_ops,
        };
        let bytes = postcard::to_allocvec(&file)
            .map_err(|e| StorageError::serialize_error(e.to_string()))?;
        let dir = self.spill_dir()?;
        let path = dir.join(format!("run-{}-{}.spill", label, self.spilled_runs.len()));
        std::fs::write(&path, &bytes)
            .map_err(|e| StorageError::io_error(format!("staging spill write failed: {e}")))?;
        let row_count = file.rows.len();
        self.staged_bytes = self.staged_bytes.saturating_sub(run_bytes);
        self.spilled_runs.push(SpilledRun {
            label,
            path,
            rows: row_count,
            bytes: run_bytes,
        });
        self.spilled_int_ranges
            .entry(label)
            .or_default()
            .push((lo, hi));
        Ok(true)
    }

    /// Remove every spill file of this buffer. Runs are deleted as they
    /// are replayed; this covers rollback and drop paths.
    fn drop_spill_files(&mut self) {
        for run in self.spilled_runs.drain(..) {
            let _ = std::fs::remove_file(&run.path);
        }
        self.spilled_int_ranges.clear();
        if let Some(dir) = self.spill_dir.take() {
            let _ = std::fs::remove_dir(&dir);
        }
    }

    /// Fold staged column updates into the transaction buffer.
    pub(crate) fn stage_update(
        &mut self,
        label: LabelId,
        key: IdKey,
        columns: PropertyRowList,
    ) -> StorageResult<()> {
        let pair = (label, key.clone());
        self.reject_spilled_key_mutation(label, &key)?;
        if self.inserts.contains_key(&pair) {
            // An update of a row this transaction inserted merges into the
            // staged insert row; the main table never sees the update.
            self.record_inserts(pair.clone());
            let row_names: Vec<Arc<str>>;
            {
                let row = &mut self.inserts.get_mut(&pair).expect("checked").1;
                for (name, value) in columns {
                    match row
                        .iter_mut()
                        .find(|(existing, _)| existing.as_ref() == name.as_ref())
                    {
                        Some(slot) => slot.1 = value,
                        None => row.push((name, value)),
                    }
                }
                row_names = row.iter().map(|(name, _)| name.clone()).collect();
            }
            if self.property_deletes.contains_key(&pair) {
                self.record_property_deletes(pair.clone());
                if let Some(deleted) = self.property_deletes.get_mut(&pair) {
                    deleted.retain(|d| !row_names.iter().any(|n| n == d));
                    if deleted.is_empty() {
                        self.property_deletes.remove(&pair);
                    }
                }
            }
            return Ok(());
        }
        if self.counts_as_new(label, &key) {
            self.ensure_capacity()?;
        }
        if self.property_deletes.contains_key(&pair) {
            self.record_property_deletes(pair.clone());
            if let Some(deleted) = self.property_deletes.get_mut(&pair) {
                let incoming: Vec<Arc<str>> =
                    columns.iter().map(|(name, _)| name.clone()).collect();
                deleted.retain(|d| !incoming.iter().any(|n| n == d));
                if deleted.is_empty() {
                    self.property_deletes.remove(&pair);
                }
            }
        }
        self.record_updates(pair.clone());
        self.updates.entry(pair).or_default().extend(columns);
        Ok(())
    }

    /// Fold staged column deletions into the transaction buffer.
    pub(crate) fn stage_property_delete(
        &mut self,
        label: LabelId,
        key: IdKey,
        columns: Vec<Arc<str>>,
    ) -> StorageResult<()> {
        if columns.is_empty() {
            return Ok(());
        }
        let pair = (label, key.clone());
        self.reject_spilled_key_mutation(label, &key)?;
        if self.inserts.contains_key(&pair) {
            self.record_inserts(pair.clone());
            let row = &mut self.inserts.get_mut(&pair).expect("checked").1;
            row.retain(|(name, _)| !columns.iter().any(|d| d == name));
            if self.property_deletes.contains_key(&pair) {
                self.record_property_deletes(pair.clone());
                if let Some(deleted) = self.property_deletes.get_mut(&pair) {
                    deleted.retain(|d| !columns.iter().any(|c| c == d));
                    if deleted.is_empty() {
                        self.property_deletes.remove(&pair);
                    }
                }
            }
            return Ok(());
        }
        if self.counts_as_new(label, &key) {
            self.ensure_capacity()?;
        }
        if self.updates.contains_key(&pair) {
            self.record_updates(pair.clone());
            if let Some(staged) = self.updates.get_mut(&pair) {
                staged.retain(|(name, _)| !columns.iter().any(|d| d == name));
                if staged.is_empty() {
                    self.updates.remove(&pair);
                }
            }
        }
        self.record_property_deletes(pair.clone());
        let entry = self.property_deletes.entry(pair).or_default();
        for name in columns {
            if !entry.contains(&name) {
                entry.push(name);
            }
        }
        Ok(())
    }

    /// Stage a delete of the identified row. Returns the reserved id of a
    /// cancelled insert row for the caller to release.
    pub(crate) fn stage_delete(
        &mut self,
        label: LabelId,
        key: IdKey,
    ) -> StorageResult<Option<u32>> {
        let pair = (label, key.clone());
        self.reject_spilled_key_mutation(label, &key)?;
        if self.inserts.contains_key(&pair) {
            // insert-then-delete cancels: the row never reaches the main
            // table, so its reservation leaves the buffer. The journal
            // captures the full row ahead of removal for statement
            // rollback to restore it.
            self.record_inserts(pair.clone());
            let cancelled = self.inserts.remove(&pair).map(|(reserved, _)| reserved);
            if self.updates.contains_key(&pair) {
                self.record_updates(pair.clone());
                self.updates.remove(&pair);
            }
            if self.property_deletes.contains_key(&pair) {
                self.record_property_deletes(pair.clone());
                self.property_deletes.remove(&pair);
            }
            return Ok(cancelled);
        }
        // A delete swallows earlier updates and column deletions of the same row.
        if self.updates.contains_key(&pair) {
            self.record_updates(pair.clone());
            self.updates.remove(&pair);
        }
        if self.property_deletes.contains_key(&pair) {
            self.record_property_deletes(pair.clone());
            self.property_deletes.remove(&pair);
        }
        if !self.deletes.contains(&pair) {
            self.ensure_capacity()?;
        }
        self.record_deletes(pair.clone());
        self.deletes.insert(pair);
        Ok(None)
    }

    // ── read-facade probes ────────────────────────────────────────────────

    pub(crate) fn has_pending_delete(&self, label: LabelId, key: &IdKey) -> bool {
        self.deletes.contains(&(label, key.clone()))
    }

    /// The reserved global id a staged insert row will commit under.
    pub(crate) fn pending_insert_id(&self, label: LabelId, key: &IdKey) -> Option<u32> {
        self.inserts.get(&(label, key.clone())).map(|(id, _)| *id)
    }

    /// A staged insert row as `(reserved id, properties)`.
    pub(crate) fn pending_insert_row(
        &self,
        label: LabelId,
        key: &IdKey,
    ) -> Option<(u32, &[PropertyRow])> {
        self.inserts
            .get(&(label, key.clone()))
            .map(|(id, props)| (*id, props.as_slice()))
    }

    /// Point a restored reservation at a freshly reserved id after a
    /// failed reclaim. Returns the id the buffer held before.
    pub(crate) fn replace_insert_id(
        &mut self,
        label: LabelId,
        key: &IdKey,
        new_id: u32,
    ) -> Option<u32> {
        self.inserts
            .get_mut(&(label, key.clone()))
            .map(|(id, _)| std::mem::replace(id, new_id))
    }

    pub(crate) fn pending_update(&self, label: LabelId, key: &IdKey) -> Option<&[PropertyRow]> {
        self.updates.get(&(label, key.clone())).map(Vec::as_slice)
    }

    pub(crate) fn pending_property_deletes(
        &self,
        label: LabelId,
        key: &IdKey,
    ) -> Option<&[Arc<str>]> {
        self.property_deletes
            .get(&(label, key.clone()))
            .map(Vec::as_slice)
    }

    /// Staged insert rows of one label (external key, reserved id,
    /// properties).
    pub(crate) fn insert_rows(
        &self,
        label: LabelId,
    ) -> impl Iterator<Item = (&IdKey, u32, &[PropertyRow])> {
        self.inserts
            .iter()
            .filter(move |pair| pair.0 .0 == label)
            .map(|((_, key), (reserved, props))| (key, *reserved, props.as_slice()))
    }

    /// Staged update rows of one label (external key, columns).
    pub(crate) fn update_rows(
        &self,
        label: LabelId,
    ) -> impl Iterator<Item = (&IdKey, &[PropertyRow])> {
        self.updates
            .iter()
            .filter(move |pair| pair.0 .0 == label)
            .map(|((_, key), cols)| (key, cols.as_slice()))
    }

    /// Staged delete keys of one label.
    pub(crate) fn delete_keys(&self, label: LabelId) -> impl Iterator<Item = &IdKey> {
        self.deletes
            .iter()
            .filter(move |pair| pair.0 == label)
            .map(|(_, key)| key)
    }

    /// Staged column deletions of one label (external key, columns).
    pub(crate) fn property_delete_rows(
        &self,
        label: LabelId,
    ) -> impl Iterator<Item = (&IdKey, &[Arc<str>])> {
        self.property_deletes
            .iter()
            .filter(move |pair| pair.0 .0 == label)
            .map(|((_, key), cols)| (key, cols.as_slice()))
    }

    // ── statement journal ─────────────────────────────────────────────────

    /// Journal an index maintenance operation for commit-time replay.
    pub(crate) fn stage_index_op(&mut self, op: StagedIndexOp) {
        self.index_ops.push(op);
    }

    /// Mark the current journal length as a statement boundary.
    pub(crate) fn mark(&self) -> TxnStagingMark {
        TxnStagingMark {
            journal_len: self.journal.len(),
            index_len: self.index_ops.len(),
        }
    }

    /// Undo every buffered mutation after `mark`, in reverse order, and
    /// report the net reservation movement so the caller can settle it
    /// against the shard id managers: ids the buffer no longer holds (to
    /// release) and ids a restored entry claims again (to reclaim,
    /// re-reserving through the owning table when the slot was meanwhile
    /// taken).
    pub(crate) fn rollback_to(&mut self, mark: TxnStagingMark) -> StagingRollback {
        let before: HashSet<(LabelId, u32)> = self
            .inserts
            .iter()
            .map(|((label, _), (reserved, _))| (*label, *reserved))
            .collect();
        for op in self.journal.drain(mark.journal_len..).rev() {
            match op {
                UndoOp::Inserts { pair, prev } => {
                    self.inserts.remove(&pair);
                    if let Some(entry) = prev {
                        self.inserts.insert(pair, entry);
                    }
                }
                UndoOp::Updates { pair, prev } => {
                    self.updates.remove(&pair);
                    if let Some(columns) = prev {
                        self.updates.insert(pair, columns);
                    }
                }
                UndoOp::Deletes { pair, prev_present } => {
                    if prev_present {
                        self.deletes.insert(pair);
                    } else {
                        self.deletes.remove(&pair);
                    }
                }
                UndoOp::PropertyDeletes { pair, prev } => {
                    self.property_deletes.remove(&pair);
                    if let Some(columns) = prev {
                        self.property_deletes.insert(pair, columns);
                    }
                }
            }
        }
        self.index_ops.truncate(mark.index_len);
        let after: HashSet<(LabelId, u32)> = self
            .inserts
            .iter()
            .map(|((label, _), (reserved, _))| (*label, *reserved))
            .collect();
        let released = before
            .difference(&after)
            .copied()
            .collect::<Vec<(LabelId, u32)>>();
        let reclaimed = self
            .inserts
            .iter()
            .filter(|((label, _), (reserved, _))| !before.contains(&(*label, *reserved)))
            .map(|((label, key), (reserved, _))| (*label, key.clone(), *reserved))
            .collect();
        StagingRollback {
            released,
            reclaimed,
        }
    }

    // ── commit apply support ──────────────────────────────────────────────

    /// Labels touched by this staging (any of the four sets).
    pub(crate) fn labels(&self) -> Vec<LabelId> {
        let mut labels: Vec<LabelId> = self
            .inserts
            .keys()
            .chain(self.updates.keys())
            .chain(self.deletes.iter())
            .chain(self.property_deletes.keys())
            .map(|(label, _)| *label)
            .chain(self.spilled_runs.iter().map(|run| run.label))
            .collect();
        labels.sort_unstable();
        labels.dedup();
        labels
    }

    /// Rows of one label still waiting, in memory or on disk.
    fn label_pending_rows(&self, label: LabelId) -> usize {
        let memory = self.inserts.keys().filter(|(l, _)| *l == label).count()
            + self.updates.keys().filter(|(l, _)| *l == label).count()
            + self.deletes.iter().filter(|(l, _)| *l == label).count()
            + self
                .property_deletes
                .keys()
                .filter(|(l, _)| *l == label)
                .count();
        let spilled: usize = self
            .spilled_runs
            .iter()
            .filter(|run| run.label == label)
            .map(|run| run.rows)
            .sum();
        memory.saturating_add(spilled)
    }

    /// Drain one label's staged rows into a [`WriteScope`] for the point
    /// write channel apply. Insert rows carry their reserved ids; updates,
    /// column deletions and deletes require their cached internal ids; a
    /// missing resolution is a staging misuse.
    pub(crate) fn take_label_scope(&mut self, label: LabelId) -> StorageResult<WriteScope> {
        self.take_label_scope_budgeted(label, usize::MAX)
    }

    /// Drain at most `max_inserts` insert rows of one label plus all of
    /// its updates, deletes and column deletions. Bounded takes keep each
    /// commit piece under the piece budget no matter how large the label
    /// grows; the caller repeats until the label drains. Journal entries
    /// of remaining rows are retained so statement rollback still works.
    pub(crate) fn take_label_scope_budgeted(
        &mut self,
        label: LabelId,
        max_inserts: usize,
    ) -> StorageResult<WriteScope> {
        let mut scoped_inserts = HashMap::new();
        for (key, entry) in self.inserts.extract_within_limit(label, max_inserts) {
            scoped_inserts.insert((label, key), entry);
        }
        let mut scoped_updates = HashMap::new();
        for (key, columns) in self.updates.extract_within(label) {
            let id = self.resolved_id(label, &key)?;
            scoped_updates.insert((label, id), columns);
        }
        let mut scoped_property_deletes = HashMap::new();
        for (key, columns) in self.property_deletes.extract_within(label) {
            let id = self.resolved_id(label, &key)?;
            scoped_property_deletes.insert((label, id), columns);
        }
        let mut scoped_deletes = HashSet::new();
        for key in self.deletes.extract_within(label) {
            let id = self.resolved_id(label, &key)?;
            scoped_deletes.insert((label, id));
        }
        // Partial takes keep the journal entries of rows that stay
        // staged, so a later statement rollback still restores them.
        // The retained set is small: only pairs still present in a map.
        let remaining: HashSet<(LabelId, IdKey)> = self
            .inserts
            .keys()
            .chain(self.updates.keys())
            .chain(self.deletes.iter())
            .chain(self.property_deletes.keys())
            .cloned()
            .collect();
        self.journal.retain(|op| {
            let pair = match op {
                UndoOp::Inserts { pair, .. } => pair,
                UndoOp::Updates { pair, .. } => pair,
                UndoOp::Deletes { pair, .. } => pair,
                UndoOp::PropertyDeletes { pair, .. } => pair,
            };
            remaining.contains(pair)
        });
        Ok(WriteScope::from_staged_with_property_deletes(
            self.write_ts,
            scoped_inserts,
            scoped_updates,
            scoped_deletes,
            scoped_property_deletes,
        ))
    }

    fn resolved_id(&self, label: LabelId, key: &IdKey) -> StorageResult<u32> {
        self.resolve(label, key).ok_or_else(|| {
            StorageError::db_error(format!(
                "staged vertex row of label {label} lost its key resolution: {key:?}"
            ))
        })
    }

    /// Drain the pending index operations for commit-time replay.
    pub(crate) fn take_index_ops(&mut self) -> Vec<StagedIndexOp> {
        std::mem::take(&mut self.index_ops)
    }

    /// Drain at most `limit` pending index operations for sharded replay.
    ///
    /// Each commit shard replays only its own slice so the replay cost
    /// stays bounded by the shard instead of the whole transaction.
    /// Remaining operations stay staged for later shards.
    pub(crate) fn take_index_ops_budgeted(&mut self, limit: usize) -> Vec<StagedIndexOp> {
        if limit == 0 || self.index_ops.is_empty() {
            return Vec::new();
        }
        if self.index_ops.len() <= limit {
            return std::mem::take(&mut self.index_ops);
        }
        self.index_ops.drain(..limit).collect()
    }

    /// Discard every staged row without touching global state, returning
    /// the `(label, reserved id)` pairs of the dropped insert rows for the
    /// caller to release.
    pub(crate) fn clear(&mut self) -> Vec<(LabelId, u32)> {
        let reservations: Vec<(LabelId, u32)> = self
            .inserts
            .iter()
            .map(|((label, _), (reserved, _))| (*label, *reserved))
            .collect();
        self.inserts.clear();
        self.updates.clear();
        self.deletes.clear();
        self.property_deletes.clear();
        self.resolved.clear();
        self.journal.clear();
        self.index_ops.clear();
        self.staged_bytes = 0;
        self.drop_spill_files();
        reservations
    }
}

impl Drop for TxnStaging {
    fn drop(&mut self) {
        self.drop_spill_files();
    }
}

/// Drain helpers scoped to one label for the staging maps and set.
trait ExtractByLabel<V> {
    fn extract_within(&mut self, label: LabelId) -> Vec<(IdKey, V)>;
    fn extract_within_limit(&mut self, label: LabelId, limit: usize) -> Vec<(IdKey, V)>;
}

impl<V> ExtractByLabel<V> for HashMap<(LabelId, IdKey), V> {
    fn extract_within(&mut self, label: LabelId) -> Vec<(IdKey, V)> {
        self.extract_within_limit(label, usize::MAX)
    }
    fn extract_within_limit(&mut self, label: LabelId, limit: usize) -> Vec<(IdKey, V)> {
        let keys: Vec<(LabelId, IdKey)> = self
            .keys()
            .filter(|(entry_label, _)| *entry_label == label)
            .take(limit)
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(keys.len());
        for pair in keys {
            if let Some(value) = self.remove(&pair) {
                out.push((pair.1, value));
            }
        }
        out
    }
}

trait ExtractKeysByLabel {
    fn extract_within(&mut self, label: LabelId) -> Vec<IdKey>;
}

impl ExtractKeysByLabel for HashSet<(LabelId, IdKey)> {
    fn extract_within(&mut self, label: LabelId) -> Vec<IdKey> {
        let keys: Vec<(LabelId, IdKey)> = self
            .iter()
            .filter(|(entry_label, _)| *entry_label == label)
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(keys.len());
        for pair in keys {
            if self.remove(&pair) {
                out.push(pair.1);
            }
        }
        out
    }
}

type StagingBuffers = dashmap::DashMap<TransactionId, Arc<Mutex<TxnStaging>>>;

impl super::GraphStorageContext {
    /// The staging buffer bound to the active write transaction, if any.
    /// Read composition treats `None` as "nothing staged".
    pub(crate) fn active_txn_staging(&self) -> Option<Arc<Mutex<TxnStaging>>> {
        let transaction_id = self.operation_context()?.transaction_id?;
        self.txn_staging_buffers()
            .get(&transaction_id)
            .map(|entry| entry.clone())
    }

    /// The buffer for the active write transaction, created on first use.
    /// Staging requires a transaction-bound write context; offline barrier
    /// tools keep their direct-write entries and never call this.
    pub(crate) fn txn_staging_buffer(
        &self,
        write_ts: Timestamp,
    ) -> StorageResult<Arc<Mutex<TxnStaging>>> {
        let transaction_id = self
            .operation_context()
            .and_then(|context| context.transaction_id)
            .ok_or_else(|| {
                StorageError::db_error("vertex staging requires a transaction-bound write context")
            })?;
        let buffers = self.txn_staging_buffers();
        // Memory bounds come from the storage budget: spill past half the
        // hard limit, commit in eighths. Buffers created without a budget
        // keep the old unbounded behavior behind the count wall.
        let hard_limit = self
            .persistent
            .resource_accounting
            .budget()
            .hard_limit_bytes;
        let buffer = buffers
            .entry(transaction_id)
            .or_insert_with(|| {
                Arc::new(Mutex::new(TxnStaging::new_with_memory(
                    write_ts,
                    hard_limit / 2,
                    hard_limit / 8,
                )))
            })
            .clone();
        buffer.lock().ensure_same_write_ts(write_ts)?;
        Ok(buffer)
    }

    fn txn_staging_buffers(&self) -> &Arc<StagingBuffers> {
        &self.persistent.txn_staging
    }

    // ── online staging entries ────────────────────────────────────────────

    /// Whether the active context is an online write bound to a transaction.
    /// Online vertex writes stage into the transaction buffer; contexts
    /// without a transaction binding (offline barrier tools, direct harness
    /// writes) keep the statement-scoped apply path.
    pub(crate) fn is_online_write(&self) -> bool {
        self.operation_context()
            .is_some_and(|context| context.transaction_id.is_some())
    }

    fn staging_vertex_table(&self, label: LabelId) -> StorageResult<Arc<ShardedVertexTable>> {
        self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .get(&label)
                .cloned()
                .ok_or_else(|| StorageError::label_not_found(format!("vertex label {}", label)))
        })
    }

    /// Release `(label, reserved id)` reservations a buffer dropped. Global
    /// ids are unique only inside one label's table, hence the pairing.
    pub(crate) fn release_staged_reservations(&self, entries: &[(LabelId, u32)]) {
        if entries.is_empty() {
            return;
        }
        self.persistent.data_store.with_vertex_tables(|tables| {
            for (label, id) in entries {
                if let Some(table) = tables.get(label) {
                    table.release_reserved_vertex(*id);
                }
            }
        });
    }

    /// Settle a statement rollback's reservation movement against the
    /// owning tables: release dropped ids, reclaim restored ids, and
    /// re-reserve for a restored row whose slot was meanwhile taken.
    pub(crate) fn settle_staging_rollback(
        &self,
        buffer: &Arc<Mutex<TxnStaging>>,
        rollback: StagingRollback,
    ) {
        self.release_staged_reservations(&rollback.released);
        for (label, key, id) in rollback.reclaimed {
            let Ok(table) = self.staging_vertex_table(label) else {
                continue;
            };
            if table.try_reclaim_reserved_vertex(id) {
                continue;
            }
            if let Ok(fresh) = table.reserve_vertex_id(&key) {
                buffer.lock().replace_insert_id(label, &key, fresh);
            }
        }
    }

    /// Statement boundary mark for the active transaction's buffer, taken
    /// before a compound statement stages.
    pub(crate) fn txn_staging_mark(
        &self,
        ts: Timestamp,
    ) -> StorageResult<(Arc<Mutex<TxnStaging>>, TxnStagingMark)> {
        let buffer = self.txn_staging_buffer(ts)?;
        let mark = buffer.lock().mark();
        Ok((buffer, mark))
    }

    /// Roll the active transaction's buffer back to a mark and settle the
    /// reservation movement it reports.
    pub(crate) fn rollback_staging_to(
        &self,
        buffer: &Arc<Mutex<TxnStaging>>,
        mark: TxnStagingMark,
    ) {
        let rollback = buffer.lock().rollback_to(mark);
        self.settle_staging_rollback(buffer, rollback);
    }

    /// Mark of one transaction's buffer as it stands, without creating the
    /// buffer. `None` means no buffer exists yet, whose mark is the zero
    /// lengths.
    pub(crate) fn peek_txn_staging_mark(
        &self,
        transaction_id: TransactionId,
    ) -> Option<(usize, usize)> {
        self.persistent
            .txn_staging
            .get(&transaction_id)
            .map(|buffer| buffer.lock().mark().to_lengths())
    }

    /// Rewind one grouped transaction to a statement's start: roll the
    /// buffer back to the statement mark and truncate the staged WAL (both
    /// shared across the group) back to the statement's append position.
    /// Edge undo stays with the group undo log segment.
    pub(crate) fn rewind_grouped_statement(
        &self,
        transaction_id: TransactionId,
        staging_start: (usize, usize),
        wal_start: usize,
    ) {
        if let Some(buffer) = self
            .persistent
            .txn_staging
            .get(&transaction_id)
            .map(|entry| entry.clone())
        {
            let mark = TxnStagingMark::from_lengths(staging_start.0, staging_start.1);
            let rollback = buffer.lock().rollback_to(mark);
            self.settle_staging_rollback(&buffer, rollback);
        }
        if let Some(mut entries) = self.persistent.staged_wal.get_mut(&transaction_id) {
            let keep = wal_start.min(entries.len());
            entries.truncate(keep);
        }
    }

    /// Stage one online vertex property update. An update of a row this
    /// transaction inserted folds into the staged insert row.
    pub(crate) fn stage_vertex_update(
        &self,
        label: LabelId,
        key: &IdKey,
        columns: PropertyRowList,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let table = self.staging_vertex_table(label)?;
        let columns = table.prepare_vertex_update(&columns)?;
        let buffer = self.txn_staging_buffer(ts)?;
        let mut guard = buffer.lock();
        if guard.pending_insert_id(label, key).is_some() {
            return guard.stage_update(label, key.clone(), columns);
        }
        if guard.has_pending_delete(label, key) {
            return Err(StorageError::vertex_not_found());
        }
        let id = match key {
            IdKey::Text(name) => table.get_internal_id(name, ts),
            IdKey::Int(n) => table.get_internal_id_by_i64(*n, ts),
        };
        let Some(id) = id else {
            return Err(StorageError::vertex_not_found());
        };
        guard.cache_resolution(label, key.clone(), id);
        guard.stage_update(label, key.clone(), columns)
    }

    /// Stage one online vertex column deletion. Only liveness is checked;
    /// column values are never validated.
    pub(crate) fn stage_vertex_property_delete(
        &self,
        label: LabelId,
        key: &IdKey,
        column: &str,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let table = self.staging_vertex_table(label)?;
        let buffer = self.txn_staging_buffer(ts)?;
        let mut guard = buffer.lock();
        if guard.pending_insert_id(label, key).is_some() {
            return guard.stage_property_delete(label, key.clone(), vec![Arc::from(column)]);
        }
        if guard.has_pending_delete(label, key) {
            return Err(StorageError::vertex_not_found());
        }
        let id = match key {
            IdKey::Text(name) => table.get_internal_id(name, ts),
            IdKey::Int(n) => table.get_internal_id_by_i64(*n, ts),
        };
        let Some(id) = id else {
            return Err(StorageError::vertex_not_found());
        };
        guard.cache_resolution(label, key.clone(), id);
        guard.stage_property_delete(label, key.clone(), vec![Arc::from(column)])
    }

    /// Stage one online vertex delete. Cancelling a staged insert drops that
    /// row and releases its reservation.
    pub(crate) fn stage_vertex_delete(
        &self,
        label: LabelId,
        key: &IdKey,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let table = self.staging_vertex_table(label)?;
        let buffer = self.txn_staging_buffer(ts)?;
        let mut guard = buffer.lock();
        if guard.pending_insert_id(label, key).is_some() {
            let cancelled = guard.stage_delete(label, key.clone())?;
            drop(guard);
            if let Some(id) = cancelled {
                self.release_staged_reservations(&[(label, id)]);
            }
            return Ok(());
        }
        if guard.has_pending_delete(label, key) {
            return Err(StorageError::vertex_not_found());
        }
        let id = match key {
            IdKey::Text(name) => table.get_internal_id(name, ts),
            IdKey::Int(n) => table.get_internal_id_by_i64(*n, ts),
        };
        let Some(id) = id else {
            return Err(StorageError::vertex_not_found());
        };
        guard.cache_resolution(label, key.clone(), id);
        guard.stage_delete(label, key.clone())?;
        Ok(())
    }

    /// Journal an index maintenance operation for commit-time replay.
    pub(crate) fn stage_vertex_index_op(
        &self,
        ts: Timestamp,
        op: StagedIndexOp,
    ) -> StorageResult<()> {
        let buffer = self.txn_staging_buffer(ts)?;
        buffer.lock().stage_index_op(op);
        Ok(())
    }

    // ── statement absorption ──────────────────────────────────────────────

    /// Fold a finished request-scoped [`WriteScope`] into the transaction
    /// buffer under a statement mark, so a mid-statement failure restores
    /// the buffer and settles every reservation the statement held without
    /// any global write.
    pub(crate) fn absorb_write_scope(
        &self,
        scope: &mut WriteScope,
        ts: Timestamp,
    ) -> StorageResult<()> {
        if scope.is_empty() {
            return Ok(());
        }
        let buffer = self.txn_staging_buffer(ts)?;
        let mark = buffer.lock().mark();
        if let Err(error) = self.absorb_write_scope_inner(&buffer, scope) {
            self.rollback_staging_to(&buffer, mark);
            let mut held: Vec<(LabelId, u32)> = Vec::new();
            for label in scope.labels() {
                held.extend(
                    scope
                        .rollback_label(label)
                        .into_iter()
                        .map(|id| (label, id)),
                );
            }
            self.release_staged_reservations(&held);
            return Err(error);
        }
        Ok(())
    }

    fn absorb_write_scope_inner(
        &self,
        buffer: &Arc<Mutex<TxnStaging>>,
        scope: &mut WriteScope,
    ) -> StorageResult<()> {
        for label in scope.labels() {
            let table = self.staging_vertex_table(label)?;
            for (key, reserved, props) in scope.take_inserts_for_label(label) {
                let evicted = buffer
                    .lock()
                    .stage_insert(label, key.clone(), reserved, props)?;
                if let Some(id) = evicted {
                    self.release_staged_reservations(&[(label, id)]);
                }
            }
            for (id, columns) in scope.take_updates_for_label(label) {
                let key = reverse_key(&table, id)?;
                let mut guard = buffer.lock();
                guard.cache_resolution(label, key.clone(), id);
                guard.stage_update(label, key, columns)?;
            }
            for (id, columns) in scope.take_property_deletes_for_label(label) {
                let key = reverse_key(&table, id)?;
                let mut guard = buffer.lock();
                guard.cache_resolution(label, key.clone(), id);
                guard.stage_property_delete(label, key, columns)?;
            }
            for id in scope.take_deletes_for_label(label) {
                let key = reverse_key(&table, id)?;
                let mut guard = buffer.lock();
                guard.cache_resolution(label, key.clone(), id);
                let cancelled = guard.stage_delete(label, key)?;
                drop(guard);
                if let Some(cancelled) = cancelled {
                    self.release_staged_reservations(&[(label, cancelled)]);
                }
            }
        }
        Ok(())
    }

    // ── commit apply ──────────────────────────────────────────────────────

    /// Install every staged row of one transaction into the main tables
    /// through the per-label point write channel (shard-index order inside
    /// each label is the table channel's), then replay the journalled index
    /// operations and seed the record caches. A failing label undoes the
    /// labels this call already applied; the buffer keeps whatever it still
    /// holds for the caller's abort cleanup. On success the buffer is
    /// removed and the applied `(label, ids)` mapping is returned so the
    /// caller can compensate a later durability failure.
    /// Approximate bytes staged by one transaction, in memory and spilled.
    /// Missing buffers stage nothing.
    pub(crate) fn staging_bytes_for(&self, transaction_id: TransactionId) -> u64 {
        self.persistent
            .txn_staging
            .get(&transaction_id)
            .map(|entry| entry.lock().staged_bytes())
            .unwrap_or(0)
    }

    /// Approximate bytes staged by every in-flight transaction.
    ///
    /// Reported under the `Background` memory category so admission and soft
    /// pressure see staging growth that never reaches the main tables.
    pub(crate) fn total_staging_bytes(&self) -> u64 {
        self.persistent
            .txn_staging
            .iter()
            .map(|entry| entry.value().lock().staged_bytes())
            .sum()
    }

    /// Approximate bytes of staged WAL redo held for all transactions.
    ///
    /// Uses the same deliberate overestimate as
    /// [`Self::staged_wal_bytes_for`] so the pressure trigger fires early
    /// rather than late.
    pub(crate) fn total_staged_wal_bytes(&self) -> u64 {
        const BYTES_PER_REDO_ENTRY: u64 = 256;
        let entries: usize = self
            .persistent
            .staged_wal
            .iter()
            .map(|entry| entry.value().len())
            .sum();
        entries as u64 * BYTES_PER_REDO_ENTRY
    }

    /// Hard-limit budget bytes backing this context's staging bounds.
    pub(crate) fn hard_limit_bytes(&self) -> u64 {
        self.persistent
            .resource_accounting
            .budget()
            .hard_limit_bytes
    }

    /// Approximate staged-WAL redo bytes held for one transaction. Edge
    /// bulk loads stage here (their tables commit per batch), so the
    /// group chunk sizer must see this alongside vertex staging.
    pub(crate) fn staged_wal_bytes_for(&self, transaction_id: TransactionId) -> u64 {
        // Overestimate per entry on purpose: the byte bound is a trigger,
        // and overshooting early only spills or chunks sooner.
        const BYTES_PER_REDO_ENTRY: u64 = 256;
        self.staged_wal_len_for(transaction_id) as u64 * BYTES_PER_REDO_ENTRY
    }

    /// Per-piece commit bookkeeping shared by spilled-run replay and
    /// memory pieces: record-cache insert (skipped inside bulk windows
    /// where resolution bypasses it) plus id-domain observation.
    fn record_commit_mapping(
        &self,
        label: LabelId,
        commit: &crate::vertex::vertex_table::sharded::CommitApplied,
        ts: Timestamp,
    ) {
        let bulk_window = self
            .persistent
            .persistence
            .as_ref()
            .is_some_and(|coordinator| coordinator.read().bulk_load_active());
        for (key, id) in &commit.mapping {
            if !bulk_window {
                let external = match key {
                    IdKey::Text(name) => name.as_str().to_string(),
                    IdKey::Int(n) => n.to_string(),
                };
                self.cache_inserted_vertex_id(label, &external, *id, ts);
            }
            match key {
                IdKey::Int(n) => self.observe_vertex_id_i64(label, *n),
                IdKey::Text(_) => self.observe_vertex_id_string(label),
            }
        }
    }

    pub(crate) fn apply_txn_staging(
        &self,
        transaction_id: TransactionId,
    ) -> StorageResult<Vec<AppliedLabel>> {
        let Some(buffer) = self
            .persistent
            .txn_staging
            .get(&transaction_id)
            .map(|entry| entry.clone())
        else {
            return Ok(Vec::new());
        };
        let ts = buffer.lock().write_ts();
        // A commit stamped after an in-progress checkpoint's snapshot
        // must not install rows into the tables being flushed; it waits
        // for the checkpoint pause to end. Older stamps proceed and the
        // checkpoint drain waits for them to settle.
        self.persistent
            .auto_commit_write_gate
            .wait_checkpoint_pause_after(ts);
        // The guard must not outlive this statement: a `for` expression would
        // keep it alive across the loop body, which locks the buffer again.
        let labels = buffer.lock().labels();
        // Piece sizing from the buffer's own byte estimate: each commit
        // piece stays under the piece budget no matter how large the
        // label grows, bounding the commit-merge spike that used to kill
        // large single-label imports.
        let (avg_row_bytes, piece_bytes) = {
            let guard = buffer.lock();
            let rows: usize = labels.iter().map(|l| guard.label_pending_rows(*l)).sum();
            let avg = if rows == 0 {
                256
            } else {
                (guard.staged_bytes() / rows as u64).max(64)
            };
            (avg, guard.commit_piece_bytes())
        };
        let piece_rows = ((piece_bytes / avg_row_bytes).max(1_000).min(500_000)) as usize;
        let mut applied: Vec<AppliedLabel> = Vec::new();
        for label in labels {
            // Spilled runs replay first, in spill order, one commit piece
            // per run. Memory drains after, in budgeted pieces.
            let spilled_paths: Vec<PathBuf> =
                buffer.lock().spilled_run_paths(label).into_iter().collect();
            for path in spilled_paths {
                let file_bytes = std::fs::read(&path).map_err(|e| {
                    self.undo_applied_staging(&applied);
                    StorageError::io_error(format!("staging spill replay failed: {e}"))
                })?;
                let file: SpilledRunFile = postcard::from_bytes(&file_bytes).map_err(|e| {
                    self.undo_applied_staging(&applied);
                    StorageError::deserialize_error(format!("staging spill decode failed: {e}"))
                })?;
                let _ = std::fs::remove_file(&path);
                buffer.lock().forget_spilled_run(&path);
                let mut scope_inserts = HashMap::new();
                for (key, reserved, properties) in file.rows {
                    scope_inserts.insert((label, key), (reserved, properties));
                }
                let mut scope = WriteScope::from_staged_with_property_deletes(
                    ts,
                    scope_inserts,
                    HashMap::new(),
                    HashSet::new(),
                    HashMap::new(),
                );
                if scope.is_empty() {
                    continue;
                }
                let commit = match self.commit_write_scope_tracked(label, &mut scope, ts) {
                    Ok(commit) => commit,
                    Err(error) => {
                        self.undo_applied_staging(&applied);
                        return Err(error);
                    }
                };
                self.record_commit_mapping(label, &commit, ts);
                self.mark_vertex_modified(label);
                applied.push(AppliedLabel::from_commit(label, ts, commit));
                if let Err(error) = self.replay_staged_index_ops(file.index_ops, ts) {
                    self.undo_applied_staging(&applied);
                    return Err(error);
                }
            }
            loop {
                // Invalidations are collected per piece: updates, deletes
                // and column deletions drain fully in the first piece, so
                // later pieces of the same label see empty maps.
                let invalidations: Vec<(IdKey, u32)> = {
                    let guard = buffer.lock();
                    let mut pairs = Vec::new();
                    for (key, _) in guard.update_rows(label) {
                        if let Some(id) = guard.resolve(label, key) {
                            pairs.push((key.clone(), id));
                        }
                    }
                    for (key, _) in guard.property_delete_rows(label) {
                        if let Some(id) = guard.resolve(label, key) {
                            pairs.push((key.clone(), id));
                        }
                    }
                    for key in guard.delete_keys(label) {
                        if let Some(id) = guard.resolve(label, key) {
                            pairs.push((key.clone(), id));
                        }
                    }
                    pairs
                };
                let mut scope = match buffer.lock().take_label_scope_budgeted(label, piece_rows) {
                    Ok(scope) => scope,
                    Err(error) => {
                        self.undo_applied_staging(&applied);
                        return Err(error);
                    }
                };
                if scope.is_empty() {
                    break;
                }
                let commit = match self.commit_write_scope_tracked(label, &mut scope, ts) {
                    Ok(commit) => commit,
                    Err(error) => {
                        self.undo_applied_staging(&applied);
                        return Err(error);
                    }
                };
                self.record_commit_mapping(label, &commit, ts);
                for (key, id) in invalidations {
                    let external = match &key {
                        IdKey::Text(name) => name.clone(),
                        IdKey::Int(n) => n.to_string(),
                    };
                    self.persistent
                        .cache_manager
                        .remove_cached_vertex_id(label, &external);
                    self.persistent
                        .cache_manager
                        .remove_cached_vertex(label, id);
                }
                self.mark_vertex_modified(label);
                applied.push(AppliedLabel::from_commit(label, ts, commit));
                let shard_ops = buffer.lock().take_index_ops_budgeted(piece_rows);
                if !shard_ops.is_empty() {
                    if let Err(error) = self.replay_staged_index_ops(shard_ops, ts) {
                        self.undo_applied_staging(&applied);
                        return Err(error);
                    }
                }
            }
        }
        let tail_ops = buffer.lock().take_index_ops();
        if !tail_ops.is_empty() {
            let maintenance = self.replay_staged_index_ops(tail_ops, ts);
            if let Err(error) = maintenance {
                self.undo_applied_staging(&applied);
                return Err(error);
            }
        }
        self.persistent.txn_staging.remove(&transaction_id);
        Ok(applied)
    }

    fn replay_staged_index_ops(&self, ops: Vec<StagedIndexOp>, ts: Timestamp) -> StorageResult<()> {
        use crate::engine::graph_storage::writer::index_maintenance;
        for op in ops {
            match op {
                StagedIndexOp::Insert {
                    space_id,
                    vid,
                    tag,
                    properties,
                } => index_maintenance::update_vertex_indexes(
                    self,
                    self.index_metadata_manager(),
                    space_id,
                    &vid,
                    &tag,
                    &properties,
                    ts,
                )?,
                StagedIndexOp::Update {
                    space_id,
                    vid,
                    tag,
                    properties,
                } => index_maintenance::refresh_vertex_indexes(
                    self,
                    self.index_metadata_manager(),
                    space_id,
                    &vid,
                    &tag,
                    &properties,
                    ts,
                )?,
                StagedIndexOp::Delete { space_id, vid, tag } => {
                    index_maintenance::delete_vertex_indexes(
                        self,
                        self.index_metadata_manager(),
                        space_id,
                        &vid,
                        &tag,
                        ts,
                    )?
                }
            }
        }
        Ok(())
    }

    /// Undo every mutation an [`Self::apply_txn_staging`] run already
    /// installed: deletes are revived, updates pop their version entry,
    /// inserts drop their keys. A durability failure after the apply (WAL
    /// append, index replay) leaves no committed-timestamp residue behind.
    pub(crate) fn undo_applied_staging(&self, applied: &[AppliedLabel]) {
        self.persistent.data_store.with_vertex_tables(|tables| {
            for entry in applied {
                if let Some(table) = tables.get(&entry.label) {
                    table.undo_applied_commit(&entry.commit, entry.write_ts);
                }
            }
        });
    }

    /// Drop one transaction's buffer, releasing every reservation it held.
    pub(crate) fn discard_txn_staging_for(&self, transaction_id: TransactionId) {
        if let Some(buffer) = self
            .persistent
            .txn_staging
            .get(&transaction_id)
            .map(|entry| entry.clone())
        {
            let released = buffer.lock().clear();
            self.release_staged_reservations(&released);
        }
        self.persistent.txn_staging.remove(&transaction_id);
    }
}

/// One label's installed mutations for later compensation.
pub(crate) struct AppliedLabel {
    pub(crate) label: LabelId,
    pub(crate) write_ts: Timestamp,
    commit: crate::vertex::vertex_table::sharded::CommitApplied,
}

impl AppliedLabel {
    fn from_commit(
        label: LabelId,
        write_ts: Timestamp,
        commit: crate::vertex::vertex_table::sharded::CommitApplied,
    ) -> Self {
        Self {
            label,
            write_ts,
            commit,
        }
    }
}

/// Reverse a global id to its external key through the owning table. A
/// staged row's id is only ever reverse-resolvable when the key is bound,
/// which holds for every update and delete a request scope carries.
fn reverse_key(table: &ShardedVertexTable, global_id: u32) -> StorageResult<IdKey> {
    table.get_external_id_raw(global_id).ok_or_else(|| {
        StorageError::db_error(format!(
            "staged vertex row {global_id} lost its key resolution"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_core::Value;

    fn key(id: i64) -> IdKey {
        IdKey::Int(id)
    }

    fn props(name: &str) -> PropertyRowList {
        vec![("name".into(), Value::from(name))]
    }

    #[test]
    fn insert_then_delete_cancels_both() {
        let mut staging = TxnStaging::new(10);
        assert_eq!(
            staging.stage_insert(1, key(7), 5, props("a")).unwrap(),
            None
        );
        assert_eq!(staging.stage_delete(1, key(7)).unwrap(), Some(5));
        assert!(staging.is_empty());
        assert!(staging.pending_insert_row(1, &key(7)).is_none());
        assert!(!staging.has_pending_delete(1, &key(7)));
    }

    #[test]
    fn delete_then_insert_folds_to_row_update() {
        let mut staging = TxnStaging::new(10);
        staging.cache_resolution(1, key(7), 3);
        assert_eq!(staging.stage_delete(1, key(7)).unwrap(), None);
        // The reservation of a re-inserted existing row names the bound id
        // and never enters the buffer.
        assert_eq!(
            staging.stage_insert(1, key(7), 3, props("b")).unwrap(),
            Some(3)
        );
        assert!(staging.inserts.is_empty());
        assert!(!staging.has_pending_delete(1, &key(7)));
        assert_eq!(
            staging.pending_update(1, &key(7)).unwrap(),
            props("b").as_slice()
        );
    }

    #[test]
    fn update_merges_into_staged_insert() {
        let mut staging = TxnStaging::new(10);
        staging.stage_insert(1, key(7), 5, props("a")).unwrap();
        staging
            .stage_update(1, key(7), vec![("age".into(), Value::from(3))])
            .unwrap();
        let row = &staging.pending_insert_row(1, &key(7)).unwrap().1;
        assert_eq!(row.len(), 2);
        assert_eq!(staging.pending_insert_id(1, &key(7)), Some(5));
        assert!(staging.updates.is_empty());
        assert_eq!(staging.len(), 1);
    }

    #[test]
    fn delete_swallows_earlier_updates() {
        let mut staging = TxnStaging::new(10);
        staging.cache_resolution(1, key(7), 3);
        staging
            .stage_update(1, key(7), vec![("age".into(), Value::from(3))])
            .unwrap();
        assert_eq!(staging.stage_delete(1, key(7)).unwrap(), None);
        assert!(staging.updates.is_empty());
        assert!(staging.has_pending_delete(1, &key(7)));
        assert_eq!(staging.len(), 1);
    }

    #[test]
    fn later_write_overwrites_staged_insert() {
        let mut staging = TxnStaging::new(10);
        staging.stage_insert(1, key(7), 5, props("a")).unwrap();
        // Restating with the buffer's held id keeps it.
        assert_eq!(
            staging.stage_insert(1, key(7), 5, props("b")).unwrap(),
            None
        );
        // Restating with a fresh id supersedes the held reservation for the
        // caller to release.
        assert_eq!(
            staging.stage_insert(1, key(7), 9, props("c")).unwrap(),
            Some(5)
        );
        assert_eq!(staging.len(), 1);
        assert_eq!(staging.pending_insert_id(1, &key(7)), Some(9));
        assert_eq!(
            staging.pending_insert_row(1, &key(7)).unwrap().1,
            props("c").as_slice()
        );
    }

    #[test]
    fn rollback_to_mark_restores_entries_and_reports_ids() {
        let mut staging = TxnStaging::new(10);
        staging.stage_insert(1, key(7), 5, props("a")).unwrap();
        let mark = staging.mark();
        // Statement two cancels the insert and re-inserts with a fresh id.
        assert_eq!(staging.stage_delete(1, key(7)).unwrap(), Some(5));
        staging.stage_insert(1, key(7), 8, props("z")).unwrap();
        staging
            .stage_update(1, key(7), vec![("age".into(), Value::from(2))])
            .unwrap();
        let outcome = staging.rollback_to(mark);
        assert_eq!(outcome.released, vec![(1, 8)]);
        assert_eq!(outcome.reclaimed, vec![(1, key(7), 5)]);
        // The pre-statement insert row is restored intact with its id.
        assert_eq!(
            staging.pending_insert_row(1, &key(7)).unwrap().1,
            props("a").as_slice()
        );
        assert_eq!(staging.pending_insert_id(1, &key(7)), Some(5));
        assert!(staging.updates.is_empty());
        assert!(!staging.has_pending_delete(1, &key(7)));
    }

    #[test]
    fn rollback_of_new_statement_rows_empties_them() {
        let mut staging = TxnStaging::new(10);
        staging.cache_resolution(1, key(9), 4);
        let mark = staging.mark();
        staging.stage_insert(1, key(7), 5, props("a")).unwrap();
        // The cancelling delete hands id 5 straight back to the caller.
        assert_eq!(staging.stage_delete(1, key(7)).unwrap(), Some(5));
        staging.stage_delete(1, key(9)).unwrap();
        let outcome = staging.rollback_to(mark);
        // Nothing remained in the buffer at rollback time, so no net id
        // movement: id 5 was already released by the caller.
        assert!(outcome.released.is_empty());
        assert!(outcome.reclaimed.is_empty());
        assert!(staging.is_empty());
    }

    #[test]
    fn take_label_scope_resolves_ids_and_drains() {
        let mut staging = TxnStaging::new(10);
        staging.stage_insert(1, key(7), 5, props("a")).unwrap();
        staging.cache_resolution(1, key(9), 4);
        staging.stage_delete(1, key(9)).unwrap();
        let mut scope = staging.take_label_scope(1).unwrap();
        assert_eq!(scope.write_ts(), 10);
        let inserts = scope.take_inserts_for_label(1);
        assert_eq!(inserts.len(), 1);
        assert_eq!(inserts[0].1, 5);
        assert_eq!(scope.take_deletes_for_label(1), vec![4]);
        assert!(staging.is_empty());
    }

    #[test]
    fn take_label_scope_requires_resolution() {
        let mut staging = TxnStaging::new(10);
        staging.updates.insert((1, key(7)), props("a"));
        assert!(staging.take_label_scope(1).is_err());
    }

    #[test]
    fn rejects_cross_timestamp_staging() {
        let staging = TxnStaging::new(10);
        assert!(staging.ensure_same_write_ts(11).is_err());
    }

    #[test]
    fn budgeted_take_drains_label_in_pieces() {
        let mut staging = TxnStaging::new(10);
        for id in 0..5 {
            staging
                .stage_insert(1, key(id), id as u32, props("a"))
                .unwrap();
        }
        let mut scope = staging.take_label_scope_budgeted(1, 2).unwrap();
        assert_eq!(scope.take_inserts_for_label(1).len(), 2);
        assert!(staging.labels().contains(&1));
        let mut scope = staging.take_label_scope_budgeted(1, 10).unwrap();
        assert_eq!(scope.take_inserts_for_label(1).len(), 3);
        assert!(!staging.labels().contains(&1));
    }

    #[test]
    fn partial_take_keeps_statement_rollback_working() {
        let mut staging = TxnStaging::new(10);
        let mark = staging.mark();
        for id in 0..3 {
            staging
                .stage_insert(1, key(id), id as u32, props("a"))
                .unwrap();
        }
        let mut scope = staging.take_label_scope_budgeted(1, 1).unwrap();
        assert_eq!(scope.take_inserts_for_label(1).len(), 1);
        let rollback = staging.rollback_to(mark);
        assert!(staging.labels().iter().all(|l| *l != 1));
        assert_eq!(rollback.released.len(), 2);
    }

    #[test]
    fn byte_threshold_spills_integer_label_to_disk() {
        let mut staging = TxnStaging::new_with_memory(10, 1, 1 << 20);
        for id in 0..3 {
            staging
                .stage_insert(1, key(id), id as u32, props("a"))
                .unwrap();
        }
        // Threshold 1 spills on every insert; integer keys make the label
        // eligible. All three rows end up on disk, none in memory.
        assert_eq!(staging.spilled_runs.len(), 3);
        assert!(staging.inserts.is_empty());
        let total: usize = staging.spilled_runs.iter().map(|run| run.rows).sum();
        assert_eq!(total, 3);
        let paths = staging.spilled_run_paths(1);
        assert_eq!(paths.len(), 3);
        assert!(paths[0].exists());
        let bytes = std::fs::read(&paths[0]).unwrap();
        let file: SpilledRunFile = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(file.rows.len(), 1);
        // Mutations of spilled-but-uncommitted keys fail loudly.
        let err = staging.stage_update(1, key(0), props("b")).unwrap_err();
        assert!(err.to_string().contains("spilled"));
        // Updates of other keys still stage normally.
        staging.cache_resolution(1, key(99), 42);
        staging.stage_update(1, key(99), props("c")).unwrap();
        // Rollback drops the spill files with the buffer.
        let dir = staging.spill_dir.clone().unwrap();
        drop(staging);
        assert!(!dir.exists());
    }

    #[test]
    fn text_keyed_labels_keep_count_wall() {
        let mut staging = TxnStaging::new_with_memory(10, 1, 1 << 20);
        let tkey = IdKey::Text("n".to_string());
        staging
            .stage_insert(1, tkey.clone(), 7, props("a"))
            .unwrap();
        // Text keys never spill: the range guard cannot cover them.
        assert!(staging.spilled_runs.is_empty());
        assert!(staging.pending_insert_row(1, &tkey).is_some());
    }

    #[test]
    fn budgeted_index_drain_bounds_shard_replay() {
        let mut staging = TxnStaging::new(10);
        for i in 0..5 {
            staging.stage_index_op(StagedIndexOp::Delete {
                space_id: 1,
                vid: Value::BigInt(i),
                tag: "n".to_string(),
            });
        }
        let first = staging.take_index_ops_budgeted(2);
        assert_eq!(first.len(), 2);
        let second = staging.take_index_ops_budgeted(10);
        assert_eq!(second.len(), 3);
        assert!(staging.take_index_ops().is_empty());
    }
}
