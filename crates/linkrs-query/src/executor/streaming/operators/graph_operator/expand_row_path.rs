use std::collections::HashMap;
use std::sync::Arc;

use crate::executor::streaming::chunk::DataChunk;
use crate::executor::streaming::slot::SlotLayout;
use crate::storage::QueryStorage;
use linkrs_core::error::QueryError;
use linkrs_core::types::storage_ids::VertexId;
use linkrs_core::{Edge, EdgeDirection, Value};

use super::expand_buffer::{visible_rows, ExpandOutputBuffer};
use super::expand_columnar::check_output_layout;
use super::expand_dispatch::{
    dst_bypass_value, dst_vertices_batch, edge_bypass_value, edge_projection, hop_bypass,
};
use super::expand_seeds::{
    identity_seed_ids, lightweight_seed_row, materialize_rowless_rows, seed_slot, seed_vid,
};
use super::ExpandCtx;

/// Fast path for single-step expand (step_limit == 1, no filter).
///
/// Avoids TraversalRuntime construction (HashSet, VecDeque, TraversalConfig)
/// and directly calls storage for each seed vertex's edges.
/// Estimated ~4x speedup vs the generic `expand_on_chunk` path.
pub(super) fn expand_single_step(
    chunk: DataChunk,
    output_layout: Arc<SlotLayout>,
    reader: &dyn QueryStorage,
    src_vids: Vec<Value>,
    ctx: &mut ExpandCtx,
) -> Result<Option<DataChunk>, QueryError> {
    let chunk = materialize_rowless_rows(chunk);
    let space_name = ctx.space_name;
    let edge_types = ctx.edge_types;
    let direction = ctx.direction;
    let emit_raw_ids = ctx.emit_raw_ids;
    let lightweight_source = ctx.lightweight_source;
    let seed_slot = seed_slot(&chunk.get_layout(), &ctx.col_names_template);

    let mut seed_vids: Vec<VertexId> = Vec::new();
    let mut seed_rows: Vec<Vec<Value>> = Vec::new();
    let identity_seeds = identity_seed_ids(&chunk, seed_slot);

    for (index, row) in visible_rows(&chunk) {
        if let Some(vid) = seed_vid(identity_seeds, index, row, seed_slot) {
            seed_vids.push(vid);
            // Raw-id path: forward a lightweight seed row (the source column
            // replaced by `Value::VertexId`) so the output never deep-clones
            // the full `Value::Vertex(Box)` carried in from upstream.
            let seed_row = if emit_raw_ids && lightweight_source {
                lightweight_seed_row(row, seed_slot, vid)
            } else {
                row.clone()
            };
            seed_rows.push(seed_row);
        }
    }

    if seed_vids.is_empty() && !src_vids.is_empty() {
        for vid_val in &src_vids {
            if let Ok(vid) = VertexId::try_from(vid_val) {
                seed_vids.push(vid);
                seed_rows.push(Vec::new());
            }
        }
    }

    let seed_width = seed_rows.first().map_or(0, |r| r.len());
    let mut buf =
        ExpandOutputBuffer::new(seed_width, chunk.visible_count().saturating_mul(4).max(1));

    if emit_raw_ids {
        // Raw-id path: one batched storage read for the whole chunk, no
        // `Value::Vertex(Box)` / `Value::Edge(Box)` allocation. Any bypass
        // demand violates the plan contract: raw ids carry no properties.
        let edge_empty = matches!(ctx.edge_required_props.as_ref(), Some(v) if v.is_empty());
        let dst_empty = matches!(ctx.dst_required_props.as_ref(), Some(v) if v.is_empty());
        if !edge_empty || !dst_empty {
            return Err(QueryError::execution(
                "raw-id expand with property demands violates the plan contract".to_string(),
            ));
        }
        // The raw-id batched neighbor read walks CSR adjacency without
        // materializing edges, so it cannot evaluate TTL. When any relevant
        // edge type has TTL, fall back to materialized edges — which filter
        // expired rows via the ttl column — and take the far endpoint per
        // edge. Full properties are read so the ttl column is present; the
        // raw-id output shape (VertexId + Null edge) is preserved.
        let neighbors: Vec<Vec<VertexId>> = if ctx.edge_ttl_active(reader)? {
            let edge_batches = reader.get_node_edges_projected_batch(
                space_name, &seed_vids, direction, edge_types, None,
            )?;
            let mut out = Vec::with_capacity(seed_vids.len());
            for (vid, edges) in seed_vids.iter().zip(edge_batches.iter()) {
                let mut ids = Vec::with_capacity(edges.len());
                for edge in edges {
                    let dst = match direction {
                        EdgeDirection::Out => *edge.dst(),
                        EdgeDirection::In => *edge.src(),
                        EdgeDirection::Both => {
                            if edge.src() == vid {
                                *edge.dst()
                            } else {
                                *edge.src()
                            }
                        }
                    };
                    ids.push(dst);
                }
                out.push(ids);
            }
            out
        } else {
            reader.neighbor_dst_ids_batch(space_name, &seed_vids, direction, edge_types)?
        };
        for (dst_ids, seed_row) in neighbors.iter().zip(seed_rows.iter()) {
            if dst_ids.is_empty() && ctx.include_empty_paths {
                buf.push_row(
                    seed_row,
                    Value::Null(linkrs_core::NullType::Null),
                    Value::Null(linkrs_core::NullType::Null),
                );
            }
            for dst in dst_ids {
                buf.push_row(
                    seed_row,
                    Value::Null(linkrs_core::NullType::Null),
                    Value::VertexId(*dst),
                );
            }
        }
        let out_rows = buf.finish();
        if out_rows.is_empty() {
            return Ok(None);
        }
        return Ok(Some(DataChunk::new_with_layout(out_rows, output_layout)));
    }

    // Materialized path: per-seed edge fanout keeps the `Edge` objects
    // the edge slot must bind, then destination vertices resolve with one
    // batched read per tag group instead of one point lookup per edge.
    struct PendingExpand {
        seed_idx: usize,
        edge: Edge,
        dst: VertexId,
        tag_slot: u32,
    }

    let mut pending: Vec<PendingExpand> = Vec::new();
    let mut successful_seeds: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut tag_slots: Vec<Arc<str>> = Vec::new();
    let mut slot_of_tag: HashMap<Arc<str>, u32> = HashMap::new();
    // One batched edge read serves the whole chunk: per-seed reads pay one
    // storage round-trip per source vertex, while the batched form amortizes
    // it across all seeds with identical edge semantics (`None` projection
    // keeps full `Edge` objects, matching `get_node_edges`).
    // Decode only demanded edge properties. TTL edge types keep the
    // full read: the expiry verdict reads the TTL column from the
    // decoded edge, so projecting it away would leak expired edges.
    let edge_ttl = ctx.edge_ttl_active(reader)?;
    let projection = if edge_ttl {
        None
    } else {
        edge_projection(ctx.edge_required_props.as_deref())
    };
    let edge_batches = reader.get_node_edges_projected_batch(
        space_name,
        &seed_vids,
        direction,
        edge_types,
        projection.as_deref(),
    )?;
    // Move edges out of the owned batch into pending; the batch has no
    // other consumer, so surviving edges pay no clone here.
    for ((seed_idx, vid), edges) in seed_vids.iter().enumerate().zip(edge_batches) {
        for edge in edges {
            let dst_vid = match direction {
                EdgeDirection::Out => *edge.dst(),
                EdgeDirection::In => *edge.src(),
                EdgeDirection::Both => {
                    if edge.src() == vid {
                        *edge.dst()
                    } else {
                        *edge.src()
                    }
                }
            };
            let Some(neighbor_tag) =
                ctx.neighbor_tag(reader, edge.edge_type(), dst_vid == *edge.dst())
            else {
                continue;
            };
            let tag_slot = match slot_of_tag.get(&neighbor_tag) {
                Some(&slot) => slot,
                None => {
                    let slot = tag_slots.len() as u32;
                    tag_slots.push(Arc::clone(&neighbor_tag));
                    slot_of_tag.insert(neighbor_tag, slot);
                    slot
                }
            };
            pending.push(PendingExpand {
                seed_idx,
                edge,
                dst: dst_vid,
                tag_slot,
            });
        }
    }

    // Batch-read unique destinations per tag slot. Fanout repeats the
    // same neighbor across seeds; decoding it once per tag beats
    // decoding per occurrence, and the demanded projection keeps
    // unrequested attributes out of the row clones below. The map is
    // keyed by numeric slot so assembly needs no string allocation
    // per surviving edge.
    let mut vertex_map: HashMap<(u32, VertexId), Value> =
        HashMap::with_capacity(pending.len());
    {
        let mut ids_by_slot: Vec<Vec<VertexId>> = vec![Vec::new(); tag_slots.len()];
        let mut seen_by_slot: Vec<std::collections::HashSet<VertexId>> =
            vec![Default::default(); tag_slots.len()];
        for req in &pending {
            let slot = req.tag_slot as usize;
            if seen_by_slot[slot].insert(req.dst) {
                ids_by_slot[slot].push(req.dst);
            }
        }
        for (slot, ids) in ids_by_slot.iter().enumerate() {
            if ids.is_empty() {
                continue;
            }
            let vertices = dst_vertices_batch(reader, space_name, &tag_slots[slot], ctx, ids)?;
            for (id, vertex) in ids.iter().zip(vertices) {
                if let Some(v) = vertex {
                    vertex_map.insert((slot as u32, *id), Value::Vertex(Box::new(v)));
                }
            }
        }
    }

    // Legacy row fallback also honors the bypass layout: demanded properties
    // ride the same flat suffix so the evaluator's compound-slot reads hit
    // whether the hop ran columnar or fell back here. Bypass values are
    // read while each pending edge is still owned, then the edge moves
    // into its row, so assembly pays no second clone and no re-scan of
    // pending against the vertex map.
    let (edge_bypass_opt, dst_bypass_opt) = hop_bypass(
        &ctx.col_names_template,
        ctx.edge_required_props.as_ref(),
        ctx.dst_required_props.as_ref(),
        &chunk.get_layout(),
    );
    let edge_bypass = edge_bypass_opt.unwrap_or_default();
    let dst_bypass = dst_bypass_opt.unwrap_or_default();
    let mut bypass_rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    for req in pending {
        if let Some(dst_vertex) = vertex_map.get(&(req.tag_slot, req.dst)) {
            let edge_values: Vec<Value> = edge_bypass
                .iter()
                .map(|prop| edge_bypass_value(&req.edge, prop))
                .collect();
            let dst_values: Vec<Value> = dst_bypass
                .iter()
                .map(|prop| match dst_vertex {
                    Value::Vertex(vertex) => dst_bypass_value(Some(vertex), prop),
                    _ => dst_bypass_value(None, prop),
                })
                .collect();
            buf.push_row(
                &seed_rows[req.seed_idx],
                Value::Edge(Box::new(req.edge)),
                dst_vertex.clone(),
            );
            successful_seeds.insert(req.seed_idx);
            bypass_rows.push((edge_values, dst_values));
        }
    }

    let mut out_rows = buf.finish();
    if !edge_bypass.is_empty() || !dst_bypass.is_empty() {
        if out_rows.len() != bypass_rows.len() {
            return Err(QueryError::execution(format!(
                "legacy expand rows {} do not match kept destinations {}",
                out_rows.len(),
                bypass_rows.len()
            )));
        }
        for (row, (edge_values, dst_values)) in out_rows.iter_mut().zip(bypass_rows) {
            row.extend(edge_values);
            row.extend(dst_values);
        }
        check_output_layout(
            &output_layout,
            output_layout.len(),
            out_rows.first().map(Vec::len),
        )?;
    }
    if ctx.include_empty_paths {
        for (seed_idx, seed_row) in seed_rows.iter().enumerate() {
            if successful_seeds.contains(&seed_idx) {
                continue;
            }
            let mut new_row = seed_row.clone();
            new_row.push(Value::Null(linkrs_core::NullType::Null));
            new_row.push(Value::Null(linkrs_core::NullType::Null));
            for _ in &edge_bypass {
                new_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            for _ in &dst_bypass {
                new_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            out_rows.push(new_row);
        }
    }

    if out_rows.is_empty() {
        return Ok(None);
    }

    Ok(Some(DataChunk::new_with_layout(out_rows, output_layout)))
}
