use std::sync::Arc;

use crate::executor::streaming::chunk::{ColumnInfo, DataChunk, Schema};
use crate::executor::streaming::executor::StreamingExecutor;
use linkrs_core::error::QueryError;
use linkrs_core::Value;

use super::expand_dispatch::ColumnarOutcome;
use super::{
    expand_buffer, expand_columnar, expand_dispatch, expand_frontier, expand_row_path, expand_seeds,
};
use super::{ExpandCtx, GraphOperator, GraphOperatorKind};
use crate::executor::streaming::subquery::EvalEnv;

/// Snapshot the statement parameters and session variables from the
/// execution runtime, mirroring the env injection the unary filter
/// operator performs at open. Only the two value bundles travel into
/// the graph operator; subquery execution stays with the filter, so
/// mask compilation can resolve parameter conjuncts but never subquery
/// conjuncts.
fn eval_env_from_runtime(
    runtime: Option<&crate::executor::streaming::runtime::ExecutionRuntime>,
) -> EvalEnv {
    match runtime {
        Some(rt) => EvalEnv {
            params: rt.parameter_values(),
            session_variables: rt.session_variable_values(),
            ..EvalEnv::default()
        },
        None => EvalEnv::default(),
    }
}

pub(super) fn handle(
    op: &mut GraphOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let count_runtime = op.runtime.clone();
    let GraphOperatorKind::Expand {
        storage,
        space_name,
        dst_tag,
        src_tag,
        edge_types,
        direction,
        filter_expr,
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "expand::handle called for a non-expand graph source".to_string(),
        ));
    };
    let storage = &*storage;
    let space_name = &*space_name;
    let dst_tag = &*dst_tag;
    let src_tag = &*src_tag;
    let edge_types = &*edge_types;
    let direction = *direction;
    let filter_expr = &*filter_expr;
    let cancel_token = op.runtime.as_ref().map(|rt| rt.cancel_token());
    // One storage read guard serves the whole fragment: acquiring it per
    // chunk turns the shared lock word into cross-worker contention with no
    // snapshot benefit, since every chunk already reads at one timestamp.
    let reader_guard = storage.as_ref().map(|storage_lock| storage_lock.read());
    let mut ctx = ExpandCtx {
        space_name,
        dst_tag,
        src_tag,
        edge_types,
        direction,
        filter_expr,
        col_names_template: Vec::new(),
        cancel_token: cancel_token.clone(),
        path_semantic: None,
        edge_required_props: None,
        dst_required_props: None,
        closed_loop: false,
        skip_rows: false,
        emit_raw_ids: false,
        lightweight_source: false,
        include_empty_paths: false,
        ttl_active: None,
        dst_tag_cache: None,
        packed_key_name: None,
        packed_identity_type: None,
        topology_schema: None,
        handle_count_binding: None,
        runtime: count_runtime.clone(),
        eval_env: eval_env_from_runtime(count_runtime.as_deref()),
        shared_caches: Arc::clone(&op.shared_caches),
        endpoint_local: Default::default(),
        dst_tag_arc: None,
    };
    while let Some(chunk) = input.advance()? {
        if let Some(reader) = reader_guard.as_deref() {
            if let Some(output) = expand_dispatch::expand_on_chunk(
                chunk,
                Arc::clone(&op.output_layout),
                reader,
                Vec::new(),
                1,
                &mut ctx,
            )? {
                return Ok(Some(output));
            }
        } else {
            let mut new_cols: Vec<ColumnInfo> = chunk
                .schema
                .columns
                .iter()
                .map(|c| ColumnInfo {
                    name: c.name.clone(),
                    data_type: c.data_type.clone(),
                })
                .collect();
            new_cols.push(ColumnInfo {
                name: "_expand_edge".to_string(),
                data_type: "edge".to_string(),
            });
            new_cols.push(ColumnInfo {
                name: "_expand_dst".to_string(),
                data_type: "vertex".to_string(),
            });
            let schema = Arc::new(Schema::new(new_cols));
            let mut rows = expand_buffer::visible_rows(&chunk)
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>();
            for row in rows.iter_mut() {
                row.push(Value::Null(linkrs_core::NullType::Null));
                row.push(Value::Null(linkrs_core::NullType::Null));
            }
            let out_col_names = schema
                .columns
                .iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>();
            rows.retain(|row| expand_seeds::row_passes_filter(row, &out_col_names, filter_expr));
            if !rows.is_empty() {
                return Ok(Some(DataChunk::new_with_layout(
                    rows,
                    Arc::clone(&op.output_layout),
                )));
            }
        }
    }
    Ok(None)
}

pub(super) fn handle_all(
    op: &mut GraphOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let count_runtime = op.runtime.clone();
    let GraphOperatorKind::ExpandAll {
        storage,
        space_name,
        dst_tag,
        src_tag,
        edge_types,
        direction,
        filter_expr,
        col_names,
        src_vids,
        step_limit,
        step_limits,
        count_only,
        emit_raw_ids,
        lightweight_source,
        path_semantic,
        edge_required_props,
        dst_required_props,
        packed_key_name,
        packed_identity_type,
        closed_loop,
        skip_rows,
        include_empty_paths,
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "expand::handle_all called for a non-expand-all graph source".to_string(),
        ));
    };
    let storage = &*storage;
    let space_name = &*space_name;
    let dst_tag = &*dst_tag;
    let src_tag = &*src_tag;
    let edge_types = &*edge_types;
    let direction = *direction;
    let filter_expr = &*filter_expr;
    let col_names = col_names.clone();
    let src_vids = src_vids.clone();
    let step_limit = *step_limit;
    let step_limits = step_limits.clone();
    let count_only = *count_only;
    let emit_raw_ids = *emit_raw_ids;
    let lightweight_source = *lightweight_source;
    let path_semantic = path_semantic.clone();
    let edge_required_props = edge_required_props.clone();
    let dst_required_props = dst_required_props.clone();
    let packed_key_name = packed_key_name.clone();
    let packed_identity_type = packed_identity_type.clone();
    let closed_loop = *closed_loop;
    let include_empty_paths = *include_empty_paths;
    let mut skip_rows = *skip_rows;
    if skip_rows && !crate::executor::streaming::chunk::use_columnar_path(&op.runtime) {
        skip_rows = false;
    }

    // The raw-id fast path (`emit_raw_ids`) is handled inside
    // `expand_single_step`; it is not a reason to fall back to the generic
    // runtime path. Only a real filter, literal seed ids or a path semantic
    // require the generic walk.
    let filter_columnar_ok = filter_expr.as_ref().is_some_and(|expr| {
        expand_seeds::filter_references_known_vars(expr, &op.output_layout.names())
    });
    let filter_absent_or_true = filter_expr.is_none()
        || matches!(
            filter_expr,
            Some(linkrs_core::types::expr::Expression::Literal(Value::Bool(true)))
        );
    let use_fast_path = step_limit == 1
        && step_limits.is_none()
        && (filter_expr.is_none() || filter_columnar_ok)
        && src_vids.is_empty()
        && path_semantic.is_none();

    let cancel_token = op.runtime.as_ref().map(|rt| rt.cancel_token());
    // One storage read guard serves the whole fragment (same rationale as
    // `handle` above): per-chunk acquisition only adds lock-word contention.
    let reader_guard = storage.as_ref().map(|storage_lock| storage_lock.read());
    let mut ctx = ExpandCtx {
        space_name,
        dst_tag,
        src_tag,
        edge_types,
        direction,
        filter_expr,
        col_names_template: col_names.clone(),
        cancel_token: cancel_token.clone(),
        path_semantic: path_semantic.clone(),
        edge_required_props: edge_required_props.clone(),
        dst_required_props: dst_required_props.clone(),
        closed_loop,
        skip_rows,
        emit_raw_ids,
        lightweight_source,
        include_empty_paths,
        ttl_active: None,
        dst_tag_cache: None,
        packed_key_name: packed_key_name.clone(),
        packed_identity_type: packed_identity_type.clone(),
        topology_schema: None,
        handle_count_binding: None,
        runtime: count_runtime.clone(),
        eval_env: eval_env_from_runtime(count_runtime.as_deref()),
        shared_caches: Arc::clone(&op.shared_caches),
        endpoint_local: Default::default(),
        dst_tag_arc: None,
    };
    if filter_columnar_ok {
        ctx.skip_rows = false;
    }
    let mut count_total: i64 = 0;
    while let Some(chunk) = input.advance()? {
        if let Some(reader) = reader_guard.as_deref() {
            // The degree-batch count path ignores per-path repeat rules,
            // so it only applies when no semantic constrains the walk. A
            // count-only plan with property demands is a contract error:
            // attribute counts observe nullability, not edge degrees.
            if count_only
                && filter_absent_or_true
                && matches!(
                    path_semantic,
                    None | Some(crate::parser::ast::pattern::PathSemantic::Walk)
                )
            {
                let edge_empty = matches!(edge_required_props.as_ref(), Some(v) if v.is_empty());
                let dst_empty = matches!(dst_required_props.as_ref(), Some(v) if v.is_empty());
                if !edge_empty || !dst_empty {
                    return Err(linkrs_core::error::QueryError::execution(
                        "count-only expand with property demands violates the plan contract"
                            .to_string(),
                    ));
                }
                // Count-only expansion is blocking: every input chunk
                // contributes walks, so the operator drains the whole input
                // and emits one total row. Returning after the first
                // non-empty chunk would report only that chunk's walks.
                let count = expand_frontier::expand_count_only(
                    chunk,
                    reader,
                    src_vids.clone(),
                    step_limits.as_deref(),
                    &mut ctx,
                )?;
                count_total += count;
                continue;
            }

            let step_started = std::time::Instant::now();
            let expand_result = if let Some(limits) = step_limits.clone() {
                let var_eligible = !limits.is_empty()
                    && src_vids.is_empty()
                    && (filter_expr.is_none() || filter_columnar_ok)
                    && matches!(
                        path_semantic,
                        None | Some(crate::parser::ast::pattern::PathSemantic::Walk)
                    )
                    && closed_loop
                    && ctx.resolved_dst_tag(reader).is_some();
                if var_eligible {
                    match expand_frontier::expand_variable_frontier(
                        &chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        &limits,
                        &mut ctx,
                    )? {
                        ColumnarOutcome::Produced(out) => {
                            expand_seeds::retain_filter_passing(out, &op.output_layout, filter_expr)
                        }
                        ColumnarOutcome::Empty => None,
                        ColumnarOutcome::Declined => expand_frontier::expand_variable_row_union(
                            chunk,
                            Arc::clone(&op.output_layout),
                            reader,
                            src_vids.clone(),
                            &limits,
                            &mut ctx,
                        )?,
                    }
                } else {
                    expand_frontier::expand_variable_row_union(
                        chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        &limits,
                        &mut ctx,
                    )?
                }
            } else if !use_fast_path && step_limit > 1 {
                let multi_eligible = src_vids.is_empty()
                    && (filter_expr.is_none() || filter_columnar_ok)
                    && matches!(
                        path_semantic,
                        None | Some(crate::parser::ast::pattern::PathSemantic::Walk)
                    )
                    && closed_loop
                    && ctx.resolved_dst_tag(reader).is_some();
                if multi_eligible {
                    match expand_frontier::expand_multi_hop_frontier(
                        &chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        step_limit,
                        &mut ctx,
                    )? {
                        ColumnarOutcome::Produced(out) => {
                            expand_seeds::retain_filter_passing(out, &op.output_layout, filter_expr)
                        }
                        ColumnarOutcome::Empty => None,
                        ColumnarOutcome::Declined => expand_dispatch::expand_on_chunk(
                            chunk,
                            Arc::clone(&op.output_layout),
                            reader,
                            src_vids.clone(),
                            step_limit,
                            &mut ctx,
                        )?,
                    }
                } else {
                    expand_dispatch::expand_on_chunk(
                        chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        step_limit,
                        &mut ctx,
                    )?
                }
            } else if use_fast_path {
                if !emit_raw_ids && closed_loop && ctx.resolved_dst_tag(reader).is_some() {
                    match expand_columnar::expand_single_step_columnar(
                        &chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        &mut ctx,
                    )? {
                        ColumnarOutcome::Produced(out) => {
                            expand_seeds::retain_filter_passing(out, &op.output_layout, filter_expr)
                        }
                        ColumnarOutcome::Empty => None,
                        ColumnarOutcome::Declined => {
                            if filter_expr.is_some() {
                                expand_dispatch::expand_on_chunk(
                                    chunk,
                                    Arc::clone(&op.output_layout),
                                    reader,
                                    src_vids.clone(),
                                    step_limit,
                                    &mut ctx,
                                )?
                            } else {
                                expand_row_path::expand_single_step(
                                    chunk,
                                    Arc::clone(&op.output_layout),
                                    reader,
                                    src_vids.clone(),
                                    &mut ctx,
                                )?
                            }
                        }
                    }
                } else if filter_expr.is_some() {
                    expand_dispatch::expand_on_chunk(
                        chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        step_limit,
                        &mut ctx,
                    )?
                } else {
                    expand_row_path::expand_single_step(
                        chunk,
                        Arc::clone(&op.output_layout),
                        reader,
                        src_vids.clone(),
                        &mut ctx,
                    )?
                }
            } else {
                expand_dispatch::expand_on_chunk(
                    chunk,
                    Arc::clone(&op.output_layout),
                    reader,
                    src_vids.clone(),
                    step_limit,
                    &mut ctx,
                )?
            };
            if let Some(runtime) = &count_runtime {
                runtime
                    .columnar_stats()
                    .record_expand_step_us(step_started.elapsed().as_micros() as u64);
            }
            if let Some(output) = expand_result {
                return Ok(Some(output));
            }
        } else {
            let mut new_cols: Vec<ColumnInfo> = chunk
                .schema
                .columns
                .iter()
                .map(|c| ColumnInfo {
                    name: c.name.clone(),
                    data_type: c.data_type.clone(),
                })
                .collect();
            new_cols.push(ColumnInfo {
                name: "_expand_edge".to_string(),
                data_type: "edge".to_string(),
            });
            new_cols.push(ColumnInfo {
                name: "_expand_dst".to_string(),
                data_type: "vertex".to_string(),
            });
            let _schema = Arc::new(Schema::new(new_cols));
            let mut rows = expand_buffer::visible_rows(&chunk)
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>();
            for row in rows.iter_mut() {
                row.push(Value::Null(linkrs_core::NullType::Null));
                row.push(Value::Null(linkrs_core::NullType::Null));
            }
            if !rows.is_empty() {
                return Ok(Some(DataChunk::new_with_layout(
                    rows,
                    Arc::clone(&op.output_layout),
                )));
            }
        }
    }
    // Count-only expansion drained the whole input; publish the total once.
    if count_total > 0 {
        let out_row = vec![Value::BigInt(count_total)];
        return Ok(Some(DataChunk::new_with_layout(
            vec![out_row],
            Arc::clone(&op.output_layout),
        )));
    }
    Ok(None)
}
