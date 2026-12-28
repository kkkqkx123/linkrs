use super::super::EdgeStore;
use crate::edge::edge_table::staging::EdgeStagingBatch;
use crate::edge::MutableCsrTrait;
use crate::edge::{EdgePosition, INVALID_EDGE_ID};
use linkrs_core::types::{EdgeId, Timestamp};
use linkrs_core::{StorageError, StorageResult, Value};
use std::sync::Arc;

/// One incident edge removed by the vertex-scoped batch delete.
///
/// Carries the property snapshot taken before the batch applied, so the
/// engine layer can maintain its per-edge undo records and secondary
/// indexes without re-reading the deleted topology.
#[derive(Debug, Clone, PartialEq)]
pub struct IncidentDeletedEdge {
    pub src: u32,
    pub dst: u32,
    pub rank: i64,
    pub edge_id: EdgeId,
    pub properties: Vec<(Arc<str>, Value)>,
}

impl EdgeStore {
    /// Move one staged delete into the committed structures.
    ///
    /// Full-match endpoint semantics: one call deletes every live match for
    /// the endpoint key and reports the deleted count for rollback
    /// reconciliation. Returns the deleted edge id, or `None` when no edge
    /// matched.
    pub(super) fn apply_staged_delete(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        ts: Timestamp,
    ) -> StorageResult<Option<EdgeId>> {
        // Frozen groups reject deletes explicitly instead of reporting a
        // miss: the edge exists, only the layout refuses the write.
        // Single-direction tables check only the stored leg.
        if (self.schema.has_out() && self.out_csr.is_group_frozen_for(src))
            || (self.schema.has_in() && self.in_csr.is_group_frozen_for(dst))
        {
            return Err(StorageError::invalid_operation(format!(
                "frozen group rejects deletes: ({}, {}, {})",
                src, dst, rank
            )));
        }
        // Non-resident endpoint groups defer the whole delete: neither
        // leg is materialized here, and the merge at commit, batch end
        // or flush stamps both legs together.
        if let Some(delta_result) = self.try_record_delete_delta(src, dst, rank, ts) {
            return delta_result;
        }
        let dst_key = Self::edge_endpoint_key(dst, rank);
        let src_key = Self::edge_endpoint_key(src, rank);
        let has_out = self.schema.has_out();
        let has_in = self.schema.has_in();

        let edge_properties = if self.property_index.is_some() {
            self.get_edge(src, dst, rank, ts).map(|e| e.properties)
        } else {
            None
        };

        // Single-direction tables delete only the stored leg; dual tables
        // keep both legs consistent with rollback on partial match.
        if has_out && !has_in {
            return self.apply_staged_delete_single(src, dst_key, dst, rank, ts, true);
        }
        if has_in && !has_out {
            return self.apply_staged_delete_single(dst, src_key, src, rank, ts, false);
        }
        // Single-pass out-direction delete: stamp live matches in place while
        // collecting the first stamped id and its row position, so the merged
        // read above (for the index snapshot) is the only extra locate. A
        // zero count falls through to the miss path below which distinguishes
        // absence from conflict.
        let mut first_out: Option<(EdgeId, Option<EdgePosition>)> = None;
        let out_deleted = self.out_csr.delete_edge_by_dst_reporting_positioned(
            src,
            dst_key,
            ts,
            &mut |edge_id, position| {
                if first_out.is_none() {
                    first_out = Some((edge_id, position));
                }
            },
        );
        if out_deleted > 0 {
            let (edge_id, position) = first_out.expect("reported delete carries an id");
            if out_deleted > 1 {
                log::debug!(
                    "apply_staged_delete multi-match: ({}, {}, {}) out_deleted={}",
                    src,
                    dst,
                    rank,
                    out_deleted
                );
            }
            let mut noop_in = |_edge_id: EdgeId, _position: Option<EdgePosition>| {};
            let in_deleted =
                self.in_csr
                    .delete_edge_by_dst_reporting_positioned(dst, src_key, ts, &mut noop_in);
            if in_deleted == 0 {
                // Roll back the out-direction deletion to keep both sides
                // consistent. Count reconciliation: expected exactly one
                // in-direction match for the out edge just deleted. The
                // position captured by the reporting pass addresses the slot
                // directly; without one the edge-id scan is the fallback.
                let reverted = match position {
                    Some(slot) => self
                        .out_csr
                        .revert_delete_at_position(src, slot, edge_id, ts),
                    None => self.out_csr.revert_delete_by_edge_id(src, edge_id, ts),
                };
                if !reverted {
                    return Err(StorageError::invalid_operation(format!(
                        "delete rollback failed for edge {:?}: out-direction revert missed",
                        edge_id
                    )));
                }
                // Dual-leg inconsistency, already repaired by the revert
                // above: surface it in logs so callers can tell a repaired
                // inconsistency apart from a plain miss, which shares the
                // same `None` return.
                log::warn!(
                    "edge table '{}' delete ({}, {}, {}) hit a dual-leg mismatch \
                     and rolled the out leg back; reporting as miss",
                    self.label_name,
                    src,
                    dst,
                    rank,
                );
                return Ok(None);
            }
            if in_deleted > 1 {
                log::debug!(
                    "apply_staged_delete multi-match: ({}, {}, {}) in_deleted={}",
                    src,
                    dst,
                    rank,
                    in_deleted
                );
            }

            self.mvcc.record_edge_deletion(edge_id, ts);
            let _ = self
                .properties
                .mark_deleted(self.owner_gid_for(src, dst), edge_id, ts);
            self.update_property_index_on_delete(&edge_properties, src, dst, rank, ts);
            self.mark_properties_dirty();
            self.debug_assert_copies_consistent(edge_id);
            return Ok(Some(edge_id));
        }

        // Missed the merged read: distinguish absent edges from conflicting
        // re-deletes. Scan every physical generation sharing the endpoint
        // key and check each against the authority, so a stale tombstone
        // generation never masks the visible generation.
        let mut candidates: Vec<EdgeId> = Vec::new();
        self.out_csr.visit_physical(src, |nbr| {
            if nbr.endpoint == dst && nbr.rank == rank {
                candidates.push(nbr.edge_id);
            }
            true
        });
        for candidate in candidates {
            if let Some(info) = self.mvcc.edge_timestamps.get(&candidate) {
                if info.delete_ts != Timestamp::MAX && info.delete_ts != ts {
                    return Err(StorageError::write_write_conflict(format!(
                        "edge {:?} already deleted at ts={}, attempted delete at ts={}",
                        candidate, info.delete_ts, ts
                    )));
                }
            }
        }

        Ok(None)
    }

    /// Delete on a single-direction table: stamp the stored leg only.
    ///
    /// `bound` is the row address on the stored leg, `key` the endpoint key,
    /// `peer` the opposite endpoint kept for index bookkeeping. No cross-leg
    /// reconciliation runs because the missing leg stores nothing.
    fn apply_staged_delete_single(
        &mut self,
        bound: u32,
        key: linkrs_core::types::VertexId,
        peer: u32,
        rank: i64,
        ts: Timestamp,
        is_out: bool,
    ) -> StorageResult<Option<EdgeId>> {
        let (src, dst) = if is_out { (bound, peer) } else { (peer, bound) };
        if let Some(delta_result) = self.try_record_delete_delta(src, dst, rank, ts) {
            return delta_result;
        }
        let edge_properties = if self.property_index.is_some() {
            self.get_edge(src, dst, rank, ts).map(|e| e.properties)
        } else {
            None
        };
        let mut first: Option<(EdgeId, Option<EdgePosition>)> = None;
        let deleted = if is_out {
            self.out_csr.delete_edge_by_dst_reporting_positioned(
                bound,
                key,
                ts,
                &mut |edge_id, position| {
                    if first.is_none() {
                        first = Some((edge_id, position));
                    }
                },
            )
        } else {
            self.in_csr.delete_edge_by_dst_reporting_positioned(
                bound,
                key,
                ts,
                &mut |edge_id, position| {
                    if first.is_none() {
                        first = Some((edge_id, position));
                    }
                },
            )
        };
        if deleted == 0 {
            let mut candidates: Vec<EdgeId> = Vec::new();
            let want_endpoint = if is_out { dst } else { src };
            let csr = if is_out { &self.out_csr } else { &self.in_csr };
            csr.visit_physical(bound, |nbr| {
                if nbr.endpoint == want_endpoint && nbr.rank == rank {
                    candidates.push(nbr.edge_id);
                }
                true
            });
            for candidate in candidates {
                if let Some(info) = self.mvcc.edge_timestamps.get(&candidate) {
                    if info.delete_ts != Timestamp::MAX && info.delete_ts != ts {
                        return Err(StorageError::write_write_conflict(format!(
                            "edge {:?} already deleted at ts={}, attempted delete at ts={}",
                            candidate, info.delete_ts, ts
                        )));
                    }
                }
            }
            return Ok(None);
        }
        let (edge_id, _) = first.expect("reported delete carries an id");
        self.mvcc.record_edge_deletion(edge_id, ts);
        let _ = self
            .properties
            .mark_deleted(self.owner_gid_for(src, dst), edge_id, ts);
        self.update_property_index_on_delete(&edge_properties, src, dst, rank, ts);
        self.mark_properties_dirty();
        self.debug_assert_copies_consistent(edge_id);
        Ok(Some(edge_id))
    }

    /// Erase one batch-applied insert during batch rollback.
    ///
    /// Physical removal across all copies; tolerates absence so rollback
    /// stays total even under partial application.
    pub(super) fn erase_applied_insert(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        edge_id: EdgeId,
        ts: Timestamp,
    ) {
        let properties = self.erased_edge_index_pairs(src, dst, edge_id);
        if self.schema.has_out() {
            self.out_csr.rollback_insert(src, edge_id);
        }
        if self.schema.has_in() {
            self.in_csr.rollback_insert(dst, edge_id);
        }
        let _ = self
            .properties
            .remove_row_for_edge(self.owner_gid_for(src, dst), edge_id);
        self.mvcc.remove_edge_timestamps(edge_id);
        self.edge_owner.remove(&edge_id);
        if self.property_index.is_some() {
            let outcomes: Vec<(Arc<str>, StorageResult<()>, u64)> =
                if let Some(ref mut index) = self.property_index {
                    properties
                        .iter()
                        .map(|(prop_name, prop_value)| {
                            let started = std::time::Instant::now();
                            let result = index.delete(prop_name, prop_value, src, dst, rank, ts);
                            let latency = started.elapsed().as_millis() as u64;
                            (prop_name.clone(), result, latency)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            for (prop_name, result, latency) in outcomes {
                let _ = self.note_index_result(&prop_name, result, latency);
            }
        }
        self.mark_properties_dirty();
        self.debug_assert_copies_consistent(edge_id);
    }

    /// `wal_sync = false` defers the table-log fsync to the transaction
    /// commit point; callers pass false only for explicit-transaction
    /// staging, where uncommitted redo needs no durability barrier.
    pub fn delete_edge(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        ts: Timestamp,
    ) -> StorageResult<bool> {
        self.delete_edge_with_sync(src, dst, rank, ts, true)
    }

    /// Single-edge delete with an explicit table-log durability choice.
    /// `wal_sync = false` defers the fsync to the transaction commit point;
    /// pass false only for explicit-transaction staging, where uncommitted
    /// redo needs no durability barrier.
    pub fn delete_edge_with_sync(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        ts: Timestamp,
        wal_sync: bool,
    ) -> StorageResult<bool> {
        if !self.is_open {
            return Err(StorageError::storage_not_open());
        }

        // Single-entry staging commit: the batch owns the two-direction
        // write, so the out/in rollback lives in one place.
        let mut batch = EdgeStagingBatch::new();
        batch.stage_delete(src, dst, rank, ts);
        Ok(self.commit_staging_batch_with_sync(batch, wal_sync)? > 0)
    }

    /// Delete many edges by key in a single staging commit.
    ///
    /// One prevalidation and one commit carry the whole batch with the same
    /// all-or-nothing semantics as repeated `delete_edge` calls: entries
    /// apply in slice order and a mid-batch failure rolls the applied prefix
    /// back with the table untouched afterwards. Keys never created report
    /// no error and consume no tombstone, mirroring the single-delete
    /// no-op; re-deleting an already-deleted edge fails the batch like the
    /// single path. Returns the number of net applied deletes.
    pub fn delete_edges_batch(
        &mut self,
        keys: &[(u32, u32, i64)],
        ts: Timestamp,
        defer_delete_merge: bool,
    ) -> StorageResult<usize> {
        if !self.is_open {
            return Err(StorageError::storage_not_open());
        }

        // Bucket deletes by source group before staging: neighbors in
        // one node group share a shell decode, so ascending source
        // order pays one materialization per group per pass instead of
        // one per key. Duplicate keys stay adjacent under the stable
        // sort, which preserves the repeated-delete outcome.
        let mut sorted: Vec<(u32, u32, i64)> = keys.to_vec();
        sorted.sort();
        let mut batch = EdgeStagingBatch::new();
        batch.set_defer_delete_merge(defer_delete_merge);
        for (src, dst, rank) in &sorted {
            batch.stage_delete(*src, *dst, *rank, ts);
        }
        self.commit_staging_batch(batch)
    }

    /// Delete every authority-live incident edge of one vertex in one batch.
    ///
    /// `out_row` addresses the vertex on the stored out leg and `in_row` on
    /// the stored in leg; the two address spaces differ when the endpoint
    /// labels do, so the caller resolves each side separately and passes
    /// `None` for a side holding nothing. Missing legs read as empty, never
    /// as an error.
    ///
    /// Collection sees exactly what per-edge cascade deletes would: edges
    /// visible through the version authority at `ts`. One prevalidation,
    /// one topology pass and one commit carry the whole fanout, reusing the
    /// dual-leg consistency and prefix-rollback semantics of the regular
    /// delete path. A frozen group holding any collected edge fails the
    /// whole batch closed with the table untouched. The returned edges
    /// carry their pre-delete property snapshot for engine-level undo and
    /// index maintenance, ordered by edge id.
    pub fn delete_incident_edges_of_vertex(
        &mut self,
        out_row: Option<u32>,
        in_row: Option<u32>,
        ts: Timestamp,
    ) -> StorageResult<Vec<IncidentDeletedEdge>> {
        if !self.is_open {
            return Err(StorageError::storage_not_open());
        }
        // Out-leg entries first so the stable sort below keeps them ahead of
        // the same logical edge seen from the in leg; dedup then keeps one
        // delete per logical edge.
        let mut keys: Vec<(u32, u32, i64, EdgeId)> = Vec::new();
        if let Some(row) = out_row {
            if self.schema.has_out() {
                self.out_csr.visit_physical(row, |nbr| {
                    if nbr.edge_id != INVALID_EDGE_ID && self.is_visible(nbr.edge_id, ts) {
                        keys.push((row, nbr.endpoint, nbr.rank, nbr.edge_id));
                    }
                    true
                });
            }
        }
        if let Some(row) = in_row {
            if self.schema.has_in() {
                self.in_csr.visit_physical(row, |nbr| {
                    if nbr.edge_id != INVALID_EDGE_ID && self.is_visible(nbr.edge_id, ts) {
                        keys.push((nbr.endpoint, row, nbr.rank, nbr.edge_id));
                    }
                    true
                });
            }
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        keys.sort_by_key(|(_, _, _, edge_id)| edge_id.0);
        keys.dedup_by_key(|(_, _, _, edge_id)| *edge_id);

        let mut staged: Vec<IncidentDeletedEdge> = Vec::with_capacity(keys.len());
        let mut batch = EdgeStagingBatch::new();
        for (src, dst, rank, edge_id) in &keys {
            staged.push(IncidentDeletedEdge {
                src: *src,
                dst: *dst,
                rank: *rank,
                edge_id: *edge_id,
                properties: self.properties_for_edge(*edge_id, ts),
            });
            batch.stage_delete(*src, *dst, *rank, ts);
        }
        self.commit_staging_batch(batch)?;
        // The batch is all-or-nothing: a failure above returns with the
        // table untouched, so every staged key is gone here. Re-checking
        // authority visibility keeps the return contract exact even if a
        // future apply path ever reports a silent miss.
        staged.retain(|edge| !self.is_visible(edge.edge_id, ts));
        Ok(staged)
    }

    /// Batch-delete all incident edges of multiple vertices in one staging
    /// commit. Each `(out_row, in_row)` pair identifies one vertex's rows in
    /// the two CSR directions. Edges deduplicated by edge ID across the
    /// entire batch, so bidirectional edges and shared endpoints are deleted
    /// exactly once. Returns edges ordered by edge ID.
    pub fn delete_incident_edges_of_vertices(
        &mut self,
        vertex_rows: &[(Option<u32>, Option<u32>)],
        ts: Timestamp,
    ) -> StorageResult<Vec<IncidentDeletedEdge>> {
        if !self.is_open {
            return Err(StorageError::storage_not_open());
        }
        let mut keys: Vec<(u32, u32, i64, EdgeId)> = Vec::new();
        for &(out_row, in_row) in vertex_rows {
            if let Some(row) = out_row {
                if self.schema.has_out() {
                    self.out_csr.visit_physical(row, |nbr| {
                        if nbr.edge_id != INVALID_EDGE_ID && self.is_visible(nbr.edge_id, ts) {
                            keys.push((row, nbr.endpoint, nbr.rank, nbr.edge_id));
                        }
                        true
                    });
                }
            }
            if let Some(row) = in_row {
                if self.schema.has_in() {
                    self.in_csr.visit_physical(row, |nbr| {
                        if nbr.edge_id != INVALID_EDGE_ID && self.is_visible(nbr.edge_id, ts) {
                            keys.push((nbr.endpoint, row, nbr.rank, nbr.edge_id));
                        }
                        true
                    });
                }
            }
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        keys.sort_by_key(|(_, _, _, edge_id)| edge_id.0);
        keys.dedup_by_key(|(_, _, _, edge_id)| *edge_id);

        let mut staged: Vec<IncidentDeletedEdge> = Vec::with_capacity(keys.len());
        let mut batch = EdgeStagingBatch::new();
        for (src, dst, rank, edge_id) in &keys {
            staged.push(IncidentDeletedEdge {
                src: *src,
                dst: *dst,
                rank: *rank,
                edge_id: *edge_id,
                properties: self.properties_for_edge(*edge_id, ts),
            });
            batch.stage_delete(*src, *dst, *rank, ts);
        }
        self.commit_staging_batch(batch)?;
        staged.retain(|edge| !self.is_visible(edge.edge_id, ts));
        Ok(staged)
    }

    /// Physically erase an edge inserted by an uncommitted transaction.
    ///
    /// Insert-undo path: unlike a user delete (logical deletion through
    /// `delete_edge`), aborting an insert must leave no trace in any of the
    /// three copies — otherwise the aborted edge would stay visible inside
    /// its snapshot window and leave a permanent tombstone. Every step
    /// tolerates absence, so replaying the undo (abort re-drive, WAL
    /// recovery re-application) is idempotent.
    pub fn erase_edge(&mut self, src: u32, dst: u32, rank: i64, ts: Timestamp) -> bool {
        let Some(edge_id) = self.edge_id_of(src, dst, rank, ts) else {
            return false;
        };
        let properties = self.erased_edge_index_pairs(src, dst, edge_id);
        if self.schema.has_out() {
            self.out_csr.rollback_insert(src, edge_id);
        }
        if self.schema.has_in() {
            self.in_csr.rollback_insert(dst, edge_id);
        }
        let _ = self
            .properties
            .remove_row_for_edge(self.owner_gid_for(src, dst), edge_id);
        self.mvcc.remove_edge_timestamps(edge_id);
        self.edge_owner.remove(&edge_id);
        if self.property_index.is_some() {
            let outcomes: Vec<(Arc<str>, StorageResult<()>, u64)> =
                if let Some(ref mut index) = self.property_index {
                    properties
                        .iter()
                        .map(|(prop_name, prop_value)| {
                            let started = std::time::Instant::now();
                            let result = index.delete(prop_name, prop_value, src, dst, rank, ts);
                            let latency = started.elapsed().as_millis() as u64;
                            (prop_name.clone(), result, latency)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            for (prop_name, result, latency) in outcomes {
                let _ = self.note_index_result(&prop_name, result, latency);
            }
        }
        self.debug_assert_copies_consistent(edge_id);
        true
    }

    /// Property pairs the secondary index must forget when one edge is
    /// physically erased, whichever record form currently holds the row.
    ///
    /// Bundled rows keep their word in the inline column, so the columnar
    /// read sees no rows there and the inline legs are probed instead.
    /// Columnar rows read their newest stored values directly.
    fn erased_edge_index_pairs(
        &self,
        src: u32,
        dst: u32,
        edge_id: EdgeId,
    ) -> Vec<(Arc<str>, Value)> {
        if !self.is_bundled() {
            return match self
                .properties
                .latest_properties_by_edge_id(self.owner_gid_for(src, dst), edge_id)
            {
                Ok(Some(props)) => props,
                Ok(None) => Vec::new(),
                Err(e) => {
                    log::warn!("erased edge property read failed: {e}");
                    Vec::new()
                }
            };
        }
        let lookup_src = if self.schema.has_out() { src } else { dst };
        self.bundled_index_pairs_for_erase(lookup_src, edge_id)
    }
}

/// Per-entry merge progress for deferred delete deltas. Kept beside the
/// entry while merging so a failure unwinds exactly what this merge
/// already stamped, recorded or spilled.
struct DeltaMergeEntry {
    delta: crate::edge::edge_table::staging::PendingDeleteDelta,
    stamped_out: bool,
    stamped_in: bool,
    tombstoned: bool,
}

impl EdgeStore {
    /// Whether one group currently holds a heap variant (not a shell,
    /// not a frozen mapped variant). Only heap groups take deletes
    /// directly; every other shape defers to a delta.
    fn group_heap_resident(&self, outgoing: bool, gid: usize) -> bool {
        let set = if outgoing {
            &self.out_csr
        } else {
            &self.in_csr
        };
        !set.group_is_shell(gid)
            && matches!(set.group_variant(gid), Some(variant) if !matches!(variant, crate::edge::CsrVariant::Frozen(_)))
    }

    /// Deferred-delete entry point for staged deletes. Returns `Some`
    /// when the delete was handled here (recorded as a delta, already
    /// deleted at this timestamp, or absent) and `None` when every
    /// stored leg is heap-resident and the caller runs the direct
    /// path. Presence and conflict checks walk the stored leg's
    /// physical rows, which reads mapped pages directly on frozen
    /// groups and hits the shell cache on shelled groups.
    fn try_record_delete_delta(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        ts: Timestamp,
    ) -> Option<StorageResult<Option<EdgeId>>> {
        let has_out = self.schema.has_out();
        let has_in = self.schema.has_in();
        let out_gid = if has_out {
            self.out_csr.group_of(src)
        } else {
            None
        };
        let in_gid = if has_in {
            self.in_csr.group_of(dst)
        } else {
            None
        };
        let defers = (has_out && out_gid.is_some_and(|gid| !self.group_heap_resident(true, gid)))
            || (has_in && in_gid.is_some_and(|gid| !self.group_heap_resident(false, gid)));
        if !defers {
            return None;
        }
        let outcome = (|| -> StorageResult<Option<EdgeId>> {
            for pending in &self.pending_delete_deltas {
                if pending.src == src && pending.dst == dst && pending.rank == rank {
                    if pending.ts == ts {
                        return Ok(None);
                    }
                    return Err(StorageError::write_write_conflict(format!(
                        "edge {:?} already deleted at ts={}, attempted delete at ts={}",
                        pending.edge_id, pending.ts, ts
                    )));
                }
            }
            // Inside a recovery window replay is idempotent and
            // counts are unused: skip the presence probe (shell
            // visits thrash the shell cache on random tails) and
            // record blindly; the merge stamps what exists and
            // warns on misses. The merge overwrites the placeholder
            // id with the stamped copy's id.
            if self.spill_applies() {
                self.pending_delete_deltas.push(
                    crate::edge::edge_table::staging::PendingDeleteDelta {
                        src,
                        dst,
                        rank,
                        ts,
                        edge_id: crate::edge::INVALID_EDGE_ID,
                        out_gid: if has_out { out_gid } else { None },
                        in_gid: if has_in { in_gid } else { None },
                        owner_gid: self.owner_gid_for(src, dst),
                    },
                );
                return Ok(Some(crate::edge::INVALID_EDGE_ID));
            }
            let mut candidates: Vec<EdgeId> = Vec::new();
            if has_out {
                self.out_csr.visit_physical(src, |nbr| {
                    if nbr.endpoint == dst && nbr.rank == rank {
                        candidates.push(nbr.edge_id);
                    }
                    true
                });
            } else if has_in {
                self.in_csr.visit_physical(dst, |nbr| {
                    if nbr.endpoint == src && nbr.rank == rank {
                        candidates.push(nbr.edge_id);
                    }
                    true
                });
            }
            let mut chosen: Option<EdgeId> = None;
            for candidate in candidates {
                match self.mvcc.edge_timestamps.get(&candidate) {
                    Some(info) if info.delete_ts == ts => return Ok(None),
                    Some(info) if info.delete_ts != Timestamp::MAX && info.delete_ts != ts => {
                        return Err(StorageError::write_write_conflict(format!(
                            "edge {:?} already deleted at ts={}, attempted delete at ts={}",
                            candidate, info.delete_ts, ts
                        )));
                    }
                    _ => {
                        if chosen.is_none() {
                            chosen = Some(candidate);
                        }
                    }
                }
            }
            let Some(edge_id) = chosen else {
                return Ok(None);
            };
            self.pending_delete_deltas
                .push(crate::edge::edge_table::staging::PendingDeleteDelta {
                    src,
                    dst,
                    rank,
                    ts,
                    edge_id,
                    out_gid: if has_out { out_gid } else { None },
                    in_gid: if has_in { in_gid } else { None },
                    owner_gid: self.owner_gid_for(src, dst),
                });
            Ok(Some(edge_id))
        })();
        Some(outcome)
    }

    /// Drop deferred deltas for one edge key at one timestamp. Used by
    /// every rollback route: deltas touched no variant and recorded no
    /// authority, so dropping is the whole revert. Returns whether a
    /// delta matched.
    pub(crate) fn drop_pending_delete_delta(
        &mut self,
        src: u32,
        dst: u32,
        rank: i64,
        ts: Timestamp,
    ) -> bool {
        let before = self.pending_delete_deltas.len();
        self.pending_delete_deltas.retain(|pending| {
            !(pending.src == src && pending.dst == dst && pending.rank == rank && pending.ts == ts)
        });
        self.pending_delete_deltas.len() != before
    }

    /// Stamp every pending deferred delete into topology, authority
    /// and properties, spilling each touched group as its phase
    /// completes so merge residency stays at one group per leg.
    /// On failure the merge unwinds its own stamps and restores the
    /// pending list untouched, so callers may retry later (flush) or
    /// drop the deltas through rollback.
    pub(crate) fn merge_pending_delete_deltas(&mut self) -> StorageResult<usize> {
        if self.pending_delete_deltas.is_empty() {
            return Ok(0);
        }
        let drained = std::mem::take(&mut self.pending_delete_deltas);
        let mut entries: Vec<DeltaMergeEntry> = drained
            .into_iter()
            .map(|delta| DeltaMergeEntry {
                delta,
                stamped_out: false,
                stamped_in: false,
                tombstoned: false,
            })
            .collect();
        match self.merge_delta_entries(&mut entries) {
            Ok(merged) => {
                // A batch's worth of tombstones lands in the overlay
                // at merge time; fold it into the dense baseline at
                // the same trigger the bucket-boundary spill uses so
                // the overlay does not outlive the batch.
                if self.mvcc.edge_timestamps.memory_bytes() > 16 * 1024 * 1024 {
                    self.mvcc.edge_timestamps.fold_overlay_into_backing()?;
                }
                Ok(merged)
            }
            Err(error) => {
                self.unwind_delta_entries(&entries);
                self.pending_delete_deltas = entries.into_iter().map(|entry| entry.delta).collect();
                Err(error)
            }
        }
    }

    fn merge_delta_entries(&mut self, entries: &mut [DeltaMergeEntry]) -> StorageResult<usize> {
        let has_out = self.schema.has_out();
        let has_in = self.schema.has_in();
        // Out leg first, grouped by out group so each group decodes
        // once per merge and spills before the next group loads.
        if has_out {
            let mut order: Vec<usize> = (0..entries.len())
                .filter(|&i| entries[i].delta.out_gid.is_some())
                .collect();
            order.sort_by_key(|&i| entries[i].delta.out_gid.unwrap_or(usize::MAX));
            let mut cursor = 0usize;
            while cursor < order.len() {
                let gid = entries[order[cursor]].delta.out_gid.unwrap_or(usize::MAX);
                if self.out_csr.is_frozen(gid) {
                    self.unfreeze_group(true, gid)?;
                }
                while cursor < order.len() && entries[order[cursor]].delta.out_gid == Some(gid) {
                    let entry = &mut entries[order[cursor]];
                    let delta = entry.delta;
                    let dst_key = Self::edge_endpoint_key(delta.dst, delta.rank);
                    let mut reported: Option<EdgeId> = None;
                    let deleted = self.out_csr.delete_edge_by_dst_reporting_positioned(
                        delta.src,
                        dst_key,
                        delta.ts,
                        &mut |edge_id, _position| {
                            if reported.is_none() {
                                reported = Some(edge_id);
                            }
                        },
                    );
                    if deleted > 0 {
                        entry.stamped_out = true;
                        if let Some(edge_id) = reported {
                            entry.delta.edge_id = edge_id;
                        }
                    }
                    cursor += 1;
                }
                self.spill_one_group(true, gid)?;
            }
        }
        // In leg second, grouped by in group the same way.
        if has_in {
            let mut order: Vec<usize> = (0..entries.len())
                .filter(|&i| entries[i].delta.in_gid.is_some())
                .collect();
            order.sort_by_key(|&i| entries[i].delta.in_gid.unwrap_or(usize::MAX));
            let mut cursor = 0usize;
            while cursor < order.len() {
                let gid = entries[order[cursor]].delta.in_gid.unwrap_or(usize::MAX);
                if self.in_csr.is_frozen(gid) {
                    self.unfreeze_group(false, gid)?;
                }
                while cursor < order.len() && entries[order[cursor]].delta.in_gid == Some(gid) {
                    let entry = &mut entries[order[cursor]];
                    let delta = entry.delta;
                    let src_key = Self::edge_endpoint_key(delta.src, delta.rank);
                    let mut reported: Option<EdgeId> = None;
                    let deleted = self.in_csr.delete_edge_by_dst_reporting_positioned(
                        delta.dst,
                        src_key,
                        delta.ts,
                        &mut |edge_id, _position| {
                            if reported.is_none() {
                                reported = Some(edge_id);
                            }
                        },
                    );
                    if deleted > 0 {
                        entry.stamped_in = true;
                        if !entry.stamped_out {
                            if let Some(edge_id) = reported {
                                entry.delta.edge_id = edge_id;
                            }
                        }
                    }
                    cursor += 1;
                }
                self.spill_one_group(false, gid)?;
            }
        }
        // Authority and properties last, grouped by owner so each
        // property group materializes once and spills behind its run.
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&i| entries[i].delta.owner_gid);
        let mut merged = 0usize;
        let mut cursor = 0usize;
        let mut property_touched = false;
        while cursor < order.len() {
            let owner = entries[order[cursor]].delta.owner_gid;
            let mut run_changed = false;
            while cursor < order.len() && entries[order[cursor]].delta.owner_gid == owner {
                let entry = &mut entries[order[cursor]];
                let delta = entry.delta;
                let stamped = (!has_out || entry.stamped_out) && (!has_in || entry.stamped_in);
                if !stamped {
                    // Mirror the direct delete's dual-leg rule: a
                    // one-leg stamp is a mismatch, so revert it and
                    // report the delete as a miss.
                    if entry.stamped_out && has_out && has_in {
                        self.out_csr
                            .revert_delete_by_edge_id(delta.src, delta.edge_id, delta.ts);
                        entry.stamped_out = false;
                    }
                    if entry.stamped_in && has_out && has_in {
                        self.in_csr
                            .revert_delete_by_edge_id(delta.dst, delta.edge_id, delta.ts);
                        entry.stamped_in = false;
                    }
                    // Blind recovery records (placeholder id) skip
                    // silently: replay is idempotent, and a miss here
                    // usually means an earlier replay pass already
                    // stamped the delete.
                    if delta.edge_id != crate::edge::INVALID_EDGE_ID {
                        log::warn!(
                            "edge table '{}' deferred delete ({}, {}, {}) matched no live copy at merge; skipping authority record",
                            self.label_name, delta.src, delta.dst, delta.rank
                        );
                    }
                    cursor += 1;
                    continue;
                }
                if self.property_index.is_some() {
                    let props = self.properties_for_edge(delta.edge_id, delta.ts);
                    self.update_property_index_on_delete(
                        &Some(props),
                        delta.src,
                        delta.dst,
                        delta.rank,
                        delta.ts,
                    );
                }
                self.mvcc.record_edge_deletion(delta.edge_id, delta.ts);
                entry.tombstoned = true;
                let _ = self.properties.mark_deleted(owner, delta.edge_id, delta.ts);
                run_changed = true;
                merged += 1;
                cursor += 1;
            }
            if run_changed {
                property_touched = true;
                self.spill_one_property_group(owner)?;
            }
        }
        if property_touched {
            self.mark_properties_dirty();
        }
        Ok(merged)
    }

    /// Spill one dirty property group after a merge touched it. Mirrors
    /// the spill pass's per-group property spill so merged property
    /// deletes park in the same derived spill family.
    fn spill_one_property_group(&mut self, gid: u32) -> StorageResult<()> {
        if self.properties.is_inline_stub() {
            return Ok(());
        }
        let Some(dir) = self.wal_dir.clone().or_else(|| self.spill_dir.clone()) else {
            return Ok(());
        };
        let path = dir.join(format!("spill_props_g{gid}.spill"));
        let freed = self.properties.spill_dirty_group(
            gid,
            &path,
            crate::compression::DEFAULT_PAGE_SIZE,
            1,
        )?;
        if freed > 0 && !self.spilled_files.contains(&path) {
            self.spilled_files.push(path);
        }
        Ok(())
    }

    /// Best-effort reversal of one failed merge: unstamped topology
    /// stamps revert by edge id, recorded tombstones revive, and
    /// property deletions revert. Errors here are logged, never
    /// masking the original merge failure.
    fn unwind_delta_entries(&mut self, entries: &[DeltaMergeEntry]) {
        for entry in entries {
            let delta = &entry.delta;
            if entry.stamped_out && self.schema.has_out() {
                if !self
                    .out_csr
                    .revert_delete_by_edge_id(delta.src, delta.edge_id, delta.ts)
                {
                    log::warn!(
                        "edge table '{}' merge unwind could not revert out stamp for edge {:?}",
                        self.label_name,
                        delta.edge_id
                    );
                }
            }
            if entry.stamped_in && self.schema.has_in() {
                if !self
                    .in_csr
                    .revert_delete_by_edge_id(delta.dst, delta.edge_id, delta.ts)
                {
                    log::warn!(
                        "edge table '{}' merge unwind could not revert in stamp for edge {:?}",
                        self.label_name,
                        delta.edge_id
                    );
                }
            }
            if entry.tombstoned {
                self.mvcc.edge_timestamps.revive(&delta.edge_id);
                let _ = self
                    .properties
                    .revert_deletion_for_edge(delta.owner_gid, delta.edge_id);
            }
        }
        if entries.iter().any(|entry| entry.tombstoned) {
            self.mark_properties_dirty();
        }
    }
}
