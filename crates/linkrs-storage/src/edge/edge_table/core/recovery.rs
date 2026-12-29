//! Checkpoint wrappers, integrity audit and WAL replay.

use super::EdgeStore;
use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};
use std::path::Path;

/// WAL torn-tail policy for [`EdgeStore::load_with_wal_recovery`].
///
/// The default stays fail-closed: a torn tail rejects the open and only
/// an explicit repair truncates. The truncating mode is for single-node
/// restarts without an operator, and it always reports what it dropped.
/// Read-only diagnosis stays on [`EdgeStore::diagnose_edge_wal_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeWalRecoveryMode {
    /// Reject the open on any torn tail.
    Strict,
    /// Truncate the torn tail at the last valid entry, then load and
    /// report the salvaged prefix with the discarded bytes.
    TruncateTornTail,
}

impl EdgeStore {
    /// Whether this table may skip the flush and reuse the previous
    /// published checkpoint's files.
    ///
    /// Clean means no logical change since the last published checkpoint:
    /// no pending record-form fence, no property dirt, and no topology or
    /// column dirt in either direction. Representation-only maintenance
    /// (freeze, compaction, version GC) may still have run; carried files
    /// stay a consistent older snapshot with identical logical content, so
    /// skipping them is safe. The checkpoint caller additionally gates on
    /// the table-level checkpoint tracker, so a missed write-time mark on
    /// either layer forces a full flush instead of a stale carryover.
    pub(crate) fn checkpoint_carryover_eligible(&self) -> bool {
        if self.migration_pending_checkpoint || self.properties_dirty {
            return false;
        }
        self.out_csr.dirty_group_ids().is_empty()
            && self.in_csr.dirty_group_ids().is_empty()
            && self.out_csr.column_dirty_group_ids().is_empty()
            && self.in_csr.column_dirty_group_ids().is_empty()
    }

    /// Carry the previous published checkpoint's files into a fresh table
    /// directory without re-flushing.
    ///
    /// Hardlinks every regular file except the live write-ahead log, so the
    /// new directory is a complete snapshot the unchanged restore path
    /// reads directly. Returns `false` (the caller falls back to a full
    /// flush) when the previous directory lacks the group manifest. Any
    /// link failure errors so the caller flushes instead of publishing a
    /// partial directory.
    pub(crate) fn carryover_checkpoint_from(
        &mut self,
        prev_dir: &Path,
        new_dir: &Path,
    ) -> StorageResult<bool> {
        use super::super::checkpoint::layout::GROUPS_MANIFEST_FILE;
        if !prev_dir.join(GROUPS_MANIFEST_FILE).exists() {
            return Ok(false);
        }
        std::fs::create_dir_all(new_dir)?;
        let entries = std::fs::read_dir(prev_dir)?.collect::<Result<Vec<_>, _>>()?;
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Derived caches are rebuilt by the load side; linking them
            // would alias inodes the live process rewrites in place.
            if name_str == "edge_wal.bin"
                || name_str.ends_with(".tmp")
                || name_str.contains(".tmp.")
                || name_str.starts_with('.')
                || linkrs_sync::checkpoint_manifest::is_derived_sidecar(&entry.path())
            {
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            }
            let target = new_dir.join(&name);
            if target.exists() {
                std::fs::remove_file(&target)?;
            }
            std::fs::hard_link(entry.path(), &target).map_err(|e| {
                StorageError::io_error(format!(
                    "checkpoint carryover link failed for {}: {e}",
                    target.display()
                ))
            })?;
        }
        crate::compression::sync_dir(new_dir)?;
        // Same post-flush tail as a real flush: live redo owns the new
        // directory from here, and the previous directory keeps its own
        // log untouched for the retained snapshot.
        self.checkpoint_fenced = false;
        self.wal_dir = Some(new_dir.to_path_buf());
        let _ = super::super::wal::truncate(new_dir);
        Ok(true)
    }

    pub(crate) fn set_checkpoint_fence(&mut self) {
        self.checkpoint_fenced = true;
    }

    pub(crate) fn clear_checkpoint_fence(&mut self) {
        self.checkpoint_fenced = false;
    }

    pub(crate) fn is_checkpoint_fenced(&self) -> bool {
        self.checkpoint_fenced
    }

    /// Record that a live-directory flush persisted this table outside
    /// a checkpoint tree, consuming local dirt marks.
    pub(crate) fn note_live_dir_flush(&mut self) {
        self.live_flush_pending = true;
    }

    pub(crate) fn live_flush_pending(&self) -> bool {
        self.live_flush_pending
    }

    /// Clear the live-flush mark after a checkpoint publishing this
    /// table's current state has succeeded.
    pub(crate) fn clear_live_flush_pending(&mut self) {
        self.live_flush_pending = false;
    }

    pub fn flush<P: AsRef<std::path::Path>>(
        &mut self,
        path: P,
        compression: crate::compression::CompressionType,
    ) -> StorageResult<crate::edge::EdgeCheckpointKind> {
        self.flush_with_carryover(path, compression, None)
    }

    /// Flush to a checkpoint directory, carrying clean per-group files
    /// over from the previous published checkpoint when supplied.
    pub fn flush_with_carryover<P: AsRef<std::path::Path>>(
        &mut self,
        path: P,
        compression: crate::compression::CompressionType,
        carryover_dir: Option<&Path>,
    ) -> StorageResult<crate::edge::EdgeCheckpointKind> {
        let path = path.as_ref();
        let crate::compression::CompressionType::Zstd { level } = compression;
        let page_size = crate::compression::DEFAULT_PAGE_SIZE;
        self.flush_incremental_with_carryover(path, page_size, level, carryover_dir)
    }

    pub fn load<P: AsRef<std::path::Path>>(&mut self, path: P) -> StorageResult<()> {
        self.load_incremental(path.as_ref())
    }

    /// Read-only WAL diagnosis for an offline table directory.
    ///
    /// Never mutates the log. Reports the last valid entry boundary and the
    /// salvageable operation count. The load path stays fail-closed; run this
    /// after a torn-tail load failure, then trigger repair explicitly.
    pub fn diagnose_edge_wal_at<P: AsRef<std::path::Path>>(
        path: P,
    ) -> StorageResult<super::super::wal::EdgeWalDiagnosis> {
        super::super::wal::diagnose_ops(path.as_ref())
    }

    /// Explicit offline WAL repair for a table directory.
    ///
    /// Truncates the log at the last valid entry and returns the salvaged
    /// operation count. Only run while no writer holds the table, under the
    /// same single-writer discipline as every other mutation. Never called by
    /// the load path.
    pub fn repair_edge_wal_at<P: AsRef<std::path::Path>>(path: P) -> StorageResult<usize> {
        super::super::wal::discard_torn_tail(path.as_ref())
    }

    /// Explicit offline WAL repair with a full before/after report.
    ///
    /// Same fail-closed contract as [`Self::repair_edge_wal_at`]: the load
    /// path defaults to reject, only this explicit call truncates, and the
    /// returned report carries the salvaged prefix plus the discarded tail
    /// byte counts with diagnostic logs on both sides.
    pub fn repair_edge_wal_at_reported<P: AsRef<std::path::Path>>(
        path: P,
    ) -> StorageResult<super::super::wal::EdgeWalRepairReport> {
        super::super::wal::discard_torn_tail_reported(path.as_ref())
    }

    /// Load a checkpoint with an explicit WAL torn-tail policy.
    ///
    /// `Strict` behaves exactly like [`Self::load`]. `TruncateTornTail`
    /// runs the same explicit repair [`Self::repair_edge_wal_at_reported`]
    /// performs before loading, and returns its report so the discarded
    /// tail stays observable instead of silent. Repair still requires sole
    /// ownership of the table directory.
    pub fn load_with_wal_recovery<P: AsRef<std::path::Path>>(
        &mut self,
        path: P,
        mode: EdgeWalRecoveryMode,
    ) -> StorageResult<Option<super::super::wal::EdgeWalRepairReport>> {
        match mode {
            EdgeWalRecoveryMode::Strict => {
                self.load(path)?;
                Ok(None)
            }
            EdgeWalRecoveryMode::TruncateTornTail => {
                let report = Self::repair_edge_wal_at_reported(&path)?;
                self.load(path)?;
                Ok(Some(report))
            }
        }
    }

    /// Unattended single-node restart entry: truncates a torn WAL tail (if
    /// any), loads, and logs the repair report for audit ingestion.
    ///
    /// Server restart paths without an operator call this instead of
    /// [`Self::load`]. The report is logged at warn level when a repair ran
    /// and returned to the caller for audit storage; `Strict` behavior is
    /// unchanged for attended opens.
    pub fn load_for_unattended_restart<P: AsRef<std::path::Path>>(
        &mut self,
        path: P,
    ) -> StorageResult<Option<super::super::wal::EdgeWalRepairReport>> {
        let report = self.load_with_wal_recovery(path, EdgeWalRecoveryMode::TruncateTornTail)?;
        if let Some(ref r) = report {
            log::warn!(
                "edge WAL torn tail truncated on unattended restart: {:?}",
                r
            );
        }
        Ok(report)
    }

    /// Fail-closed cross-copy audit used by [`EdgeStore::load`].
    ///
    /// Damage detection only: returns `(orphan property mappings, orphan CSR
    /// rows, live authority orphans)`. A nonzero count signals corrupt files
    /// or a write-path regression; callers reject the load. Crash consistency
    /// itself comes from the checkpoint commit protocol (groups before
    /// metadata, manifest published last with its tail embedded in
    /// `meta.bin`), not from this audit.
    ///
    /// One CSR traversal feeds both the orphan-row count and the live
    /// authority check, so the load path pays a single pass over both
    /// directions instead of two.
    pub(crate) fn copy_audit(&self) -> (usize, usize, usize) {
        // Streaming bitmap audit: authority presence and physical CSR
        // presence each take one bit per id in the table id space, so
        // the audit peak stays at two bitsets (a few bits per edge)
        // instead of two sorted id columns plus their sorts. Edge ids
        // are table-allocated dense values, which is what makes the
        // bitset exact rather than probabilistic.
        struct IdBits {
            words: Vec<u64>,
        }
        impl IdBits {
            fn with_capacity_for(max_id: u64) -> Self {
                Self {
                    words: vec![0; (max_id / 64 + 1) as usize],
                }
            }
            fn set(&mut self, id: u64) {
                let word = (id / 64) as usize;
                if word >= self.words.len() {
                    self.words.resize(word + 1, 0);
                }
                self.words[word] |= 1u64 << (id % 64);
            }
            fn get(&self, id: u64) -> bool {
                self.words
                    .get((id / 64) as usize)
                    .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
            }
        }
        let id_ceiling = self.mvcc.edge_timestamps.max_edge_id();
        let mut authority_bits = IdBits::with_capacity_for(id_ceiling);
        self.mvcc
            .edge_timestamps
            .for_each_entry(|edge_id, _| authority_bits.set(edge_id.0));
        let mut csr_bits = IdBits::with_capacity_for(id_ceiling);
        let mut orphan_csr_rows = 0usize;
        for (_, nbr) in self.out_csr.iter_all().chain(self.in_csr.iter_all()) {
            if !authority_bits.get(nbr.edge_id.0) {
                orphan_csr_rows += 1;
            }
            csr_bits.set(nbr.edge_id.0);
        }
        let mut orphan_mappings = 0usize;
        {
            let mvcc = &self.mvcc;
            let mut count_orphan = |edge_id: linkrs_core::types::EdgeId| {
                if !mvcc.edge_timestamps.contains_key(&edge_id) {
                    orphan_mappings += 1;
                }
            };
            if let Err(e) = self.properties.for_each_edge_id(&mut count_orphan) {
                log::warn!("copy audit property walk failed: {e}");
            }
        }
        let mut live_orphans = 0usize;
        self.mvcc.edge_timestamps.for_each_entry(|edge_id, ts| {
            if ts.delete_ts == Timestamp::MAX && !csr_bits.get(edge_id.0) {
                live_orphans += 1;
            }
        });
        (orphan_mappings, orphan_csr_rows, live_orphans)
    }

    /// Orphan property mappings plus orphan CSR rows.
    /// Audit-only (load path plus tests); a nonzero count means corrupt files
    /// or a write-path regression.
    ///
    /// Live-authority orphans (a live authority entry with no CSR row) are
    /// reported separately by [`EdgeStore::live_authority_orphans`] and also
    /// reject the load. The single-slot form rejects conflicting overwrites,
    /// so any such orphan indicates a regression, never an expected overwrite.
    pub fn loaded_copy_mismatches(&self) -> (usize, usize) {
        let (orphan_mappings, orphan_csr_rows, _) = self.copy_audit();
        (orphan_mappings, orphan_csr_rows)
    }

    /// Live authority entries with no CSR row in either direction.
    /// Audit-only (load path plus tests); a nonzero count means a past
    /// silent overwrite orphaned the authority record.
    pub fn live_authority_orphans(&self) -> usize {
        let (_, _, live_orphans) = self.copy_audit();
        live_orphans
    }

    /// Authority-versus-projection drift report.
    ///
    /// Single audit entry for the version-truth contract: the authority map
    /// owns every creation/deletion stamp, CSR cold halves and property row
    /// stamps are projections for collection only. Walks both CSR directions
    /// plus the property mappings and reports every divergence as a string:
    /// orphan rows/mappings, live authority orphans, and per-edge
    /// `delete_ts` (or deleted-state) mismatches between a projection and
    /// the authority. Empty means no drift. Load and reclaim paths fail
    /// closed on any nonzero presence subset; this report adds the stamp
    /// comparison so maintenance-time drift fails loudly instead of
    /// continuing silently.
    pub fn audit_copy_drift(&self) -> Vec<String> {
        self.audit_copy_drift_counted().0
    }

    /// Single-pass form of [`Self::audit_copy_drift`]: the drift
    /// report and the orphan counters come from one `copy_audit`
    /// walk, so reporting callers never pay two full-table audits
    /// (each with its own sorted id columns) for one verdict.
    pub(crate) fn audit_copy_drift_counted(&self) -> (Vec<String>, (usize, usize, usize)) {
        let mut drift = Vec::new();
        let (orphan_mappings, orphan_csr_rows, live_orphans) = self.copy_audit();
        if orphan_mappings > 0 {
            drift.push(format!("orphan property mappings={}", orphan_mappings));
        }
        if orphan_csr_rows > 0 {
            drift.push(format!("orphan CSR rows={}", orphan_csr_rows));
        }
        if live_orphans > 0 {
            drift.push(format!("live authority orphans={}", live_orphans));
        }
        // Orphan rows surface on both legs; collect and dedup by sorted
        // id word instead of a full-table hash set, then report in id
        // order after the walk.
        let mut orphan_ids: Vec<linkrs_core::types::EdgeId> = Vec::new();
        for (_, nbr) in self.out_csr.iter_all().chain(self.in_csr.iter_all()) {
            match self.mvcc.edge_timestamps.get(&nbr.edge_id) {
                None => {
                    orphan_ids.push(nbr.edge_id);
                }
                Some(info) => {
                    if info.delete_ts != nbr.delete_ts {
                        drift.push(format!(
                            "edge {:?} delete_ts drift: authority={} csr={}",
                            nbr.edge_id, info.delete_ts, nbr.delete_ts
                        ));
                    }
                }
            }
        }
        orphan_ids.sort_unstable();
        orphan_ids.dedup();
        for edge_id in orphan_ids {
            drift.push(format!("edge {:?} has CSR row but no authority", edge_id));
        }
        if !self.properties.is_inline_stub() {
            let mut visit = |edge_id| {
                let authority_deleted = self
                    .mvcc
                    .edge_timestamps
                    .get(&edge_id)
                    .map(|info| info.delete_ts != linkrs_core::types::Timestamp::MAX);
                match authority_deleted {
                    None => {
                        drift.push(format!(
                            "edge {:?} has property row but no authority",
                            edge_id
                        ));
                    }
                    Some(expected) => {
                        let gid = self.property_owner_of(edge_id);
                        let row_deleted = self
                            .properties
                            .row_deleted_for_edge(gid, edge_id)
                            .unwrap_or(None);
                        if row_deleted != Some(expected) {
                            drift.push(format!("edge {:?} property deleted-state drift", edge_id));
                        }
                    }
                }
            };
            if let Err(e) = self.properties.for_each_edge_id(&mut visit) {
                drift.push(format!("property audit walk failed: {e}"));
            }
        }
        (drift, (orphan_mappings, orphan_csr_rows, live_orphans))
    }

    /// On-demand authority-versus-projection audit with metric emission.
    ///
    /// Runs the same [`EdgeStore::audit_copy_drift`] report the load,
    /// freeze and reclaim paths enforce, and additionally emits the three
    /// orphan counters through the table metrics registry so drift is
    /// observable when operators trigger it. Read-only: never mutates table
    /// state. Callers are manual diagnostics and tests; maintenance passes
    /// only refresh lag gauges and never run this full-table walk on a timer.
    pub fn audit_and_report(&self) -> Vec<String> {
        let (drift, (orphan_mappings, orphan_csr_rows, live_orphans)) =
            self.audit_copy_drift_counted();
        if let Some(stats) = &self.stats_manager {
            stats.add_value_with_amount(
                linkrs_metrics::MetricType::EdgeOrphanMappings,
                orphan_mappings as u64,
            );
            stats.add_value_with_amount(
                linkrs_metrics::MetricType::EdgeOrphanRows,
                orphan_csr_rows as u64,
            );
            stats.add_value_with_amount(
                linkrs_metrics::MetricType::EdgeLiveAuthorityOrphans,
                live_orphans as u64,
            );
        }
        drift
    }

    /// Replay one write-ahead log operation idempotently.
    ///
    /// Called only during load recovery with `wal_dir` cleared so replayed
    /// commits never append back to the log. Inserts skip on
    /// `EdgeAlreadyExists`, deletes treat a missing edge (no match) as done
    /// and keep cross-timestamp conflicts as errors, updates overwrite the
    /// same value, and schema changes skip when already applied, so a
    /// repeated replay yields the same state.
    pub(crate) fn replay_one_wal_op(
        &mut self,
        op: super::super::wal::EdgeWalOp,
    ) -> StorageResult<()> {
        match op {
            super::super::wal::EdgeWalOp::Insert {
                src,
                dst,
                rank,
                properties,
                create_ts,
            } => match self.insert_edge(src, dst, rank, &properties, create_ts) {
                Ok(()) => Ok(()),
                Err(e)
                    if e.kind()
                        == linkrs_core::error::storage::StorageErrorKind::EdgeAlreadyExists =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            },
            super::super::wal::EdgeWalOp::Delete {
                src,
                dst,
                rank,
                delete_ts,
            } => match self.delete_edge(src, dst, rank, delete_ts) {
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            },
            super::super::wal::EdgeWalOp::PropertyUpdate {
                src,
                dst,
                rank,
                prop_name,
                value,
                ts,
            } => {
                self.update_edge_property(src, dst, rank, &prop_name, &value, ts)?;
                Ok(())
            }
            super::super::wal::EdgeWalOp::SchemaAdd {
                name,
                data_type,
                nullable,
                default,
            } => {
                if self.properties.has_property(&name) {
                    return Ok(());
                }
                self.prepare_add_property(name.clone(), data_type, nullable, default)?;
                if let Err(e) = self.fill_pending_add_property() {
                    let _ = self.abort_pending_add_property();
                    return Err(e);
                }
                match self.publish_pending_add_property() {
                    Ok(()) => Ok(()),
                    Err(e)
                        if e.kind()
                            == linkrs_core::error::storage::StorageErrorKind::ColumnAlreadyExists =>
                    {
                        let _ = self.abort_pending_add_property();
                        Ok(())
                    }
                    Err(e) => {
                        let _ = self.abort_pending_add_property();
                        Err(e)
                    }
                }
            }
            super::super::wal::EdgeWalOp::SchemaDrop { name } => {
                if !self.properties.has_property(&name) {
                    return Ok(());
                }
                match self.remove_property(&name) {
                    Ok(()) => Ok(()),
                    Err(e)
                        if e.kind()
                            == linkrs_core::error::storage::StorageErrorKind::ColumnNotFound =>
                    {
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            super::super::wal::EdgeWalOp::SchemaRename { old_name, new_name } => {
                // Already-applied (published then truncated window) skips;
                // any other missing column is genuine damage and propagates.
                if self.properties.has_property(&new_name)
                    && !self.properties.has_property(&old_name)
                {
                    return Ok(());
                }
                self.rename_property(&old_name, &new_name)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EdgeStore;
    use crate::edge::edge_table::config::EdgeTableConfig;
    use crate::edge::{EdgeSchema, EdgeStrategy, RecordForm};
    use crate::types::StoragePropertyDef;
    use linkrs_core::types::{CommitLsn, DataType, EdgeId, Timestamp};
    use linkrs_core::Value;

    fn audit_table() -> EdgeStore {
        let schema = EdgeSchema {
            label_id: 0,
            label_name: "knows".into(),
            src_label: 0,
            dst_label: 0,
            properties: vec![StoragePropertyDef {
                name: "weight".into(),
                data_type: DataType::Double,
                nullable: false,
                default_value: Some(Value::Double(0.0)),
            }],
            oe_strategy: EdgeStrategy::Multiple,
            ie_strategy: EdgeStrategy::Multiple,
            schema_version: 1,
            record_form: RecordForm::default(),
        };
        EdgeStore::with_config(schema, EdgeTableConfig::default()).unwrap()
    }

    #[test]
    fn audit_covers_write_delete_rollback_compaction_freeze_serving_checkpoint() {
        let mut table = audit_table();
        assert!(table.audit_copy_drift().is_empty());

        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        table
            .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
            .unwrap();
        table
            .insert_edge(1, 2, 0, &[("weight".into(), Value::Double(3.0))], 100)
            .unwrap();
        assert!(table.audit_copy_drift().is_empty());

        assert!(table.delete_edge(0, 1, 0, 150).unwrap());
        assert!(table.audit_copy_drift().is_empty());

        assert!(table.revert_delete_edge(0, 1, 0, 150).unwrap());
        assert!(table.has_edge(0, 1, 0, 200));
        assert!(table.audit_copy_drift().is_empty());

        assert!(table.delete_edge(0, 1, 0, 160).unwrap());
        let watermarks =
            linkrs_transaction::MvccWatermarks::from_parts(300, 300, None, CommitLsn::ZERO);
        table
            .compact_csr_only_with_watermarks(&watermarks, 0, 0.2)
            .expect("drift-free compaction passes");
        assert!(table.audit_copy_drift().is_empty());

        table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
        table.freeze_group(false, 0, Timestamp::MAX, 0.0).unwrap();
        assert!(table.audit_copy_drift().is_empty());
        table.unfreeze_group(true, 0).unwrap();
        table.unfreeze_group(false, 0).unwrap();
        assert!(table.audit_copy_drift().is_empty());

        let dir = tempfile::tempdir().expect("temporary edge table directory");
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush succeeds");
        let mut loaded = audit_table();
        loaded.load(dir.path()).expect("load succeeds");
        assert!(loaded.audit_copy_drift().is_empty());
        assert_eq!(loaded.out_edges(0, 500).len(), 1);
        assert!(loaded.has_edge(0, 2, 0, 500));
        assert!(!loaded.has_edge(0, 1, 0, 500));
    }

    #[test]
    fn wal_recovery_mode_strict_rejects_truncate_repairs_torn_tail() {
        use super::EdgeWalRecoveryMode;
        use std::io::Write as _;
        let mut table = audit_table();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        let dir = tempfile::tempdir().expect("temporary edge table directory");
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush succeeds");
        // Torn tail: length prefix claims a payload the file does not hold.
        let wal_path = dir.path().join("edge_wal.bin");
        {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&wal_path)
                .expect("torn wal writable");
            file.write_all(&128u64.to_le_bytes())
                .expect("torn prefix writable");
            file.write_all(&[9u8, 9, 9]).expect("torn body writable");
        }
        let mut strict_table = audit_table();
        assert!(strict_table.load(dir.path()).is_err());
        let mut strict_mode = audit_table();
        assert!(strict_mode
            .load_with_wal_recovery(dir.path(), EdgeWalRecoveryMode::Strict)
            .is_err());
        let mut repaired = audit_table();
        let report = repaired
            .load_with_wal_recovery(dir.path(), EdgeWalRecoveryMode::TruncateTornTail)
            .expect("truncating recovery loads");
        let report = report.expect("truncating recovery always reports");
        assert!(report.repaired);
        assert_eq!(report.torn_bytes, 11);
        assert!(repaired.audit_copy_drift().is_empty());
        assert!(repaired.has_edge(0, 1, 0, 500));
    }

    #[test]
    fn strict_property_reads_fence_pre_floor_history_after_reload() {
        let mut table = audit_table();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        table
            .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 200)
            .unwrap();
        let dir = tempfile::tempdir().expect("temporary edge table directory");
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush succeeds");
        let mut loaded = audit_table();
        loaded.load(dir.path()).expect("load succeeds");
        // Dropped version chains start a new epoch at the maximum creation
        // stamp: the older row has no retained history below the floor.
        let err = loaded
            .properties
            .try_get_projected_physical_by_edge_id(0, EdgeId(0), 150, None)
            .expect_err("pre-floor history must fail closed");
        assert!(err.to_string().contains("floor"));
        assert!(loaded
            .properties
            .try_get_projected_physical_by_edge_id(0, EdgeId(0), 250, None)
            .expect("post-floor read serves")
            .is_some());
        let batch_err = loaded
            .properties
            .try_get_projected_physical_batch_by_edge_ids(0, &[EdgeId(0), EdgeId(1)], 150, None)
            .expect_err("pre-floor batch must fail closed");
        assert!(batch_err.to_string().contains("floor"));
        assert_eq!(
            loaded
                .properties
                .try_get_projected_physical_batch_by_edge_ids(0, &[EdgeId(0), EdgeId(1)], 250, None)
                .expect("post-floor batch serves")
                .len(),
            2
        );
    }

    #[test]
    fn audit_and_report_emits_orphan_counters() {
        use linkrs_metrics::{MetricType, StatsManager};
        let mut table = audit_table();
        let stats = std::sync::Arc::new(StatsManager::new());
        table.set_stats_manager(stats.clone());
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        assert!(table.audit_and_report().is_empty());
        assert_eq!(
            stats.get_value(MetricType::EdgeOrphanMappings).unwrap_or(0),
            0
        );
        assert_eq!(stats.get_value(MetricType::EdgeOrphanRows).unwrap_or(0), 0);
        assert_eq!(
            stats
                .get_value(MetricType::EdgeLiveAuthorityOrphans)
                .unwrap_or(0),
            0
        );

        // Injected authority-only deletion surfaces as drift and reaches
        // the counters through the same report.
        table.mvcc.record_deletion(EdgeId(0), 50);
        assert!(!table.audit_and_report().is_empty());
    }

    #[test]
    fn reclaim_refusal_reports_orphan_counters() {
        use linkrs_metrics::{MetricType, StatsManager};
        let mut table = audit_table();
        let stats = std::sync::Arc::new(StatsManager::new());
        table.set_stats_manager(stats.clone());
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        // The refusal gate counts orphans, not stamp drift: drop the
        // authority record so both CSR directions and the property row
        // dangle.
        table.mvcc.edge_timestamps.remove(&EdgeId(0));
        let watermarks =
            linkrs_transaction::MvccWatermarks::from_parts(300, 300, None, CommitLsn::ZERO);
        assert!(table
            .reclaim_authority_with_watermarks(&watermarks, 0)
            .is_err());
        let reported = stats.get_value(MetricType::EdgeOrphanMappings).unwrap_or(0)
            + stats.get_value(MetricType::EdgeOrphanRows).unwrap_or(0)
            + stats
                .get_value(MetricType::EdgeLiveAuthorityOrphans)
                .unwrap_or(0);
        assert!(reported > 0, "reclaim refusal must emit orphan counters");
        // Storage refusal never flows through the import discard counters:
        // the two layers keep distinct metric names by construction.
        assert_eq!(
            stats.get_value(MetricType::ImportAcceptedRows).unwrap_or(0),
            0
        );
        assert_eq!(
            stats.get_value(MetricType::ImportDroppedRows).unwrap_or(0),
            0
        );
    }

    #[test]
    fn replay_window_skips_table_wal_append_and_sync() {
        // During transaction-WAL replay the table log append (and
        // its per-row fsync) is redundant: the transaction WAL is
        // the durable source and the post-replay checkpoint
        // truncates this log. The window flag must leave the file
        // untouched for inserts and property updates alike, and
        // normal appends must resume the moment it disarms.
        let mut table = audit_table();
        let dir = tempfile::tempdir().expect("temporary edge table directory");
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush succeeds");
        let wal_path = dir.path().join("edge_wal.bin");
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        let appended = std::fs::metadata(&wal_path)
            .expect("normal insert appends to the table log")
            .len();
        assert!(appended > 0);

        table.set_recovery_spill_active(true);
        table
            .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
            .unwrap();
        table
            .update_edge_property(0, 1, 0, "weight", &Value::Double(9.0), 110)
            .unwrap();
        table.set_recovery_spill_active(false);
        assert_eq!(
            std::fs::metadata(&wal_path)
                .expect("table log readable")
                .len(),
            appended,
            "replay window must not grow the table log"
        );
        assert!(table.has_edge(0, 2, 0, 200));

        table
            .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 120)
            .unwrap();
        assert!(
            std::fs::metadata(&wal_path)
                .expect("table log readable")
                .len()
                > appended,
            "normal appends resume after the window disarms"
        );
    }

    #[test]
    fn batch_existence_reports_live_deleted_and_missing() {
        let mut table = audit_table();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        table
            .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
            .unwrap();
        table.delete_edge(0, 2, 0, 150).unwrap();
        let exists = table
            .edges_exist_batch(&[(0, 1, 0), (0, 2, 0), (1, 2, 0), (0, 1, 7)], 200)
            .expect("batch existence succeeds");
        assert_eq!(exists, vec![true, false, false, false]);
    }

    #[test]
    fn injected_authority_drift_is_reported_not_silent() {
        let mut table = audit_table();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        assert!(table.audit_copy_drift().is_empty());

        table.mvcc.record_deletion(EdgeId(0), 50);
        let drift = table.audit_copy_drift();
        assert!(
            !drift.is_empty(),
            "authority-only deletion must surface as drift"
        );
    }

    #[test]
    fn injected_property_drift_is_reported_not_silent() {
        let mut table = audit_table();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        assert!(table.audit_copy_drift().is_empty());

        assert!(table
            .properties
            .mark_deleted(0, EdgeId(0), 120)
            .expect("mark deleted"));
        let drift = table.audit_copy_drift();
        assert!(
            !drift.is_empty(),
            "property-only deletion must surface as drift"
        );
    }

    #[test]
    fn reuse_cutoff_only_refreshes_from_watermarks() {
        let mut table = audit_table();
        assert_eq!(
            table.out_csr.tombstone_reuse_cutoff(),
            Timestamp::MAX,
            "fresh tables disable reuse"
        );

        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        assert!(table.delete_edge(0, 1, 0, 150).unwrap());
        table.maybe_run_auto_maintenance();
        assert_eq!(
            table.out_csr.tombstone_reuse_cutoff(),
            Timestamp::MAX,
            "pin-cache maintenance must never refresh the reuse hint"
        );

        let watermarks =
            linkrs_transaction::MvccWatermarks::from_parts(200, 200, None, CommitLsn::ZERO);
        table.maybe_run_auto_maintenance_with_watermarks(&watermarks, 0);
        assert_eq!(table.out_csr.tombstone_reuse_cutoff(), 200);
        assert_eq!(table.in_csr.tombstone_reuse_cutoff(), 200);

        table.out_csr.clear_tombstone_reuse_cutoff();
        assert_eq!(
            table.out_csr.tombstone_reuse_cutoff(),
            Timestamp::MAX,
            "unrefreshed tables degrade to no reuse"
        );

        table.out_csr.set_tombstone_reuse_cutoff(200);
        table.out_csr.set_tombstone_reuse_cutoff(150);
        assert_eq!(
            table.out_csr.tombstone_reuse_cutoff(),
            150,
            "stale values only narrow reuse"
        );
    }
}
