use std::sync::Arc;

use crate::executor::base::MemoryTracker;
use crate::executor::expression::evaluator::ExpressionEvaluator;
use crate::executor::streaming::chunk::ColumnarBatch;
use crate::executor::streaming::context::BorrowedRowContext;
use crate::executor::streaming::executor::SortDirection;
use crate::executor::streaming::helpers::compare_values;
use crate::executor::streaming::slot::SlotLayout;
use crate::executor::streaming::spill::{
    schema_fingerprint, RunReader, SpillManager, SpilledRun, COLLECTOR_RUN_ROWS_MAX,
};
use linkrs_core::error::QueryError;
use linkrs_core::types::expr::Expression;
use linkrs_core::value::NullType;
use linkrs_core::Value;

#[derive(Debug)]
pub struct SortState {
    pub col_names: Vec<String>,
    pub input_layout: Option<Arc<SlotLayout>>,
    /// Columnar accumulation of the in-memory prefix (below the spill
    /// boundary). This is the primary in-memory store: rows stay columnar
    /// until sort/merge forces a `to_rows()` conversion. Once spilled,
    /// remaining rows are materialized and handed to the row-based
    /// `spill_sorted_run`/merge machinery.
    pub columnar_batch: Option<ColumnarBatch>,
    /// Row-mode fallback buffer (used once a spill occurred).
    pub all_rows: Vec<Vec<Value>>,
    pub row_iter: Option<std::vec::IntoIter<Vec<Value>>>,
    pub runs: Vec<SpilledRun>,
    pub has_spilled: bool,
    pub merge_state: Option<MergeState>,
}

impl SortState {
    /// In-memory buffered row count without materializing the columnar batch.
    pub fn buffered_rows(&self) -> usize {
        let columnar = self.columnar_batch.as_ref().map_or(0, |b| b.num_rows());
        columnar + self.all_rows.len()
    }
}

#[derive(Debug)]
pub struct MergeState {
    pub run_buffers: Vec<RunBuffer>,
    pub col_names: Vec<String>,
}

#[derive(Debug)]
pub struct RunBuffer {
    pub rows: Vec<Vec<Value>>,
    pub index: usize,
    pub reader: RunReader,
}

#[derive(Debug)]
pub struct TopNState {
    /// Bounded columnar accumulation (kept at most `n` rows after each
    /// chunk append).
    pub columnar_batch: Option<ColumnarBatch>,
    pub col_names: Vec<String>,
    pub input_layout: Option<Arc<SlotLayout>>,
    pub result_iter: Option<std::vec::IntoIter<Vec<Value>>>,
}

pub(crate) fn spill_sorted_run(
    buffer: &mut Vec<Vec<Value>>,
    col_names: &[String],
    sort_expressions: &[Expression],
    sort_directions: &[SortDirection],
    sm: &SpillManager,
    tracker: &mut MemoryTracker,
    runs: &mut Vec<SpilledRun>,
) -> Result<u64, QueryError> {
    if buffer.is_empty() {
        return Ok(0);
    }

    sort_rows(buffer, col_names, sort_expressions, sort_directions);

    let fp = schema_fingerprint(col_names);

    // Rotate writers every COLLECTOR_RUN_ROWS_MAX rows so neither the
    // writer-side body buffer nor the reader-side full-run load grows
    // without bound (same bound as the terminal collector and Grace join).
    let mut count = 0u64;
    for chunk in buffer.chunks(COLLECTOR_RUN_ROWS_MAX as usize) {
        let mut writer = sm.create_run_writer(fp)?;
        writer.write_rows(chunk)?;
        let run = sm.finalize_run(writer)?;
        count += chunk.len() as u64;
        runs.push(run);
    }

    buffer.clear();
    tracker.reset();
    Ok(count)
}

pub(crate) fn sort_rows(
    buffer: &mut [Vec<Value>],
    col_names: &[String],
    sort_expressions: &[Expression],
    sort_directions: &[SortDirection],
) {
    if sort_expressions.is_empty() || buffer.len() <= 1 {
        return;
    }

    let layout = Arc::new(SlotLayout::from_names(col_names));

    let mut ctx = BorrowedRowContext::new(&buffer[0], Arc::clone(&layout));
    let sort_keys: Vec<Vec<Value>> = buffer
        .iter()
        .enumerate()
        .map(|(i, row)| {
            if i > 0 {
                ctx.set_row(row);
            }
            sort_expressions
                .iter()
                .map(|expr| {
                    ExpressionEvaluator::evaluate(expr, &mut ctx)
                        .unwrap_or(Value::Null(NullType::Null))
                })
                .collect()
        })
        .collect();

    let mut indices: Vec<usize> = (0..buffer.len()).collect();
    indices.sort_by(|&i, &j| {
        for (idx, _) in sort_expressions.iter().enumerate() {
            let direction = sort_directions
                .get(idx)
                .copied()
                .unwrap_or(SortDirection::Ascending);

            let cmp = compare_values(&sort_keys[i][idx], &sort_keys[j][idx]);
            let final_cmp = match direction {
                SortDirection::Ascending => cmp,
                SortDirection::Descending => cmp.reverse(),
            };

            if final_cmp != std::cmp::Ordering::Equal {
                return final_cmp;
            }
        }
        std::cmp::Ordering::Equal
    });

    let mut sorted = Vec::with_capacity(buffer.len());
    for &i in &indices {
        sorted.push(std::mem::take(&mut buffer[i]));
    }
    buffer.clone_from_slice(&sorted);
}

/// Resolve a sort expression that references a bare column (a `Variable` or
/// a flat `Property` access) to its column index in `col_names`.
///
/// Bare column references compare directly on the typed raw values of a
/// [`ColumnarBatch`]; anything else needs per-row expression evaluation.
fn bare_column_index(expr: &Expression, col_names: &[String]) -> Option<usize> {
    match expr {
        Expression::Variable(name) => col_names.iter().position(|c| c == name),
        Expression::Property { object, property } => {
            if let Expression::Variable(var) = object.as_ref() {
                let compound = format!("{}.{}", var, property);
                col_names.iter().position(|c| c == &compound)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Precompute per-row sort keys for expressions that are not bare column
/// references (evaluated once per row, matching `sort_rows`).
fn eval_row_sort_keys(
    rows: &[Vec<Value>],
    col_names: &[String],
    sort_expressions: &[Expression],
) -> Vec<Vec<Value>> {
    let layout = Arc::new(SlotLayout::from_names(col_names));
    let mut ctx = BorrowedRowContext::new(
        rows.first().map_or(&[], |r| r.as_slice()),
        Arc::clone(&layout),
    );
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            if i > 0 {
                ctx.set_row(row);
            }
            sort_expressions
                .iter()
                .map(|expr| {
                    ExpressionEvaluator::evaluate(expr, &mut ctx)
                        .unwrap_or(Value::Null(NullType::Null))
                })
                .collect()
        })
        .collect()
}

/// Columnar in-place sort of a [`ColumnarBatch`].
///
/// Sort keys that are bare column references compare directly on the typed
/// raw column values (no per-row `Value` construction); remaining
/// expressions are evaluated once per row (same semantics as `sort_rows`).
/// The batch is reordered in place via a permutation.
///
/// Single-column integer sorts use a radix fast path (LSD
/// 8-pass counting sort, O(n)) instead of comparison sort. The radix path
/// is selected only for `I64`/`I32` columns in ascending order with no NULL
/// bitmap (NULLs sort last via the comparison path).
pub(crate) fn sort_columnar_batch(
    batch: &mut ColumnarBatch,
    col_names: &[String],
    sort_expressions: &[Expression],
    sort_directions: &[SortDirection],
) {
    if sort_expressions.is_empty() || batch.num_rows() <= 1 {
        return;
    }

    let key_cols: Vec<Option<usize>> = sort_expressions
        .iter()
        .map(|expr| bare_column_index(expr, col_names))
        .collect();
    // Radix fast path: single bare fixed-width column, non-nullable,
    // large batch. Both directions take the ascending radix permutation;
    // descending reverses it (single-key order, ties unspecified).
    if key_cols.len() == 1 && key_cols[0].is_some() && batch.num_rows() > 2048 {
        let col = key_cols[0].unwrap();
        let direction = sort_directions
            .first()
            .copied()
            .unwrap_or(SortDirection::Ascending);
        if try_radix_sort(batch, col, direction) {
            return;
        }
    }
    let needs_row_keys = key_cols.iter().any(Option::is_none);

    // Expressions that are not bare column references are evaluated once per
    // row and compared as `Value`s.
    let row_keys: Vec<Vec<Value>> = if needs_row_keys {
        let rows = batch.to_rows();
        eval_row_sort_keys(&rows, col_names, sort_expressions)
    } else {
        Vec::new()
    };

    let mut indices: Vec<usize> = (0..batch.num_rows()).collect();
    indices.sort_by(|&i, &j| {
        for (k, _) in sort_expressions.iter().enumerate() {
            let direction = sort_directions
                .get(k)
                .copied()
                .unwrap_or(SortDirection::Ascending);

            let cmp = match key_cols[k] {
                Some(col) => batch.compare_rows_at(col, i, j),
                None => compare_values(&row_keys[i][k], &row_keys[j][k]),
            };
            let final_cmp = match direction {
                SortDirection::Ascending => cmp,
                SortDirection::Descending => cmp.reverse(),
            };

            if final_cmp != std::cmp::Ordering::Equal {
                return final_cmp;
            }
        }
        std::cmp::Ordering::Equal
    });

    batch.permute(&indices);
}

/// Attempt LSD radix sort for a single fixed-width column (non-nullable).
/// `F64` uses order-preserving bits and bails to the comparison path when
/// a NaN is present (NaN ordering stays on the `Value` semantics path).
/// Returns `true` when the fast path was taken.
fn try_radix_sort(
    batch: &mut ColumnarBatch,
    col_idx: usize,
    direction: SortDirection,
) -> bool {
    let col = batch.column(col_idx);
    let mut perm: Option<Vec<usize>> = None;
    match col {
        crate::executor::streaming::chunk::BatchColumn::I64(vals) => {
            perm = Some(radix_sort_i64(vals));
        }
        crate::executor::streaming::chunk::BatchColumn::I32(vals) => {
            let vals_i64: Vec<i64> = vals.iter().map(|&x| x as i64).collect();
            perm = Some(radix_sort_i64(&vals_i64));
        }
        crate::executor::streaming::chunk::BatchColumn::Date(vals) => {
            perm = Some(radix_sort_i64(vals));
        }
        crate::executor::streaming::chunk::BatchColumn::DateTime(vals) => {
            perm = Some(radix_sort_i64(vals));
        }
        crate::executor::streaming::chunk::BatchColumn::F64(vals) => {
            if vals.iter().any(|v| v.is_nan()) {
                return false;
            }
            let ordered: Vec<u64> = vals.iter().map(|&v| ordered_f64_bits(v)).collect();
            perm = Some(radix_sort_u64(&ordered));
        }
        _ => return false,
    }
    if let Some(mut perm) = perm {
        if direction == SortDirection::Descending {
            perm.reverse();
        }
        batch.permute(&perm);
        return true;
    }
    false
}

/// Map `f64` to order-preserving `u64` (negative values invert, positive
/// values flip the sign bit). Ascending `u64` order matches ascending
/// Map `f64` to order-preserving `u64` (negative values invert, positive
/// values flip the sign bit). Ascending `u64` order matches ascending
/// `f64` order for non-NaN inputs.
fn ordered_f64_bits(value: f64) -> u64 {
    let bits = value.to_bits();
    if bits & (1u64 << 63) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    }
}

/// LSD radix sort over pre-ordered `u64` keys (same pass structure as
/// [`radix_sort_i64`] without the sign-bit transform).
fn radix_sort_u64(keys: &[u64]) -> Vec<usize> {
    let n = keys.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let mut indices: Vec<usize> = (0..n).collect();
    let mut aux = vec![0usize; n];
    let mut cur_keys: Vec<u64> = keys.to_vec();
    let mut cur_aux = vec![0u64; n];
    for shift in (0..64).step_by(8) {
        let mut count = [0usize; 256];
        for &k in &cur_keys {
            count[((k >> shift) & 0xFF) as usize] += 1;
        }
        let mut pos = [0usize; 256];
        let mut sum = 0usize;
        for i in 0..256 {
            pos[i] = sum;
            sum += count[i];
        }
        for &idx in &indices {
            let bucket = ((cur_keys[idx] >> shift) & 0xFF) as usize;
            aux[pos[bucket]] = idx;
            cur_aux[pos[bucket]] = cur_keys[idx];
            pos[bucket] += 1;
        }
        std::mem::swap(&mut indices, &mut aux);
        std::mem::swap(&mut cur_keys, &mut cur_aux);
    }
    indices
}

/// LSD radix sort (8 passes of 8 bits) for `Vec<i64>` keys.
///
/// Stability is preserved (counting sort is stable). Negative values are
/// handled by flipping the sign bit so the unsigned order matches signed
/// order. Returns the permutation that sorts `keys`.
fn radix_sort_i64(keys: &[i64]) -> Vec<usize> {
    let n = keys.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let mut indices: Vec<usize> = (0..n).collect();
    let mut aux = vec![0usize; n];
    // Transform to unsigned with sign-bit flipped for correct signed ordering.
    let mut cur_keys: Vec<u64> = keys.iter().map(|&x| (x as u64) ^ (1u64 << 63)).collect();
    let mut cur_aux = vec![0u64; n];
    for shift in (0..64).step_by(8) {
        let mut count = [0usize; 256];
        for &k in &cur_keys {
            count[((k >> shift) & 0xFF) as usize] += 1;
        }
        let mut pos = [0usize; 256];
        let mut sum = 0usize;
        for i in 0..256 {
            pos[i] = sum;
            sum += count[i];
        }
        for &idx in &indices {
            let bucket = ((cur_keys[idx] >> shift) & 0xFF) as usize;
            aux[pos[bucket]] = idx;
            cur_aux[pos[bucket]] = cur_keys[idx];
            pos[bucket] += 1;
        }
        std::mem::swap(&mut indices, &mut aux);
        std::mem::swap(&mut cur_keys, &mut cur_aux);
    }
    // After 8 even passes (64/8=8) the indices are back in `indices`.
    indices
}

pub(crate) fn find_min_run(
    run_buffers: &[RunBuffer],
    col_names: &[String],
    sort_expressions: &[Expression],
    sort_directions: &[SortDirection],
) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    let mut best_row: Option<&[Value]> = None;

    if sort_expressions.is_empty() {
        return None;
    }

    let layout = Arc::new(SlotLayout::from_names(col_names));

    for (i, buf) in run_buffers.iter().enumerate() {
        if buf.index < buf.rows.len() {
            let row = &buf.rows[buf.index];
            if best_idx.is_none() {
                best_idx = Some(i);
                best_row = Some(row);
            } else if let Some(best) = best_row {
                let cmp = compare_two_rows_for_merge(
                    row,
                    best,
                    &layout,
                    sort_expressions,
                    sort_directions,
                );
                if cmp == std::cmp::Ordering::Less {
                    best_idx = Some(i);
                    best_row = Some(row);
                }
            }
        }
    }
    best_idx
}

pub(crate) fn compare_two_rows_for_merge(
    a: &[Value],
    b: &[Value],
    layout: &Arc<SlotLayout>,
    sort_expressions: &[Expression],
    sort_directions: &[SortDirection],
) -> std::cmp::Ordering {
    let mut ctx_a = BorrowedRowContext::new(a, Arc::clone(layout));
    let mut ctx_b = BorrowedRowContext::new(b, Arc::clone(layout));

    for (idx, expr) in sort_expressions.iter().enumerate() {
        let direction = sort_directions
            .get(idx)
            .copied()
            .unwrap_or(SortDirection::Ascending);

        if idx > 0 {
            ctx_a.set_row(a);
            ctx_b.set_row(b);
        }

        let val_a =
            ExpressionEvaluator::evaluate(expr, &mut ctx_a).unwrap_or(Value::Null(NullType::Null));
        let val_b =
            ExpressionEvaluator::evaluate(expr, &mut ctx_b).unwrap_or(Value::Null(NullType::Null));

        let cmp = compare_values(&val_a, &val_b);

        let final_cmp = match direction {
            SortDirection::Ascending => cmp,
            SortDirection::Descending => cmp.reverse(),
        };

        if final_cmp != std::cmp::Ordering::Equal {
            return final_cmp;
        }
    }
    std::cmp::Ordering::Equal
}

pub(crate) fn refill_run_buffer(buf: &mut RunBuffer, batch_size: usize) -> Result<(), QueryError> {
    buf.rows.clear();
    buf.index = 0;
    for _ in 0..batch_size {
        match buf.reader.read_row()? {
            Some(row) => buf.rows.push(row),
            None => break,
        }
    }
    Ok(())
}
