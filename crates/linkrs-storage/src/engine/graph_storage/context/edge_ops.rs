use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Point-probe phase timing (resolve vs table probe), env-gated by
/// `LINKRS_PROBE_PHASES` and reported from the reader layer.
static PROBE_ENABLED: OnceLock<bool> = OnceLock::new();
static PROBE_RESOLVE_NS: AtomicU64 = AtomicU64::new(0);
static PROBE_TABLE_NS: AtomicU64 = AtomicU64::new(0);

fn probe_timing() -> Option<Instant> {
    let enabled = *PROBE_ENABLED.get_or_init(|| std::env::var("LINKRS_PROBE_PHASES").is_ok());
    enabled.then(Instant::now)
}

/// Cumulative (endpoint-resolve, table-probe) nanoseconds.
pub(crate) fn probe_phase_stats() -> (u64, u64) {
    (
        PROBE_RESOLVE_NS.load(Ordering::Relaxed),
        PROBE_TABLE_NS.load(Ordering::Relaxed),
    )
}

use parking_lot::RwLock;

use crate::edge::{BatchInsertEntry, EdgeRecord, EdgeStore, HotNbr};
use crate::engine::data_store::EdgeTableKey;
use crate::engine::{
    DeleteEdgesBatchParams, EdgeOperationParams, InsertEdgeParams, InsertEdgesBatchParams,
};
use crate::mvcc_visibility::PendingGate;
use crate::vertex::ShardedVertexTable;
use linkrs_core::types::{LabelId, Timestamp, VertexId};
use linkrs_core::{StorageError, StorageResult};

use super::helpers;
use super::GraphStorageContext;

type LabelPair = (LabelId, LabelId);
type EdgeEndpoints = Vec<(u32, u32, i64)>;
type PartitionedEdges = Vec<(LabelPair, EdgeEndpoints)>;

/// Seeds per shared property-decode segment in the projected frontier batch.
///
/// Bounds the transient hot/id/decode buffers of one table call while the
/// sorted seed order keeps each segment contiguous in the CSR tables.
/// Output order is unaffected: results scatter back to the seed positions.
const PROJECTED_MULTI_SEGMENT_SEEDS: usize = 512;

/// Parent-major topology entries with prefix offsets. The scan appends each
/// parent's visible edges in one run, so no event buffer or scatter cursor is
/// needed between the CSR walk and the packed arrays.
#[derive(Debug, Default)]
pub(crate) struct PackedTopologyBatch {
    pub entries: Vec<(LabelId, HotNbr)>,
    pub offsets: Vec<usize>,
}

impl PackedTopologyBatch {
    fn new(parent_count: usize) -> Self {
        Self {
            entries: Vec::new(),
            offsets: vec![0usize; parent_count + 1],
        }
    }

    fn push(&mut self, parent: usize, label: LabelId, hot: HotNbr) {
        self.entries.push((label, hot));
        self.offsets[parent + 1] += 1;
    }

    fn finish(mut self) -> Self {
        for index in 1..self.offsets.len() {
            self.offsets[index] += self.offsets[index - 1];
        }
        self
    }
}

/// Project a stored internal endpoint id to its external `VertexId` using the
/// edge table's owning label. Unresolved ids stay unchanged (dangling edge).
pub(crate) fn endpoint_to_external(
    ctx: &GraphStorageContext,
    label: LabelId,
    vid: VertexId,
    ts: Timestamp,
) -> VertexId {
    if label == 0 {
        return vid;
    }
    match vid.as_internal_u32() {
        Some(internal) => ctx
            .get_external_id_by_internal_id(label, internal)
            .or_else(|| ctx.get_external_vertex_id(label, internal, ts))
            .unwrap_or(vid),
        None => vid,
    }
}

struct EdgeLabelLookupCtx<'a> {
    graph: &'a GraphStorageContext,
    vertex_tables: &'a HashMap<LabelId, Arc<ShardedVertexTable>>,
    src_id: &'a VertexId,
    src_label: LabelId,
    dst_id: &'a VertexId,
    dst_label: LabelId,
    edge_label: LabelId,
    ts: Timestamp,
}

/// Whether table-WAL fsyncs defer to the commit point: true for
/// explicit-transaction staging (uncommitted redo needs no durability
/// barrier) and for group-commit windows (one fsync per group at
/// `finalize_group`). Auto-commit statements (each its own commit) and
/// context-free paths keep per-call sync.
fn defer_edge_wal_sync(ctx: &GraphStorageContext) -> bool {
    let Some(operation) = ctx.operation_context.as_ref() else {
        return false;
    };
    !operation.auto_commit || ctx.is_group_bound()
}

impl GraphStorageContext {
    /// Project a raw CSR endpoint through its owning vertex label.
    pub(crate) fn endpoint_to_external(
        &self,
        label: LabelId,
        vid: VertexId,
        ts: Timestamp,
    ) -> VertexId {
        endpoint_to_external(self, label, vid, ts)
    }

    pub fn insert_edge(&self, params: InsertEdgeParams) -> StorageResult<()> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        // A checkpoint stamped before this write is flushing live tables;
        // applying now would leak the row into that checkpoint even
        // though its timestamp is outside the checkpoint snapshot.
        self.persistent
            .auto_commit_write_gate
            .wait_checkpoint_pause_after(params.ts);

        let (src_internal, dst_internal, actual_src_label, actual_dst_label) =
            self.persistent.data_store.with_vertex_tables(
                |vertex_tables| -> StorageResult<(u32, u32, LabelId, LabelId)> {
                    let src_internal = helpers::resolve_internal_id(
                        self,
                        vertex_tables,
                        params.src_label,
                        params.src_id,
                        params.ts,
                    )
                    .ok_or(StorageError::vertex_not_found())?;
                    let dst_internal = helpers::resolve_internal_id(
                        self,
                        vertex_tables,
                        params.dst_label,
                        params.dst_id,
                        params.ts,
                    )
                    .ok_or(StorageError::vertex_not_found())?;
                    let actual_src_label = if params.src_label == 0 {
                        helpers::resolve_internal_id_label(
                            self,
                            vertex_tables,
                            &params.src_id,
                            params.ts,
                        )
                        .ok_or(StorageError::vertex_not_found())?
                    } else {
                        params.src_label
                    };
                    let actual_dst_label = if params.dst_label == 0 {
                        helpers::resolve_internal_id_label(
                            self,
                            vertex_tables,
                            &params.dst_id,
                            params.ts,
                        )
                        .ok_or(StorageError::vertex_not_found())?
                    } else {
                        params.dst_label
                    };
                    Ok((
                        src_internal,
                        dst_internal,
                        actual_src_label,
                        actual_dst_label,
                    ))
                },
            )?;

        let key = EdgeTableKey::new(actual_src_label, actual_dst_label, params.edge_label);
        let template_key = EdgeTableKey::new(0, 0, params.edge_label);
        let stats_manager = self.persistent.stats_manager.clone();
        let maintenance_requested = self.persistent.data_store.with_edge_partition_mut(
            key,
            template_key,
            |template| {
                let mut s = template.schema().clone();
                s.src_label = actual_src_label;
                s.dst_label = actual_dst_label;
                let mut table = crate::edge::EdgeStore::new(s)?;
                if let Some(stats) = stats_manager {
                    table.set_stats_manager(stats);
                }
                Ok(table)
            },
            |edge_table| {
                edge_table.insert_edge_with_sync(
                    src_internal,
                    dst_internal,
                    params.rank,
                    params.properties,
                    params.ts,
                    !defer_edge_wal_sync(self),
                )?;
                Ok(edge_table.needs_background_maintenance())
            },
        )?;
        if maintenance_requested {
            self.schedule_background_maintenance();
        }
        self.mark_edge_modified(params.edge_label);
        Ok(())
    }

    /// Insert many edges of one edge type with one staging commit per owner
    /// partition shard.
    ///
    /// Every endpoint resolves once under a single vertex-table read, then
    /// edges group by owner partition and source group shard so each edge
    /// lands exactly where repeated single inserts put it. One partition
    /// lock and one staging commit serve each shard instead of one per
    /// edge, so the commit cost scales with the touched shards rather than
    /// the whole table. Shards follow the node-group boundary
    /// (`DEFAULT_NODE_GROUP_BITS`) and oversized shards split further at
    /// the caller chunk size, matching the adaptive commit threshold.
    pub fn insert_edges_batch(&self, params: InsertEdgesBatchParams) -> StorageResult<()> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        self.persistent
            .auto_commit_write_gate
            .wait_checkpoint_pause_after(params.ts);
        if params.edges.is_empty() {
            return Ok(());
        }
        // TEMP-DIAG: sub-phase timing; remove after the slope is fixed.
        let ddiag = std::env::var("LINKRS_COPY_PHASES").is_ok();
        let dt0 = ddiag.then(std::time::Instant::now);
        let resolved: Vec<(u32, u32, LabelId, LabelId)> =
            self.persistent.data_store.with_vertex_tables(
                |vertex_tables| -> StorageResult<Vec<(u32, u32, LabelId, LabelId)>> {
                    let mut resolved = Vec::with_capacity(params.edges.len());
                    // Endpoints repeat heavily inside one import batch while
                    // the underlying tables never change under the batch's
                    // single timestamp; memoize committed resolutions only.
                    let mut resolve_cache: HashMap<(LabelId, VertexId), u32> = HashMap::new();
                    for edge in params.edges {
                        let src_internal = helpers::resolve_internal_id_cached(
                            self,
                            vertex_tables,
                            params.src_label,
                            edge.src_id,
                            params.ts,
                            &mut resolve_cache,
                        )
                        .ok_or(StorageError::vertex_not_found())?;
                        let dst_internal = helpers::resolve_internal_id_cached(
                            self,
                            vertex_tables,
                            params.dst_label,
                            edge.dst_id,
                            params.ts,
                            &mut resolve_cache,
                        )
                        .ok_or(StorageError::vertex_not_found())?;
                        let actual_src_label = if params.src_label == 0 {
                            helpers::resolve_internal_id_label(
                                self,
                                vertex_tables,
                                &edge.src_id,
                                params.ts,
                            )
                            .ok_or(StorageError::vertex_not_found())?
                        } else {
                            params.src_label
                        };
                        let actual_dst_label = if params.dst_label == 0 {
                            helpers::resolve_internal_id_label(
                                self,
                                vertex_tables,
                                &edge.dst_id,
                                params.ts,
                            )
                            .ok_or(StorageError::vertex_not_found())?
                        } else {
                            params.dst_label
                        };
                        resolved.push((
                            src_internal,
                            dst_internal,
                            actual_src_label,
                            actual_dst_label,
                        ));
                    }
                    Ok(resolved)
                },
            )?;

        let mut by_partition: HashMap<(LabelId, LabelId), Vec<usize>> = HashMap::new();
        for (index, (_, _, actual_src, actual_dst)) in resolved.iter().enumerate() {
            by_partition
                .entry((*actual_src, *actual_dst))
                .or_default()
                .push(index);
        }
        if ddiag {
            eprintln!(
                "RESOLVE-DIAG resolve={}us",
                dt0.map(|t| t.elapsed().as_micros()).unwrap_or(0),
            );
        }
        let mut partitions: Vec<((LabelId, LabelId), Vec<usize>)> =
            by_partition.into_iter().collect();
        partitions.sort_unstable_by_key(|(key, _)| *key);

        let stats_manager = self.persistent.stats_manager.clone();
        let mut maintenance_requested = false;
        for ((actual_src, actual_dst), indices) in partitions {
            let shards = Self::shard_edge_indices(&resolved, &indices);
            for shard in shards {
                let key = EdgeTableKey::new(actual_src, actual_dst, params.edge_label);
                let template_key = EdgeTableKey::new(0, 0, params.edge_label);
                let entries: Vec<BatchInsertEntry> = shard
                    .iter()
                    .map(|&index| {
                        let (src_internal, dst_internal, _, _) = resolved[index];
                        let edge = &params.edges[index];
                        (
                            src_internal,
                            dst_internal,
                            edge.rank,
                            edge.properties,
                            params.ts,
                        )
                    })
                    .collect();
                let stats_manager = stats_manager.clone();
                let requested = self.persistent.data_store.with_edge_partition_mut(
                    key,
                    template_key,
                    |template| {
                        let mut s = template.schema().clone();
                        s.src_label = actual_src;
                        s.dst_label = actual_dst;
                        let mut table = crate::edge::EdgeStore::new(s)?;
                        if let Some(stats) = stats_manager {
                            table.set_stats_manager(stats);
                        }
                        Ok(table)
                    },
                    |edge_table| {
                        edge_table.insert_edges_batch_with_sync(&entries, params.wal_sync)?;
                        Ok(edge_table.needs_background_maintenance())
                    },
                )?;
                maintenance_requested |= requested;
            }
        }
        if maintenance_requested {
            self.schedule_background_maintenance();
        }
        self.mark_edge_modified(params.edge_label);
        Ok(())
    }

    /// Delete many edges of one edge type with one staging commit per owner
    /// partition.
    ///
    /// Every endpoint resolves once under a single vertex-table read, then
    /// keys group by owner partition so each delete lands exactly where
    /// repeated single deletes put it. One partition lock and one staging
    /// commit serve each group instead of one per edge. Keys whose endpoints
    /// do not resolve delete nothing and report no error, mirroring the
    /// single-delete no-op; keys resolving to tombstoned edges fail through
    /// the table batch like the single path. A missing partition table
    /// errors like the single path. Returns the number of net applied
    /// deletes.
    /// Node-group address bits of one edge table, for bucketing
    /// batch writes by owner group without materializing the table.
    pub(crate) fn edge_group_bits(
        &self,
        src_label: LabelId,
        edge_label: LabelId,
        dst_label: LabelId,
    ) -> Option<u32> {
        let key = EdgeTableKey::new(src_label, dst_label, edge_label);
        self.persistent
            .data_store
            .catalog_read_snapshot()
            .with_edge_tables(|tables| {
                tables
                    .get(&key)
                    .map(|table| table.read().config.node_group_bits)
            })
    }

    pub fn delete_edges_batch(&self, params: DeleteEdgesBatchParams) -> StorageResult<usize> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        self.persistent
            .auto_commit_write_gate
            .wait_checkpoint_pause_after(params.ts);
        if params.edges.is_empty() {
            return Ok(0);
        }
        let resolved: Vec<Option<(u32, u32, LabelId, LabelId)>> = self
            .persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                let mut resolved = Vec::with_capacity(params.edges.len());
                for edge in params.edges {
                    let src_internal = helpers::resolve_internal_id(
                        self,
                        vertex_tables,
                        params.src_label,
                        edge.src_id,
                        params.ts,
                    )
                    .or_else(|| {
                        helpers::resolve_internal_id_any(
                            self,
                            vertex_tables,
                            params.src_label,
                            edge.src_id,
                        )
                    });
                    let dst_internal = helpers::resolve_internal_id(
                        self,
                        vertex_tables,
                        params.dst_label,
                        edge.dst_id,
                        params.ts,
                    )
                    .or_else(|| {
                        helpers::resolve_internal_id_any(
                            self,
                            vertex_tables,
                            params.dst_label,
                            edge.dst_id,
                        )
                    });
                    let (Some(src_internal), Some(dst_internal)) = (src_internal, dst_internal)
                    else {
                        resolved.push(None);
                        continue;
                    };
                    let actual_src_label = if params.src_label == 0 {
                        helpers::resolve_internal_id_label(
                            self,
                            vertex_tables,
                            &edge.src_id,
                            params.ts,
                        )
                        .unwrap_or(params.src_label)
                    } else {
                        params.src_label
                    };
                    let actual_dst_label = if params.dst_label == 0 {
                        helpers::resolve_internal_id_label(
                            self,
                            vertex_tables,
                            &edge.dst_id,
                            params.ts,
                        )
                        .unwrap_or(params.dst_label)
                    } else {
                        params.dst_label
                    };
                    resolved.push(Some((
                        src_internal,
                        dst_internal,
                        actual_src_label,
                        actual_dst_label,
                    )));
                }
                resolved
            });

        let mut by_partition: HashMap<LabelPair, EdgeEndpoints> = HashMap::new();
        for (edge, slot) in params.edges.iter().zip(resolved.iter()) {
            if let Some((src_internal, dst_internal, actual_src, actual_dst)) = slot {
                by_partition
                    .entry((*actual_src, *actual_dst))
                    .or_default()
                    .push((*src_internal, *dst_internal, edge.rank));
            }
        }
        let mut partitions: PartitionedEdges = by_partition.into_iter().collect();
        partitions.sort_unstable_by_key(|(key, _)| *key);

        let mut applied = 0usize;
        let mut maintenance_requested = false;
        for ((actual_src, actual_dst), keys) in partitions {
            let key = EdgeTableKey::new(actual_src, actual_dst, params.edge_label);
            let (count, requested) =
                self.persistent
                    .data_store
                    .with_single_edge_table_mut(&key, |edge_table| {
                        let count = edge_table.delete_edges_batch(
                            &keys,
                            params.ts,
                            params.defer_delete_merge,
                        )?;
                        Ok((count, edge_table.needs_background_maintenance()))
                    })?;
            applied += count;
            maintenance_requested |= requested;
        }
        // Deferred deltas stay pending across calls: the batch owner
        // merges them at its own end (see merge_pending_delete_deltas
        // below), still inside the caller's write timestamp so
        // transactional visibility is unchanged.
        if maintenance_requested {
            self.schedule_background_maintenance();
        }
        self.mark_edge_modified(params.edge_label);
        Ok(applied)
    }

    /// Merge deferred delete deltas on one edge table. Batch delete
    /// calls this once per edge type after its bucket loop; the merge
    /// runs under the table lock inside the caller's write timestamp.
    pub fn merge_pending_delete_deltas(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        dst_label: LabelId,
    ) -> StorageResult<usize> {
        let key = EdgeTableKey::new(src_label, dst_label, edge_label);
        let merged = self
            .persistent
            .data_store
            .with_single_edge_table_mut(&key, |edge_table| {
                let merged = edge_table.merge_pending_delete_deltas()?;
                Ok(merged)
            })?;
        Ok(merged)
    }

    /// Merge deferred delete deltas on every edge table. Recovery
    /// calls this after the replay window disarms: engine-WAL
    /// deletes recorded during replay must stamp before the open
    /// completes, whether or not a checkpoint follows.
    pub fn merge_all_pending_delete_deltas(&self) -> StorageResult<()> {
        let tables: Vec<std::sync::Arc<parking_lot::RwLock<crate::edge::EdgeStore>>> = self
            .persistent
            .data_store
            .catalog_read_snapshot()
            .with_edge_tables(|tables| tables.values().cloned().collect());
        for table in tables {
            table.write().merge_pending_delete_deltas()?;
        }
        Ok(())
    }

    fn resolve_edge_table_key(ctx: EdgeLabelLookupCtx) -> EdgeTableKey {
        let actual_src_label = if ctx.src_label == 0 {
            helpers::resolve_internal_id_label(ctx.graph, ctx.vertex_tables, ctx.src_id, ctx.ts)
                .unwrap_or(ctx.src_label)
        } else {
            ctx.src_label
        };
        let actual_dst_label = if ctx.dst_label == 0 {
            helpers::resolve_internal_id_label(ctx.graph, ctx.vertex_tables, ctx.dst_id, ctx.ts)
                .unwrap_or(ctx.dst_label)
        } else {
            ctx.dst_label
        };
        EdgeTableKey::new(actual_src_label, actual_dst_label, ctx.edge_label)
    }

    /// Resolve one endpoint's internal id, optionally falling back to an
    /// any-label scan (delete/erase paths, where data may be partially gone).
    fn resolve_endpoint_id(
        &self,
        vertex_tables: &HashMap<LabelId, Arc<ShardedVertexTable>>,
        label: LabelId,
        id: VertexId,
        ts: Timestamp,
        allow_any_fallback: bool,
    ) -> Option<u32> {
        helpers::resolve_internal_id(self, vertex_tables, label, id, ts).or_else(|| {
            allow_any_fallback
                .then(|| helpers::resolve_internal_id_any(self, vertex_tables, label, id))
                .flatten()
        })
    }

    /// Resolve both endpoints and the edge table key for point operations.
    /// `allow_any_fallback` enables the any-label id fallback used by
    /// delete/erase paths (data may already be partially gone).
    fn resolve_edge_endpoints(
        &self,
        params: &EdgeOperationParams,
        ts: Timestamp,
        allow_any_fallback: bool,
    ) -> Option<(u32, u32, EdgeTableKey)> {
        self.persistent.data_store.with_vertex_tables(
            |vertex_tables| -> Option<(u32, u32, EdgeTableKey)> {
                let src_internal = self.resolve_endpoint_id(
                    vertex_tables,
                    params.src_label,
                    params.src_id,
                    ts,
                    allow_any_fallback,
                )?;
                let dst_internal = self.resolve_endpoint_id(
                    vertex_tables,
                    params.dst_label,
                    params.dst_id,
                    ts,
                    allow_any_fallback,
                )?;
                let key = Self::resolve_edge_table_key(EdgeLabelLookupCtx {
                    graph: self,
                    vertex_tables,
                    src_id: &params.src_id,
                    src_label: params.src_label,
                    dst_id: &params.dst_id,
                    dst_label: params.dst_label,
                    edge_label: params.edge_label,
                    ts,
                });
                Some((src_internal, dst_internal, key))
            },
        )
    }

    /// Split one owner-partition index list into source-group shards.
    ///
    /// Each shard holds edges whose source internal id falls in one node
    /// group (`src >> group_bits`), so a commit touches only the groups in
    /// the shard instead of the whole table. Oversized shards split further
    /// at the caller chunk size, sharing the adaptive threshold with vertex
    /// commit pieces. Order within a shard follows the input order so the
    /// staging commit stays deterministic.
    fn shard_edge_indices(
        resolved: &[(u32, u32, LabelId, LabelId)],
        indices: &[usize],
    ) -> Vec<Vec<usize>> {
        use std::collections::BTreeMap;
        const GROUP_BITS: u32 = crate::edge::node_group::DEFAULT_NODE_GROUP_BITS;
        const SHARD_CAP: usize =
            crate::engine::graph_storage::writer::RECOMMENDED_BATCH_CHUNK_EDGES;
        let mut by_group: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &index in indices {
            let (src, _, _, _) = resolved[index];
            let group = (src >> GROUP_BITS) as usize;
            by_group.entry(group).or_default().push(index);
        }
        let mut shards = Vec::new();
        for (_, group_indices) in by_group {
            if group_indices.len() <= SHARD_CAP {
                shards.push(group_indices);
            } else {
                for chunk in group_indices.chunks(SHARD_CAP) {
                    shards.push(chunk.to_vec());
                }
            }
        }
        if shards.is_empty() {
            shards.push(indices.to_vec());
        }
        shards
    }

    /// Resolve one endpoint's internal id and actual owning label (label 0
    /// means resolve the owning label from the id). Shared by scan paths.
    fn resolve_node_endpoint(
        &self,
        label: LabelId,
        id: VertexId,
        ts: Timestamp,
    ) -> Option<(u32, LabelId)> {
        self.persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                let internal = self.resolve_endpoint_id(vertex_tables, label, id, ts, false)?;
                let actual = if label == 0 {
                    helpers::resolve_internal_id_label(self, vertex_tables, &id, ts)
                        .unwrap_or(label)
                } else {
                    label
                };
                Some((internal, actual))
            })
    }

    pub fn get_edge(&self, params: &EdgeOperationParams, ts: Timestamp) -> Option<EdgeRecord> {
        self.try_get_edge(params, ts).ok().flatten()
    }

    /// Fallible point lookup: a corrupt shell base on the probed
    /// table surfaces as an error instead of an isolated miss.
    /// Closed storage and unresolved endpoints keep the plain
    /// `Ok(None)` miss semantics of [`Self::get_edge`].
    pub fn try_get_edge(
        &self,
        params: &EdgeOperationParams,
        ts: Timestamp,
    ) -> StorageResult<Option<EdgeRecord>> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Ok(None);
        }

        let probe_t0 = probe_timing();
        let resolved = self.resolve_edge_endpoints(params, ts, false);
        if let Some(started) = probe_t0 {
            PROBE_RESOLVE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let Some((src_internal, dst_internal, key)) = resolved else {
            return Ok(None);
        };
        let probe_table_t0 = probe_timing();

        // Pending-aware recheck of the point lookup: the plain timestamp
        // predicate inside `get_edge` cannot see slot states, so a foreign
        // uncommitted creation would leak (dirty read) and a foreign
        // uncommitted deletion would hide a live edge. Recheck through the
        // gate; a creation owned by a foreign pending transaction hides the
        // edge, a foreign pending deletion is ignored by re-reading below it.
        // Scan-class funnels share the same gate through the table
        // `*_with_gate` methods.
        let own_write = self
            .operation_context
            .as_ref()
            .and_then(|context| context.write_timestamp);
        let gate = PendingGate::new(&self.persistent.version_manager, own_write);
        // Single table lock: the fused lookup resolves the record and its
        // edge id in one row scan, and the gate verdict reuses that id with
        // no second scan and no second lock acquisition. One snapshot closes
        // the lock-to-lock race window the old triple acquisition retried
        // against, so no retry loop remains: no match reads empty, and a
        // gate-hidden match is a filtered dirty read (a foreign uncommitted
        // creation leaking through the plain predicate).
        // Scatter-gather point lookup: the catalog lock covers only the
        // handle collection inside `with_single_edge_table`, and the fused
        // row scan plus gate recheck run under the single table lock alone.
        let found = self
            .persistent
            .data_store
            .with_single_edge_table(&key, |table| {
                let probed =
                    table.try_get_edge_with_id(src_internal, dst_internal, params.rank, ts)?;
                Ok(match probed {
                    Some((record, edge_id))
                        if table.mvcc.is_edge_visible_with_gate(edge_id, ts, &gate) =>
                    {
                        Some(record)
                    }
                    _ => None,
                })
            })?;
        if let Some(started) = probe_table_t0 {
            PROBE_TABLE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Ok(found)
    }

    /// Resolve one external endpoint to its internal row id under
    /// an explicit label, for batch ordering: callers sorting probes
    /// by node group need internal ids (string-id spaces sort
    /// externally in an order unrelated to group ranges). Missing
    /// endpoints resolve to `None`; the caller decides the fallback.
    pub(crate) fn internal_id_of_label(
        &self,
        label: LabelId,
        vid: &VertexId,
        ts: Timestamp,
    ) -> Option<u32> {
        self.persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                self.resolve_endpoint_id(vertex_tables, label, *vid, ts, false)
            })
    }

    /// Projected point lookup: same pending-aware recheck as `get_edge`
    /// but decodes only `projection` (`None` = all columns, `Some(&[])` =
    /// topology only). Empty query projection means all columns; topology-only
    /// is requested explicitly with an empty slice via batch/cursor paths.
    pub fn get_edge_projected(
        &self,
        params: &EdgeOperationParams,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> Option<EdgeRecord> {
        self.try_get_edge_projected(params, ts, projection)
            .ok()
            .flatten()
    }

    /// Fallible form of [`Self::get_edge_projected`].
    pub fn try_get_edge_projected(
        &self,
        params: &EdgeOperationParams,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Option<EdgeRecord>> {
        if !self
            .persistent
            .is_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(None);
        }
        let probe_t0 = probe_timing();
        let resolved = self.resolve_edge_endpoints(params, ts, false);
        if let Some(started) = probe_t0 {
            PROBE_RESOLVE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let Some((src_internal, dst_internal, key)) = resolved else {
            return Ok(None);
        };
        let probe_table_t0 = probe_timing();
        let own_write = self
            .operation_context
            .as_ref()
            .and_then(|context| context.write_timestamp);
        let gate = PendingGate::new(&self.persistent.version_manager, own_write);
        // Single table lock mirroring `get_edge`: the fused lookup resolves
        // the projected record and its edge id in one gate-aware row scan,
        // and the recheck below reuses that id with no second scan and no
        // second lock acquisition. One snapshot closes the lock-to-lock race
        // window, so the old retry loop collapses to a single pass.
        let found = self
            .persistent
            .data_store
            .with_single_edge_table(&key, |table| {
                let probed = table.try_get_edge_projected_with_id(
                    src_internal,
                    dst_internal,
                    params.rank,
                    ts,
                    &gate,
                    projection,
                )?;
                Ok(match probed {
                    Some((record, edge_id))
                        if table.mvcc.is_edge_visible_with_gate(edge_id, ts, &gate) =>
                    {
                        Some(record)
                    }
                    _ => None,
                })
            })?;
        if let Some(started) = probe_table_t0 {
            PROBE_TABLE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Ok(found)
    }

    /// Batch projected point lookups at one read timestamp.
    ///
    /// Params arrive with schema labels already resolved (once per
    /// edge type by the reader layer). Sort keys come from one
    /// internal-id resolution per distinct endpoint, cached across
    /// the batch; probes then run in ascending internal-source
    /// order so each touched group decodes once through the shell
    /// cache instead of once per key. Every probe is the unchanged
    /// fused single lookup (pending gate recheck included), so
    /// visibility and error semantics match sequential calls exactly;
    /// results scatter back to input order.
    pub(crate) fn try_get_edges_projected_batch(
        &self,
        params_list: &[EdgeOperationParams],
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Vec<Option<EdgeRecord>>> {
        let mut out: Vec<Option<EdgeRecord>> = vec![None; params_list.len()];
        if params_list.is_empty() || !self.persistent.is_open.load(Ordering::Acquire) {
            return Ok(out);
        }
        let mut endpoint_cache: HashMap<(LabelId, VertexId), Option<u32>> = HashMap::new();
        let mut sort_keys: Vec<(u32, u32, i64)> = Vec::with_capacity(params_list.len());
        for params in params_list {
            let src_internal = *endpoint_cache
                .entry((params.src_label, params.src_id))
                .or_insert_with(|| self.internal_id_of_label(params.src_label, &params.src_id, ts));
            let dst_internal = *endpoint_cache
                .entry((params.dst_label, params.dst_id))
                .or_insert_with(|| self.internal_id_of_label(params.dst_label, &params.dst_id, ts));
            sort_keys.push((
                src_internal.unwrap_or(u32::MAX),
                dst_internal.unwrap_or(u32::MAX),
                params.rank,
            ));
        }
        let mut order: Vec<usize> = (0..params_list.len()).collect();
        order.sort_by_key(|&index| sort_keys[index]);
        for index in order {
            out[index] = self.try_get_edge_projected(&params_list[index], ts, projection)?;
        }
        Ok(out)
    }

    pub fn delete_edge(&self, params: &EdgeOperationParams, ts: Timestamp) -> StorageResult<bool> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        self.persistent
            .auto_commit_write_gate
            .wait_checkpoint_pause_after(ts);

        let Some((src_internal, dst_internal, key)) = self.resolve_edge_endpoints(params, ts, true)
        else {
            return Ok(false);
        };

        let deleted =
            self.persistent
                .data_store
                .with_single_edge_table_mut(&key, |edge_table| {
                    edge_table.delete_edge_with_sync(
                        src_internal,
                        dst_internal,
                        params.rank,
                        ts,
                        !defer_edge_wal_sync(self),
                    )
                })?;
        if deleted {
            self.mark_edge_modified(params.edge_label);
        }

        Ok(deleted)
    }

    /// Physically erase an edge created by an uncommitted insert.
    ///
    /// Insert-undo entry point (see `UndoTarget::delete_edge`): aborts must
    /// leave no trace in any of the three copies, unlike user deletes which
    /// go through logical deletion. Missing endpoints, partitions or edges
    /// report `Ok(false)` so undo replay stays idempotent.
    pub fn erase_inserted_edge(
        &self,
        params: &EdgeOperationParams,
        ts: Timestamp,
    ) -> StorageResult<bool> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Err(StorageError::storage_not_open());
        }
        let resolved = self.resolve_edge_endpoints(params, ts, true);
        let Some((src_internal, dst_internal, key)) = resolved else {
            return Ok(false);
        };
        if self
            .persistent
            .data_store
            .try_get_edge_table_mut(&key)
            .is_none()
        {
            return Ok(false);
        }
        let erased = self
            .persistent
            .data_store
            .with_single_edge_table_mut(&key, |edge_table| {
                Ok(edge_table.erase_edge(src_internal, dst_internal, params.rank, ts))
            })?;
        if erased {
            self.mark_edge_modified(params.edge_label);
        }
        Ok(erased)
    }

    /// Visit raw out-edge neighbors of `src` without building a vector.
    ///
    /// Zero-copy fan-out entry point: resolves the internal id once, then
    /// streams every visible neighbor of every matching table into the
    /// visitor as `(src_internal, far_label, nbr)` pairs — `far_label` is the
    /// table's owning dst label so callers can project internal endpoints to
    /// external ids even when the edge type's endpoint tags are unconstrained.
    /// Returns the resolved internal src id.
    ///
    /// Lock contract: the visitor runs under one table read lock at a time
    /// and must never acquire a vertex, catalog or second table lock
    /// (no vertex-id resolution inside the callback). Stage neighbor ids in
    /// the callback and resolve them after the visit returns; reversing the
    /// order inverts the vertex-before-edge discipline and can deadlock
    /// against writers. Handles are collected under a brief catalog lock and
    /// the catalog is released before any table is touched, so DDL is never
    /// blocked by a long fan-out.
    /// Resolve many endpoint ids under a single vertex-catalog lock.
    ///
    /// Batch counterpart of [`Self::resolve_node_endpoint`]: one catalog
    /// acquisition serves the whole seed list instead of one per seed.
    /// Positions of unresolvable ids stay `None` so callers keep input order.
    fn resolve_node_endpoints(
        &self,
        label: LabelId,
        ids: &[VertexId],
        ts: Timestamp,
    ) -> Vec<Option<(u32, LabelId)>> {
        self.persistent
            .data_store
            .with_vertex_tables(|vertex_tables| {
                ids.iter()
                    .map(|id| {
                        let internal =
                            self.resolve_endpoint_id(vertex_tables, label, *id, ts, false)?;
                        let actual = if label == 0 {
                            helpers::resolve_internal_id_label(self, vertex_tables, id, ts)
                                .unwrap_or(label)
                        } else {
                            label
                        };
                        Some((internal, actual))
                    })
                    .collect()
            })
    }

    /// Visit raw out-edge neighbors for a whole seed batch.
    ///
    /// Each edge table is locked once for all seeds instead of once per
    /// seed. The visitor reports the seed index with every neighbor so
    /// callers can accumulate per-seed state.
    ///
    /// Lock contract: the visitor runs under one table read lock at a time
    /// and must never acquire a vertex, catalog or second table lock
    /// (no vertex-id resolution inside the callback). Stage neighbor ids in
    /// the callback and resolve them after the visit returns; reversing the
    /// order inverts the vertex-before-edge discipline and can deadlock
    /// against writers. Handles are collected under a brief catalog lock and
    /// the catalog is released before any table is touched, so DDL is never
    /// blocked by a long fan-out.
    pub fn visit_out_nbrs_batched<F>(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        _dst_label: LabelId,
        seeds: &[VertexId],
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(usize, u32, LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let resolved = self.resolve_node_endpoints(src_label, seeds, ts);
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut tables = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            tables.push((table.dst_label(), table));
        }
        for (index, seed) in resolved.iter().enumerate() {
            let Some((src_internal, actual_src)) = seed else {
                continue;
            };
            for (far_label, table) in &tables {
                if table.src_label() != *actual_src {
                    continue;
                }
                table.visit_out_with_gate(*src_internal, ts, &gate, |nbr| {
                    f(index, *src_internal, *far_label, nbr)
                });
            }
        }
    }

    /// Visit raw in-edge neighbors for a whole seed batch.
    ///
    /// In-direction counterpart of [`Self::visit_out_nbrs_batched`] with the
    /// same single-lock-per-table behavior and lock contract.
    pub fn visit_in_nbrs_batched<F>(
        &self,
        edge_label: LabelId,
        _src_label: LabelId,
        dst_label: LabelId,
        seeds: &[VertexId],
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(usize, u32, LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let resolved = self.resolve_node_endpoints(dst_label, seeds, ts);
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut tables = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            tables.push((table.src_label(), table));
        }
        for (index, seed) in resolved.iter().enumerate() {
            let Some((dst_internal, actual_dst)) = seed else {
                continue;
            };
            for (far_label, table) in &tables {
                if table.dst_label() != *actual_dst {
                    continue;
                }
                table.visit_in_with_gate(*dst_internal, ts, &gate, |nbr| {
                    f(index, *dst_internal, *far_label, nbr)
                });
            }
        }
    }

    /// Collect edge tables whose near label matches a count-only read.
    ///
    /// The returned handles are pinned for one fixed-snapshot operator
    /// instance; every read still takes its own table lock.
    pub(crate) fn handle_count_arcs(
        &self,
        edge_label: LabelId,
        near_label: LabelId,
        outward: bool,
    ) -> Vec<Arc<RwLock<EdgeStore>>> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return Vec::new();
        }
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        arcs.into_iter()
            .filter(|arc| {
                let table = self.persistent.data_store.read_edge_table(arc);
                if outward {
                    table.label() == edge_label && table.src_label() == near_label
                } else {
                    table.label() == edge_label && table.dst_label() == near_label
                }
            })
            .collect()
    }

    /// Visit visible out-neighbors of resolved internal parent handles.
    ///
    /// Count-only reads use this instead of staging a full
    /// [`PackedTopologyBatch`]: the callback receives only the far label and
    /// neighbor slot, so no rank, edge id or external id is materialized.
    /// Already validated handles are borrowed instead of copied.
    pub(crate) fn visit_out_nbrs_by_internal<F>(
        &self,
        arcs: &[Arc<RwLock<EdgeStore>>],
        near_label: LabelId,
        parents: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let borrowed = handles.filter(|handles| {
            handles.len() == parents.len()
                && handles
                    .iter()
                    .all(|handle| matches!(handle, Some((_, label)) if *label == near_label))
        });
        let owned: Vec<Option<(u32, LabelId)>>;
        let handles: &[Option<(u32, LabelId)>] = if let Some(borrowed) = borrowed {
            borrowed
        } else {
            owned = match handles {
                Some(handles) if handles.len() == parents.len() => handles
                    .iter()
                    .zip(parents.iter())
                    .map(|(&handle, &id)| match handle {
                        Some((internal, label)) if label == near_label => Some((internal, label)),
                        _ => self.resolve_node_endpoint(near_label, id, ts),
                    })
                    .collect(),
                _ => self.resolve_node_endpoints(near_label, parents, ts),
            };
            &owned
        };
        let gate = self.pending_gate();
        for arc in arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            let far_label = table.dst_label();
            for handle in handles {
                let Some((src_internal, _)) = *handle else {
                    continue;
                };
                table.visit_out_with_gate(src_internal, ts, &gate, |nbr| f(far_label, nbr));
            }
        }
    }

    /// In-direction counterpart of [`Self::visit_out_nbrs_by_internal`].
    pub(crate) fn visit_in_nbrs_by_internal<F>(
        &self,
        arcs: &[Arc<RwLock<EdgeStore>>],
        near_label: LabelId,
        parents: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let borrowed = handles.filter(|handles| {
            handles.len() == parents.len()
                && handles
                    .iter()
                    .all(|handle| matches!(handle, Some((_, label)) if *label == near_label))
        });
        let owned: Vec<Option<(u32, LabelId)>>;
        let handles: &[Option<(u32, LabelId)>] = if let Some(borrowed) = borrowed {
            borrowed
        } else {
            owned = match handles {
                Some(handles) if handles.len() == parents.len() => handles
                    .iter()
                    .zip(parents.iter())
                    .map(|(&handle, &id)| match handle {
                        Some((internal, label)) if label == near_label => Some((internal, label)),
                        _ => self.resolve_node_endpoint(near_label, id, ts),
                    })
                    .collect(),
                _ => self.resolve_node_endpoints(near_label, parents, ts),
            };
            &owned
        };
        let gate = self.pending_gate();
        for arc in arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            let far_label = table.src_label();
            for handle in handles {
                let Some((dst_internal, _)) = *handle else {
                    continue;
                };
                table.visit_in_with_gate(dst_internal, ts, &gate, |nbr| f(far_label, nbr));
            }
        }
    }

    /// Quiescence proof for the handle-count plain traversal. Plain authority
    /// matches the gated check when the reader owns no write and no foreign
    /// pending write exists. Timestamps are monotonic, so a proof taken at
    /// binding time stays valid for the fixed snapshot of this execution.
    pub(crate) fn handle_count_plain_ok(&self) -> bool {
        let own_write = self
            .operation_context
            .as_ref()
            .and_then(|context| context.write_timestamp);
        own_write.is_none() && !self.has_pending_writes()
    }

    /// Plain out-neighbor traversal for quiescent snapshots. Handle
    /// resolution is identical to the gated path; only the per-edge
    /// visibility check drops the slot probes.
    pub(crate) fn visit_out_nbrs_by_internal_plain<F>(
        &self,
        arcs: &[Arc<RwLock<EdgeStore>>],
        near_label: LabelId,
        parents: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let borrowed = handles.filter(|handles| {
            handles.len() == parents.len()
                && handles
                    .iter()
                    .all(|handle| matches!(handle, Some((_, label)) if *label == near_label))
        });
        let owned: Vec<Option<(u32, LabelId)>>;
        let handles: &[Option<(u32, LabelId)>] = if let Some(borrowed) = borrowed {
            borrowed
        } else {
            owned = match handles {
                Some(handles) if handles.len() == parents.len() => handles
                    .iter()
                    .zip(parents.iter())
                    .map(|(&handle, &id)| match handle {
                        Some((internal, label)) if label == near_label => Some((internal, label)),
                        _ => self.resolve_node_endpoint(near_label, id, ts),
                    })
                    .collect(),
                _ => self.resolve_node_endpoints(near_label, parents, ts),
            };
            &owned
        };
        for arc in arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            let far_label = table.dst_label();
            for handle in handles {
                let Some((src_internal, _)) = *handle else {
                    continue;
                };
                table.visit_out_plain(src_internal, ts, |nbr| f(far_label, nbr));
            }
        }
    }

    /// Plain in-neighbor traversal for quiescent snapshots.
    pub(crate) fn visit_in_nbrs_by_internal_plain<F>(
        &self,
        arcs: &[Arc<RwLock<EdgeStore>>],
        near_label: LabelId,
        parents: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
        mut f: F,
    ) where
        F: FnMut(LabelId, HotNbr),
    {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return;
        }
        let borrowed = handles.filter(|handles| {
            handles.len() == parents.len()
                && handles
                    .iter()
                    .all(|handle| matches!(handle, Some((_, label)) if *label == near_label))
        });
        let owned: Vec<Option<(u32, LabelId)>>;
        let handles: &[Option<(u32, LabelId)>] = if let Some(borrowed) = borrowed {
            borrowed
        } else {
            owned = match handles {
                Some(handles) if handles.len() == parents.len() => handles
                    .iter()
                    .zip(parents.iter())
                    .map(|(&handle, &id)| match handle {
                        Some((internal, label)) if label == near_label => Some((internal, label)),
                        _ => self.resolve_node_endpoint(near_label, id, ts),
                    })
                    .collect(),
                _ => self.resolve_node_endpoints(near_label, parents, ts),
            };
            &owned
        };
        for arc in arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            let far_label = table.src_label();
            for handle in handles {
                let Some((dst_internal, _)) = *handle else {
                    continue;
                };
                table.visit_in_plain(dst_internal, ts, |nbr| f(far_label, nbr));
            }
        }
    }

    /// Count visible out-edges for already resolved internal row ids.
    ///
    /// Used by the fused two-hop count after the first adjacency pass has
    /// staged neighbor endpoints. No vertex-id resolution happens here: the
    /// caller owns the label for each endpoint, and no other lock is taken
    /// while an edge table is held.
    pub fn count_out_nbrs_by_internal(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        endpoints: &[u32],
        ts: Timestamp,
    ) -> Vec<usize> {
        let mut counts = vec![0usize; endpoints.len()];
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return counts;
        }
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label || table.src_label() != src_label {
                continue;
            }
            for (index, endpoint) in endpoints.iter().enumerate() {
                table.visit_out_with_gate(*endpoint, ts, &gate, |_| counts[index] += 1);
            }
        }
        counts
    }

    /// In-direction counterpart of [`Self::count_out_nbrs_by_internal`].
    pub fn count_in_nbrs_by_internal(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        endpoints: &[u32],
        ts: Timestamp,
    ) -> Vec<usize> {
        let mut counts = vec![0usize; endpoints.len()];
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return counts;
        }
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label || table.dst_label() != dst_label {
                continue;
            }
            for (index, endpoint) in endpoints.iter().enumerate() {
                table.visit_in_with_gate(*endpoint, ts, &gate, |_| counts[index] += 1);
            }
        }
        counts
    }

    pub fn out_edges_projected(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        src_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> Option<Vec<EdgeRecord>> {
        self.out_edges_projected_impl(edge_label, src_label, src_id, ts, projection, None)
    }

    pub fn in_edges_projected(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        dst_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> Option<Vec<EdgeRecord>> {
        self.in_edges_projected_impl(edge_label, dst_label, dst_id, ts, projection, None)
    }

    pub fn out_edges_projected_limit(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        src_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        limit: usize,
    ) -> Option<Vec<EdgeRecord>> {
        self.out_edges_projected_impl(edge_label, src_label, src_id, ts, projection, Some(limit))
    }

    pub fn in_edges_projected_limit(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        dst_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        limit: usize,
    ) -> Option<Vec<EdgeRecord>> {
        self.in_edges_projected_impl(edge_label, dst_label, dst_id, ts, projection, Some(limit))
    }

    /// Projected out-edges for a whole seed batch. Edge tables are locked
    /// once per table instead of once per seed; endpoint translation runs
    /// after the guards are released to preserve the lock discipline.
    pub fn out_edges_projected_batch(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        src_ids: &[VertexId],
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        dst_groups: Option<&std::collections::HashSet<usize>>,
    ) -> Vec<Vec<EdgeRecord>> {
        let resolved = self.resolve_node_endpoints(src_label, src_ids, ts);
        // A wide frontier arrives in discovery order and jumps across the
        // CSR tables; visiting seeds sorted by (label, internal id) walks
        // each table sequentially. Results land in `staged[original]` so
        // output order is unchanged.
        let mut order: Vec<usize> = (0..resolved.len()).collect();
        order.sort_by_key(|&i| resolved[i]);
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut staged: Vec<Vec<(LabelId, EdgeRecord)>> = vec![Vec::new(); src_ids.len()];
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            let far_label = table.dst_label();
            let mut segment: Vec<(usize, u32)> = Vec::new();
            for &index in &order {
                let Some((src_internal, actual_src)) = resolved[index] else {
                    continue;
                };
                if table.src_label() != actual_src {
                    continue;
                }
                segment.push((index, src_internal));
            }
            for chunk in segment.chunks(PROJECTED_MULTI_SEGMENT_SEEDS) {
                let internals: Vec<u32> = chunk.iter().map(|&(_, src)| src).collect();
                let batches = table.out_edges_with_gate_projected_multi(
                    &internals, ts, &gate, projection, dst_groups,
                );
                for ((seed_idx, _), records) in chunk.iter().zip(batches) {
                    staged[*seed_idx].extend(records.into_iter().map(|record| (far_label, record)));
                }
            }
        }
        Self::resolve_staged_far_endpoints(self, staged, ts, true)
    }

    /// In-direction counterpart of [`Self::out_edges_projected_batch`].
    pub fn in_edges_projected_batch(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        dst_ids: &[VertexId],
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        src_groups: Option<&std::collections::HashSet<usize>>,
    ) -> Vec<Vec<EdgeRecord>> {
        let resolved = self.resolve_node_endpoints(dst_label, dst_ids, ts);
        // Same sequential-CSR visit order as the out-direction batch; output
        // order still follows the input seed order.
        let mut order: Vec<usize> = (0..resolved.len()).collect();
        order.sort_by_key(|&i| resolved[i]);
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut staged: Vec<Vec<(LabelId, EdgeRecord)>> = vec![Vec::new(); dst_ids.len()];
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            let far_label = table.src_label();
            let mut segment: Vec<(usize, u32)> = Vec::new();
            for &index in &order {
                let Some((dst_internal, actual_dst)) = resolved[index] else {
                    continue;
                };
                if table.dst_label() != actual_dst {
                    continue;
                }
                segment.push((index, dst_internal));
            }
            for chunk in segment.chunks(PROJECTED_MULTI_SEGMENT_SEEDS) {
                let internals: Vec<u32> = chunk.iter().map(|&(_, dst)| dst).collect();
                let batches = table.in_edges_with_gate_projected_multi(
                    &internals, ts, &gate, projection, src_groups,
                );
                for ((seed_idx, _), records) in chunk.iter().zip(batches) {
                    staged[*seed_idx].extend(records.into_iter().map(|record| (far_label, record)));
                }
            }
        }
        Self::resolve_staged_far_endpoints(self, staged, ts, false)
    }

    /// Translate staged far endpoints to external ids with one table read
    /// per label for the whole frontier instead of two lookups per edge.
    /// `outward` selects the `dst_vid` (out-edges) or `src_vid` (in-edges)
    /// field. Unresolvable endpoints keep the staged internal vid, matching
    /// the per-edge `endpoint_to_external` fallback exactly.
    fn resolve_staged_far_endpoints(
        ctx: &GraphStorageContext,
        mut staged: Vec<Vec<(LabelId, EdgeRecord)>>,
        ts: Timestamp,
        outward: bool,
    ) -> Vec<Vec<EdgeRecord>> {
        let mut by_label: HashMap<LabelId, Vec<(usize, usize, u32)>> = HashMap::new();
        for (seed_idx, records) in staged.iter().enumerate() {
            for (rec_idx, (far_label, record)) in records.iter().enumerate() {
                let staged_vid = if outward {
                    record.dst_vid
                } else {
                    record.src_vid
                };
                if let Some(internal) = staged_vid.as_internal_u32() {
                    by_label
                        .entry(*far_label)
                        .or_default()
                        .push((seed_idx, rec_idx, internal));
                }
            }
        }
        for (label, positions) in by_label {
            let internals: Vec<u32> = positions.iter().map(|&(_, _, id)| id).collect();
            let resolved_ids = ctx.external_ids_by_internal_batch(label, &internals, ts);
            for ((seed_idx, rec_idx, internal), external) in positions.into_iter().zip(resolved_ids)
            {
                let external_vid = external.unwrap_or_else(|| VertexId::from_u32(internal));
                let record = &mut staged[seed_idx][rec_idx].1;
                if outward {
                    record.dst_vid = external_vid;
                } else {
                    record.src_vid = external_vid;
                }
            }
        }
        staged
            .into_iter()
            .map(|records| records.into_iter().map(|(_, record)| record).collect())
            .collect()
    }

    /// Topology-only out-adjacency for a whole seed batch.
    ///
    /// Keeps raw internal endpoints so the caller can translate the much
    /// smaller set of distinct destinations once, rather than per edge.
    pub fn out_topology_batch(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        src_ids: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
    ) -> PackedTopologyBatch {
        let resolved: Vec<Option<(u32, LabelId)>> = match handles {
            Some(handles) => handles
                .iter()
                .zip(src_ids.iter())
                .map(|(&handle, &id)| match handle {
                    Some((internal, label)) if label == src_label => Some((internal, label)),
                    _ => self.resolve_node_endpoint(src_label, id, ts),
                })
                .collect(),
            None => self.resolve_node_endpoints(src_label, src_ids, ts),
        };
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut tables = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            tables.push((table.dst_label(), table));
        }
        let mut packed = PackedTopologyBatch::new(src_ids.len());
        let mut hots = Vec::new();
        for (index, seed) in resolved.iter().enumerate() {
            let Some((src_internal, actual_src)) = seed else {
                continue;
            };
            for (far_label, table) in &tables {
                if table.src_label() != *actual_src {
                    continue;
                }
                table.out_topology_with_gate(*src_internal, ts, &gate, &mut hots);
                for &hot in &hots {
                    packed.push(index, *far_label, hot);
                }
            }
        }
        packed.finish()
    }

    /// In-direction counterpart of [`Self::out_topology_batch`].
    pub fn in_topology_batch(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        dst_ids: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        ts: Timestamp,
    ) -> PackedTopologyBatch {
        let resolved: Vec<Option<(u32, LabelId)>> = match handles {
            Some(handles) => handles
                .iter()
                .zip(dst_ids.iter())
                .map(|(&handle, &id)| match handle {
                    Some((internal, label)) if label == dst_label => Some((internal, label)),
                    _ => self.resolve_node_endpoint(dst_label, id, ts),
                })
                .collect(),
            None => self.resolve_node_endpoints(dst_label, dst_ids, ts),
        };
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut tables = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label {
                continue;
            }
            tables.push((table.src_label(), table));
        }
        let mut packed = PackedTopologyBatch::new(dst_ids.len());
        let mut hots = Vec::new();
        for (index, seed) in resolved.iter().enumerate() {
            let Some((dst_internal, actual_dst)) = seed else {
                continue;
            };
            for (far_label, table) in &tables {
                if table.dst_label() != *actual_dst {
                    continue;
                }
                table.in_topology_with_gate(*dst_internal, ts, &gate, &mut hots);
                for &hot in &hots {
                    packed.push(index, *far_label, hot);
                }
            }
        }
        packed.finish()
    }

    /// Out-direction projected scan shared by the unbounded and limit
    /// variants; `limit` of `None` reads every matching edge.
    fn out_edges_projected_impl(
        &self,
        edge_label: LabelId,
        src_label: LabelId,
        src_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        limit: Option<usize>,
    ) -> Option<Vec<EdgeRecord>> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return None;
        }
        let (src_internal, actual_src) = self.resolve_node_endpoint(src_label, src_id, ts)?;
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut staged: Vec<(LabelId, EdgeRecord)> = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label || table.src_label() != actual_src {
                continue;
            }
            let tbl_dst = table.dst_label();
            match limit {
                Some(limit) => {
                    let remaining = limit.saturating_sub(staged.len());
                    if remaining == 0 {
                        break;
                    }
                    for record in table.out_edges_with_gate_projected_limit(
                        src_internal,
                        ts,
                        &gate,
                        projection,
                        remaining,
                    ) {
                        staged.push((tbl_dst, record));
                    }
                }
                None => {
                    for record in
                        table.out_edges_with_gate_projected(src_internal, ts, &gate, projection)
                    {
                        staged.push((tbl_dst, record));
                    }
                }
            }
        }
        // Vertex resolution runs after the edge-table guards are released,
        // so no edge lock is held while taking vertex-table locks.
        let mut records = Vec::with_capacity(staged.len());
        for (tbl_dst, mut record) in staged.drain(..) {
            record.dst_vid = endpoint_to_external(self, tbl_dst, record.dst_vid, ts);
            records.push(record);
        }
        Some(records)
    }

    /// In-direction counterpart of `out_edges_projected_impl`.
    fn in_edges_projected_impl(
        &self,
        edge_label: LabelId,
        dst_label: LabelId,
        dst_id: VertexId,
        ts: Timestamp,
        projection: Option<&[Arc<str>]>,
        limit: Option<usize>,
    ) -> Option<Vec<EdgeRecord>> {
        if !self.persistent.is_open.load(Ordering::Acquire) {
            return None;
        }
        let (dst_internal, actual_dst) = self.resolve_node_endpoint(dst_label, dst_id, ts)?;
        let arcs = self
            .persistent
            .data_store
            .matching_edge_partition_arcs(edge_label);
        let gate = self.pending_gate();
        let mut staged: Vec<(LabelId, EdgeRecord)> = Vec::new();
        for arc in &arcs {
            let table = self.persistent.data_store.read_edge_table(arc);
            if table.label() != edge_label || table.dst_label() != actual_dst {
                continue;
            }
            let tbl_src = table.src_label();
            match limit {
                Some(limit) => {
                    let remaining = limit.saturating_sub(staged.len());
                    if remaining == 0 {
                        break;
                    }
                    for record in table.in_edges_with_gate_projected_limit(
                        dst_internal,
                        ts,
                        &gate,
                        projection,
                        remaining,
                    ) {
                        staged.push((tbl_src, record));
                    }
                }
                None => {
                    for record in
                        table.in_edges_with_gate_projected(dst_internal, ts, &gate, projection)
                    {
                        staged.push((tbl_src, record));
                    }
                }
            }
        }
        let mut records = Vec::with_capacity(staged.len());
        for (tbl_src, mut record) in staged.drain(..) {
            record.src_vid = endpoint_to_external(self, tbl_src, record.src_vid, ts);
            records.push(record);
        }
        Some(records)
    }
}

#[cfg(test)]
mod shard_tests {
    use super::*;
    #[test]
    fn shard_splits_by_source_group_and_caps_oversized_shards() {
        let group_bits = crate::edge::node_group::DEFAULT_NODE_GROUP_BITS;
        let g0 = 0u32;
        let g1 = 1u32 << group_bits;
        let resolved = vec![
            (g0, 1, 1, 1),
            (g0 + 1, 2, 1, 1),
            (g1, 3, 1, 1),
            (g1 + 1, 4, 1, 1),
        ];
        let indices = vec![0usize, 1, 2, 3];
        let shards = GraphStorageContext::shard_edge_indices(&resolved, &indices);
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].len(), 2);
        assert_eq!(shards[1].len(), 2);
        let total: usize = shards.iter().map(Vec::len).sum();
        assert_eq!(total, 4);
    }
}
