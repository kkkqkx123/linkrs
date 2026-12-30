use std::collections::HashMap;
use std::sync::Arc;

use crate::engine::graph_storage::context::helpers;
use crate::engine::graph_storage::GraphStorageContext;
use crate::engine::params::EdgeOperationParams;
use crate::engine::transaction::{AddEdgeParams, TransactionOps};
use crate::vertex::ShardedVertexTable;
use linkrs_core::metadata::IndexMetadataManager;
use linkrs_core::types::{LabelId, Timestamp, UndoLogError, VertexId};
use linkrs_core::{StorageError, StorageResult, Value};
use linkrs_transaction::wal::{
    DeleteEdgeRedo, DeleteVertexPropsRedo, InsertEdgeRedo, UpdateEdgePropRedo,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Recovery phase diagnostics, env-gated like the copy-phase timers:
/// endpoint resolution time, edge-insert apply time and applied edge
/// insert count. Zero cost when `LINKRS_RECOVERY_PHASES` is unset.
static PHASES_ENABLED: OnceLock<bool> = OnceLock::new();
static RESOLVE_NS: AtomicU64 = AtomicU64::new(0);
static INSERT_NS: AtomicU64 = AtomicU64::new(0);
static INSERT_OPS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn recovery_phases_enabled() -> bool {
    *PHASES_ENABLED.get_or_init(|| std::env::var("LINKRS_RECOVERY_PHASES").is_ok())
}

fn record_phase(counter: &AtomicU64, started: Instant) {
    if recovery_phases_enabled() {
        counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

/// One-line summary of the recovery counters plus shell materialize
/// and spill totals, for the finish-of-replay log line.
pub(crate) fn recovery_phase_snapshot() -> String {
    let (materialize_calls, materialize_hits) = crate::edge::node_group::shell::materialize_stats();
    let (spill_groups, spill_bytes) = crate::edge::edge_table::core::spill::spill_stats();
    let (
        decode_calls,
        decode_us,
        read_hits,
        read_misses,
        evictions,
        insert_bytes,
        budget,
        consumers,
    ) = crate::edge::node_group::shell::shell_read_stats();
    format!(
        "edge_inserts={} resolve_ms={} insert_ms={} shell_materialize={} shell_cache_hits={} spill_groups={} spill_freed_bytes={} shell_load_failures={} shell_decode_calls={} shell_decode_us={} shell_read_hits={} shell_read_misses={} shell_evictions={} shell_insert_bytes={} shell_budget_total={} shell_consumers={}",
        INSERT_OPS.load(Ordering::Relaxed),
        RESOLVE_NS.load(Ordering::Relaxed) / 1_000_000,
        INSERT_NS.load(Ordering::Relaxed) / 1_000_000,
        materialize_calls,
        materialize_hits,
        spill_groups,
        spill_bytes,
        crate::edge::node_group::shell::shell_load_failure_count(),
        decode_calls,
        decode_us,
        read_hits,
        read_misses,
        evictions,
        insert_bytes,
        budget,
        consumers,
    )
}

/// Endpoints resolved once per replayed edge operation: both vertex
/// internal ids plus their owning labels.
struct ResolvedEndpoints {
    src_internal: u32,
    dst_internal: u32,
    actual_src_label: LabelId,
    actual_dst_label: LabelId,
}

fn resolve_replay_endpoints(
    ctx: &GraphStorageContext,
    src_label: LabelId,
    src_vid: VertexId,
    dst_label: LabelId,
    dst_vid: VertexId,
    ts: Timestamp,
) -> Option<ResolvedEndpoints> {
    let started = Instant::now();
    let resolved = ctx.data_store().with_vertex_tables(|vertex_tables| {
        let (actual_src_label, src_internal) =
            resolve_endpoint(ctx, vertex_tables, src_label, src_vid, ts)?;
        let (actual_dst_label, dst_internal) =
            resolve_endpoint(ctx, vertex_tables, dst_label, dst_vid, ts)?;
        Some(ResolvedEndpoints {
            src_internal,
            dst_internal,
            actual_src_label,
            actual_dst_label,
        })
    });
    record_phase(&RESOLVE_NS, started);
    resolved
}

/// Whether an edge-insert replay failure is a benign duplicate.
///
/// Replay is idempotent: a crash between commit and checkpoint replays an
/// insert the table already holds. The duplicate surfaces as an
/// already-exists failure rendered with either separator spelling, so both
/// spellings are accepted here instead of a single fragile substring.
fn is_replayable_edge_duplicate(err: &UndoLogError) -> bool {
    is_replayable_duplicate_text(&err.to_string())
}

/// Text form of the duplicate check for errors that render codes
/// instead of sentences (`[vertex_already_exists]`) as often as they
/// render spaced prose (`already exists`).
pub(crate) fn is_replayable_duplicate_text(text: &str) -> bool {
    text.contains("already exists") || text.contains("already_exists")
}

/// Whether a property-update replay failure is a benign miss.
///
/// Replay is idempotent: a second replay after a partial checkpoint, or a
/// replay racing a newer delete, meets a target that is already gone. Absent
/// labels, vertices, edges and columns are moot updates, while type mismatches
/// and other substantive failures still propagate.
fn is_benign_replay_missing(err: &UndoLogError) -> bool {
    match err {
        UndoLogError::LabelNotFound(_)
        | UndoLogError::VertexNotFound(_)
        | UndoLogError::EdgeNotFound(_)
        | UndoLogError::PropertyNotFound(_) => true,
        UndoLogError::UndoFailed(text) | UndoLogError::InvalidState(text) => {
            let folded = text.to_lowercase();
            folded.contains("not found")
                || folded.contains("missing")
                || folded.contains("no such")
                || folded.contains("does not exist")
                || folded.contains("unknown column")
                || folded.contains("column_not_found")
        }
    }
}

pub(crate) fn replay_insert_vertex(
    ctx: &GraphStorageContext,
    label: LabelId,
    vid: VertexId,
    properties: &[(Arc<str>, Value)],
    ts: Timestamp,
) -> StorageResult<()> {
    ctx.data_store().with_vertex_tables_mut(|vertex_tables| {
        if let Err(e) = TransactionOps::add_vertex(vertex_tables, label, vid, properties, ts) {
            if is_replayable_duplicate_text(&e.to_string()) {
                return Ok(());
            }
            return Err(StorageError::db_error(format!(
                "Failed to replay insert vertex: {}",
                e
            )));
        }
        Ok(())
    })?;
    ctx.mark_vertex_modified(label);
    ctx.replay_vertex_index_update(label, vid, properties, ts)?;
    Ok(())
}

pub(crate) fn replay_insert_edge(
    ctx: &GraphStorageContext,
    redo: &InsertEdgeRedo,
    ts: Timestamp,
) -> StorageResult<()> {
    // Single endpoint resolution shared by the defer check and the
    // insert itself: under a tight budget each extra resolution is a
    // fresh vertex-chunk decode.
    let Some(resolved) = resolve_replay_endpoints(
        ctx,
        redo.src_label,
        redo.src_vid,
        redo.dst_label,
        redo.dst_vid,
        ts,
    ) else {
        ctx.defer_edge_insert(redo.clone(), ts);
        return Ok(());
    };
    ctx.do_replay_insert_edge_resolved(redo, ts, resolved)
}

pub(crate) fn replay_delete_edge(
    ctx: &GraphStorageContext,
    redo: &DeleteEdgeRedo,
    ts: Timestamp,
) -> StorageResult<()> {
    let Some(resolved) = resolve_replay_endpoints(
        ctx,
        redo.src_label,
        redo.src_vid,
        redo.dst_label,
        redo.dst_vid,
        ts,
    ) else {
        ctx.defer_edge_delete(redo.clone(), ts);
        return Ok(());
    };
    ctx.do_replay_delete_edge_resolved(redo, ts, resolved)
}

pub(crate) fn replay_update_vertex_prop(
    ctx: &GraphStorageContext,
    label: LabelId,
    vid: VertexId,
    prop_name: &str,
    value: &Value,
    ts: Timestamp,
) -> StorageResult<()> {
    let replayed = ctx
        .data_store()
        .with_vertex_tables_mut_result(|vertex_tables| {
            TransactionOps::update_vertex_property_by_vid(
                vertex_tables,
                label,
                vid,
                prop_name,
                value,
                ts,
            )
        });
    if let Err(e) = replayed {
        if !is_benign_replay_missing(&e) {
            return Err(StorageError::db_error(format!(
                "Failed to replay update vertex property: {}",
                e
            )));
        }
    }

    ctx.mark_vertex_modified(label);
    Ok(())
}

pub(crate) fn replay_update_edge_prop(
    ctx: &GraphStorageContext,
    redo: &UpdateEdgePropRedo,
    ts: Timestamp,
) -> StorageResult<()> {
    let params = EdgeOperationParams {
        src_label: redo.src_label,
        src_id: redo.src_vid,
        dst_label: redo.dst_label,
        dst_id: redo.dst_vid,
        edge_label: redo.edge_label,
        rank: redo.rank,
    };

    {
        let mut catalog = ctx.data_store().catalog_write_set();
        let replayed = TransactionOps::update_edge_property(
            &mut catalog.edge_tables,
            &catalog.vertex_tables,
            params,
            &redo.prop_name,
            &redo.value,
            ts,
        );
        if let Err(e) = replayed {
            if !is_benign_replay_missing(&e) {
                return Err(StorageError::db_error(format!(
                    "Failed to replay update edge property: {}",
                    e
                )));
            }
        }
    }
    ctx.mark_edge_modified(redo.edge_label);

    Ok(())
}

pub(crate) fn replay_delete_vertex(
    ctx: &GraphStorageContext,
    label: LabelId,
    vid: VertexId,
    ts: Timestamp,
) -> StorageResult<()> {
    ctx.data_store().with_vertex_tables_mut(|vertex_tables| {
        let _ = TransactionOps::delete_vertex_by_external_vid(vertex_tables, label, vid, ts);
        Ok(())
    })?;
    ctx.mark_vertex_modified(label);

    ctx.replay_vertex_index_delete(label, vid, ts)?;

    Ok(())
}

pub(crate) fn replay_delete_vertex_props(
    ctx: &GraphStorageContext,
    redo: &DeleteVertexPropsRedo,
    ts: Timestamp,
) -> StorageResult<()> {
    let replayed = ctx
        .data_store()
        .with_vertex_tables_mut_result(|vertex_tables| {
            TransactionOps::delete_vertex_props_by_vid(
                vertex_tables,
                redo.label,
                redo.vid,
                &redo.prop_names,
                ts,
            )
        });
    if let Err(e) = replayed {
        if !is_benign_replay_missing(&e) {
            return Err(StorageError::db_error(format!(
                "Failed to replay delete vertex props: {}",
                e
            )));
        }
    }
    ctx.mark_vertex_modified(redo.label);
    Ok(())
}

/// Resolve one edge endpoint to its owning label and internal row id.
///
/// A label of `0` means the endpoint tag was unspecified when the edge was
/// written; the live insert path finds the owning label by scanning the
/// vertex tables, so replay does the same instead of looking up label `0`
/// directly (which has no vertex table).
fn resolve_endpoint(
    ctx: &GraphStorageContext,
    vertex_tables: &HashMap<LabelId, Arc<ShardedVertexTable>>,
    label: LabelId,
    vid: VertexId,
    ts: Timestamp,
) -> Option<(LabelId, u32)> {
    let actual_label = if label == 0 {
        helpers::resolve_internal_id_label(ctx, vertex_tables, &vid, ts)?
    } else {
        label
    };
    let table = vertex_tables.get(&actual_label)?;
    let internal = TransactionOps::resolve_vertex_id(table, vid, ts)?;
    Some((actual_label, internal))
}

impl GraphStorageContext {
    pub(crate) fn do_replay_insert_edge(
        &self,
        redo: &InsertEdgeRedo,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let resolved = resolve_replay_endpoints(
            self,
            redo.src_label,
            redo.src_vid,
            redo.dst_label,
            redo.dst_vid,
            ts,
        )
        .ok_or_else(|| {
            StorageError::db_error(format!(
                "Source or destination vertex not found during recovery: src={:?} dst={:?}",
                redo.src_vid, redo.dst_vid
            ))
        })?;
        self.do_replay_insert_edge_resolved(redo, ts, resolved)
    }

    pub(crate) fn do_replay_insert_edge_resolved(
        &self,
        redo: &InsertEdgeRedo,
        ts: Timestamp,
        resolved: ResolvedEndpoints,
    ) -> StorageResult<()> {
        let ResolvedEndpoints {
            src_internal,
            dst_internal,
            actual_src_label,
            actual_dst_label,
        } = resolved;

        self.ensure_edge_table_for_restore(crate::engine::data_store::EdgeTableKey::new(
            actual_src_label,
            actual_dst_label,
            redo.edge_label,
        ))?;

        let params = AddEdgeParams {
            src_label: actual_src_label,
            src_vid: src_internal,
            dst_label: actual_dst_label,
            dst_vid: dst_internal,
            edge_label: redo.edge_label,
            rank: redo.rank,
        };

        let started = Instant::now();
        {
            let mut catalog = self.data_store().catalog_write_set();

            if let Err(e) = TransactionOps::add_edge(
                &mut catalog.edge_tables,
                &catalog.vertex_tables,
                params,
                &redo.properties,
                ts,
            ) {
                if !is_replayable_edge_duplicate(&e) {
                    return Err(StorageError::db_error(format!(
                        "Failed to replay insert edge: {}",
                        e
                    )));
                }
            }
        }
        record_phase(&INSERT_NS, started);
        let ops = INSERT_OPS.fetch_add(1, Ordering::Relaxed) + 1;
        if recovery_phases_enabled() && ops % 50_000 == 0 {
            eprintln!("[recovery-progress] {}", recovery_phase_snapshot());
        }

        self.mark_edge_modified(redo.edge_label);
        Ok(())
    }

    pub(crate) fn do_replay_delete_edge_resolved(
        &self,
        redo: &DeleteEdgeRedo,
        ts: Timestamp,
        resolved: ResolvedEndpoints,
    ) -> StorageResult<()> {
        let ResolvedEndpoints {
            src_internal,
            dst_internal,
            actual_src_label,
            actual_dst_label,
        } = resolved;
        let key = crate::engine::data_store::EdgeTableKey::new(
            actual_src_label,
            actual_dst_label,
            redo.edge_label,
        );
        let arc = self
            .data_store()
            .with_edge_tables(|tables| tables.get(&key).cloned());
        if let Some(arc) = arc {
            let mut table = arc.write();
            let _ = table.delete_edge(src_internal, dst_internal, redo.rank, ts)?;
        }
        self.mark_edge_modified(redo.edge_label);
        Ok(())
    }

    pub(crate) fn do_replay_delete_edge(
        &self,
        redo: &DeleteEdgeRedo,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let (src_internal, dst_internal, actual_src_label, actual_dst_label) =
            self.data_store().with_vertex_tables(
                |vertex_tables| -> StorageResult<(u32, u32, LabelId, LabelId)> {
                    let (actual_src_label, src_internal) =
                        resolve_endpoint(self, vertex_tables, redo.src_label, redo.src_vid, ts)
                            .ok_or_else(|| {
                                StorageError::db_error(format!(
                        "Source vertex not found during delete-edge recovery: label={}, vid={:?}",
                        redo.src_label, redo.src_vid
                    ))
                            })?;
                    let (actual_dst_label, dst_internal) =
                        resolve_endpoint(self, vertex_tables, redo.dst_label, redo.dst_vid, ts)
                            .ok_or_else(|| {
                                StorageError::db_error(format!(
                    "Destination vertex not found during delete-edge recovery: label={}, vid={:?}",
                    redo.dst_label, redo.dst_vid
                ))
                            })?;
                    Ok((
                        src_internal,
                        dst_internal,
                        actual_src_label,
                        actual_dst_label,
                    ))
                },
            )?;

        let key = crate::engine::data_store::EdgeTableKey::new(
            actual_src_label,
            actual_dst_label,
            redo.edge_label,
        );

        let arc = self
            .data_store()
            .with_edge_tables(|tables| tables.get(&key).cloned());
        if let Some(arc) = arc {
            let mut table = arc.write();
            let _ = table.delete_edge(src_internal, dst_internal, redo.rank, ts)?;
        }

        self.mark_edge_modified(redo.edge_label);
        Ok(())
    }

    /// Arm or disarm dirty-group spilling on every edge table. The
    /// recovery orchestration enables it around WAL replay and
    /// disables it before the post-replay checkpoint; the estimated
    /// tail size decides whether the replay window spills at all.
    pub(crate) fn set_recovery_spill_active(&self, active: bool, tail_entries: u64) {
        crate::edge::edge_table::core::spill::set_recovery_spill_global(active, tail_entries);
        self.data_store().with_edge_tables(|tables| {
            for table in tables.values() {
                table.write().set_recovery_spill_active(active);
            }
        });
    }

    pub(crate) fn replay_vertex_index_update(
        &self,
        label: LabelId,
        vid: VertexId,
        properties: &[(Arc<str>, Value)],
        ts: Timestamp,
    ) -> StorageResult<()> {
        let Some((space_name, tag_info)) = self.schema_manager().find_tag_by_id(label) else {
            return Ok(());
        };
        let Some(space_info) = self.schema_manager().get_space(&space_name)? else {
            return Ok(());
        };
        let space_id = space_info.space_id;
        if properties.is_empty() {
            return Ok(());
        }
        let indexes = self.index_metadata_manager().list_tag_indexes(space_id)?;
        let vid_value = Value::from(vid);
        for index in indexes {
            if index.schema_name == tag_info.tag_name {
                self.update_vertex_indexes_mvcc(space_id, &vid_value, &index.name, properties, ts)?;
            }
        }
        Ok(())
    }

    pub(crate) fn replay_vertex_index_delete(
        &self,
        label: LabelId,
        vid: VertexId,
        ts: Timestamp,
    ) -> StorageResult<()> {
        let Some((space_name, tag_info)) = self.schema_manager().find_tag_by_id(label) else {
            return Ok(());
        };
        let Some(space_info) = self.schema_manager().get_space(&space_name)? else {
            return Ok(());
        };
        let space_id = space_info.space_id;
        let index_names: Vec<String> = self
            .index_metadata_manager()
            .list_tag_indexes(space_id)?
            .into_iter()
            .filter(|index| index.schema_name == tag_info.tag_name)
            .map(|index| index.name)
            .collect();
        if !index_names.is_empty() {
            let vid_value = Value::from(vid);
            self.delete_vertex_indexes_mvcc(space_id, &vid_value, &index_names, ts)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayable_duplicate_accepts_both_spellings() {
        let spaced = UndoLogError::UndoFailed("Resource already exists: 0 -> 1".to_string());
        let underscored = UndoLogError::UndoFailed("[edge_already_exists] 0 -> 1@0".to_string());
        assert!(is_replayable_edge_duplicate(&spaced));
        assert!(is_replayable_edge_duplicate(&underscored));
        let conflict = UndoLogError::UndoFailed("Write-write conflict: e".to_string());
        assert!(!is_replayable_edge_duplicate(&conflict));
        assert!(is_replayable_duplicate_text(
            "[vertex_already_exists] Int(1)"
        ));
        assert!(!is_replayable_duplicate_text("Write-write conflict: v"));
    }

    #[test]
    fn benign_replay_missing_covers_absent_targets_only() {
        assert!(is_benign_replay_missing(&UndoLogError::LabelNotFound(1)));
        assert!(is_benign_replay_missing(&UndoLogError::EdgeNotFound(
            linkrs_core::types::EdgeId(7)
        )));
        assert!(is_benign_replay_missing(&UndoLogError::PropertyNotFound(
            "weight".to_string()
        )));
        assert!(is_benign_replay_missing(&UndoLogError::UndoFailed(
            "column not found: score".to_string()
        )));
        assert!(is_benign_replay_missing(&UndoLogError::UndoFailed(
            "Edge does not exist: 0 -> 1".to_string()
        )));
        assert!(!is_benign_replay_missing(&UndoLogError::UndoFailed(
            "Write-write conflict: edge already deleted at ts=5".to_string()
        )));
        assert!(!is_benign_replay_missing(&UndoLogError::UndoFailed(
            "type mismatch: expected Int".to_string()
        )));
    }
}
