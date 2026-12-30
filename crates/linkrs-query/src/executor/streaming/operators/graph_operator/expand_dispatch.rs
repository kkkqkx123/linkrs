use std::sync::Arc;

use crate::executor::expression::evaluator::traits::ExpressionContext;
use crate::executor::streaming::chunk::{DataChunk, TypedColumn};
use crate::executor::streaming::context::ValueRowContext;
use crate::executor::streaming::query_registry::CancelToken;
use crate::executor::streaming::slot::SlotLayout;
use crate::executor::traversal::config::TraversalConfig;
use crate::executor::traversal::graph_reader::TraversalGraphReader;
use crate::executor::traversal::runtime::TraversalRuntime;
use crate::parser::ast::pattern::PathSemantic;
use crate::storage::QueryStorage;
use linkrs_core::error::QueryError;
use linkrs_core::types::storage_ids::VertexId;
use linkrs_core::{Edge, EdgeDirection, Value, Vertex};

use super::super::visited_set::VisitedSet;
use super::expand_buffer::visible_rows;
use super::expand_columnar::check_output_layout;
use super::expand_mask::{compile_dst_key_set, compile_edge_mask, BuildKeySet, EdgeMask};
use super::expand_seeds::{materialize_rowless_rows, row_passes_filter, seed_slot};
use super::ExpandCtx;

/// Columnar expand outcome with an explicit decline signal.
///
/// Produced carries the output chunk, Empty confirms the input chunk has no
/// expansion rows, Declined means the columnar path does not serve this shape
/// and the caller must fall back to the row path instead of dropping input.
pub(super) enum ColumnarOutcome {
    Produced(DataChunk),
    Empty,
    Declined,
}

impl ExpandCtx<'_> {
    /// Resolve the neighbor tag once per operator instance. All batches of
    /// one execution read the same snapshot and plan constant, so later
    /// batches reuse the schema decision instead of re-reading metadata.
    pub(super) fn resolved_dst_tag(&mut self, reader: &dyn QueryStorage) -> Option<String> {
        if self.dst_tag_cache.is_none() {
            self.dst_tag_cache = Some(closed_loop_dst_tag(
                reader,
                self.space_name,
                self.edge_types,
                self.direction,
                self.dst_tag,
            ));
        }
        self.dst_tag_cache.clone().flatten()
    }

    /// Resolve the packed topology schema once per operator instance.
    /// Every batch of one execution reads at the same snapshot, so later
    /// batches reuse the catalog decision instead of locking it again.
    pub(super) fn topology_schema(
        &mut self,
        reader: &dyn QueryStorage,
    ) -> Result<std::sync::Arc<crate::storage::TopologySchema>, QueryError> {
        if let Some(schema) = &self.topology_schema {
            return Ok(std::sync::Arc::clone(schema));
        }
        let schema = reader
            .resolve_topology_schema(self.space_name, self.edge_types)
            .map_err(|error| {
                QueryError::execution(format!("resolve topology schema failed: {error}"))
            })?;
        self.topology_schema = Some(std::sync::Arc::clone(&schema));
        Ok(schema)
    }

    /// Resolve the fixed-snapshot handle-count tables once per operator
    /// instance. A failed prepare keeps the ordinary packed topology path.
    pub(super) fn handle_count_binding(
        &mut self,
        reader: &dyn QueryStorage,
        schema: &crate::storage::TopologySchema,
    ) -> Option<std::sync::Arc<crate::storage::HandleCountBinding>> {
        if let Some(binding) = &self.handle_count_binding {
            return binding.clone();
        }
        let binding = reader
            .prepare_handle_count_binding(self.space_name, self.direction, self.edge_types, schema)
            .ok()
            .flatten()
            .map(std::sync::Arc::new);
        self.handle_count_binding = Some(binding.clone());
        binding
    }

    /// Edge endpoint labels for one edge type, resolved once per operator
    /// execution. The schema is fixed for the execution snapshot, so every
    /// chunk and edge after the first pays one map probe instead of a
    /// schema-manager scan per edge.
    fn endpoint_tags(
        &mut self,
        reader: &dyn QueryStorage,
        edge_type: &str,
    ) -> Option<(Arc<str>, Arc<str>)> {
        if let Some(hit) = self.endpoint_local.get(edge_type) {
            return hit.clone();
        }
        {
            let shared = self.shared_caches.endpoint_tags.read();
            if let Some(hit) = shared.get(edge_type) {
                let hit = hit.clone();
                drop(shared);
                self.endpoint_local.insert(edge_type.to_string(), hit.clone());
                return hit;
            }
        }
        let resolved = match reader.get_edge_type(self.space_name, edge_type) {
            Ok(Some(info)) if !info.src_tag_name.is_empty() && !info.dst_tag_name.is_empty() => {
                Some((
                    Arc::from(info.src_tag_name.as_str()),
                    Arc::from(info.dst_tag_name.as_str()),
                ))
            }
            _ => None,
        };
        self.endpoint_local
            .insert(edge_type.to_string(), resolved.clone());
        self.shared_caches
            .endpoint_tags
            .write()
            .insert(edge_type.to_string(), resolved.clone());
        resolved
    }

    /// Neighbor label for one hop edge: the plan destination tag when the
    /// plan fixes one, otherwise the schema endpoint on the neighbor side.
    /// Replaces per-edge schema reads with the execution endpoint cache.
    pub(super) fn neighbor_tag(
        &mut self,
        reader: &dyn QueryStorage,
        edge_type: &str,
        neighbor_is_dst: bool,
    ) -> Option<Arc<str>> {
        if !self.dst_tag.is_empty() {
            if self.dst_tag_arc.is_none() {
                self.dst_tag_arc = Some(Arc::from(self.dst_tag));
            }
            return self.dst_tag_arc.clone();
        }
        let (src_tag, dst_tag) = self.endpoint_tags(reader, edge_type)?;
        Some(if neighbor_is_dst { dst_tag } else { src_tag })
    }

    /// Static edge-predicate mask for this execution, compiled once.
    /// The filter and statement environment are execution constants, so
    /// every chunk reuses the same compiled conditions.
    pub(super) fn edge_mask(&self) -> Arc<Option<EdgeMask>> {
        self.shared_caches
            .edge_mask
            .get_or_init(|| {
                Arc::new(compile_edge_mask(
                    self.filter_expr,
                    &self.col_names_template,
                    Some(&self.eval_env),
                ))
            })
            .clone()
    }

    /// Destination key set for this execution, compiled once. See
    /// [`Self::edge_mask`] for the lifetime rationale.
    pub(super) fn dst_keys(&self) -> Arc<Option<BuildKeySet>> {
        self.shared_caches
            .dst_keys
            .get_or_init(|| {
                Arc::new(compile_dst_key_set(
                    self.filter_expr,
                    &self.col_names_template,
                    Some(&self.eval_env),
                ))
            })
            .clone()
    }
}

/// The single agreed neighbor label for a closed loop, or `None` when the
/// schemas disagree or are untyped. An empty plan tag falls back to the schema
/// label so anonymous endpoints stay closed-loop.
///
/// Schemas without endpoint labels cannot prove closure, so a purely untyped
/// edge set falls through to the storage-observed single-tag proof: when the
/// space holds exactly one vertex label, every stored endpoint carries that
/// label. The read runs under the query snapshot and the result is cached per
/// operator, so a concurrent second label cannot slip past the check; any
/// catalog error or multi-tag space falls back to `None` (row path).
/// Typed schemas keep their existing behavior exclusively: any mixing of
/// schema-claimed and untyped edge types falls back instead of merging proofs.
pub(super) fn closed_loop_dst_tag(
    reader: &dyn QueryStorage,
    space_name: &str,
    edge_types: &[String],
    direction: EdgeDirection,
    dst_tag: &str,
) -> Option<String> {
    if edge_types.is_empty() {
        return None;
    }
    let mut agreed: Option<String> = None;
    let mut saw_untyped = false;
    for edge_type in edge_types {
        let Ok(Some(info)) = reader.get_edge_type(space_name, edge_type) else {
            return None;
        };
        if info.src_tag_name.is_empty() || info.dst_tag_name.is_empty() {
            saw_untyped = true;
            continue;
        }
        let neighbor = match direction {
            EdgeDirection::Out => info.dst_tag_name.clone(),
            EdgeDirection::In => info.src_tag_name.clone(),
            EdgeDirection::Both => {
                if info.src_tag_name != info.dst_tag_name {
                    return None;
                }
                info.src_tag_name.clone()
            }
        };
        if !dst_tag.is_empty() && neighbor != dst_tag {
            return None;
        }
        match agreed.as_ref() {
            None => agreed = Some(neighbor),
            Some(prev) if prev == &neighbor => {}
            _ => return None,
        }
    }
    if let Some(label) = agreed {
        if saw_untyped {
            return None;
        }
        return Some(label);
    }
    if !saw_untyped {
        return None;
    }
    single_tag_closure(reader, space_name, dst_tag)
}

/// Storage-observed neighbor label for a purely untyped edge set.
///
/// Returns the only vertex label in the space when it agrees with the plan
/// destination tag (empty plan tags accept the single label). Defined-but-empty
/// tags still count, so the proof stays conservative: precision for observed
/// (non-empty) endpoints is the census follow-up, this gate never over-claims.
fn single_tag_closure(
    reader: &dyn QueryStorage,
    space_name: &str,
    dst_tag: &str,
) -> Option<String> {
    let Ok(tags) = reader.list_tags(space_name) else {
        return None;
    };
    let [only] = tags.as_slice() else {
        return None;
    };
    if !dst_tag.is_empty() && only.tag_name != dst_tag {
        return None;
    }
    Some(only.tag_name.clone())
}

/// Convert the planner edge demand into a storage projection. `None` means the
/// whole edge (all properties), `Some([])` means topology only.
pub(super) fn edge_projection(
    edge_required: Option<&[String]>,
) -> Option<Vec<std::sync::Arc<str>>> {
    edge_required.map(|props| {
        props
            .iter()
            .map(|s| std::sync::Arc::from(s.as_str()))
            .collect()
    })
}

/// Whether the hop demands a flat bypass name already present in the input
/// prefix. A conflict means the current hop rebinds a variable whose old
/// bypass column is still carried upstream: reusing that slot would point the
/// compound read at the old entity, so the hop must not use the flat bypass
/// contract and stays on the row path.
pub(super) fn has_bypass_conflict(
    col_names: &[String],
    edge_props: Option<&Vec<String>>,
    dst_props: Option<&Vec<String>>,
    input: &SlotLayout,
) -> bool {
    let (Some(edge_var), Some(dst_var)) = (col_names.get(1), col_names.get(2)) else {
        return false;
    };
    if let Some(props) = edge_props {
        for prop in props {
            if input.slot_id(&format!("{edge_var}.{prop}")).is_some() {
                return true;
            }
        }
    }
    if let Some(props) = dst_props {
        for prop in props {
            if input.slot_id(&format!("{dst_var}.{prop}")).is_some() {
                return true;
            }
        }
    }
    false
}

/// New flat bypass properties for this hop, excluding columns already present
/// in the input prefix (upstream bypass passthrough).
///
/// Returns `None` per slot when the slot needs the whole entity: the hop must
/// stay on the row path with boxed values. `Some` (possibly empty) lists the
/// demanded properties in deterministic sorted order, matching the plan
/// layout's bypass suffix. Malformed column templates also yield `None` so
/// the row path keeps entity extraction working. Callers gate rowless on
/// [`has_bypass_conflict`]: filtered assembly still matches the layout for
/// the row path, but a conflicting hop never takes the rowless contract.
pub(super) fn hop_bypass(
    col_names: &[String],
    edge_props: Option<&Vec<String>>,
    dst_props: Option<&Vec<String>>,
    input: &SlotLayout,
) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let (Some(edge_var), Some(dst_var)) = (col_names.get(1), col_names.get(2)) else {
        return (None, None);
    };
    let mut taken: Vec<String> = Vec::new();
    let edge = match edge_props {
        None => None,
        Some(props) => {
            let mut sorted = props.clone();
            sorted.sort();
            sorted.dedup();
            let mut out = Vec::new();
            for prop in sorted {
                let name = format!("{edge_var}.{prop}");
                if input.slot_id(&name).is_none() && !taken.contains(&name) {
                    taken.push(name);
                    out.push(prop);
                }
            }
            Some(out)
        }
    };
    let dst = match dst_props {
        None => None,
        Some(props) => {
            let mut sorted = props.clone();
            sorted.sort();
            sorted.dedup();
            let mut out = Vec::new();
            for prop in sorted {
                let name = format!("{dst_var}.{prop}");
                if input.slot_id(&name).is_none() && !taken.contains(&name) {
                    taken.push(name);
                    out.push(prop);
                }
            }
            Some(out)
        }
    };
    (edge, dst)
}

/// Edge bypass value: the demanded property or NULL when the edge lacks it,
/// matching row-path `Edge` property reads.
pub(super) fn edge_bypass_value(edge: &Edge, prop: &str) -> Value {
    edge.props
        .get(prop)
        .cloned()
        .unwrap_or(Value::Null(linkrs_core::NullType::Null))
}

/// Destination bypass value: the demanded property or NULL when the vertex
/// lacks it, matching row-path `Vertex` property reads.
pub(super) fn dst_bypass_value(vertex: Option<&Vertex>, prop: &str) -> Value {
    vertex
        .and_then(|v| v.property_value(prop))
        .unwrap_or(Value::Null(linkrs_core::NullType::Null))
}

/// Bypass columns stay `Fallback`: mixed property kinds keep exact `Value`
/// semantics, and the direct-property consumer reads them through the
/// compound-slot column path.
pub(super) fn bypass_column(values: Vec<Value>) -> TypedColumn {
    TypedColumn::Fallback(values)
}

pub(super) fn expand_on_chunk(
    chunk: DataChunk,
    output_layout: Arc<SlotLayout>,
    reader: &dyn QueryStorage,
    src_vids: Vec<Value>,
    step_limit: u32,
    ctx: &mut ExpandCtx,
) -> Result<Option<DataChunk>, QueryError> {
    let chunk = materialize_rowless_rows(chunk);
    let space_name = ctx.space_name;
    let edge_types = ctx.edge_types;
    let direction = ctx.direction;
    let filter_expr = ctx.filter_expr;
    let seed_slot = seed_slot(&chunk.get_layout(), &ctx.col_names_template);
    // Static edge-predicate mask compiled from the filter's top-level AND
    // chain. Edges that fail a maskable conjunct can never pass the row
    // filter, so they skip row assembly below. A mask hit still runs the
    // full row filter; no mask keeps the prior path byte-identical.
    let edge_mask = ctx.edge_mask();
    let edge_mask_ref: Option<&EdgeMask> = match &*edge_mask {
        Some(mask) => Some(mask),
        None => None,
    };

    // Build the list of seed vertex IDs: from the chunk rows, or from explicit src_vids.
    // Seeds prefer full vertex values (preserving tags); bare ids without
    // tags are illegal under single-label semantics.
    let mut seed_vids: Vec<VertexId> = Vec::new();
    let mut seed_rows: Vec<Vec<Value>> = Vec::new();
    let mut seed_vertices: Vec<Option<linkrs_core::Vertex>> = Vec::new();

    for (_, row) in visible_rows(&chunk) {
        let vid_val = row
            .get(seed_slot)
            .or_else(|| row.first())
            .cloned()
            .unwrap_or(Value::Null(linkrs_core::NullType::Null));

        if let Value::Vertex(vertex) = &vid_val {
            seed_vids.push(vertex.vid);
            seed_rows.push(row.clone());
            seed_vertices.push(Some((**vertex).clone()));
        } else if let Ok(vid) = VertexId::try_from(&vid_val) {
            seed_vids.push(vid);
            seed_rows.push(row.clone());
            seed_vertices.push(None);
        }
    }

    // Rowless identity seeds carry only `VertexId`: rebuild full seeds from
    // the hop edge schemas before the row walk. A plan-provided source
    // label wins; otherwise a unique seed-side schema label batch-reads
    // vertices. Ambiguous or unresolvable domains error instead of guessing
    // a label. Missing seeds walk nothing.
    if seed_vertices.iter().any(|v| v.is_none()) && !seed_vids.is_empty() {
        let seed_tag = crate::executor::traversal::graph_reader::resolve_seed_tag(
            reader,
            space_name,
            edge_types,
            direction,
            ctx.src_tag,
        )?;
        let mut bare_ids: Vec<VertexId> = Vec::new();
        let mut bare_pos: Vec<usize> = Vec::new();
        for (idx, vertex) in seed_vertices.iter().enumerate() {
            if vertex.is_none() {
                bare_ids.push(seed_vids[idx]);
                bare_pos.push(idx);
            }
        }
        if !bare_ids.is_empty() {
            let fetched = reader.get_vertices_batch(space_name, &seed_tag, &bare_ids)?;
            let mut missing: Vec<usize> = Vec::new();
            for (pos, vertex) in bare_pos.iter().zip(fetched) {
                match vertex {
                    Some(v) => {
                        seed_vertices[*pos] = Some(v.clone());
                        if let Some(slot) =
                            seed_rows.get_mut(*pos).and_then(|r| r.get_mut(seed_slot))
                        {
                            *slot = Value::Vertex(Box::new(v));
                        }
                    }
                    None => missing.push(*pos),
                }
            }
            if !missing.is_empty() {
                let drop: std::collections::HashSet<usize> = missing.into_iter().collect();
                let mut kept_vids = Vec::with_capacity(seed_vids.len() - drop.len());
                let mut kept_rows = Vec::with_capacity(seed_rows.len() - drop.len());
                let mut kept_vertices = Vec::with_capacity(seed_vertices.len() - drop.len());
                for (idx, ((vid, row), vertex)) in seed_vids
                    .into_iter()
                    .zip(seed_rows)
                    .zip(seed_vertices)
                    .enumerate()
                {
                    if !drop.contains(&idx) {
                        kept_vids.push(vid);
                        kept_rows.push(row);
                        kept_vertices.push(vertex);
                    }
                }
                seed_vids = kept_vids;
                seed_rows = kept_rows;
                seed_vertices = kept_vertices;
            }
        }
    }

    // Literal seeds carry no label: resolve them in the seed domain. The
    // plan-provided source label wins (it names the seed domain); the
    // destination label is kept only as a fallback for specs built without
    // a source label. Seeds missing from that domain walk nothing;
    // ambiguous domains error instead of guessing a label.
    if seed_vids.is_empty() && !src_vids.is_empty() {
        let scope_override = if ctx.src_tag.is_empty() {
            ctx.dst_tag
        } else {
            ctx.src_tag
        };
        let scope_tag = if src_vids.iter().any(|v| !matches!(v, Value::Vertex(_))) {
            Some(crate::executor::traversal::graph_reader::resolve_seed_tag(
                reader,
                space_name,
                edge_types,
                direction,
                scope_override,
            )?)
        } else {
            None
        };
        for vid_val in &src_vids {
            if let Value::Vertex(vertex) = vid_val {
                seed_vids.push(vertex.vid);
                seed_rows.push(Vec::new());
                seed_vertices.push(Some((**vertex).clone()));
            } else if let Ok(vid) = VertexId::try_from(vid_val) {
                let Some(scope) = scope_tag.as_deref() else {
                    continue;
                };
                let Some(vertex) = reader.get_vertex(space_name, scope, &vid)? else {
                    continue;
                };
                seed_vids.push(vid);
                seed_rows.push(Vec::new());
                seed_vertices.push(Some(vertex));
            }
        }
    }

    let (edge_bypass_opt, dst_bypass_opt) = hop_bypass(
        &ctx.col_names_template,
        ctx.edge_required_props.as_ref(),
        ctx.dst_required_props.as_ref(),
        &chunk.get_layout(),
    );
    let edge_bypass = edge_bypass_opt.unwrap_or_default();
    let dst_bypass = dst_bypass_opt.unwrap_or_default();

    let mut out_rows = Vec::new();
    if step_limit == 1
        && matches!(
            ctx.path_semantic.clone(),
            None | Some(PathSemantic::Walk)
                | Some(PathSemantic::Trail)
                | Some(PathSemantic::Acyclic)
        )
        && seed_vertices.iter().all(|v| v.is_some())
    {
        if let Some(batched) = expand_single_layer_batched(
            reader,
            space_name,
            edge_types,
            direction,
            ctx,
            &seed_vids,
            &seed_rows,
            &seed_vertices,
            &edge_bypass,
            &dst_bypass,
            edge_mask_ref,
        )? {
            return finish_expand_chunk(batched, output_layout);
        }
    }
    for ((vid, row), seed_vertex) in seed_vids
        .iter()
        .zip(seed_rows.iter())
        .zip(seed_vertices.iter())
    {
        let _ = vid;
        let rows_before_seed = out_rows.len();
        let mut config =
            TraversalConfig::expand(space_name.to_string(), direction, edge_types.to_vec());
        if step_limit > 1 {
            config.min_depth = step_limit;
            config.max_depth = step_limit;
        } else if step_limit == 0 {
            // An unbounded hop count: walk until the frontier is exhausted.
            config.min_depth = 1;
            config.max_depth = u32::MAX;
        }
        config.vertex_tag = ctx.dst_tag.to_string();
        config.path_semantic = ctx.path_semantic.clone();
        match config.path_semantic {
            // Walk/Trail/Acyclic allow or constrain repeats per path, so
            // the runtime must not apply global vertex dedup. Trail and
            // Acyclic are enforced per path inside TraversalRuntime.
            Some(PathSemantic::Walk)
            | Some(PathSemantic::Trail)
            | Some(PathSemantic::Acyclic)
            | None => {
                if config.path_semantic.is_some() {
                    config.visited_policy = crate::executor::traversal::config::VisitedPolicy::None;
                }
            }
            // Shortest variants rely on a global first-visit order: the
            // first time a vertex is reached is via a shortest path, so
            // global dedup is the algorithm rather than an optimization.
            // The weighted variant runs Dijkstra inside the runtime, which
            // also needs global dedup.
            Some(PathSemantic::Shortest)
            | Some(PathSemantic::AllShortest)
            | Some(PathSemantic::WeightedShortest(_)) => {
                config.visited_policy = crate::executor::traversal::config::VisitedPolicy::Global;
                config.order = crate::executor::traversal::config::TraversalOrder::Bfs;
            }
        }
        let runtime_reader = TraversalGraphReader::new(reader);
        let mut runtime = TraversalRuntime::new(runtime_reader, config);
        if let Some(token) = ctx.cancel_token.clone() {
            runtime.set_cancel_token(token);
        }

        if let Some(vertex) = seed_vertex.clone() {
            runtime.seed_from_vertex(vertex);
        } else {
            return Err(QueryError::execution(
                "Traversal seed requires a vertex value with tag; bare id is illegal".to_string(),
            ));
        }

        while let Some(event) = runtime.next_event() {
            // Mask pre-check before assembly: a miss implies the row
            // filter would drop this edge. Edges without materialized
            // properties fall through to the row filter unchanged.
            if let (Some(mask), Some(edge)) = (edge_mask_ref, event.edge.as_ref()) {
                if !mask.matches(edge) {
                    continue;
                }
            }
            let mut out_row = row.clone();
            if let Some(ref edge) = event.edge {
                out_row.push(Value::Edge(Box::new(edge.clone())));
            } else {
                out_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            out_row.push(Value::Vertex(Box::new(event.vertex.clone())));
            for prop in &edge_bypass {
                let value = match event.edge.as_ref() {
                    Some(edge) => edge_bypass_value(edge, prop),
                    None => Value::Null(linkrs_core::NullType::Null),
                };
                out_row.push(value);
            }
            for prop in &dst_bypass {
                out_row.push(dst_bypass_value(Some(&event.vertex), prop));
            }
            let mut out_col_names = ctx.col_names_template.clone();
            out_col_names.push("_expand_edge".to_string());
            out_col_names.push("_expand_dst".to_string());
            if row_passes_filter(&out_row, &out_col_names, filter_expr) {
                out_rows.push(out_row);
            }
        }
        // OPTIONAL MATCH: seed with no matching traversal event still emits a
        // row whose edge and destination are NULL.
        if ctx.include_empty_paths && out_rows.len() == rows_before_seed {
            let mut out_row = row.clone();
            out_row.push(Value::Null(linkrs_core::NullType::Null));
            out_row.push(Value::Null(linkrs_core::NullType::Null));
            for _ in &edge_bypass {
                out_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            for _ in &dst_bypass {
                out_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            let mut out_col_names = ctx.col_names_template.clone();
            out_col_names.push("_expand_edge".to_string());
            out_col_names.push("_expand_dst".to_string());
            if row_passes_filter(&out_row, &out_col_names, filter_expr) {
                out_rows.push(out_row);
            }
        }
    }

    if out_rows.is_empty() {
        return Ok(None);
    }
    check_output_layout(
        &output_layout,
        output_layout.len(),
        out_rows.first().map(Vec::len),
    )?;

    Ok(Some(DataChunk::new_with_layout(out_rows, output_layout)))
}

fn finish_expand_chunk(
    out_rows: Vec<Vec<Value>>,
    output_layout: Arc<SlotLayout>,
) -> Result<Option<DataChunk>, QueryError> {
    if out_rows.is_empty() {
        return Ok(None);
    }
    check_output_layout(
        &output_layout,
        output_layout.len(),
        out_rows.first().map(Vec::len),
    )?;
    Ok(Some(DataChunk::new_with_layout(out_rows, output_layout)))
}

/// Layer-batched single-step expansion for the generic row path.
///
/// Collects one layer of frontier edges with a single batched storage read
/// instead of one call per seed, then replays per-seed filtering in the
/// original seed and edge order. Semantics match the per-seed runtime for
/// single hops: visited contains only the seed, per-path checks reduce to a
/// self-loop guard, and every surviving edge still runs the full row
/// filter. Returns `None` when the shape needs the per-seed runtime path.
/// Batch-read destination vertices decoding only the demanded
/// properties. A non-empty plan demand projects the read unless the
/// tag carries TTL: the expiry verdict reads the TTL column from the
/// decoded record, so projecting it away would resurrect expired
/// vertices. Every other demand shape keeps the full read.
pub(super) fn dst_vertices_batch(
    reader: &dyn QueryStorage,
    space_name: &str,
    tag: &str,
    ctx: &ExpandCtx,
    ids: &[VertexId],
) -> Result<Vec<Option<Vertex>>, linkrs_core::StorageError> {
    let projected = match ctx.dst_required_props.as_ref() {
        Some(props) if !props.is_empty() => {
            let tag_ttl = reader
                .get_tag(space_name, tag)
                .map(|tag| tag.is_some_and(|info| info.ttl_duration.is_some()))
                .unwrap_or(true);
            if tag_ttl {
                None
            } else {
                Some(
                    props
                        .iter()
                        .map(|s| Arc::from(s.as_str()))
                        .collect::<Vec<Arc<str>>>(),
                )
            }
        }
        _ => None,
    };
    match projected {
        Some(projection) => reader.get_vertices_projected_batch(space_name, tag, ids, &projection),
        None => reader.get_vertices_batch(space_name, tag, ids),
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_single_layer_batched(
    reader: &dyn QueryStorage,
    space_name: &str,
    edge_types: &[String],
    direction: EdgeDirection,
    ctx: &mut ExpandCtx,
    seed_vids: &[VertexId],
    seed_rows: &[Vec<Value>],
    seed_vertices: &[Option<Vertex>],
    edge_bypass: &[String],
    dst_bypass: &[String],
    edge_mask: Option<&EdgeMask>,
) -> Result<Option<Vec<Vec<Value>>>, QueryError> {
    if seed_vids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let dst_keys = ctx.dst_keys();
    let dst_keys_ref: Option<&BuildKeySet> = match &*dst_keys {
        Some(keys) => Some(keys),
        None => None,
    };
    // Push the key-set groups into the storage read so far-end neighbors
    // outside every key group skip property decoding. The exact key check
    // below still runs per edge; an empty group set keeps the full read.
    let dst_groups = dst_keys_ref.and_then(|keys| {
        let groups = keys.groups();
        (!groups.is_empty()).then_some(groups)
    });
    // Decode only the demanded edge properties. TTL types keep the full
    // read: the expiry check reads the TTL column from the decoded edge,
    // so a projection without it would leak expired edges.
    let edge_ttl = match reader.edge_types_ttl_active(space_name, edge_types) {
        Ok(active) => active,
        Err(_) => return Ok(None),
    };
    let projection = if edge_ttl {
        None
    } else {
        edge_projection(ctx.edge_required_props.as_deref())
    };
    let batches = match reader.get_node_edges_projected_batch_with_dst_groups(
        space_name, seed_vids, direction, edge_types, projection.as_deref(), dst_groups,
    ) {
        Ok(batches) => batches,
        Err(_) => return Ok(None),
    };
    if batches.len() != seed_vids.len() {
        return Ok(None);
    }
    struct KeptEdge {
        seed_idx: usize,
        edge: Edge,
        dst: VertexId,
    }
    let mut kept: Vec<KeptEdge> = Vec::new();
    // Move edges out of the batch instead of cloning survivors: the batch
    // is owned here and KeptEdge is its only consumer after filtering.
    for (seed_idx, (seed_vid, edges)) in seed_vids.iter().zip(batches).enumerate() {
        if let Some(token) = ctx.cancel_token.clone() {
            if token.is_cancelled() {
                return Err(QueryError::execution(
                    "Query cancelled during traversal".to_string(),
                ));
            }
        }
        for edge in edges {
            if let Some(mask) = edge_mask {
                if !mask.matches(&edge) {
                    continue;
                }
            }
            let dst = match direction {
                EdgeDirection::Out => *edge.dst(),
                EdgeDirection::In => *edge.src(),
                EdgeDirection::Both => {
                    if edge.src() == seed_vid {
                        *edge.dst()
                    } else {
                        *edge.src()
                    }
                }
            };
            if let Some(keys) = dst_keys_ref {
                if !keys.contains(&dst) {
                    continue;
                }
            }
            kept.push(KeptEdge {
                seed_idx,
                edge,
                dst,
            });
        }
        let _ = seed_vertices.get(seed_idx);
    }
    if kept.is_empty() {
        if !ctx.include_empty_paths {
            return Ok(Some(Vec::new()));
        }
        let mut out_rows = Vec::new();
        let mut out_col_names = ctx.col_names_template.clone();
        out_col_names.push("_expand_edge".to_string());
        out_col_names.push("_expand_dst".to_string());
        for row in seed_rows.iter() {
            let mut out_row = row.clone();
            out_row.push(Value::Null(linkrs_core::NullType::Null));
            out_row.push(Value::Null(linkrs_core::NullType::Null));
            for _ in edge_bypass {
                out_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            for _ in dst_bypass {
                out_row.push(Value::Null(linkrs_core::NullType::Null));
            }
            if row_passes_filter(&out_row, &out_col_names, ctx.filter_expr) {
                out_rows.push(out_row);
            }
        }
        return Ok(Some(out_rows));
    }
    // Resolve destinations once per unique (tag, id). Fanout shapes
    // reference the same neighbor from many seeds, so per-edge reads
    // repeat the same column decoding; unique ids are batch-read per
    // tag and each kept edge clones its destination from that set.
    // Neighbor tags come from the execution endpoint cache instead of
    // a schema lookup per edge.
    let destinations: Vec<Option<Vertex>> = {
        let mut tag_slots: Vec<Arc<str>> = Vec::new();
        let mut slot_of_tag: std::collections::HashMap<Arc<str>, usize> =
            std::collections::HashMap::new();
        let mut kept_slot: Vec<Option<usize>> = Vec::with_capacity(kept.len());
        for k in &kept {
            let tag = ctx.neighbor_tag(reader, k.edge.edge_type(), k.dst == *k.edge.dst());
            kept_slot.push(match tag {
                Some(tag) => Some(match slot_of_tag.get(&tag) {
                    Some(&slot) => slot,
                    None => {
                        let slot = tag_slots.len();
                        tag_slots.push(Arc::clone(&tag));
                        slot_of_tag.insert(tag, slot);
                        slot
                    }
                }),
                None => None,
            });
        }
        let mut unique_by_slot: Vec<Vec<VertexId>> = vec![Vec::new(); tag_slots.len()];
        let mut seen_by_slot: Vec<std::collections::HashSet<VertexId>> =
            vec![Default::default(); tag_slots.len()];
        for (k, slot) in kept.iter().zip(kept_slot.iter()) {
            if let Some(slot) = slot {
                if seen_by_slot[*slot].insert(k.dst) {
                    unique_by_slot[*slot].push(k.dst);
                }
            }
        }
        let mut unique_vertices: std::collections::HashMap<(usize, VertexId), Vertex> =
            std::collections::HashMap::new();
        for (slot, ids) in unique_by_slot.iter().enumerate() {
            if ids.is_empty() {
                continue;
            }
            let rows = match dst_vertices_batch(reader, space_name, &tag_slots[slot], ctx, ids) {
                Ok(rows) => rows,
                Err(_) => return Ok(None),
            };
            for (id, vertex) in ids.iter().zip(rows) {
                if let Some(vertex) = vertex {
                    unique_vertices.insert((slot, *id), vertex);
                }
            }
        }
        kept.iter()
            .enumerate()
            .map(|(idx, k)| match kept_slot[idx] {
                Some(slot) => unique_vertices.get(&(slot, k.dst)).cloned(),
                None => None,
            })
            .collect()
    };
    // Consume kept edges and destinations by value: assembly moves each
    // edge into its row instead of cloning it per emitted row, and the
    // output column names (identical for every row) are built once.
    // The include-empty branch groups rows per seed in this same single
    // pass instead of re-assembling the whole frontier a second time.
    let mut out_col_names = ctx.col_names_template.clone();
    out_col_names.push("_expand_edge".to_string());
    out_col_names.push("_expand_dst".to_string());
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut emitted_per_seed: Vec<bool> = vec![false; seed_rows.len()];
    let mut by_seed: Vec<Vec<Vec<Value>>> = ctx
        .include_empty_paths
        .then(|| vec![Vec::new(); seed_rows.len()])
        .unwrap_or_default();
    for (kept_edge, dst_vertex) in kept.into_iter().zip(destinations) {
        let Some(vertex) = dst_vertex else { continue };
        let seed_idx = kept_edge.seed_idx;
        let mut out_row = seed_rows[seed_idx].clone();
        let edge_bypass_values: Vec<Value> = edge_bypass
            .iter()
            .map(|prop| edge_bypass_value(&kept_edge.edge, prop))
            .collect();
        let dst_bypass_values: Vec<Value> = dst_bypass
            .iter()
            .map(|prop| dst_bypass_value(Some(&vertex), prop))
            .collect();
        out_row.push(Value::Edge(Box::new(kept_edge.edge)));
        out_row.push(Value::Vertex(Box::new(vertex)));
        out_row.extend(edge_bypass_values);
        out_row.extend(dst_bypass_values);
        if row_passes_filter(&out_row, &out_col_names, ctx.filter_expr) {
            emitted_per_seed[seed_idx] = true;
            if ctx.include_empty_paths {
                by_seed[seed_idx].push(out_row);
            } else {
                out_rows.push(out_row);
            }
        }
    }
    if ctx.include_empty_paths {
        let kept_count: usize = by_seed.iter().map(Vec::len).sum();
        let mut with_empty = Vec::with_capacity(kept_count + seed_rows.len());
        for (seed_idx, row) in seed_rows.iter().enumerate() {
            if by_seed[seed_idx].is_empty() && !emitted_per_seed[seed_idx] {
                let mut out_row = row.clone();
                out_row.push(Value::Null(linkrs_core::NullType::Null));
                out_row.push(Value::Null(linkrs_core::NullType::Null));
                for _ in edge_bypass {
                    out_row.push(Value::Null(linkrs_core::NullType::Null));
                }
                for _ in dst_bypass {
                    out_row.push(Value::Null(linkrs_core::NullType::Null));
                }
                if row_passes_filter(&out_row, &out_col_names, ctx.filter_expr) {
                    with_empty.push(out_row);
                }
            } else {
                with_empty.extend(by_seed[seed_idx].drain(..));
            }
        }
        return Ok(Some(with_empty));
    }
    Ok(Some(out_rows))
}

pub(super) fn traverse_on_chunk_with_semantic(
    chunk: DataChunk,
    output_layout: Arc<SlotLayout>,
    reader: &dyn QueryStorage,
    config: &TraversalConfig,
    visited: &mut VisitedSet,
    skip_visited: bool,
    cancel_token: Option<CancelToken>,
) -> Result<Option<DataChunk>, QueryError> {
    let _col_names = chunk.col_names();
    let edge_type = config.edge_types.first().map(|s| s.as_str()).unwrap_or("");
    let dir_str = match config.direction {
        EdgeDirection::Out => "out",
        EdgeDirection::In => "in",
        EdgeDirection::Both => "both",
    };

    let mut out_rows = Vec::new();
    for (_, row) in visible_rows(&chunk) {
        let context = ValueRowContext::new(row.clone(), chunk.get_layout());
        let vid_val = context
            .get_variable("vid")
            .or_else(|| row.first().cloned())
            .unwrap_or(Value::Null(linkrs_core::NullType::Null));
        let seed_vertex = match &vid_val {
            Value::Vertex(vertex) => Some((**vertex).clone()),
            _ => None,
        };
        let Some(seed) = seed_vertex else {
            return Err(QueryError::execution(
                "Traversal seed requires a vertex value with tag; bare id is illegal".to_string(),
            ));
        };
        {
            let runtime_reader = TraversalGraphReader::new(reader);
            let mut runtime_config = config.clone();
            // Keep the declared semantic for the runtime: Trail/Acyclic
            // are enforced per path, Shortest uses BFS first-visit and
            // WeightedShortest uses Dijkstra (both need global dedup).
            // The operator-level `skip_visited` (global VisitedSet) is
            // applied separately below so per-path semantics are never
            // silently replaced by global dedup.
            match runtime_config.path_semantic {
                Some(PathSemantic::Walk)
                | Some(PathSemantic::Trail)
                | Some(PathSemantic::Acyclic)
                | None => {
                    if runtime_config.path_semantic.is_some() {
                        runtime_config.visited_policy =
                            crate::executor::traversal::config::VisitedPolicy::None;
                    }
                }
                Some(PathSemantic::Shortest)
                | Some(PathSemantic::AllShortest)
                | Some(PathSemantic::WeightedShortest(_)) => {
                    runtime_config.visited_policy =
                        crate::executor::traversal::config::VisitedPolicy::Global;
                    runtime_config.order = crate::executor::traversal::config::TraversalOrder::Bfs;
                }
            }
            let mut runtime = TraversalRuntime::new(runtime_reader, runtime_config);
            if let Some(token) = cancel_token.clone() {
                runtime.set_cancel_token(token);
            }

            runtime.seed_from_vertex(seed);

            while let Some(event) = runtime.next_event() {
                let nid = event.vertex.vid();
                if skip_visited && !visited.insert(*nid) {
                    continue;
                }

                let mut out_row = row.clone();
                out_row.push(Value::Vertex(Box::new(event.vertex)));
                out_row.push(Value::string(edge_type));
                out_row.push(Value::string(dir_str));
                out_row.push(Value::BigInt(event.depth as i64));
                out_rows.push(out_row);
            }
        }
    }

    if out_rows.is_empty() {
        return Ok(None);
    }

    Ok(Some(DataChunk::new_with_layout(out_rows, output_layout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_of(names: &[&str]) -> SlotLayout {
        SlotLayout::from_names(&names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn col_names_of(vars: &[&str]) -> Vec<String> {
        vars.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hop_bypass_sorts_and_filters_input_prefix() {
        let input = layout_of(&["a", "b.name"]);
        let (edge, dst) = hop_bypass(
            &col_names_of(&["a", "r", "b"]),
            Some(&vec!["weight".to_string(), "kind".to_string()]),
            Some(&vec!["name".to_string(), "age".to_string()]),
            &input,
        );
        assert_eq!(
            edge,
            Some(vec!["kind".to_string(), "weight".to_string()]),
            "edge demands stay sorted"
        );
        assert_eq!(
            dst,
            Some(vec!["age".to_string()]),
            "upstream bypass columns are not duplicated"
        );
    }

    #[test]
    fn hop_bypass_full_entity_forces_row_path() {
        let input = layout_of(&["a"]);
        let (edge, dst) = hop_bypass(
            &col_names_of(&["a", "r", "b"]),
            None,
            Some(&vec!["name".to_string()]),
            &input,
        );
        assert_eq!(edge, None, "whole-edge use must stay on the row path");
        assert!(dst.is_some(), "destination bypass alone still resolves");
    }
}
