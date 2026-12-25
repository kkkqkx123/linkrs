use super::super::EdgeStore;
use crate::edge::edge_table::staging::{EdgeStagingBatch, StagedInsert};
use crate::edge::edge_table::wal;
use linkrs_core::types::EdgeId;
use linkrs_core::{StorageError, StorageResult};
use std::collections::HashMap;

impl EdgeStore {

    /// Create an empty staging batch for one atomic group of edge writes.
    pub fn staging_batch() -> EdgeStagingBatch {
        EdgeStagingBatch::new()
    }

    /// Commit one staging batch atomically.
    ///
    /// Entries apply in stage order with batch prefix effects: a later entry
    /// observes earlier entries of the same batch. An insert cancelled by a
    /// later delete of the same key leaves no tombstone and no visible edge;
    /// a delete followed by an insert of the same key rebuilds. Staged writes
    /// stay invisible to every read until commit. Prevalidation failures leave
    /// committed state untouched. When a late failure still occurs, only the
    /// entries this batch already applied are rolled back; committed data from
    /// other batches is never touched. Dropping a batch without committing
    /// discards it with no residue. Cancelled inserts consume at most the
    /// monotonic edge-id counter, never visible state.
    ///
    /// Crash-atomic boundary: the batch is the atomic unit. Logical redo is
    /// appended to the write-ahead log before any topology, timestamp or
    /// property mutation, and replay is idempotent (inserts skip on
    /// `EdgeAlreadyExists`, deletes treat missing edges as done), so a crash
    /// at any point replays to either the whole batch visible or the whole
    /// batch invisible. A torn apply can never leave single-direction
    /// topology or ownerless timestamps behind: the load-time copy audit
    /// counts such residue and rejects the load fail-closed. The manifest
    /// publish order (group shards before metadata, manifest file last with
    /// its tail embedded in `meta.bin`) is unchanged; only this contract and
    /// its tests are new.
    ///
    /// Returns the number of net applied entries (inserts plus deletes,
    /// excluding batch-cancelled pairs).
    pub fn commit_staging_batch(&mut self, batch: EdgeStagingBatch) -> StorageResult<usize> {
        self.commit_staging_batch_with_sync(batch, true)
    }

    /// Staging commit with an explicit table-log durability choice.
    /// `wal_sync = false` defers the fsync to the transaction commit point;
    /// pass false only for explicit-transaction staging, where uncommitted
    /// redo needs no durability barrier.
    pub fn commit_staging_batch_with_sync(
        &mut self,
        mut batch: EdgeStagingBatch,
        wal_sync: bool,
    ) -> StorageResult<usize> {
        if !self.is_open {
            return Err(StorageError::storage_not_open());
        }
        if self.migration_pending_checkpoint {
            return Err(StorageError::invalid_operation(
                "table requires a checkpoint after record-form switch before further writes"
                    .to_string(),
            ));
        }
        let defer_delete_merge = batch.defer_delete_merge();
        if batch.insert_count() > 0 && !self.schema.has_out() && !self.schema.has_in() {
            return Err(StorageError::invalid_operation(
                "Cannot insert edge: table stores neither direction".to_string(),
            ));
        }
        self.prevalidate_staging_batch(&batch)?;
        let plan = self.staging_group_plan(&batch);
        if !plan.is_empty() {
            log::debug!(
                "edge table '{}' commit split across {} owner groups for {} staged entries",
                self.label_name,
                plan.len(),
                batch.len(),
            );
        }
        let max_ts = batch.max_timestamp();
        let mut inserts = batch.take_inserts();
        let deletes = batch.take_deletes();
        let order = batch.take_order();
        // One owned property vector serves both the WAL redo and the apply:
        // the redo serializes from the moved values and the apply below
        // takes them back, so neither stage clones string payloads.
        let mut ops = Vec::with_capacity(order.len());
        for ord in &order {
            if ord.is_insert {
                let ins = &mut inserts[ord.slot];
                ops.push(wal::EdgeWalOp::Insert {
                    src: ins.src,
                    dst: ins.dst,
                    rank: ins.rank,
                    properties: std::mem::take(&mut ins.properties),
                    create_ts: ins.create_ts,
                });
            } else {
                let del = &deletes[ord.slot];
                ops.push(wal::EdgeWalOp::Delete {
                    src: del.src,
                    dst: del.dst,
                    rank: del.rank,
                    delete_ts: del.delete_ts,
                });
            }
        }
        // During the recovery replay window this append is skipped
        // entirely: the transaction WAL is the durable source and
        // the post-replay checkpoint truncates the table log.
        self.append_table_wal(&ops, wal_sync)?;
        if order.is_empty() {
            return Ok(0);
        }
        self.reserve_topology_for_inserts(&inserts);

        // Recycled working buffers: cleared, not reallocated, and handed
        // back on every exit path below so the next commit reuses them.
        let mut scratch = self.commit_scratch.take();
        scratch.reset(inserts.len(), deletes.len());
        let applied_inserts = &mut scratch.applied_inserts;
        let insert_by_key = &mut scratch.insert_by_key;
        let applied_deletes = &mut scratch.applied_deletes;
        for (op_index, ord) in order.iter().enumerate() {
            if ord.is_insert {
                let (src, dst, rank, create_ts, properties) = match &mut ops[op_index] {
                    wal::EdgeWalOp::Insert {
                        src,
                        dst,
                        rank,
                        properties,
                        create_ts,
                    } => (
                        *src,
                        *dst,
                        *rank,
                        *create_ts,
                        std::mem::take(properties),
                    ),
                    _ => {
                        let err = self.rollback_applied_batch(
                            applied_deletes,
                            applied_inserts,
                            StorageError::db_error(
                                "staging batch order diverged from WAL ops".to_string(),
                            ),
                        );
                        self.commit_scratch = scratch;
                        return Err(err);
                    }
                };
                match self.apply_staged_insert(src, dst, rank, properties, create_ts) {
                    Ok(edge_id) => {
                        let entry = (src, dst, rank, edge_id, create_ts);
                        applied_inserts.push(entry);
                        insert_by_key.insert((src, dst, rank), entry);
                    }
                    Err(e) => {
                        let err = self.rollback_applied_batch(applied_deletes, applied_inserts, e);
                        self.commit_scratch = scratch;
                        return Err(err);
                    }
                }
            } else {
                let del = &deletes[ord.slot];
                let key = (del.src, del.dst, del.rank);
                if let Some((src, dst, rank, edge_id, ts)) = insert_by_key.remove(&key) {
                    self.erase_applied_insert(src, dst, rank, edge_id, ts);
                    applied_inserts.retain(|(_, _, _, eid, _)| *eid != edge_id);
                    continue;
                }
                match self.apply_staged_delete(del.src, del.dst, del.rank, del.delete_ts) {
                    Ok(Some(edge_id)) => {
                        applied_deletes.push((del.src, del.dst, del.rank, edge_id, del.delete_ts));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let err = self.rollback_applied_batch(applied_deletes, applied_inserts, e);
                        self.commit_scratch = scratch;
                        return Err(err);
                    }
                }
            }
        }

        // Deferred deletes merge inside the committing call unless
        // the caller owns the merge point (batch buckets) or the
        // recovery window defers them to the post-replay flush.
        // Merging before the copy audit keeps the audit on the fully
        // stamped state, exactly like a directly applied delete.
        if !defer_delete_merge
            && !self.spill_applies()
            && !self.pending_delete_deltas.is_empty()
        {
            if let Err(e) = self.merge_pending_delete_deltas() {
                let err = self.rollback_applied_batch(applied_deletes, applied_inserts, e);
                self.commit_scratch = scratch;
                return Err(err);
            }
        }

        let applied = applied_inserts.len() + applied_deletes.len();
        if applied > 0 {
            // Hotspot observability: committed entries count once against
            // their owner group. Cancelled pairs never reach here.
            for (src, dst, _, _, _) in applied_inserts.iter().chain(applied_deletes.iter()) {
                let owner = self.owner_gid_for(*src, *dst);
                *self.group_write_counts.entry(owner).or_insert(0) += 1;
            }
            // Backpressure is observed, not dropped: an over-limit commit
            // warns and the maintenance pass below runs synchronously.
            let mut pressured = false;
            if let Some(ts) = max_ts {
                pressured = self.check_and_apply_write_backpressure(ts);
            }
            self.maybe_run_auto_maintenance();
            if pressured {
                log::warn!(
                    "edge table '{}' over mutable CSR budget, synchronous maintenance ran",
                    self.label_name
                );
            }
            for (_, _, _, edge_id, _) in applied_inserts.iter().chain(applied_deletes.iter()) {
                self.ensure_copies_consistent(*edge_id)?;
            }
            // Spill gate at the staging layer: every commit shape
            // (single insert, delete, batch) passes here, so neither
            // a replay tail nor an ordinary write batch can grow
            // dirty residency past its watermark unchecked. Replay
            // uses the window ceiling; ordinary writes use the
            // process soft budget. Groups this commit just touched
            // stay resident until the next check.
            if self.spill_applies()
                || crate::engine::page_frames::soft_budget() > 0
            {
                let mut touched_out: Vec<usize> = applied_inserts
                    .iter()
                    .chain(applied_deletes.iter())
                    .filter_map(|(src, _, _, _, _)| self.out_csr.group_of(*src))
                    .collect();
                let mut touched_in: Vec<usize> = applied_inserts
                    .iter()
                    .chain(applied_deletes.iter())
                    .filter_map(|(_, dst, _, _, _)| self.in_csr.group_of(*dst))
                    .collect();
                touched_out.sort_unstable();
                touched_out.dedup();
                touched_in.sort_unstable();
                touched_in.dedup();
                if self.spill_applies() {
                    self.enforce_recovery_spill_limit(&touched_out, &touched_in)?;
                } else {
                    self.enforce_write_spill_limit(&touched_out, &touched_in)?;
                }
            }
        }
        self.commit_scratch = scratch;
        Ok(applied)
    }

    /// Per-owner commit split for one staging batch.
    ///
    /// Pure routing helper: counts inserts and deletes per owner group so
    /// reservation, WAL grouping and future parallel applies stay
    /// group-local. No state change. The commit itself stays one serialized
    /// pass with prefix rollback, so any group failure still rolls back the
    /// whole batch and the caller observes one atomic commit.
    pub fn staging_group_plan(&self, batch: &EdgeStagingBatch) -> HashMap<u32, (usize, usize)> {
        let mut plan: HashMap<u32, (usize, usize)> = HashMap::new();
        for ins in batch.staged_inserts() {
            let owner = self.owner_gid_for(ins.src, ins.dst);
            let entry = plan.entry(owner).or_insert((0, 0));
            entry.0 += 1;
        }
        for del in batch.staged_deletes() {
            let owner = self.owner_gid_for(del.src, del.dst);
            let entry = plan.entry(owner).or_insert((0, 0));
            entry.1 += 1;
        }
        plan
    }

    /// Contention benchmark snapshot over committed write volume.
    ///
    /// Returns `(groups, total, max, skew)` where skew is max over mean.
    /// Decision gate for finer locking: partitioned lock-free applies or
    /// vertex-level locks are only introduced when this snapshot proves a
    /// bottleneck with measured data. The write path itself stays
    /// table-serialized under the single-writer discipline.
    pub fn write_contention_snapshot(&self) -> (usize, u64, u64, f64) {
        if self.group_write_counts.is_empty() {
            return (0, 0, 0, 1.0);
        }
        let groups = self.group_write_counts.len();
        let total: u64 = self.group_write_counts.values().sum();
        let max = self.group_write_counts.values().copied().max().unwrap_or(0);
        let mean = total as f64 / groups as f64;
        let skew = if mean > 0.0 { max as f64 / mean } else { 1.0 };
        (groups, total, max, skew)
    }

    /// Pre-size touched topology rows and property columns once for staged
    /// inserts.
    ///
    /// Counts inserts per bound endpoint per direction and sizes each row a
    /// single time at the packed density target (`PACKED_CSR_DENSITY = 0.8`,
    /// fixed with no tunable set), so the apply loop below lands in reserved
    /// gaps instead of growing overflow chunk by chunk. Property columns and
    /// row indexes are reserved once by batch size for the same reason.
    /// Sizing only; inserts still flow through the regular apply path so
    /// authority, properties, dirt and append logs stay exact. Failures leave
    /// at most empty groups behind.
    fn reserve_topology_for_inserts(&mut self, inserts: &[StagedInsert]) {
        if inserts.is_empty() {
            return;
        }
        let mut by_src: Vec<u32> = inserts.iter().map(|ins| ins.src).collect();
        by_src.sort_unstable();
        let mut out_counts: Vec<(u32, usize)> = Vec::new();
        for src in by_src {
            if let Some(last) = out_counts.last_mut() {
                if last.0 == src {
                    last.1 += 1;
                    continue;
                }
            }
            out_counts.push((src, 1));
        }
        let mut by_dst: Vec<u32> = inserts.iter().map(|ins| ins.dst).collect();
        by_dst.sort_unstable();
        let mut in_counts: Vec<(u32, usize)> = Vec::new();
        for dst in by_dst {
            if let Some(last) = in_counts.last_mut() {
                if last.0 == dst {
                    last.1 += 1;
                    continue;
                }
            }
            in_counts.push((dst, 1));
        }
        // Best-effort sizing only: the apply loop below reserves through the
        // routed insert path and reports real failures there. A reservation
        // miss here only leaves sizing undone, never corrupt state, so it is
        // observed and ignored rather than aborting the batch.
        // Single-direction tables reserve only the stored leg.
        if self.schema.has_out() {
            if let Err(e) = self.out_csr.reserve_for_batch(&out_counts) {
                log::debug!("reserve out topology skipped: {}", e);
            }
        }
        if self.schema.has_in() {
            if let Err(e) = self.in_csr.reserve_for_batch(&in_counts) {
                log::debug!("reserve in topology skipped: {}", e);
            }
        }
        self.properties.reserve_for_batch(inserts.len());
    }

    #[inline]
    pub(super) fn partial_revert_error(edge_id: EdgeId) -> StorageError {
        StorageError::invalid_operation(format!(
            "delete rollback failed for edge {:?}: partial direction revert",
            edge_id
        ))
    }
}
