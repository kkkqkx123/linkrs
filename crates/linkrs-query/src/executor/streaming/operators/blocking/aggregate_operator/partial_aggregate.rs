use std::collections::HashMap;
use std::time::Instant;

use linkrs_core::columnar::MaterializedBatch;
use linkrs_core::error::QueryError;
use linkrs_core::types::expr::Expression;
use linkrs_core::types::operators::AggregateFunction;
use linkrs_core::value::NullType;
use linkrs_core::Value;

use crate::executor::base::MemoryTracker;
use crate::executor::streaming::chunk::DataChunk;
use crate::executor::streaming::executor::StreamingExecutor;
use crate::executor::streaming::helpers::accumulator_states::{
    accumulator_to_value, AggregateAccumulator,
};

use super::super::aggregate::PartialAggregateState;
use super::super::helpers::{aggregate_arg_field_name, emit_batch_slice, BlockingContext};
use super::shared::eval_group_key;
use super::typed_group_count::{
    accumulate_packed_keys, deopt, take_typed_partial_rows, try_accumulate,
    ACCUMULATOR_OVERHEAD_BYTES,
};

pub(crate) fn open_partial_aggregate(state: &mut Option<PartialAggregateState>) {
    *state = Some(PartialAggregateState {
        group_map: HashMap::new(),
        typed_group_count: None,
        col_names: vec![],
        result_batch: MaterializedBatch::new(0, 0),
        emitted_offset: 0,
    });
}

pub(crate) fn next_partial_aggregate(
    group_by_expressions: &[Expression],
    aggregate_functions: &[(AggregateFunction, Vec<Expression>)],
    aggregate_filters: &[Option<Expression>],
    memory_tracker: &mut MemoryTracker,
    state: &mut PartialAggregateState,
    ctx: &BlockingContext<'_>,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    if state.emitted_offset < state.result_batch.num_rows() {
        let started = Instant::now();
        let chunk = emit_batch_slice(&state.result_batch, &mut state.emitted_offset, ctx);
        if let Some(rt) = ctx.runtime.as_ref() {
            rt.columnar_stats().record_aggregate_phases(
                0,
                0,
                0,
                started.elapsed().as_micros() as u64,
            );
        }
        return Ok(Some(chunk));
    }
    if state.emitted_offset > 0 {
        return Ok(None);
    }

    let loop_started = Instant::now();
    let mut input_wait_us = 0u64;
    let mut col_names: Vec<String> = vec![];
    loop {
        let wait_started = Instant::now();
        let Some(mut chunk) = input.advance()? else {
            input_wait_us += wait_started.elapsed().as_micros() as u64;
            break;
        };
        input_wait_us += wait_started.elapsed().as_micros() as u64;
        if let Some(rt) = ctx.runtime.as_ref() {
            rt.ensure_not_cancelled()?;
        }
        if let Some(mut payload) = chunk.take_packed_expand() {
            let direct = group_by_expressions.len() == 1
                && matches!(&group_by_expressions[0], Expression::Variable(name) if name == &payload.key_name)
                && aggregate_functions.len() == 1
                && matches!(aggregate_functions[0].0, AggregateFunction::Count)
                && aggregate_filters.iter().all(|filter| filter.is_none());
            if direct
                && accumulate_packed_keys(
                    &mut state.typed_group_count,
                    &state.group_map,
                    memory_tracker,
                    aggregate_functions.len() * ACCUMULATOR_OVERHEAD_BYTES,
                    &payload.keys,
                    &payload.weights,
                    chunk.multiplicity(),
                )
            {
                if let Some(rt) = ctx.runtime.as_ref() {
                    rt.columnar_stats().record_typed_group_hit();
                }
                continue;
            }
            let width = chunk.get_layout().len();
            let slot = chunk
                .get_layout()
                .slot_id(&payload.key_name)
                .unwrap_or(width.saturating_sub(1));
            let null = Value::Null(NullType::Null);
            let weights = std::mem::take(&mut payload.weights);
            let mut rows = Vec::with_capacity(payload.keys.len());
            for (index, key) in payload.keys.into_iter().enumerate() {
                let weight = weights.get(index).copied().unwrap_or(1);
                let mut row = vec![null.clone(); width];
                if slot < width {
                    row[slot] = key;
                }
                for _ in 0..weight {
                    rows.push(row.clone());
                }
            }
            chunk.rows = rows;
            chunk.typed_columns = None;
            chunk.selection = None;
        }
        // The typed group-count state consumes symbolic multiplicity as a
        // weight, so no row duplication is needed for the narrow shape. Only
        // the generic row loop expands it at the opaque boundary.
        let multiplicity = chunk.multiplicity();
        let typed_candidate = chunk.rows.is_empty() && chunk.typed_columns.is_some();
        let typed_consumed = typed_candidate
            && try_accumulate(
                &mut state.typed_group_count,
                &state.group_map,
                memory_tracker,
                aggregate_functions.len() * ACCUMULATOR_OVERHEAD_BYTES,
                aggregate_filters.iter().any(|f| f.is_some()),
                group_by_expressions,
                aggregate_functions,
                &mut chunk,
                multiplicity,
            );
        if typed_candidate {
            if let Some(rt) = ctx.runtime.as_ref() {
                let stats = rt.columnar_stats();
                if typed_consumed {
                    stats.record_typed_group_hit();
                } else {
                    stats.record_typed_group_fallback();
                }
            }
        }
        if typed_consumed {
            continue;
        }
        let _ = chunk.expand_multiplicity_in_place();
        deopt(&mut state.typed_group_count, &mut state.group_map);
        chunk.materialize_typed_rows();
        if col_names.is_empty() {
            col_names = chunk.col_names();
        }
        let visible = chunk.visible_indices();
        for idx in &visible {
            memory_tracker.try_reserve_row(&chunk.rows[*idx])?;
        }
        // Vectorized group-key evaluation is a fast path over the whole
        // chunk; a chunk it cannot handle falls back to the authoritative
        // per-row helper below rather than failing the query.
        let batch_keys: Option<Vec<Vec<Value>>> =
            if chunk.selection.is_none() && !chunk.rows.is_empty() {
                chunk.evaluate_expressions(group_by_expressions, None).ok()
            } else {
                None
            };
        let field_indices: Vec<Option<usize>> = aggregate_functions
            .iter()
            .map(|(func, args)| {
                let field = aggregate_arg_field_name(func, args);
                field.and_then(|f| col_names.iter().position(|c| c == &f))
            })
            .collect();
        for idx in visible {
            let row = &chunk.rows[idx];
            let mut group_key = Vec::new();
            if group_by_expressions.is_empty() {
                group_key.push(Value::Null(NullType::Null));
            } else {
                match &batch_keys {
                    Some(keys) => {
                        group_key = keys.iter().map(|c| c[idx].clone()).collect();
                    }
                    None => {
                        group_key = eval_group_key(row, &col_names, group_by_expressions);
                    }
                }
            }

            let group_accs = state.group_map.entry(group_key).or_insert_with(|| {
                aggregate_functions
                    .iter()
                    .filter_map(|(f, args)| AggregateAccumulator::for_function(f, args))
                    .collect()
            });

            for (i, (func, _args)) in aggregate_functions.iter().enumerate() {
                // FILTER excludes the row from this aggregate only; the
                // group itself still exists.
                if !super::shared::eval_aggregate_filter(&aggregate_filters[i], row, &col_names) {
                    continue;
                }
                if let Some(acc) = group_accs.get_mut(i) {
                    let value = match &field_indices[i] {
                        Some(j) => row
                            .get(*j)
                            .cloned()
                            .unwrap_or_else(|| Value::Null(NullType::Null)),
                        None => match func {
                            AggregateFunction::Count => Value::Int(1),
                            _ => Value::Null(NullType::Null),
                        },
                    };
                    acc.accumulate(&value);
                }
            }
        }
    }
    let loop_us = loop_started.elapsed().as_micros() as u64;
    let accumulate_us = loop_us.saturating_sub(input_wait_us);

    let finish_started = Instant::now();
    let direct_rows = if state.group_map.is_empty() {
        take_typed_partial_rows(&mut state.typed_group_count)
    } else {
        None
    };
    if let Some(rows) = direct_rows {
        state.result_batch.clear();
        state.emitted_offset = 0;
        for row in rows {
            state.result_batch.append_row(row);
        }
    } else {
        deopt(&mut state.typed_group_count, &mut state.group_map);

        let mut result_rows: Vec<Vec<Value>> = Vec::new();
        let num_group_keys = group_by_expressions.len();
        for (group_key, accs) in std::mem::take(&mut state.group_map) {
            let mut row = if num_group_keys == 0 {
                vec![]
            } else {
                group_key
            };
            for (i, _func) in aggregate_functions.iter().enumerate() {
                if let Some(acc) = accs.get(i) {
                    row.push(accumulator_to_value(acc));
                } else {
                    row.push(Value::Null(NullType::Null));
                }
            }
            result_rows.push(row);
        }

        state.result_batch.clear();
        state.emitted_offset = 0;
        for row in result_rows {
            state.result_batch.append_row(row);
        }
    }

    let finish_us = finish_started.elapsed().as_micros() as u64;
    let emit_started = Instant::now();
    let result = if state.result_batch.is_empty() {
        Ok(None)
    } else {
        Ok(Some(emit_batch_slice(
            &state.result_batch,
            &mut state.emitted_offset,
            ctx,
        )))
    };
    let emit_us = emit_started.elapsed().as_micros() as u64;
    if let Some(rt) = ctx.runtime.as_ref() {
        rt.columnar_stats().record_aggregate_phases(
            accumulate_us,
            input_wait_us,
            finish_us,
            emit_us,
        );
    }
    result
}

pub(crate) fn close_partial_aggregate(state: &mut Option<PartialAggregateState>) {
    *state = None;
}
