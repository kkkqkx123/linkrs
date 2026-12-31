use std::sync::Arc;

use crate::executor::expression::evaluator::ExpressionEvaluator;
use crate::executor::streaming::chunk::{gather_typed_column, DataChunk, TypedColumn};
use crate::executor::streaming::context::ValueRowContext;
use crate::executor::streaming::slot::SlotLayout;
use linkrs_core::types::expr::Expression;
use linkrs_core::types::storage_ids::VertexId;
use linkrs_core::types::LabelId;
use linkrs_core::Value;

use super::expand_buffer::visible_rows;

/// Read the seed id array when the seed slot carries a vertex identity
/// column, so seed parsing skips cloning and parsing the row value.
/// A topology scan also carries storage handles; their external id slice is
/// the same identity in a different container. Typed columns stay in
/// lockstep with rows across selection and gather transforms, so the
/// absolute row index addresses the id array directly.
pub(super) fn identity_seed_ids(chunk: &DataChunk, seed_slot: usize) -> Option<&[VertexId]> {
    match chunk.typed_column(seed_slot) {
        Some(TypedColumn::VertexIdentity(ids)) => Some(ids),
        Some(TypedColumn::VertexHandle(handle)) => Some(&handle.ids),
        _ => None,
    }
}

/// Recover the storage handles attached to a topology-only identity scan.
/// Positions come from `parse_seeds`, so the returned vector stays aligned
/// with the seed ids even after selection or filtering.
pub(super) fn identity_seed_handles(
    chunk: &DataChunk,
    seed_slot: usize,
    positions: &[usize],
) -> Vec<Option<(u32, LabelId)>> {
    let handle = match chunk.typed_column(seed_slot) {
        Some(TypedColumn::VertexHandle(handle)) => Some(handle),
        _ => None,
    };
    positions
        .iter()
        .map(|&pos| handle.and_then(|h| h.internals.get(pos).copied()).flatten())
        .collect()
}

/// Resolve the seed id for one visible row: identity scan output reads the
/// dense id array positionally, anything else parses the row value with the
/// historical seed-slot priority. Returns `None` for unparseable seeds.
pub(super) fn seed_vid(
    identity_seeds: Option<&[VertexId]>,
    index: usize,
    row: &[Value],
    seed_slot: usize,
) -> Option<VertexId> {
    if let Some(ids) = identity_seeds {
        return Some(ids[index]);
    }
    let vid_val = row
        .get(seed_slot)
        .or_else(|| row.first())
        .cloned()
        .unwrap_or(Value::Null(linkrs_core::NullType::Null));
    VertexId::try_from(&vid_val).ok()
}

pub(super) fn row_passes_filter(
    row: &[Value],
    col_names: &[String],
    filter: &Option<Expression>,
) -> bool {
    let Some(expr) = filter else {
        return true;
    };

    let layout = Arc::new(SlotLayout::from_names(col_names));
    let mut context = ValueRowContext::new(row.to_vec(), layout);
    matches!(
        ExpressionEvaluator::evaluate(expr, &mut context),
        Ok(Value::Bool(true))
    )
}

/// Whether every variable referenced by `expr` is present in `known` (the
/// output layout names). Columnar expand paths may then evaluate the hop
/// filter on assembled rows; anything else keeps the row dispatch path.
pub(super) fn filter_references_known_vars(expr: &Expression, known: &[String]) -> bool {
    match expr {
        Expression::Variable(name) => known.iter().any(|k| k == name),
        Expression::EdgeProperty { edge_name, .. } => known.iter().any(|k| k == edge_name),
        Expression::TagProperty { tag_name, .. } => known.iter().any(|k| k == tag_name),
        _ => expr
            .children()
            .iter()
            .all(|child| filter_references_known_vars(child, known)),
    }
}

/// Retain only rows passing the hop filter. Returns `None` when no row
/// survives, matching the empty-outcome convention of the columnar paths.
pub(super) fn retain_filter_passing(
    mut chunk: DataChunk,
    layout: &SlotLayout,
    filter: &Option<Expression>,
) -> Option<DataChunk> {
    if filter.is_none() || chunk.rows.is_empty() {
        return Some(chunk);
    }
    let names = layout.names();
    chunk.rows.retain(|row| row_passes_filter(row, &names, filter));
    if chunk.rows.is_empty() {
        return None;
    }
    chunk.typed_columns = None;
    Some(chunk)
}

/// Pre-resolve the seed-variable slot for the fast expand paths.  Mirrors the
/// historical extraction priority (`"vid"`, `"src"`, the first col-name
/// template entry, then the input's destination column) without building a
/// per-row expression context.
///
/// A fused multi-step expand carries the template of its *last* hop, whose
/// source variable never appears in the input layout. Its seed is the input's
/// destination column, which expand inputs place last, after any property
/// bypass columns (those are named `var.prop`). Falling back to column zero
/// would seed from the first hop's source and count the wrong walks.
pub(super) fn seed_slot(layout: &SlotLayout, col_names_template: &[String]) -> usize {
    if let Some(slot) = layout.slot_id("vid") {
        return slot;
    }
    if let Some(slot) = layout.slot_id("src") {
        return slot;
    }
    if let Some(name) = col_names_template.first() {
        if let Some(slot) = layout.slot_id(name) {
            return slot;
        }
    }
    let names = layout.names();
    names
        .iter()
        .rposition(|name| !name.contains('.'))
        .unwrap_or(0)
}

/// Forward a seed row into an id_only expand output with the source column
/// replaced by a lightweight `Value::VertexId`, so intermediate hops never
/// deep-clone the full `Value::Vertex(Box)` (with its property maps) that a
/// storage scan puts in the entity column.
pub(super) fn lightweight_seed_row(row: &[Value], src_slot: usize, vid: VertexId) -> Vec<Value> {
    if matches!(row.get(src_slot), Some(Value::VertexId(_))) {
        return row.to_vec();
    }
    let mut out = Vec::with_capacity(row.len());
    for (i, val) in row.iter().enumerate() {
        if i == src_slot {
            out.push(Value::VertexId(vid));
        } else {
            out.push(val.clone());
        }
    }
    out
}

/// Parse seeds from both row and rowless inputs. Returns the seed ids, the
/// materialized seed rows for row outputs, and the absolute input positions
/// for typed gathering in rowless outputs. Consumers served entirely by
/// typed columns can skip row materialization.
pub(super) fn parse_seeds(
    chunk: &DataChunk,
    seed_slot: usize,
    src_vids: &[Value],
    materialize_rows: bool,
) -> (Vec<VertexId>, Vec<Vec<Value>>, Vec<usize>) {
    let mut vids = Vec::new();
    let mut rows = Vec::new();
    let mut positions = Vec::new();
    let identity = identity_seed_ids(chunk, seed_slot);
    if !chunk.rows.is_empty() {
        for (index, row) in visible_rows(chunk) {
            if let Some(vid) = seed_vid(identity, index, row, seed_slot) {
                vids.push(vid);
                if materialize_rows {
                    rows.push(row.clone());
                }
                positions.push(index);
            }
        }
    } else if let Some(n) = chunk.typed_len() {
        let selected: Vec<usize> = chunk
            .selection()
            .map(|s| s.to_vec())
            .unwrap_or_else(|| (0..n).collect());
        let width = chunk.get_layout().len();
        for pos in selected {
            let vid_opt = if let Some(ids) = identity {
                ids.get(pos).copied()
            } else {
                chunk
                    .get_typed_by_slot(pos, seed_slot)
                    .and_then(|v| VertexId::try_from(&v).ok())
            };
            if let Some(vid) = vid_opt {
                vids.push(vid);
                if materialize_rows {
                    let mut row = Vec::with_capacity(width);
                    for slot in 0..width {
                        row.push(
                            chunk
                                .get_typed_by_slot(pos, slot)
                                .unwrap_or(Value::Null(linkrs_core::NullType::Null)),
                        );
                    }
                    rows.push(row);
                }
                positions.push(pos);
            }
        }
    }
    if vids.is_empty() && !src_vids.is_empty() {
        for vid_val in src_vids {
            if let Ok(vid) = VertexId::try_from(vid_val) {
                vids.push(vid);
                if materialize_rows {
                    rows.push(Vec::new());
                }
                positions.push(0);
            }
        }
    }
    (vids, rows, positions)
}

/// Unified row-materialization boundary for row-path expand operators.
///
/// Rowless chunks carry data only in typed columns; a row-path loop over
/// `chunk.rows` would observe zero seeds and silently drop the input (e.g. an
/// upstream closed-loop hop feeding a downstream hop that falls back to the
/// row path on open schemas, filters or path semantics). Every row-path entry
/// point must call this first: rowless inputs rebuild into a compact row view
/// with the selection applied and the typed layout gathered in lockstep, row
/// inputs pass through untouched.
pub(super) fn materialize_rowless_rows(mut chunk: DataChunk) -> DataChunk {
    if !chunk.rows.is_empty() || chunk.typed_columns.is_none() {
        return chunk;
    }
    let Some(n) = chunk.typed_len() else {
        return chunk;
    };
    let selected: Vec<usize> = chunk
        .selection()
        .map(|s| s.to_vec())
        .unwrap_or_else(|| (0..n).collect());
    let width = chunk.get_layout().len();
    let mut rows = Vec::with_capacity(selected.len());
    for pos in &selected {
        let mut row = Vec::with_capacity(width);
        for slot in 0..width {
            row.push(
                chunk
                    .get_typed_by_slot(*pos, slot)
                    .unwrap_or(Value::Null(linkrs_core::NullType::Null)),
            );
        }
        rows.push(row);
    }
    if let Some(cols) = chunk.typed_columns.take() {
        chunk.typed_columns = Some(
            cols.iter()
                .map(|col| gather_typed_column(col, &selected))
                .collect(),
        );
    }
    chunk.rows = rows;
    chunk.selection = None;
    chunk
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_of(names: &[&str]) -> SlotLayout {
        SlotLayout::from_names(&names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn materialize_rowless_rebuilds_visible_rows_in_lockstep() {
        let layout = Arc::new(layout_of(&["a", "b"]));
        let mut chunk = DataChunk::new_with_layout(Vec::new(), Arc::clone(&layout));
        chunk.typed_columns = Some(vec![
            TypedColumn::Fallback(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
            TypedColumn::Fallback(vec![Value::Int(10), Value::Int(20), Value::Int(30)]),
        ]);
        chunk.selection = Some(vec![0, 2]);
        let out = materialize_rowless_rows(chunk);
        assert_eq!(
            out.rows,
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(3), Value::Int(30)]
            ],
            "only visible positions materialize"
        );
        assert!(
            out.selection().is_none(),
            "materialization consumes the selection"
        );
        assert_eq!(
            out.typed_len(),
            Some(2),
            "typed layout stays in lockstep with the rebuilt rows"
        );
    }

    #[test]
    fn parse_seeds_can_skip_row_materialization() {
        let layout = Arc::new(layout_of(&["vid"]));
        let mut chunk = DataChunk::new_with_layout(Vec::new(), layout);
        chunk.typed_columns = Some(vec![TypedColumn::VertexIdentity(vec![
            VertexId::from_u32(7),
            VertexId::from_u32(9),
        ])]);
        chunk.selection = Some(vec![1]);
        let with_rows = parse_seeds(&chunk, 0, &[], true);
        let without_rows = parse_seeds(&chunk, 0, &[], false);
        assert_eq!(with_rows.0, without_rows.0);
        assert_eq!(with_rows.2, without_rows.2);
        assert_eq!(without_rows.1, Vec::<Vec<Value>>::new());
        assert_eq!(with_rows.1.len(), 1);
    }

    #[test]
    fn materialize_rowless_passes_rows_through() {
        let layout = Arc::new(layout_of(&["a"]));
        let chunk = DataChunk::new_with_layout(vec![vec![Value::Int(7)]], layout);
        let out = materialize_rowless_rows(chunk);
        assert_eq!(out.rows, vec![vec![Value::Int(7)]]);
    }
}
