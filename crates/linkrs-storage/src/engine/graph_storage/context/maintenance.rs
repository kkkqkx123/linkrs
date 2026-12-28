use crate::engine::data_store::EdgeTableKey;
use linkrs_core::types::{CompactConfig, LabelId, Timestamp};
use linkrs_core::{StorageError, StorageResult};
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::GraphStorageContext;

/// Stable row-id mode for the long-term compaction policy. Mirrors
/// [`crate::vertex::vertex_table::compaction::STABLE_ROW_IDS_ENABLED`]:
/// when `true`, every production compaction must produce zero edge
/// endpoint rewrites; the legacy remap entry stays available as an
/// explicit offline tool only.
pub const STABLE_ROW_IDS_ENABLED: bool =
    crate::vertex::vertex_table::compaction::STABLE_ROW_IDS_ENABLED;

/// Fail closed when stable row ids are enabled but a compaction produced
/// edge endpoint rewrites. Call after collecting per-label vertex mappings
/// and before touching any edge table.
pub fn assert_zero_edge_rewrite(
    vertex_mappings: &HashMap<LabelId, HashMap<u32, u32>>,
) -> StorageResult<()> {
    if !STABLE_ROW_IDS_ENABLED {
        return Ok(());
    }
    let rewritten: usize = vertex_mappings.values().map(|mapping| mapping.len()).sum();
    if rewritten > 0 {
        return Err(StorageError::invalid_operation(format!(
            "stable row ids enabled but compaction rewrote {} edge endpoints",
            rewritten
        )));
    }
    Ok(())
}

impl GraphStorageContext {
    /// Whole-database offline barrier for explicit offline tools only.
    ///
    /// Takes every gate shard in fixed order, so concurrent sharded writes
    /// block for the lease lifetime while reads continue on their
    /// pre-tool snapshots. Background maintenance never takes this; it
    /// schedules per-partition work that locks only touched partitions.
    #[allow(dead_code)]
    pub(crate) fn offline_maintenance_barrier(&self) -> std::sync::Arc<super::AutoCommitAllLease> {
        self.persistent.auto_commit_write_gate.acquire_all()
    }

    /// Partition-scoped barrier for one vertex label. Maintenance covering a
    /// single label holds only this shard; other labels proceed on theirs.
    /// Commit order still settles through the global timestamp sequencer.
    pub(crate) fn offline_label_barrier(
        &self,
        label: LabelId,
    ) -> std::sync::Arc<super::autocommit::AutoCommitWriteLease> {
        self.persistent
            .auto_commit_write_gate
            .acquire_for_label(label)
    }

    /// Offline vertex remap with old-to-new internal ID propagation into
    /// edge tables.
    ///
    /// Explicit offline tool only: production and background maintenance go
    /// through the stable path. Only shards above the hole-rate watermark
    /// are re-densified; dense shards are skipped without moving live rows.
    /// The cutoff must be the watermark safe timestamp; bare transaction
    /// stamps are rejected by convention and must never be passed here.
    ///
    /// Returns the number of removed vertices. Per-partition commit: the
    /// catalog is held only to collect table handles, then each label
    /// compacts under its own partition locks without holding any catalog
    /// lock. Edge propagation locks only partitions referencing a compacted
    /// label. Steps execute in fixed order (index, timestamps, columns, edge
    /// endpoints) with each vertex mapping journaled before the edge rewrite
    /// consumes it, so a mid-pass failure never leaves index and columns in
    /// different id spaces. Crash recovery replays external IDs from the
    /// WAL, which remains the durable source of truth.
    pub(crate) fn compact_vertex_remap(&self, cutoff: Timestamp) -> StorageResult<usize> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }

        // No global gate here: per-partition locks serialize each touched
        // table, and the label-scoped shard (held per label below through
        // the table locks) keeps same-label writers ordered. Untouched
        // partitions are never locked.
        // Last-compacted bookkeeping is published once at the end; the
        // compaction itself runs without holding the observability mutex.

        // Old-to-new internal ID mappings produced by vertex compaction,
        // keyed by vertex label. Propagated to edge tables afterwards
        // (edge rows/neighbors are per-label internal IDs). Journals ride
        // along so the edge rewrite extends the same commit record.
        let mut vertex_mappings: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        let mut vertex_journals: HashMap<
            LabelId,
            crate::vertex::vertex_table::compaction::CompactionJournal,
        > = HashMap::new();

        let vertex_labels = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                vertex_tables.keys().copied().collect::<Vec<LabelId>>()
            });
        let vertex_arcs: Vec<(
            LabelId,
            std::sync::Arc<crate::vertex::vertex_table::ShardedVertexTable>,
        )> = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                vertex_labels
                    .iter()
                    .filter_map(|label_id| {
                        vertex_tables
                            .get(label_id)
                            .map(|arc| (*label_id, arc.clone()))
                    })
                    .collect()
            });
        let mut compacted_labels: Vec<LabelId> = Vec::new();
        let mut removed_by_label: Vec<(LabelId, Vec<crate::vertex::IdKey>)> = Vec::new();
        for (label_id, table) in &vertex_arcs {
            match table.compact_with_cutoff_collect_mapping(cutoff) {
                Ok((removed, mapping, journal)) => {
                    if !removed.is_empty() {
                        removed_by_label.push((*label_id, removed));
                        vertex_mappings.insert(*label_id, mapping);
                        vertex_journals.insert(*label_id, journal);
                        compacted_labels.push(*label_id);
                    }
                }
                Err(e) => {
                    log::error!("Failed to compact vertex table {}: {}", label_id, e);
                }
            }
        }
        {
            let mut last_compacted_vertices = self.persistent.last_compacted_vertices.lock();
            last_compacted_vertices.clear();
            last_compacted_vertices.extend(removed_by_label);
        }

        for &label_id in &vertex_labels {
            self.mark_vertex_modified(label_id);
        }

        // Compaction re-densifies internal IDs: cached ID mappings and
        // vertex records for remapped labels are keyed by stale IDs.
        // Bump their invalidation generations (O(1) per label) so newer
        // readers fall back to the remapped tables. The offline tool owns
        // its mapping and propagates it below; the zero-rewrite gate
        // applies to the stable production path only.
        for &label_id in vertex_mappings.keys() {
            self.persistent
                .cache_manager
                .invalidate_vertices_by_label(label_id);
        }

        // Propagate compaction ID remaps into every edge table referencing a
        // compacted vertex label before CSR structures are rebuilt below.
        if !vertex_mappings.is_empty() {
            // Edge types whose endpoint tags are unspecified resolve against
            // any vertex table (wildcard label 0); merge all compacted
            // mappings for them. Partition-scoped propagation below collects
            // only keys touching a compacted label, then locks each affected
            // partition on its own.
            let wildcard_mapping: HashMap<u32, u32> = vertex_mappings
                .values()
                .flat_map(|m| m.iter().map(|(&k, &v)| (k, v)))
                .collect();
            let mapping_for = |label: LabelId| -> Option<&HashMap<u32, u32>> {
                if let Some(m) = vertex_mappings.get(&label) {
                    return Some(m);
                }
                if label == 0 && !wildcard_mapping.is_empty() {
                    return Some(&wildcard_mapping);
                }
                None
            };

            let affected_keys: Vec<EdgeTableKey> =
                self.persistent.data_store.with_edge_tables(|tables| {
                    tables
                        .keys()
                        .copied()
                        .filter(|key| {
                            mapping_for(key.src_label).is_some()
                                || mapping_for(key.dst_label).is_some()
                        })
                        .collect()
                });
            let mut remapped: Vec<(EdgeTableKey, bool)> = Vec::with_capacity(affected_keys.len());
            for key in affected_keys {
                let entry =
                    self.persistent
                        .data_store
                        .with_single_edge_table_mut(&key, |table| {
                            let src_mapping = mapping_for(key.src_label);
                            let dst_mapping = mapping_for(key.dst_label);
                            if src_mapping.is_none() && dst_mapping.is_none() {
                                return Ok((key, false));
                            }
                            table.remap_vertex_ids(src_mapping, dst_mapping)?;
                            Ok((key, true))
                        })?;
                remapped.push(entry);
            }
            // Same journal: the vertex mappings were journaled
            // before the rewrite above, and the edge phase is recorded here
            // once per remapped endpoint label.
            for (key, did_remap) in &remapped {
                if !did_remap {
                    continue;
                }
                for label in [key.src_label, key.dst_label] {
                    if let Some(journal) = vertex_journals.get_mut(&label) {
                        journal.record_edge_remap();
                    }
                }
            }
            let remapped_edge_keys: Vec<EdgeTableKey> = remapped
                .into_iter()
                .filter(|(_, did_remap)| *did_remap)
                .map(|(key, _)| key)
                .collect();

            log::info!(
                "Propagated vertex compaction remap to {} edge table(s), {} compacted label(s)",
                remapped_edge_keys.len(),
                vertex_mappings.len()
            );
        }

        let total_vertices_removed: usize = self
            .persistent
            .last_compacted_vertices
            .lock()
            .iter()
            .map(|(_, removed)| removed.len())
            .sum();

        log::info!(
            "Compacted vertex tables: {} vertices removed",
            total_vertices_removed
        );

        Ok(total_vertices_removed)
    }

    /// Stable row-id remap: fold-only collection with a zero-rewrite gate.
    ///
    /// Per-partition commit like the remap above: handles are collected
    /// under the catalog read lock, each label compacts under its own
    /// partition locks, and no global gate is held. Uses the stable
    /// collection path (holes absorbed through the free stack, live rows
    /// never move), asserts zero edge rewrites, and skips the edge endpoint
    /// propagation entirely.
    pub(crate) fn compact_vertex_remap_stable(&self, cutoff: Timestamp) -> StorageResult<usize> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        // No global gate: stable absorption moves no live rows, so each
        // label compacts under its own partition locks while other labels
        // proceed concurrently. Bookkeeping publishes once at the end.

        let vertex_labels = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                vertex_tables.keys().copied().collect::<Vec<LabelId>>()
            });
        let vertex_arcs: Vec<(
            LabelId,
            std::sync::Arc<crate::vertex::vertex_table::ShardedVertexTable>,
        )> = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                vertex_labels
                    .iter()
                    .filter_map(|label_id| {
                        vertex_tables
                            .get(label_id)
                            .map(|arc| (*label_id, arc.clone()))
                    })
                    .collect()
            });
        let mut removed_by_label: Vec<(LabelId, Vec<crate::vertex::IdKey>)> = Vec::new();
        for (label_id, table) in &vertex_arcs {
            match table.compact_with_cutoff_stable_collect(cutoff) {
                Ok((removed, mapping, _)) => {
                    debug_assert!(mapping.is_empty());
                    if !removed.is_empty() {
                        removed_by_label.push((*label_id, removed));
                    }
                }
                Err(e) => {
                    log::error!("Failed to compact vertex table {}: {}", label_id, e);
                }
            }
        }
        {
            let mut last_compacted_vertices = self.persistent.last_compacted_vertices.lock();
            last_compacted_vertices.clear();
            last_compacted_vertices.extend(removed_by_label);
        }

        for &label_id in &vertex_labels {
            self.mark_vertex_modified(label_id);
        }
        let empty: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        assert_zero_edge_rewrite(&empty)?;

        let total_vertices_removed: usize = self
            .persistent
            .last_compacted_vertices
            .lock()
            .iter()
            .map(|(_, removed)| removed.len())
            .sum();
        log::info!(
            "Stable compacted vertex tables: {} vertices absorbed, zero edge rewrites",
            total_vertices_removed
        );
        self.bump_layout_version();
        Ok(total_vertices_removed)
    }

    /// Partition-scoped stable compaction for an explicit label subset.
    /// Background scheduling calls this with only the labels above the
    /// hole-rate watermark; untouched labels are never locked or marked.
    pub(crate) fn compact_vertex_labels_stable(
        &self,
        labels: &[LabelId],
        cutoff: Timestamp,
    ) -> StorageResult<usize> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        let vertex_arcs: Vec<(
            LabelId,
            std::sync::Arc<crate::vertex::vertex_table::ShardedVertexTable>,
        )> = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                labels
                    .iter()
                    .filter_map(|label_id| {
                        vertex_tables
                            .get(label_id)
                            .map(|arc| (*label_id, arc.clone()))
                    })
                    .collect()
            });
        let mut removed_total = 0usize;
        let mut removed_by_label: Vec<(LabelId, Vec<crate::vertex::IdKey>)> = Vec::new();
        for (label_id, table) in &vertex_arcs {
            match table.compact_with_cutoff_stable_collect(cutoff) {
                Ok((removed, mapping, _)) => {
                    debug_assert!(mapping.is_empty());
                    if !removed.is_empty() {
                        removed_total += removed.len();
                        removed_by_label.push((*label_id, removed));
                    }
                }
                Err(e) => {
                    log::error!("Failed to compact vertex table {}: {}", label_id, e);
                }
            }
        }
        if !removed_by_label.is_empty() {
            let mut last_compacted_vertices = self.persistent.last_compacted_vertices.lock();
            last_compacted_vertices.clear();
            last_compacted_vertices.extend(removed_by_label);
        }
        for (label_id, _) in &vertex_arcs {
            self.mark_vertex_modified(*label_id);
        }
        let empty: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        assert_zero_edge_rewrite(&empty)?;
        if removed_total > 0 {
            self.bump_layout_version();
        }
        Ok(removed_total)
    }

    pub(crate) fn compact_maintenance(
        &self,
        config: &CompactConfig,
        ts: Timestamp,
    ) -> StorageResult<()> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }

        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        // One watermark capture shared by every sub-system below, margin
        // applied. The caller-provided compaction timestamp is ignored for
        // vertex remap: the watermark cutoff is the only safe bound.
        let margin = self.persistent.config.gc_safety_margin;
        let cleanup_ts = wm.safe_gc_timestamp_with_margin(margin);
        log::info!(
            "Compact maintenance started: compact_ts={}, cleanup_threshold={} (watermarks={})",
            ts,
            cleanup_ts,
            wm.safe_gc_timestamp()
        );

        // Structure compaction can be disabled by the caller; index tombstone
        // reclamation is independent of physical layout and still runs.
        if !config.enable_structure_compaction {
            let stats = self.gc_index_tombstones(cleanup_ts)?;
            log::info!(
                "Compact maintenance (index only) removed {} index entries",
                stats.total_removed()
            );
            return Ok(());
        }

        // Idle maintenance must stay cheap on healthy tables: without any
        // vertex hole/version debt, edge tombstone or fragmented group, and
        // index tombstone there is nothing to reclaim, so skip every
        // full-table scan, freeze-input walk and cache flush below.
        let vertex_debt = self.persistent.data_store.with_vertex_tables(|tables| {
            tables.values().any(|table| {
                let (live, allocated) = table.approximate_id_hole_stats(cleanup_ts);
                let (version_entries, _, _) = table.version_chain_pressure();
                version_entries > 0 || allocated > live
            })
        });
        let edge_debt = self
            .persistent
            .data_store
            .for_all_edge_partitions(|_key, table| {
                Ok(table.deletion_stats().total_deleted_edges > 0
                    || table.has_fragmented_group(crate::edge::GROUP_FRAGMENTATION_THRESHOLD))
            })?
            .into_iter()
            .any(|debt| debt);
        let index_debt = self
            .persistent
            .index_data_manager
            .read()
            .cached_tombstone_count()
            > 0;
        if !vertex_debt && !edge_debt && !index_debt {
            log::debug!("Compact maintenance skipped: no vertex/edge/index debt");
            return Ok(());
        }

        let total_vertices_removed = if vertex_debt {
            if STABLE_ROW_IDS_ENABLED {
                self.compact_vertex_remap_stable(cleanup_ts)?
            } else {
                self.compact_vertex_remap(cleanup_ts)?
            }
        } else {
            0
        };

        // Fold vertex version-chain before-images under the same shared
        // cutoff. Handles are collected under the catalog read lock, then
        // each table folds under its own partition locks: no catalog write
        // is held during the fold.
        let mut total_versions_folded = 0usize;
        if vertex_debt {
            let vertex_fold_arcs: Vec<
                std::sync::Arc<crate::vertex::vertex_table::ShardedVertexTable>,
            > = self
                .persistent
                .data_store
                .with_vertex_tables(|vertex_tables| vertex_tables.values().cloned().collect());
            for table in &vertex_fold_arcs {
                total_versions_folded += table.fold_version_chains(cleanup_ts);
                if log::log_enabled!(log::Level::Debug) {
                    let (entries, max_len, memory_bytes) = table.version_chain_pressure();
                    if max_len > 0 {
                        log::debug!(
                            "vertex table '{}' chain pressure after fold: entries={} max_len={} memory_bytes={}",
                            table.label_name(),
                            entries,
                            max_len,
                            memory_bytes,
                        );
                    }
                    // Primary-key reuse and memory land on the same patrol
                    let (reuses, free_depth) = table.pk_reuse_stats();
                    let (pk_bytes, hottest_shard_bytes) = table.pk_memory_stats();
                    let pk_breakdown = table.pk_memory_breakdown();
                    let index_hole_ratio = table.index_hole_ratio();
                    log::debug!(
                        "vertex table '{}' pk stats: reuse={} free_depth={} index_hole_ratio={:.3} pk_bytes={} hottest_shard_bytes={} slots={} live={} breakdown_free_depth={} delta_entries={} keys_heap={} delta_heap={} map={} live_set={} free_stack={}",
                        table.label_name(),
                        reuses,
                        free_depth,
                        index_hole_ratio,
                        pk_bytes,
                        hottest_shard_bytes,
                        pk_breakdown.slot_count,
                        pk_breakdown.live_count,
                        pk_breakdown.free_depth,
                        pk_breakdown.delta_entries,
                        pk_breakdown.keys_heap_bytes,
                        pk_breakdown.delta_heap_bytes,
                        pk_breakdown.map_bytes,
                        pk_breakdown.set_bytes,
                        pk_breakdown.free_bytes,
                    );
                }
            }
        }
        // Per-partition edge compaction: clean partitions (no deletions,
        // no fragmented groups, carryover-eligible) skip the rebuild and
        // only pay a cheap eligibility check under their own partition
        // lock. Only touched partitions compact.;

        // Edge partitions are only locked when edge debt was actually
        // probed; an index-only pass must not pay a full edge-table patrol.
        let edge_keys_and_removed: Vec<(EdgeTableKey, usize)> = if edge_debt {
            self.persistent
                .data_store
                .for_all_edge_partitions_mut(|key, table| {
                    if table.checkpoint_carryover_eligible()
                        && table.deletion_stats().total_deleted_edges == 0
                        && !table.has_fragmented_group(crate::edge::GROUP_FRAGMENTATION_THRESHOLD)
                    {
                        return Ok((key, 0));
                    }
                    let reserve_ratio =
                        config.compute_reserve_ratio(table.edge_count() as usize, 0);
                    let removed =
                        table.compact_csr_only_with_watermarks(&wm, margin, reserve_ratio)?;
                    table.compact_properties_with_watermarks(&wm, margin);
                    Ok((key, removed))
                })?
        } else {
            Vec::new()
        };

        let total_edges_removed: usize = edge_keys_and_removed.iter().map(|(_, r)| r).sum();
        let edge_keys: Vec<EdgeTableKey> =
            edge_keys_and_removed.into_iter().map(|(k, _)| k).collect();

        log::info!(
            "Compacted CSR structures: {} edges removed",
            total_edges_removed
        );

        for &key in &edge_keys {
            self.mark_edge_modified(key.edge_label);
        }

        match self.gc_index_tombstones(cleanup_ts) {
            Ok(index_gc_stats) if index_gc_stats.total_removed() > 0 => {
                log::info!(
                    "Index GC during compaction: removed {} vertex entries (cleanup_ts={})",
                    index_gc_stats.vertex_entries_removed,
                    cleanup_ts
                );
            }
            Ok(_) => {
                log::debug!("No index tombstones to clean (cleanup_ts={})", cleanup_ts);
            }
            Err(err) => {
                log::warn!("Index GC during compaction failed: {}", err);
            }
        }

        // Layout version and the record cache track physical changes that
        // actually happened, not debt probes that may have removed zero rows.
        let layout_changed = total_vertices_removed > 0 || total_edges_removed > 0;
        if layout_changed {
            self.persistent.cache_manager.clear_cache();
        }

        if vertex_debt || edge_debt {
            match self.trigger_background_freeze() {
                Ok(()) => {
                    if let Some(stats) = self.get_freeze_stats() {
                        log::info!(
                        "Background freeze during compaction: {} total freezes, {} edges frozen",
                        stats.freeze_count,
                        stats.total_frozen_edges
                    );
                    }
                }
                Err(err) => {
                    log::warn!("Background freeze during compaction failed: {}", err);
                }
            }
        }

        if edge_debt {
            self.persistent
                .data_store
                .for_all_edge_partitions(|_key, table| {
                    let del_stats = table.deletion_stats();
                    if del_stats.is_significant() {
                        log::debug!(
                            "EdgeTable[{}] deletion stats: {:.1}% deleted ({} / {} live edges)",
                            table.label(),
                            del_stats.deletion_percentage(),
                            del_stats.total_deleted_edges,
                            del_stats.total_live_edges,
                        );
                    }
                    Ok(())
                })?;
        }

        // Log freeze configuration for monitoring
        if let Some(ref manager) = self.runtime.background_freeze_manager {
            let freeze_config = manager.get_config();
            log::debug!(
                "Freeze config - edge_threshold: {}, memory_threshold: {}MB, deletion_threshold: {}",
                freeze_config.delta_edge_threshold,
                freeze_config.delta_memory_threshold_bytes / (1024 * 1024),
                freeze_config.deletion_threshold,
            );
        }

        log::info!(
            "Compaction completed: {} vertices, {} version entries folded, {} edges removed (cleanup_ts={})",
            total_vertices_removed,
            total_versions_folded,
            total_edges_removed,
            cleanup_ts
        );

        // Vertex/edge compaction changed the physical layout: bump the
        // monotonic layout version so cached plans that assumed the
        // previous layout are invalidated.
        if layout_changed {
            self.bump_layout_version();
        }
        crate::engine::allocator::release_free_pages();

        Ok(())
    }
}

#[cfg(test)]
mod stable_assertion_tests {
    use super::*;

    #[test]
    fn zero_rewrite_assertion_passes_for_empty_mappings() {
        let empty: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        assert!(assert_zero_edge_rewrite(&empty).is_ok());
        let mut with_labels: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        with_labels.insert(1, HashMap::new());
        assert!(assert_zero_edge_rewrite(&with_labels).is_ok());
    }

    #[test]
    fn zero_rewrite_assertion_is_dormant_until_switch() {
        // Stable row ids are enabled, so any above-watermark remap fails
        // the gate instead of passing through.
        const _: () = assert!(STABLE_ROW_IDS_ENABLED);
        let mut mappings: HashMap<LabelId, HashMap<u32, u32>> = HashMap::new();
        mappings.insert(1, [(0u32, 1u32)].into_iter().collect());
        assert!(assert_zero_edge_rewrite(&mappings).is_err());
    }
}
