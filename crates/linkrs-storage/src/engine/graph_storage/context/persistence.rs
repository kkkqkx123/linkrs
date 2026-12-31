use crate::edge::{EdgeSchema, EdgeStore};
use crate::engine::data_store::EdgeTableKey;
use crate::types::StoragePropertyDef;
use linkrs_core::metadata::IndexMetadataManager;
use linkrs_core::types::{LabelId, TableId};
use linkrs_core::{StorageError, StorageResult};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

use super::GraphStorageContext;

/// Table inventory frozen for one checkpoint flush: every vertex and
/// edge table existing at quiesce time, with the checkpoint write
/// fences installed on each. Tables created afterwards are absent
/// from the checkpoint tree by construction.
#[derive(Clone)]
pub(crate) struct CheckpointTableLists {
    pub vertex: Vec<(
        LabelId,
        Arc<crate::vertex::vertex_table::ShardedVertexTable>,
    )>,
    pub edges: Vec<(EdgeTableKey, Arc<parking_lot::RwLock<EdgeStore>>)>,
}

/// Edge shard manifest for incremental checkpoints.
///
/// Lists which edge tables were flushed (`touched`) and which reused the
/// previous checkpoint files (`carried`). The manifest is the shard
/// inventory for one checkpoint: recovery validates it before loading any
/// table, and a missing, unparsable, or mismatched manifest fails closed
/// instead of falling back to a full rewrite.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct EdgeShardManifest {
    pub version: u32,
    pub touched: Vec<String>,
    pub carried: Vec<String>,
}

impl EdgeShardManifest {
    pub const FILE_NAME: &'static str = "_shard_manifest.json";
    pub fn write_to(&self, edge_dir: &Path) -> StorageResult<()> {
        let path = edge_dir.join(Self::FILE_NAME);
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| {
            StorageError::serialize_error(format!("edge shard manifest encode failed: {e}"))
        })?;
        crate::compression::write_shadow_file(&path, &bytes)?;
        Ok(())
    }
    pub fn read_from(edge_dir: &Path) -> StorageResult<Self> {
        let path = edge_dir.join(Self::FILE_NAME);
        if !path.exists() {
            return Err(StorageError::deserialize_error(format!(
                "edge shard manifest missing at {}: not an incremental checkpoint",
                path.display()
            )));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| StorageError::io_error(format!("edge shard manifest read failed: {e}")))?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|e| {
            StorageError::deserialize_error(format!(
                "edge shard manifest format mismatch at {}: {e}",
                path.display()
            ))
        })?;
        if manifest.version != 1 {
            return Err(StorageError::deserialize_error(format!(
                "edge shard manifest version {} unsupported at {}",
                manifest.version,
                path.display()
            )));
        }
        Ok(manifest)
    }
    pub fn validate_dirs(&self, edge_dir: &Path) -> StorageResult<()> {
        for name in self.touched.iter().chain(self.carried.iter()) {
            let dir = edge_dir.join(name);
            if !dir.exists() {
                return Err(StorageError::deserialize_error(format!(
                    "edge shard manifest lists missing table dir {} at {}",
                    name,
                    edge_dir.display()
                )));
            }
        }
        Ok(())
    }
}

/// Maximum published incremental chain length before a checkpoint
/// forces a full vertex baseline, breaking the chain. Recovery replays
/// one overlay level per chain node and retention pins every ancestor,
/// so an unbounded chain in a continuously written database would grow
/// both recovery work and locked disk without limit.
pub(crate) const MAX_INCREMENTAL_CHAIN_LENGTH: usize = 8;

impl GraphStorageContext {
    /// Length of the published incremental ancestry (capped at
    /// [`MAX_INCREMENTAL_CHAIN_LENGTH`]), counted by walking
    /// `base_checkpoint_id` links from the latest published manifest.
    fn published_incremental_chain_length(&self) -> usize {
        let Some(persistence) = self.persistent.persistence.as_ref() else {
            return 0;
        };
        let coordinator = persistence.read();
        let Ok(Some(latest)) = coordinator.manifest_manager.load_latest() else {
            return 0;
        };
        let mut length = 0usize;
        let mut cursor = latest.checkpoint_id;
        while length < MAX_INCREMENTAL_CHAIN_LENGTH {
            let meta = coordinator
                .config
                .checkpoint_dir
                .join(format!("checkpoint_{cursor}"))
                .join("checkpoint.meta");
            let Ok(text) = std::fs::read_to_string(&meta) else {
                break;
            };
            let base = text.lines().find_map(|line| {
                line.strip_prefix("base_checkpoint_id=")
                    .and_then(|value| value.trim().parse::<u64>().ok())
            });
            match base {
                Some(sequence) if sequence != cursor => {
                    length += 1;
                    cursor = sequence;
                }
                _ => break,
            }
        }
        length
    }

    /// Monotonic checkpoint epoch for table commit manifests. Sourced from
    /// the published checkpoint sequence (the scheduler's single-flight
    /// order), so table commits share one global order without a new clock.
    pub(crate) fn checkpoint_epoch_hint(&self) -> u64 {
        if let Some(scheduler) = self.checkpoint_scheduler.lock().as_ref() {
            return scheduler.epoch_hint();
        }
        let next = self
            .persistent
            .persistence
            .as_ref()
            .and_then(|p| {
                p.read()
                    .manifest_manager
                    .load_latest()
                    .ok()
                    .flatten()
                    .map(|m| m.checkpoint_id.saturating_add(1))
            })
            .unwrap_or(1);
        next.max(1)
    }

    /// Adopt checkpoint-loaded catalogs into the live index root, then
    /// register every schema index. Returns how many catalogs were
    /// adopted from a checkpoint tree in this call.
    pub(crate) fn register_loaded_native_indexes(&self) -> StorageResult<usize> {
        let spaces = self.persistent.schema_manager.list_spaces()?;
        let index_manager = self.persistent.index_data_manager.write();
        index_manager.resolve_live_split_crash_recovery()?;
        let adopted = index_manager.adopt_checkpoint_generations()?;
        for space in spaces {
            for index in self
                .persistent
                .index_metadata_manager
                .list_tag_indexes(space.space_id)?
            {
                index_manager.register_native_index(space.space_id, &index)?;
            }
            for index in self
                .persistent
                .index_metadata_manager
                .list_edge_indexes(space.space_id)?
            {
                index_manager.register_native_index(space.space_id, &index)?;
            }
        }
        Ok(adopted)
    }

    /// Schema for rebuilding an edge partition found on disk: cloned from
    /// an in-memory template when one exists, otherwise synthesized from
    /// the schema manager. Returns `None` when no in-memory template and no
    /// schema entry know the label yet; that happens when a flush persisted
    /// tables whose schema lives only in WAL entries that have not been
    /// replayed yet.
    fn edge_schema_for_restore(&self, key: EdgeTableKey) -> Option<EdgeSchema> {
        let template_schema = self.persistent.data_store.with_edge_tables(|tables| {
            if let Some(arc) = tables.get(&EdgeTableKey::new(0, 0, key.edge_label)) {
                return Some(arc.read().schema().clone());
            }
            tables
                .iter()
                .find(|(c, _)| c.edge_label == key.edge_label)
                .map(|(_, a)| a.read().schema().clone())
        });
        if let Some(mut s) = template_schema {
            s.src_label = key.src_label;
            s.dst_label = key.dst_label;
            Some(s)
        } else {
            self.persistent
                .schema_manager
                .find_edge_type_by_id(key.edge_label)
                .map(|(_, info)| EdgeSchema {
                    label_id: key.edge_label,
                    label_name: info.edge_type_name.clone(),
                    src_label: key.src_label,
                    dst_label: key.dst_label,
                    properties: info
                        .properties
                        .iter()
                        .map(StoragePropertyDef::from_core)
                        .collect(),
                    oe_strategy: info.oe_strategy,
                    ie_strategy: info.ie_strategy,
                    schema_version: 1,
                    record_form: crate::edge::RecordForm::default(),
                })
        }
    }

    pub(crate) fn ensure_edge_table_for_restore(
        &self,
        key: EdgeTableKey,
    ) -> StorageResult<Arc<parking_lot::RwLock<EdgeStore>>> {
        if let Some(arc) = self.persistent.data_store.try_get_edge_table_mut(&key) {
            return Ok(arc);
        }
        let Some(schema) = self.edge_schema_for_restore(key) else {
            return Err(StorageError::deserialize_error(format!(
                "checkpoint holds unknown edge partition {}_{}_{}",
                key.src_label, key.dst_label, key.edge_label
            )));
        };
        let mut table = EdgeStore::new(schema)?;
        if let Some(stats) = self.persistent.stats_manager.as_ref() {
            table.set_stats_manager(stats.clone());
        }
        // Tables created lazily during replay never passed through the
        // checkpoint loader, so their wal_dir is still unset; point it
        // at the published checkpoint's table directory, the same home
        // the loader would have recorded, so derived spill files and
        // the table log land beside the base shards they belong to.
        if let Some(work_dir) = self.work_dir().as_ref() {
            let manifest_manager = linkrs_sync::checkpoint_manifest::CheckpointManifestManager::new(
                work_dir.join("checkpoint").join("manifests"),
            );
            if let Ok(Some(manifest)) = manifest_manager.load_latest() {
                let table_dir = manifest
                    .storage_snapshot
                    .path
                    .join("data")
                    .join("edges")
                    .join(format!(
                        "{}_{}_{}",
                        key.src_label, key.dst_label, key.edge_label
                    ));
                table.wal_dir = Some(table_dir);
            }
        }
        self.persistent
            .data_store
            .insert_edge_partition_if_missing(key, table)
    }

    /// Clear every edge table's live-flush mark. Called by the graph
    /// layer after a checkpoint publishing current state succeeds.
    pub(crate) fn clear_live_flush_pending_marks(&self) {
        self.persistent.data_store.with_edge_tables(|tables| {
            for table in tables.values() {
                table.write().clear_live_flush_pending();
            }
        });
    }

    /// Whether any write or background-maintenance pass landed after the
    /// last completed data flush. The coordinator consults this probe to
    /// skip zero-dirty checkpoint publishes entirely.
    pub(crate) fn checkpoint_data_clean(&self) -> bool {
        let flushed_ts = self
            .persistent
            .last_checkpoint_flush_ts
            .load(std::sync::atomic::Ordering::Relaxed);
        if flushed_ts == 0 {
            return false;
        }
        if !self.persistent.txn_staging.is_empty() || !self.persistent.staged_wal.is_empty() {
            return false;
        }
        self.version_manager().write_timestamp() == flushed_ts
            && self.runtime.background_maintenance_task.progress_runs()
                == self
                    .persistent
                    .last_checkpoint_flush_progress
                    .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Record a completed data flush in the checkpoint epoch and wire the
    /// coordinator clean probe. Called once per successful flush.
    pub(crate) fn note_data_flush_completed(&self, _ts: linkrs_core::types::Timestamp) {
        // Store the post-commit write timestamp: committing the flush
        // timestamp itself advances the watermark, so the epoch baseline
        // is the current value after commit, not the flush timestamp.
        self.persistent
            .last_checkpoint_flush_ts
            .store(
                self.version_manager().write_timestamp(),
                std::sync::atomic::Ordering::Relaxed,
            );
        self.persistent
            .last_checkpoint_flush_progress
            .store(
                self.runtime.background_maintenance_task.progress_runs(),
                std::sync::atomic::Ordering::Relaxed,
            );
    }

    pub(crate) fn flush_tables_to_dir(&self, data_dir: &Path) -> StorageResult<()> {
        use std::fs;

        match self.trigger_background_maintenance() {
            Ok(_) => {
                if let Some(stats) = self.get_freeze_stats() {
                    if stats.freeze_count > 0 {
                        log::info!(
                            "Pre-flush freeze: {} edges frozen in {} operations",
                            stats.total_frozen_edges,
                            stats.freeze_count
                        );
                    }
                }
            }
            Err(err) => {
                log::warn!("Pre-flush freeze failed: {}", err);
            }
        }

        let compression = self.persistent.config.flush_config.compression;
        let vertex_dir = data_dir.join("vertices");
        fs::create_dir_all(&vertex_dir)?;

        // One watermark capture shared by the vertex fold below and the edge
        // flush that follows. Checkpoints persist current values only, so
        // folding here keeps chains from surviving the checkpoint even when
        // no background compaction ran recently.
        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        let margin = self.persistent.config.gc_safety_margin;
        let cleanup_ts = wm.safe_gc_timestamp_with_margin(margin);
        let folded: usize = self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .values()
                .map(|table| table.fold_version_chains(cleanup_ts))
                .sum()
        });
        if folded > 0 {
            log::debug!(
                "Pre-flush vertex fold: {} version entries folded (cleanup_ts={})",
                folded,
                cleanup_ts
            );
        }

        // Vertex table flush. Scatter-gather: collect table references under a
        // brief catalog READ lock, then flush each table under its own shard
        // locks outside the catalog lock. Previously the whole flush (disk IO,
        // compression, serialization) ran inside the catalog WRITE lock,
        // freezing every transaction begin and DDL for the entire database.
        let vertex_tables: Vec<(
            LabelId,
            Arc<crate::vertex::vertex_table::ShardedVertexTable>,
        )> = self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .iter()
                .map(|(label_id, table)| (*label_id, table.clone()))
                .collect()
        });
        self.runtime
            .checkpoint_flush_pool
            .install(|| -> StorageResult<()> {
                vertex_tables.par_iter().try_for_each(|(label_id, table)| {
                    let table_dir = vertex_dir.join(format!("label_{}", label_id));
                    table.flush(&table_dir, compression)
                })?;
                Ok(())
            })?;

        let edge_dir = data_dir.join("edges");
        fs::create_dir_all(&edge_dir)?;

        {
            // Lock order: catalog (released above) -> partition -> file.
            // Each partition flushes under its own table lock only; the
            // file lock inside `flush` is the leaf. Reuses the shared
            // watermark captured before the vertex fold so every table in
            // this flush observes the same cutoff.
            let edge_tables: Vec<(
                EdgeTableKey,
                Arc<parking_lot::RwLock<crate::edge::EdgeStore>>,
            )> = self.persistent.data_store.with_edge_tables(|tables| {
                tables
                    .iter()
                    .map(|(key, arc)| (*key, arc.clone()))
                    .collect()
            });
            self.runtime
                .checkpoint_flush_pool
                .install(|| -> StorageResult<()> {
                    edge_tables.par_iter().try_for_each(
                        |(key, edge_table)| -> StorageResult<()> {
                            let table_dir = edge_dir.join(format!(
                                "{}_{}_{}",
                                key.src_label, key.dst_label, key.edge_label
                            ));
                            let mut table = edge_table.write();
                            table.maybe_compact_for_flush_with_watermarks(
                                &wm,
                                margin,
                                crate::edge::GROUP_FRAGMENTATION_THRESHOLD,
                            );
                            let kind = table.flush(&table_dir, compression)?;
                            // The live flush consumed local dirt marks
                            // without moving the checkpoint base; the
                            // next checkpoint must not carry groups over
                            // from the older checkpoint tree.
                            table.note_live_dir_flush();
                            log::info!(
                                "Edge flush {}_{}_{} kind={:?}",
                                key.src_label,
                                key.dst_label,
                                key.edge_label,
                                kind
                            );
                            if let Some(stats) = self.persistent.stats_manager.as_ref() {
                                stats.record_checkpoint_strategy_by_name(match kind {
                                    crate::edge::EdgeCheckpointKind::AppendOnly => {
                                        "edge-append-only"
                                    }
                                    crate::edge::EdgeCheckpointKind::Rebalance => "edge-rebalance",
                                });
                            }
                            Ok(())
                        },
                    )?;
                    Ok(())
                })?;
            let touched: Vec<String> = self.persistent.data_store.with_edge_tables(|tables| {
                tables
                    .keys()
                    .map(|key| format!("{}_{}_{}", key.src_label, key.dst_label, key.edge_label))
                    .collect()
            });
            let manifest = EdgeShardManifest {
                version: 1,
                touched,
                carried: Vec::new(),
            };
            manifest.write_to(&edge_dir)?;
        }

        let index_dir = data_dir.join("indexes");
        fs::create_dir_all(&index_dir)?;
        // Clone first so the flush (which takes the rebuild write gate per
        // index) never runs while the manager read lock is held.
        let index_manager = self.persistent.index_data_manager.read().clone();
        index_manager.flush(&index_dir)?;

        if let Some(persistence) = self.persistent.persistence.as_ref() {
            persistence
                .read()
                .wal_manager()
                .and_then(|w| w.read().sync().ok());
        }

        Ok(())
    }

    /// Fold vertex version chains that no active snapshot can observe.
    /// The checkpoint path runs this before quiesce so the scan does not
    /// extend the write stall; checkpoints persist current values only.
    pub(crate) fn fold_vertex_version_chains_for_checkpoint(&self) -> StorageResult<usize> {
        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        let margin = self.persistent.config.gc_safety_margin;
        let cleanup_ts = wm.safe_gc_timestamp_with_margin(margin);
        let folded: usize = self.persistent.data_store.with_vertex_tables(|tables| {
            tables
                .values()
                .map(|table| table.fold_version_chains(cleanup_ts))
                .sum()
        });
        if folded > 0 {
            log::debug!(
                "Pre-flush vertex fold: {} version entries folded (cleanup_ts={})",
                folded,
                cleanup_ts
            );
        }
        Ok(folded)
    }

    /// Snapshot of the table inventory a checkpoint flush will
    /// serialize. Collected under the write quiesce so tables created
    /// during the storage phase stay out of this checkpoint entirely.
    pub(crate) fn checkpoint_table_lists(&self) -> CheckpointTableLists {
        CheckpointTableLists {
            vertex: self.persistent.data_store.with_vertex_tables(|tables| {
                tables
                    .iter()
                    .map(|(label_id, table)| (*label_id, table.clone()))
                    .collect()
            }),
            edges: self.persistent.data_store.with_edge_tables(|tables| {
                tables
                    .iter()
                    .map(|(key, arc)| (*key, arc.clone()))
                    .collect()
            }),
        }
    }

    /// Install write fences on every listed table. Runs under the
    /// checkpoint quiesce; each table's flush clears its own fence.
    pub(crate) fn install_checkpoint_fences(&self, lists: &CheckpointTableLists) {
        for (_, table) in &lists.vertex {
            table.set_checkpoint_fence();
        }
        for (_, table) in &lists.edges {
            table.write().set_checkpoint_fence();
        }
    }

    /// Clear every listed table's checkpoint fence. Failure-path
    /// cleanup; successful flushes clear their own fences already.
    pub(crate) fn clear_checkpoint_fences(&self, lists: &CheckpointTableLists) {
        for (_, table) in &lists.vertex {
            table.clear_checkpoint_fence();
        }
        for (_, table) in &lists.edges {
            table.write().clear_checkpoint_fence();
        }
    }

    pub(crate) fn flush_tables_to_checkpoint(
        &self,
        data_dir: &Path,
        lists: &CheckpointTableLists,
    ) -> StorageResult<()> {
        use std::fs;

        let compression = self.persistent.config.flush_config.compression;
        let vertex_dir = data_dir.join("vertices");
        fs::create_dir_all(&vertex_dir)?;

        let ckpt_vertex_start = std::time::Instant::now();
        // Watermark shared with the edge flush below so every table in
        // this checkpoint observes the same compaction cutoff. Version
        // folding already ran before quiesce (see
        // `fold_vertex_version_chains_for_checkpoint`).
        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        let margin = self.persistent.config.gc_safety_margin;
        // Compute global dirty ratio to decide incremental vs full flush.
        let (global_dirty_ratio, global_total_dirty, global_total_pages) = {
            let vertex_tables = lists.vertex.clone();
            if vertex_tables.is_empty() {
                (0.0, 0usize, 0usize)
            } else {
                let mut total_dirty = 0usize;
                let mut total_pages = 0usize;
                for (_, table) in &vertex_tables {
                    total_dirty += table.total_dirty_pages();
                    total_pages += table.total_pages();
                }
                let ratio = if total_pages == 0 {
                    0.0
                } else {
                    total_dirty as f64 / total_pages as f64
                };
                (ratio, total_dirty, total_pages)
            }
        };
        let strategy =
            crate::persistence::dirty_page::select_checkpoint_strategy(global_dirty_ratio);
        if let Some(stats) = self.persistent.stats_manager.as_ref() {
            stats.record_dirty_pages(global_total_dirty as u64, global_total_pages as u64);
            stats.record_checkpoint_strategy_by_name(strategy.as_str());
        }
        log::info!(
            "Flush strategy selected: {:?} (dirty_ratio={:.3})",
            strategy,
            global_dirty_ratio
        );

        let vertex_tables = lists.vertex.clone();
        // Per-table flush-kind policy: each table's verdict decides its
        // own flush kind for this checkpoint. A table overdue for a
        // baseline rewrites only itself; other tables keep their delta
        // path. Recovery dispatches per table on the commit manifest.
        for (_, table) in vertex_tables.iter() {
            let plan = table.flush_plan();
            if plan.kind == crate::vertex::vertex_table::flush_trigger::FlushKind::Full {
                log::info!(
                    "vertex table '{}' overdue for a full baseline: reason={}",
                    table.label_name(),
                    plan.reason.as_str(),
                );
            }
        }
        // Incremental selection trusts the per-table flush-policy verdicts
        // (`decide`: delta thresholds, baseline age, fragmentation) instead of
        // the global dirty-ratio heuristic alone. The old gate additionally
        // required the global ratio < 0.1, so a steady-state ingest with the
        // global ratio in [0.1, 0.5) (the `Hybrid` band) was forced into a
        // full-dataset rewrite per checkpoint even when every table verdict
        // was incremental — the O(n²) bulk-load pathology. Writing only the
        // dirty pages as deltas is strictly cheaper than a full rewrite at
        // any ratio; the `PAGE_MERGE_RATIO` (0.5) consensus stays as the
        // eligibility guard, and a Full verdict rewrites only its own table.
        // Bulk exception: inside a bulk-load session an explicit checkpoint
        // is a progress anchor, and the escalations above (ratio band,
        // baseline age past five minutes) turn every mid-import anchor into
        // a full-dataset rewrite whose cost grows with the import. Bulk
        // anchors therefore always write deltas; the deferred full baseline
        // lands at the close checkpoint, which keeps its existing
        // full-flush path. Delta chains stay bounded by one import script.
        // Deltas need a published base: the very first checkpoint of a
        // database (no base to delta against) keeps the normal policy and
        // writes the compact full baseline instead of a page-file dump.
        let has_published_base = self.persistent.persistence.as_ref().is_some_and(|p| {
            p.read()
                .manifest_manager
                .load_latest()
                .ok()
                .flatten()
                .is_some()
        });
        // A published incremental chain at the length cap forces this
        // checkpoint to anchor a full vertex baseline (no base link),
        // bounding recovery overlay levels and retention-pinned trees.
        // The bulk deferral yields to it: correctness of the cap beats
        // one import script's deferral, and a full baseline at import
        // scale is the same cost the close checkpoint would pay anyway.
        let chain_length = self.published_incremental_chain_length();
        let force_full_baseline = chain_length >= MAX_INCREMENTAL_CHAIN_LENGTH;
        if force_full_baseline {
            log::info!(
                "incremental chain length {chain_length} reached cap {MAX_INCREMENTAL_CHAIN_LENGTH}; forcing full baseline"
            );
        }
        let bulk_window = has_published_base
            && !force_full_baseline
            && self
                .persistent
                .persistence
                .as_ref()
                .is_some_and(|coordinator| coordinator.read().bulk_load_active());
        // Incremental eligibility is decided per table in the flush loop
        // below (published base exists, no forced baseline, and the
        // table's own merge-ratio guard holds). A single hot table must
        // not force every other table into a full rewrite through a
        // global ratio. Zero dirt with a published base is the cheapest
        // delta of all: clean shards write nothing.
        let any_incremental = std::sync::Mutex::new(false);

        // Collect dirty pages for incremental meta
        let (all_dirty_pages, total_pages) = {
            use std::collections::HashSet;
            let mut seen = HashSet::new();
            let mut pages = Vec::new();
            let mut total = 0usize;
            for (_, table) in &vertex_tables {
                total += table.total_pages();
                for id in table.collect_dirty_pages() {
                    if seen.insert(id) {
                        pages.push(id);
                    }
                }
            }
            (pages, total)
        };

        let vertex_flush_start = std::time::Instant::now();
        self.runtime
            .checkpoint_flush_pool
            .install(|| -> StorageResult<()> {
                vertex_tables.par_iter().try_for_each(|(label_id, table)| {
                    let table_dir = vertex_dir.join(format!("label_{}", label_id));
                    // Fresh verdict at flush time: a table that flipped
                    // to full since policy selection rewrites itself in
                    // full instead of erroring, and recovery dispatches
                    // on this table's commit manifest kind.
                    let plan = table.flush_plan();
                    // A live-directory flush (save/flush) since the base
                    // checkpoint consumes the in-memory dirt without
                    // advancing the checkpoint baseline: an empty delta
                    // would then miss those writes entirely. The tracker
                    // still marks the table, so rewrite it in full.
                    let live_flushed_since_base = table.total_dirty_pages() == 0
                        && table.flush_signals().delta_entries == 0
                        && self
                            .persistent
                            .table_tracker
                            .is_modified_since_checkpoint(&TableId::vertex(*label_id));
                    let table_incremental = if live_flushed_since_base {
                        false
                    } else if bulk_window {
                        if plan.kind
                            == crate::vertex::vertex_table::flush_trigger::FlushKind::Full
                        {
                            log::info!(
                                "bulk checkpoint: vertex table '{}' full verdict ({}) deferred to incremental delta; full baseline lands at close",
                                table.label_name(),
                                plan.reason.as_str(),
                            );
                        }
                        true
                    } else if plan.kind
                        == crate::vertex::vertex_table::flush_trigger::FlushKind::Full
                    {
                        false
                    } else {
                        let dirty_pages = table.total_dirty_pages();
                        let total_table_pages = table.total_pages();
                        has_published_base
                            && !force_full_baseline
                            && (total_table_pages == 0
                                || (dirty_pages as f64) < 0.5 * (total_table_pages as f64))
                    };
                    if table_incremental {
                        if let Ok(mut guard) = any_incremental.lock() {
                            *guard = true;
                        }
                        let epoch = self.checkpoint_epoch_hint();
                        let base = (epoch > 1).then_some(epoch - 1);
                        table.flush_incremental_with_epoch(&table_dir, compression, epoch, base)
                    } else {
                        let epoch = self.checkpoint_epoch_hint();
                        table.flush_with_epoch(
                            &table_dir,
                            compression,
                            epoch,
                            crate::vertex::vertex_table::CommitKind::Full,
                            None,
                        )
                    }
                })?;
                Ok(())
            })?;

        let vertex_flush_elapsed = vertex_flush_start.elapsed();
        let any_incremental = any_incremental.lock().map(|guard| *guard).unwrap_or(false);
        if std::env::var("LINKRS_COPY_PHASES").is_ok() {
            eprintln!(
                "CKPT-FLUSH-DIAG vertex_done={}ms incremental={} bulk={}",
                ckpt_vertex_start.elapsed().as_millis(),
                any_incremental,
                bulk_window,
            );
        }
        // Persist incremental checkpoint meta if any table wrote a delta.
        // Written via shadow file so a crash cannot leave a half-written
        // meta next to a fully renamed data tree.
        if any_incremental {
            // base checkpoint is latest published sequence
            let base_checkpoint_id = self.persistent.persistence.as_ref().and_then(|p| {
                p.read()
                    .manifest_manager
                    .load_latest()
                    .ok()
                    .flatten()
                    .map(|m| m.checkpoint_id)
            });
            let meta = crate::persistence::dirty_page::IncrementalCheckpointMeta {
                base_checkpoint_id,
                dirty_pages: all_dirty_pages,
                page_checksums: std::collections::HashMap::new(),
                total_pages,
                dirty_ratio: global_dirty_ratio,
                strategy,
            };
            // Write incremental.meta alongside data_dir (checkpoint root = data_dir parent)
            if let Some(parent) = data_dir.parent() {
                let meta_path = parent.join("incremental.meta");
                if let Ok(json) = serde_json::to_string(&meta) {
                    if let Err(e) =
                        crate::compression::write_shadow_file(&meta_path, json.as_bytes())
                    {
                        log::warn!(
                            "failed to publish incremental.meta {}: {}",
                            meta_path.display(),
                            e
                        );
                    }
                }
                // Also clear global dirty after successful incremental persist
                // (per-table clear already done in flush_incremental, but ensure)
                for (_, table) in &vertex_tables {
                    table.clear_dirty();
                }
            }
            if let Some(stats) = self.persistent.stats_manager.as_ref() {
                stats.record_incremental_checkpoint(vertex_flush_elapsed, total_pages as u64);
            }
        } else if let Some(stats) = self.persistent.stats_manager.as_ref() {
            // Full/Hybrid still records ratio
            stats.record_incremental_checkpoint(vertex_flush_elapsed, total_pages as u64);
        }

        let edge_dir = data_dir.join("edges");
        fs::create_dir_all(&edge_dir)?;

        // Previous published checkpoint for file carryover of untouched
        // edge tables. Resolved once before the flush loop; a missing or
        // unreadable manifest disables carryover and every table flushes
        // normally. The current checkpoint is still unpublished here, so
        // the latest published entry is exactly the carryover source.
        let carryover_base: Option<std::path::PathBuf> =
            self.persistent.persistence.as_ref().and_then(|p| {
                let coord = p.read();
                let manifest = coord.manifest_manager.load_latest().ok()??;
                Some(
                    coord
                        .config
                        .checkpoint_dir
                        .join(format!("checkpoint_{}", manifest.checkpoint_id))
                        .join("data")
                        .join("edges"),
                )
            });

        {
            // Reuses the shared watermark captured before the vertex fold so
            // every table in this checkpoint observes the same cutoff.
            let edge_tables = lists.edges.clone();
            let touched: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let carried: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            self.runtime
                .checkpoint_flush_pool
                .install(|| -> StorageResult<()> {
                    edge_tables.par_iter().try_for_each(
                        |(key, edge_table)| -> StorageResult<()> {
                            let table_name = format!(
                                "{}_{}_{}",
                                key.src_label, key.dst_label, key.edge_label
                            );
                            let table_dir = edge_dir.join(&table_name);
                            // Untouched tables reuse the previous published
                            // files instead of re-flushing: both the
                            // table-local dirt and the table-level checkpoint
                            // tracker must agree the table is clean, and the
                            // previous table directory must carry its
                            // manifest. The clean check runs under a short
                            // partition read lock first, so untouched tables
                            // never take the write lock. Any failure falls
                            // back to a full flush, never to a partial
                            // directory. Lock order throughout is catalog
                            // (released) -> partition -> file (leaf inside
                            // `carryover`/`flush`).
                            let clean_hint = !self.persistent.table_tracker.is_modified_since_checkpoint(
                                &TableId::edge(key.edge_label),
                            ) && edge_table.read().checkpoint_carryover_eligible();
                            if clean_hint {
                                if let Some(prev_root) = carryover_base.as_ref() {
                                    let mut table = edge_table.write();
                                    if table.checkpoint_carryover_eligible() {
                                        match table.carryover_checkpoint_from(
                                            &prev_root.join(&table_name),
                                            &table_dir,
                                        ) {
                                            Ok(true) => {
                                                log::info!(
                                                    "Edge checkpoint carryover {}",
                                                    table_name
                                                );
                                                if let Some(stats) =
                                                    self.persistent.stats_manager.as_ref()
                                                {
                                                    stats.record_checkpoint_strategy_by_name(
                                                        "incremental",
                                                    );
                                                }
                                                if let Ok(mut guard) = carried.lock() {
                                                    guard.push(table_name.clone());
                                                }
                                                return Ok(());
                                            }
                                            Ok(false) => {}
                                            Err(e) => {
                                                log::warn!(
                                                    "edge checkpoint carryover failed for {}, falling back to flush: {}",
                                                    table_name, e
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            let mut table = edge_table.write();
                            table.maybe_compact_for_flush_with_watermarks(
                                &wm,
                                margin,
                                crate::edge::GROUP_FRAGMENTATION_THRESHOLD,
                            );
                            let previous_table_dir = carryover_base
                                .as_ref()
                                .map(|base| base.join(&table_name));
                            // A live-directory flush since the base
                            // checkpoint consumed the dirt marks the
                            // linker relies on; linking would resurrect
                            // its pre-flush contents. Rewrite instead.
                            let link_source = if table.live_flush_pending() {
                                None
                            } else {
                                previous_table_dir
                            };
                            let kind = table.flush_with_carryover(
                                &table_dir,
                                compression,
                                link_source.as_deref(),
                            )?;
                            log::info!(
                                "Edge checkpoint flush {}_{}_{} kind={:?}",
                                key.src_label,
                                key.dst_label,
                                key.edge_label,
                                kind
                            );
                            if let Some(stats) = self.persistent.stats_manager.as_ref() {
                                stats.record_checkpoint_strategy_by_name(match kind {
                                    crate::edge::EdgeCheckpointKind::AppendOnly => {
                                        "edge-append-only"
                                    }
                                    crate::edge::EdgeCheckpointKind::Rebalance => "edge-rebalance",
                                });
                            }
                            if let Ok(mut guard) = touched.lock() {
                                guard.push(table_name.clone());
                            }
                            Ok(())
                        },
                    )?;
                    Ok(())
                })?;
            let manifest = EdgeShardManifest {
                version: 1,
                touched: touched.lock().map(|g| (*g).clone()).unwrap_or_default(),
                carried: carried.lock().map(|g| (*g).clone()).unwrap_or_default(),
            };
            // Recovery fails closed on a missing shard manifest, so a
            // write failure here must fail the checkpoint instead of
            // publishing a tree recovery will reject.
            manifest.write_to(&edge_dir)?;
        }

        if std::env::var("LINKRS_COPY_PHASES").is_ok() {
            eprintln!(
                "CKPT-FLUSH-DIAG edge_done_total={}ms incremental={} bulk={}",
                ckpt_vertex_start.elapsed().as_millis(),
                any_incremental,
                bulk_window,
            );
        }
        let index_dir = data_dir.join("indexes");
        fs::create_dir_all(&index_dir)?;
        // Unchanged index generations carry their bundle over from the
        // previous published checkpoint tree (its base is the same one
        // resolved for edge carryover above); changed generations export
        // from the sealed live bundle.
        let index_carryover_base: Option<std::path::PathBuf> =
            self.persistent.persistence.as_ref().and_then(|p| {
                let coord = p.read();
                let manifest = coord.manifest_manager.load_latest().ok()??;
                Some(
                    coord
                        .config
                        .checkpoint_dir
                        .join(format!("checkpoint_{}", manifest.checkpoint_id))
                        .join("data")
                        .join("indexes"),
                )
            });
        // Clone first so the flush (which takes the rebuild write gate per
        // index) never runs while the manager read lock is held.
        let index_manager = self.persistent.index_data_manager.read().clone();
        index_manager.flush_with_carryover(&index_dir, index_carryover_base.as_deref())?;

        if let Some(persistence) = self.persistent.persistence.as_ref() {
            persistence
                .read()
                .wal_manager()
                .and_then(|w| w.read().sync().ok());
        }

        Ok(())
    }

    fn parse_base_checkpoint_id(dir: &Path) -> Option<u64> {
        use std::fs::File;
        use std::io::{BufRead, BufReader};
        let meta = dir.join("checkpoint.meta");
        let file = File::open(meta).ok()?;
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(val) = line.strip_prefix("base_checkpoint_id=") {
                if let Ok(id) = val.parse::<u64>() {
                    return Some(id);
                }
            }
        }
        None
    }

    pub(crate) fn restore_from_checkpoint(&self, checkpoint_dir: &Path) -> StorageResult<()> {
        self.restore_from_checkpoint_inner(checkpoint_dir, true)
    }

    /// Restore one checkpoint tree. `register_indexes` is true only for
    /// the top-level tree: an incremental baseline restores its tables
    /// and index catalogs without registering, so the leaf tree's
    /// catalogs (or the baseline's, when the leaf carries none) are the
    /// ones adopted into the live root and registered exactly once.
    fn restore_from_checkpoint_inner(
        &self,
        checkpoint_dir: &Path,
        register_indexes: bool,
    ) -> StorageResult<()> {
        use std::fs;

        // Incremental chain with a unified commit order: the leaf is only
        // valid on top of its baseline epoch. A missing link never degrades
        // to a partial overlay; it refuses so the caller falls back to the
        // last complete baseline instead of mixing old and new files.
        if let Some(base_id) = Self::parse_base_checkpoint_id(checkpoint_dir) {
            if let Some(parent) = checkpoint_dir.parent() {
                let base_path = parent.join(format!("checkpoint_{}", base_id));
                if base_path == *checkpoint_dir || !base_path.exists() {
                    return Err(linkrs_core::StorageError::deserialize_error(format!(
                        "incremental checkpoint {} references missing baseline epoch {} at {}",
                        checkpoint_dir.display(),
                        base_id,
                        base_path.display(),
                    )));
                }
                self.restore_from_checkpoint_inner(&base_path, false)?;
                self.load_dangling_proven_cert(checkpoint_dir);
                // Base restored; overlay this epoch strictly. Commit-manifest
                // covered files propagate corruption instead of warn-skip.
                let checkpoint_paths = crate::engine::paths::StoragePaths::new(checkpoint_dir);
                let vertex_dir = checkpoint_paths.vertices_dir();
                if vertex_dir.exists() {
                    // Orphan staging/shadow files are tolerated and cleared;
                    // manifest-listed content below is strict.
                    for entry in fs::read_dir(&vertex_dir)?.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            crate::vertex::vertex_table::ShardedVertexTable::cleanup_orphans(&p);
                        }
                    }
                    self.persistent.data_store.with_vertex_tables_mut(
                        |vertex_tables| {
                            for entry in fs::read_dir(&vertex_dir)? {
                                let entry = entry?;
                                let path = entry.path();
                                if path.is_dir() {
                                    if let Some(dir_name) = path.file_name() {
                                        if let Some(name_str) = dir_name.to_str() {
                                            if let Some(label_str) =
                                                name_str.strip_prefix("label_")
                                            {
                                                if let Ok(label_id) =
                                                    label_str.parse::<LabelId>()
                                                {
                                                    if let Some(table) =
                                                        vertex_tables.get(&label_id).cloned()
                                                    {
                                                        // Mixed-kind leaf: tables whose verdict was
                                                        // full rewrote their baseline in this epoch
                                                        // and load whole; the rest overlay deltas.
                                                        let commit_manifest =
                                                            crate::vertex::vertex_table::ShardedVertexTable::read_commit_manifest(&path)
                                                                .map_err(|err| {
                                                                    linkrs_core::StorageError::deserialize_error(format!(
                                                                        "incremental epoch {} label {} commit manifest at {}: {}",
                                                                        base_id,
                                                                        label_id,
                                                                        path.display(),
                                                                        err
                                                                    ))
                                                                })?;
                                                        let is_full = commit_manifest.as_ref().is_some_and(|m| m.kind == crate::vertex::vertex_table::CommitKind::Full);
                                                        if is_full {
                                                            if let Some(lineage) = crate::vertex::vertex_table::ShardedVertexTable::manifest_layout(&path)? {
                                                                if lineage.layout != table.layout() || lineage.generation != table.generation() {
                                                                    let rebuilt = std::sync::Arc::new(crate::vertex::vertex_table::ShardedVertexTable::open_at(label_id, table.label_name().to_string(), table.schema(), &path)?);
                                                                    rebuilt.apply_encoding_thresholds(&self.persistent.config.encoding_thresholds);
                                                                    vertex_tables.insert(label_id, rebuilt.clone());
                                                                    rebuilt.load(&path).map_err(|err| linkrs_core::StorageError::deserialize_error(format!("incremental epoch {} label {} full baseline at {}: {}", base_id, label_id, path.display(), err)))?;
                                                                } else {
                                                                    table.load(&path).map_err(|err| linkrs_core::StorageError::deserialize_error(format!("incremental epoch {} label {} full baseline at {}: {}", base_id, label_id, path.display(), err)))?;
                                                                }
                                                            } else {
                                                                table.load(&path).map_err(|err| linkrs_core::StorageError::deserialize_error(format!("incremental epoch {} label {} full baseline at {}: {}", base_id, label_id, path.display(), err)))?;
                                                            }
                                                        } else {
                                                            table.apply_delta_pages(&path).map_err(|err| {
                                                                linkrs_core::StorageError::deserialize_error(format!(
                                                                    "incremental epoch {} label {} delta at {}: {}",
                                                                    base_id,
                                                                    label_id,
                                                                    path.display(),
                                                                    err
                                                                ))
                                                            })?;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Ok::<(), linkrs_core::StorageError>(())
                        },
                    )?;
                }
                let edge_dir = checkpoint_paths.edges_dir();
                if edge_dir.exists() {
                    let manifest = EdgeShardManifest::read_from(&edge_dir)?;
                    manifest.validate_dirs(&edge_dir)?;
                    for entry in fs::read_dir(&edge_dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            if let Some(dir_name) = path.file_name() {
                                if let Some(name_str) = dir_name.to_str() {
                                    let parts: Vec<&str> = name_str.splitn(3, '_').collect();
                                    if parts.len() == 3 {
                                        if let (Ok(src_label), Ok(dst_label), Ok(edge_label)) = (
                                            parts[0].parse::<LabelId>(),
                                            parts[1].parse::<LabelId>(),
                                            parts[2].parse::<LabelId>(),
                                        ) {
                                            let key =
                                                EdgeTableKey::new(src_label, dst_label, edge_label);
                                            // The leaf edge directory is a complete table
                                            // snapshot (every group base is rewritten into
                                            // the fresh tree), so load it into a fresh table
                                            // exactly like the non-incremental path. Loading
                                            // onto the base-loaded table would leave residual
                                            // property/authority rows the copy audit rejects.
                                            self.persistent.data_store.drop_edge_partition(key)?;
                                            let arc = self.ensure_edge_table_for_restore(key)?;
                                            let mut table = arc.write();
                                            table.load(&path)?;
                                            if let Some(stats) = &self.persistent.stats_manager {
                                                table.set_stats_manager(stats.clone());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let index_dir = checkpoint_paths.data_dir().join("indexes");
                if index_dir.exists() {
                    // Fail closed: a checkpoint whose index bundle is
                    // missing or incomplete must not degrade to an empty
                    // index overlay.
                    self.persistent
                        .index_data_manager
                        .write()
                        .load_checkpoint(&index_dir)?;
                }
                if register_indexes {
                    self.register_loaded_native_indexes()?;
                }
                self.rebuild_vertex_id_domains();
                return Ok(());
            }
        }

        self.load_dangling_proven_cert(checkpoint_dir);
        let checkpoint_paths = crate::engine::paths::StoragePaths::new(checkpoint_dir);

        let vertex_dir = checkpoint_paths.vertices_dir();
        if vertex_dir.exists() {
            for entry in fs::read_dir(&vertex_dir)?.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    crate::vertex::vertex_table::ShardedVertexTable::cleanup_orphans(&p);
                }
            }
            self.persistent
                .data_store
                .with_vertex_tables_mut(|vertex_tables| {
                    for entry in fs::read_dir(&vertex_dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            if let Some(dir_name) = path.file_name() {
                                if let Some(name_str) = dir_name.to_str() {
                                    if let Some(label_str) = name_str.strip_prefix("label_") {
                                        if let Ok(label_id) = label_str.parse::<LabelId>() {
                                            if let Some(table) =
                                                vertex_tables.get(&label_id).cloned()
                                            {
                                                // The persisted lineage owns the
                                                // identifier decoding: adopt the
                                                // manifest layout and generation
                                                // when they differ from the running
                                                // configuration (which only governs
                                                // new tables). Layout, router, or
                                                // generation mismatches refuse the
                                                // open with a rebuild directive
                                                // instead of mis-decoding.
                                                if let Some(lineage) =
                                                    crate::vertex::vertex_table::ShardedVertexTable::manifest_layout(&path)?
                                                {
                                                    if lineage.layout != table.layout()
                                                        || lineage.generation != table.generation()
                                                    {
                                                        let rebuilt = std::sync::Arc::new(
                                                            crate::vertex::vertex_table::ShardedVertexTable::open_at(
                                                                label_id,
                                                                table.label_name().to_string(),
                                                                table.schema(),
                                                                &path,
                                                            )?,
                                                        );
                                                        rebuilt.apply_encoding_thresholds(
                                                            &self.persistent.config.encoding_thresholds,
                                                        );
                                                        vertex_tables.insert(label_id, rebuilt);
                                                    } else {
                                                        table.as_ref().load(&path)?;
                                                    }
                                                } else {
                                                    table.as_ref().load(&path)?;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok::<(), linkrs_core::StorageError>(())
                })?;
        }

        let edge_dir = checkpoint_paths.edges_dir();
        if edge_dir.exists() {
            let manifest = EdgeShardManifest::read_from(&edge_dir)?;
            manifest.validate_dirs(&edge_dir)?;
            for entry in fs::read_dir(&edge_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    if let Some(dir_name) = path.file_name() {
                        if let Some(name_str) = dir_name.to_str() {
                            let parts: Vec<&str> = name_str.splitn(3, '_').collect();
                            if parts.len() == 3 {
                                if let (Ok(src_label), Ok(dst_label), Ok(edge_label)) = (
                                    parts[0].parse::<LabelId>(),
                                    parts[1].parse::<LabelId>(),
                                    parts[2].parse::<LabelId>(),
                                ) {
                                    let key = EdgeTableKey::new(src_label, dst_label, edge_label);
                                    if self.edge_schema_for_restore(key).is_none()
                                        && super::super::persistence::needs_recovery(self)
                                    {
                                        // A flush snapshot is advisory: it can persist
                                        // tables whose schema lives only in WAL entries
                                        // that are replayed after this restore. Skip the
                                        // partition and let the pending replay rebuild
                                        // it; a clean open with nothing left to replay
                                        // still fails loudly inside `ensure` below.
                                        log::warn!(
                                            "Skipping restore of edge partition {}_{}_{} with no schema yet; WAL replay is pending",
                                            src_label, dst_label, edge_label
                                        );
                                        continue;
                                    }
                                    let arc = self.ensure_edge_table_for_restore(key)?;
                                    let mut table = arc.write();
                                    table.load(&path)?;
                                    if let Some(stats) = &self.persistent.stats_manager {
                                        table.set_stats_manager(stats.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Checkpoints place native index bundles below data/indexes
        // because they are flushed together with the table snapshot;
        // registration adopts them into the live root first.
        let index_dir = checkpoint_paths.data_dir().join("indexes");
        if index_dir.exists() {
            self.persistent
                .index_data_manager
                .write()
                .load_checkpoint(&index_dir)?;
        }

        if register_indexes {
            self.register_loaded_native_indexes()?;
        }

        // Restored tables bypass the write-path domain accumulator; rebuild
        // the self-proven vertex-id evidence and bump the layout version so
        // cached plans that assumed an older layout are invalidated.
        self.rebuild_vertex_id_domains();

        Ok(())
    }
}

#[cfg(test)]
mod shard_manifest_tests {
    use super::EdgeShardManifest;
    #[test]
    fn manifest_roundtrip_and_missing_dir_fails_closed() {
        let dir = tempfile::tempdir().expect("manifest dir");
        let manifest = EdgeShardManifest {
            version: 1,
            touched: vec!["1_1_1".to_string()],
            carried: vec!["1_1_2".to_string()],
        };
        manifest.write_to(dir.path()).expect("write manifest");
        let loaded = EdgeShardManifest::read_from(dir.path()).expect("read manifest");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.touched, vec!["1_1_1".to_string()]);
        assert!(loaded.validate_dirs(dir.path()).is_err());
        std::fs::create_dir_all(dir.path().join("1_1_1")).unwrap();
        std::fs::create_dir_all(dir.path().join("1_1_2")).unwrap();
        assert!(loaded.validate_dirs(dir.path()).is_ok());
        let empty = tempfile::tempdir().expect("empty dir");
        assert!(EdgeShardManifest::read_from(empty.path()).is_err());
    }
}
