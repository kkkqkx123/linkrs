use super::*;

/// Accumulation bound shared with the insert sinks: rows pile up across
/// input chunks and land through one storage batch call, so a statement
/// pays one commit per flush instead of one per row.
const DELETE_BATCH_LIMIT: usize = 65_536;

fn flush_edge_delete_batch(
    writer: &mut dyn QueryStorage,
    space_name: &str,
    batch: &mut Vec<linkrs_core::EdgeDeleteKey>,
) -> Result<u64, QueryError> {
    if batch.is_empty() {
        return Ok(0);
    }
    let drained = std::mem::take(batch);
    let deleted = StorageWriter::batch_delete_edges(writer, space_name, &drained)
        .map_err(|e| QueryError::execution(e.to_string()))?;
    Ok(deleted as u64)
}

fn flush_vertex_delete_batches(
    writer: &mut dyn QueryStorage,
    space_name: &str,
    batches: &mut HashMap<String, Vec<VertexId>>,
) -> Result<u64, QueryError> {
    let mut deleted = 0u64;
    for (tag, ids) in batches.iter_mut() {
        if ids.is_empty() {
            continue;
        }
        let drained = std::mem::take(ids);
        deleted += StorageWriter::batch_delete_vertices_with_edges(
            writer,
            space_name,
            tag,
            &drained,
        )
        .map_err(|e| QueryError::execution(e.to_string()))? as u64;
    }
    batches.clear();
    Ok(deleted)
}

fn pending_vertex_deletes(batches: &HashMap<String, Vec<VertexId>>) -> usize {
    batches.values().map(Vec::len).sum()
}

pub(super) fn handle_delete_vertices(
    op: &mut SinkOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let SinkOperatorKind::DeleteVertices {
        storage,
        space_name,
        tag,
        vertex_id_col,
        cascade,
        rows_deleted,
        summary_returned,
        ..
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "delete::handle_delete_vertices called for a non-delete-vertices sink".to_string(),
        ));
    };
    if *summary_returned {
        return Ok(None);
    }

    // Cascade deletes accumulate per tag and land through the storage
    // batch entrance (one timestamp for the whole cascade). Plain
    // deletes keep the per-row path: no batch entrance exists for them.
    let mut batches: HashMap<String, Vec<VertexId>> = HashMap::new();
    while let Some(mut chunk) = input.advance()? {
        chunk.normalize_for_opaque("Sink");
        if *cascade {
            if let Some(storage_lock) = storage {
                let mut writer = storage_lock.write();
                let layout = chunk.get_layout();
                for row in &chunk.rows {
                    let context = ValueRowContext::new(row.clone(), layout.clone());
                    let Some(vid_val) = context.get_variable(vertex_id_col) else {
                        continue;
                    };
                    if matches!(vid_val, Value::Null(_)) {
                        continue;
                    }
                    let vid = VertexId::try_from(&vid_val).map_err(|e| {
                        QueryError::execution(format!("Invalid vertex id: {}", e))
                    })?;
                    batches.entry(tag.clone()).or_default().push(vid);
                    if pending_vertex_deletes(&batches) >= DELETE_BATCH_LIMIT {
                        *rows_deleted +=
                            flush_vertex_delete_batches(&mut *writer, space_name, &mut batches)?;
                    }
                }
            } else {
                *rows_deleted += chunk.rows.len() as u64;
            }
            continue;
        }
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            let layout = chunk.get_layout();

            for row in &chunk.rows {
                let context = ValueRowContext::new(row.clone(), layout.clone());
                if let Some(vid_val) = context.get_variable(vertex_id_col) {
                    if matches!(vid_val, Value::Null(_)) {
                        continue;
                    }
                    let vid = VertexId::try_from(&vid_val)
                        .map_err(|e| QueryError::execution(format!("Invalid vertex id: {}", e)))?;
                    StorageWriter::delete_vertex(&mut *writer, space_name, tag, &vid)
                        .map_err(|e| QueryError::execution(e.to_string()))?;
                    *rows_deleted += 1;
                }
            }
        } else {
            *rows_deleted += chunk.rows.len() as u64;
        }
    }

    if *cascade && pending_vertex_deletes(&batches) > 0 {
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            *rows_deleted += flush_vertex_delete_batches(&mut *writer, space_name, &mut batches)?;
        }
    }

    *summary_returned = true;
    Ok(Some(make_modify_result(
        Arc::clone(&op.output_layout),
        "delete_vertices",
        *rows_deleted,
    )))
}

pub(super) fn handle_delete_edges(
    op: &mut SinkOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let SinkOperatorKind::DeleteEdges {
        storage,
        space_name,
        src_col,
        dst_col,
        rank_col,
        edge_type,
        rows_deleted,
        summary_returned,
        ..
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "delete::handle_delete_edges called for a non-delete-edges sink".to_string(),
        ));
    };
    if *summary_returned {
        return Ok(None);
    }

    delete_edges_batched(
        input,
        op.runtime.as_ref(),
        storage,
        space_name,
        src_col,
        dst_col,
        rank_col,
        edge_type,
        rows_deleted,
    )?;

    *summary_returned = true;
    Ok(Some(make_modify_result(
        Arc::clone(&op.output_layout),
        "delete_edges",
        *rows_deleted,
    )))
}

pub(super) fn handle_pipe_delete_edges(
    op: &mut SinkOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let SinkOperatorKind::PipeDeleteEdges {
        storage,
        space_name,
        src_col,
        dst_col,
        rank_col,
        edge_type,
        rows_deleted,
        summary_returned,
        ..
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "delete::handle_pipe_delete_edges called for a non-pipe-delete-edges sink".to_string(),
        ));
    };
    if *summary_returned {
        return Ok(None);
    }

    delete_edges_batched(
        input,
        op.runtime.as_ref(),
        storage,
        space_name,
        src_col,
        dst_col,
        rank_col,
        edge_type,
        rows_deleted,
    )?;

    *summary_returned = true;
    Ok(Some(make_modify_result(
        Arc::clone(&op.output_layout),
        "delete_edges",
        *rows_deleted,
    )))
}

/// Shared batched body for the plain and pipe edge-delete sinks: rows
/// accumulate into delete keys across chunks and flush through the
/// storage batch entrance at the shared bound and at statement end.
#[allow(clippy::too_many_arguments)]
fn delete_edges_batched(
    input: &mut StreamingExecutor,
    runtime: Option<&Arc<ExecutionRuntime>>,
    storage: &Option<Arc<RwLock<dyn QueryStorage>>>,
    space_name: &str,
    src_col: &str,
    dst_col: &str,
    rank_col: &str,
    edge_type: &str,
    rows_deleted: &mut u64,
) -> Result<(), QueryError> {
    let mut batch: Vec<linkrs_core::EdgeDeleteKey> = Vec::new();
    while let Some(mut chunk) = input.advance()? {
        chunk.normalize_for_opaque("Sink");
        if let Some(rt) = runtime {
            rt.ensure_not_cancelled()?;
        }
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            let layout = chunk.get_layout();
            for row in &chunk.rows {
                let context = ValueRowContext::new(row.clone(), layout.clone());
                let src_val = context
                    .get_variable(src_col)
                    .unwrap_or(Value::Null(linkrs_core::NullType::Null));
                let dst_val = context
                    .get_variable(dst_col)
                    .unwrap_or(Value::Null(linkrs_core::NullType::Null));
                if matches!(src_val, Value::Null(_)) || matches!(dst_val, Value::Null(_)) {
                    continue;
                }
                let (src, dst) = resolve_edge_endpoints(&src_val, &dst_val)
                    .ok_or_else(|| QueryError::execution("Invalid edge endpoint id".to_string()))?;
                let rank = resolve_edge_rank(&context, rank_col, &src_val, &dst_val)?;
                batch.push(linkrs_core::EdgeDeleteKey::new(
                    src,
                    dst,
                    edge_type.to_string(),
                    rank,
                ));
                if batch.len() >= DELETE_BATCH_LIMIT {
                    *rows_deleted += flush_edge_delete_batch(&mut *writer, space_name, &mut batch)?;
                }
            }
        } else {
            *rows_deleted += chunk.rows.len() as u64;
        }
    }
    if !batch.is_empty() {
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            *rows_deleted += flush_edge_delete_batch(&mut *writer, space_name, &mut batch)?;
        }
    }
    Ok(())
}

pub(super) fn handle_pipe_delete_vertices(
    op: &mut SinkOperator,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    let SinkOperatorKind::PipeDeleteVertices {
        storage,
        space_name,
        vertex_id_col,
        cascade,
        vertex_id_is_literal,
        rows_deleted,
        summary_returned,
        ..
    } = &mut op.kind
    else {
        return Err(QueryError::execution(
            "delete::handle_pipe_delete_vertices called for a non-pipe-delete-vertices sink"
                .to_string(),
        ));
    };
    if *summary_returned {
        return Ok(None);
    }
    if *vertex_id_is_literal {
        return Err(QueryError::execution(
            "Pipe DELETE VERTEX requires a vertex value with tag; bare id is illegal".to_string(),
        ));
    }

    // Cascade deletes accumulate per row-carried tag (the pipe form
    // tags each vertex value); plain deletes stay per-row.
    let mut batches: HashMap<String, Vec<VertexId>> = HashMap::new();
    while let Some(mut chunk) = input.advance()? {
        chunk.normalize_for_opaque("Sink");
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            let layout = chunk.get_layout();

            for row in &chunk.rows {
                let context = ValueRowContext::new(row.clone(), layout.clone());
                let Some(vid_val) = context.get_variable(vertex_id_col) else {
                    return Err(QueryError::execution(
                        "Pipe DELETE VERTEX requires a vertex value with tag; bare id is illegal"
                            .to_string(),
                    ));
                };
                if matches!(vid_val, Value::Null(_)) {
                    continue;
                }
                let (tag, vid) = match &vid_val {
                    Value::Vertex(vertex) => (vertex.tag.name.clone(), vertex.vid),
                    _ => {
                        return Err(QueryError::execution(
                            "Pipe DELETE VERTEX requires a vertex value with tag; bare id is illegal".to_string(),
                        ));
                    }
                };
                if *cascade {
                    batches.entry(tag).or_default().push(vid);
                    if pending_vertex_deletes(&batches) >= DELETE_BATCH_LIMIT {
                        *rows_deleted +=
                            flush_vertex_delete_batches(&mut *writer, space_name, &mut batches)?;
                    }
                } else {
                    StorageWriter::delete_vertex(&mut *writer, space_name, &tag, &vid)
                        .map_err(|e| QueryError::execution(e.to_string()))?;
                    *rows_deleted += 1;
                }
            }
        } else {
            *rows_deleted += chunk.rows.len() as u64;
        }
    }

    if *cascade && pending_vertex_deletes(&batches) > 0 {
        if let Some(storage_lock) = storage {
            let mut writer = storage_lock.write();
            *rows_deleted += flush_vertex_delete_batches(&mut *writer, space_name, &mut batches)?;
        }
    }

    *summary_returned = true;
    Ok(Some(make_modify_result(
        Arc::clone(&op.output_layout),
        "pipe_delete_vertices",
        *rows_deleted,
    )))
}
