//! Query execution handlers including streaming.

use std::collections::HashMap;

use tonic::{Request, Response, Status};

use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};

use super::convert::{proto_value_to_core, value_to_proto_value};
use super::error::parse_session_id;
use super::proto::*;
use super::service::{ExecuteQueryStreamStream, LinkrsService};

/// Records one streamed gRPC query when it ends.
///
/// The engine cannot profile a streamed execution: the caller materializes
/// nothing, so the transport owns the wall clock and the delivered row count.
/// A guard keeps the "exactly one record" invariant on every early return,
/// including client disconnects and mid-stream errors.
struct StreamQueryRecord {
    stats: std::sync::Arc<linkrs_metrics::StatsManager>,
    session_id: i64,
    query: String,
    trace_id: String,
    started: std::time::Instant,
    rows: std::sync::atomic::AtomicUsize,
    error: parking_lot::Mutex<Option<String>>,
}

impl StreamQueryRecord {
    fn new(
        stats: std::sync::Arc<linkrs_metrics::StatsManager>,
        session_id: i64,
        query: String,
    ) -> Self {
        Self {
            stats,
            session_id,
            query,
            trace_id: uuid::Uuid::new_v4().to_string(),
            started: std::time::Instant::now(),
            rows: std::sync::atomic::AtomicUsize::new(0),
            error: parking_lot::Mutex::new(None),
        }
    }

    fn add_rows(&self, rows: usize) {
        self.rows
            .fetch_add(rows, std::sync::atomic::Ordering::Relaxed);
    }

    fn set_error(&self, message: impl Into<String>) {
        *self.error.lock() = Some(message.into());
    }
}

impl Drop for StreamQueryRecord {
    fn drop(&mut self) {
        let error = self.error.lock().clone();
        crate::observability::query_record::record_query_outcome(
            &self.stats,
            crate::observability::query_record::QueryOutcome {
                session_id: self.session_id,
                query_text: &self.query,
                trace_id: &self.trace_id,
                elapsed_us: self
                    .started
                    .elapsed()
                    .as_micros()
                    .min(u64::MAX as u128) as u64,
                rows: self.rows.load(std::sync::atomic::Ordering::Relaxed),
                error: error.as_deref(),
            },
        );
    }
}

impl<
        S: StorageClient
            + StorageSchemaContextOps
            + StorageSyncContextOps
            + StorageOperationContextOps
            + Clone
            + Send
            + Sync
            + 'static,
    > LinkrsService<S>
{
    pub(crate) async fn handle_execute_query(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<ExecuteQueryResponse>, Status> {
        let req = request.into_inner();
        if req.query.trim().is_empty() {
            return Err(Status::invalid_argument("query must not be empty"));
        }
        let session_id = match req.session_id {
            Some(raw) => parse_session_id(&raw)?,
            None => return Err(Status::unauthenticated("session_id is required")),
        };
        let parameters = req.parameters.map(|p| {
            p.params
                .into_iter()
                .map(|(k, v)| (k, proto_value_to_core(v)))
                .collect::<HashMap<String, linkrs_core::Value>>()
        });
        let graph_service = self.app_state.server.get_graph_service();
        match graph_service
            .execute_with_params(session_id, &req.query, parameters, None)
            .await
        {
            Ok(result) => {
                let store = self.app_state.server.config_store();
                let config_path = self.app_state.server.get_config_path();
                match crate::http::handlers::config::resolve_query_config_intent(
                    result,
                    &store,
                    config_path.as_deref(),
                ) {
                    Ok(resolved) => {
                        let (query_result, metadata) = query_result_to_proto(&resolved);
                        Ok(Response::new(ExecuteQueryResponse {
                            success: true,
                            result: query_result,
                            error: String::new(),
                            metadata,
                        }))
                    }
                    Err(e) => Ok(Response::new(ExecuteQueryResponse {
                        success: false,
                        result: None,
                        error: e,
                        metadata: None,
                    })),
                }
            }
            Err(e) if e.message().contains("Invalid session ID") => {
                Err(Status::unauthenticated(e.to_string()))
            }
            Err(e) => Ok(Response::new(ExecuteQueryResponse {
                success: false,
                result: None,
                error: e.to_string(),
                metadata: None,
            })),
        }
    }

    pub(crate) async fn handle_validate_query(
        &self,
        request: Request<ValidateQueryRequest>,
    ) -> Result<Response<ValidateQueryResponse>, Status> {
        let inner = request.into_inner();
        let session_id = inner.session_id.parse::<i64>().unwrap_or(0);
        match crate::http::handlers::query::validate_gql(&inner.query) {
            Ok(parameter_names) => {
                let (estimated_rows, has_estimate) = if !inner.need_estimate
                    || crate::graph_service::GraphService::<S>::is_command_like(&inner.query)
                {
                    (0, false)
                } else {
                    match self
                        .app_state
                        .server
                        .get_graph_service()
                        .estimate_rows(session_id, &inner.query)
                        .await
                    {
                        Some(rows) => (rows, true),
                        None => (0, false),
                    }
                };
                Ok(Response::new(ValidateQueryResponse {
                    valid: true,
                    error: String::new(),
                    parameter_names,
                    estimated_rows,
                    has_estimate,
                }))
            }
            Err(e) => Ok(Response::new(ValidateQueryResponse {
                valid: false,
                error: e,
                parameter_names: vec![],
                estimated_rows: 0,
                has_estimate: false,
            })),
        }
    }

    pub(crate) async fn handle_explain_query(
        &self,
        request: Request<ExplainQueryRequest>,
    ) -> Result<Response<ExplainQueryResponse>, Status> {
        let req = request.into_inner();
        if req.query.trim().is_empty() {
            return Err(Status::invalid_argument("query must not be empty"));
        }
        let session_id = match req.session_id.filter(|s| !s.is_empty()) {
            Some(raw) => parse_session_id(&raw)?,
            None => return Err(Status::unauthenticated("session_id is required")),
        };
        let wire = linkrs_wire::query::ExplainRequest {
            query: req.query,
            session_id,
            parameters: std::collections::HashMap::new(),
            session_variables: std::collections::HashMap::new(),
        };
        match crate::http::handlers::query::explain(
            axum::extract::State(self.app_state.clone()),
            axum::Json(wire),
        )
        .await
        {
            Ok(axum::Json(resp)) => {
                if resp.success {
                    Ok(Response::new(ExplainQueryResponse {
                        success: true,
                        plan_json: serde_json::to_string(&resp)
                            .unwrap_or_else(|_| "{}".to_string()),
                        error: String::new(),
                    }))
                } else {
                    let message = resp
                        .error
                        .map(|e| e.message)
                        .unwrap_or_else(|| "explain failed".to_string());
                    Ok(Response::new(ExplainQueryResponse {
                        success: false,
                        plan_json: String::new(),
                        error: message,
                    }))
                }
            }
            Err(e) => Err(http_error_to_status(e)),
        }
    }

    pub(crate) async fn handle_execute_query_stream(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<ExecuteQueryStreamStream>, Status> {
        let inner = request.into_inner();
        let session_id: i64 = inner.session_id.unwrap_or_default().parse().unwrap_or(0);
        let query = inner.query;

        let graph_service = self.app_state.server.get_graph_service();
        let stream_record = std::sync::Arc::new(StreamQueryRecord::new(
            self.app_state.server.get_stats_manager().clone(),
            session_id,
            query.clone(),
        ));

        let stream_result = match graph_service.execute_stream(session_id, &query).await {
            Ok(stream) => stream,
            Err(error) => {
                stream_record.set_error(error.to_string());
                return Err(Status::internal(error.to_string()));
            }
        };

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<StreamResponse, Status>>(16);

        let schema_sent: std::sync::Arc<std::sync::atomic::AtomicBool> =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        if let Some(cols) = stream_result.column_names() {
            let msg = super::proto::StreamResponse {
                payload: Some(super::proto::stream_response::Payload::Schema(
                    super::proto::SchemaMessage { column_names: cols },
                )),
            };
            if tx.blocking_send(Ok(msg)).is_err() {
                stream_record.set_error("client disconnected");
                return Ok(Response::new(
                    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
                        as ExecuteQueryStreamStream,
                ));
            }
            schema_sent.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        let schema_sent_clone = schema_sent.clone();

        tokio::spawn(async move {
            let tx_pull = tx.clone();

            let pull_handle = tokio::task::spawn_blocking(move || loop {
                match stream_result.next_chunk() {
                    Ok(Some(chunk)) => {
                        if !schema_sent_clone.load(std::sync::atomic::Ordering::Relaxed) {
                            let cols = chunk.col_names();
                            let schema_msg = super::proto::StreamResponse {
                                payload: Some(super::proto::stream_response::Payload::Schema(
                                    super::proto::SchemaMessage { column_names: cols },
                                )),
                            };
                            if tx_pull.blocking_send(Ok(schema_msg)).is_err() {
                                stream_record.set_error("client disconnected");
                                stream_result.cancel();
                                return;
                            }
                            schema_sent_clone.store(true, std::sync::atomic::Ordering::Relaxed);
                        }

                        let column_names = chunk.col_names();

                        let proto_chunk_rows = chunk.rows.len();
                        let proto_rows: Vec<super::proto::Row> = chunk
                            .rows
                            .into_iter()
                            .map(|row| {
                                let values: Vec<super::proto::Value> =
                                    row.into_iter().map(value_to_proto_value).collect();
                                super::proto::Row { values }
                            })
                            .collect();

                        let proto_chunk = super::proto::StreamResponse {
                            payload: Some(super::proto::stream_response::Payload::Data(
                                super::proto::QueryResultChunk {
                                    rows: proto_rows,
                                    is_last: false,
                                    column_names,
                                },
                            )),
                        };

                        stream_record.add_rows(proto_chunk_rows);
                        if tx_pull.blocking_send(Ok(proto_chunk)).is_err() {
                            stream_record.set_error("client disconnected");
                            stream_result.cancel();
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx_pull.blocking_send(Ok(super::proto::StreamResponse {
                            payload: Some(super::proto::stream_response::Payload::Data(
                                super::proto::QueryResultChunk {
                                    rows: vec![],
                                    is_last: true,
                                    column_names: vec![],
                                },
                            )),
                        }));
                        return;
                    }
                    Err(e) => {
                        stream_record.set_error(e.to_string());
                        let _ = tx_pull.blocking_send(Err(Status::internal(e.to_string())));
                        return;
                    }
                }
            });

            let _ = pull_handle.await;
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(stream) as ExecuteQueryStreamStream))
    }
}

impl<
        S: StorageClient
            + StorageSchemaContextOps
            + StorageSyncContextOps
            + StorageOperationContextOps
            + crate::storage::AutoCommitBatchOps
            + Clone
            + Send
            + Sync
            + 'static,
    > LinkrsService<S>
{
    pub(crate) async fn handle_execute_batch_query(
        &self,
        request: Request<ExecuteBatchQueryRequest>,
    ) -> Result<Response<ExecuteBatchQueryResponse>, Status> {
        let req = request.into_inner();
        if req.statements.is_empty() {
            return Err(Status::invalid_argument("statements must not be empty"));
        }
        let session_id = match req.session_id.filter(|s| !s.is_empty()) {
            Some(raw) => parse_session_id(&raw)?,
            None => return Err(Status::unauthenticated("session_id is required")),
        };
        let graph_service = self.app_state.server.get_graph_service();
        let outcomes = graph_service
            .execute_batch(session_id, &req.statements, None, None)
            .await;
        let mut entries = Vec::with_capacity(outcomes.len());
        let mut success = true;
        for outcome in outcomes {
            match outcome {
                Ok(result) => entries.push(serde_json::json!({
                    "success": true,
                    "rows_returned": result.rows().len(),
                })),
                Err(e) => {
                    success = false;
                    entries.push(serde_json::json!({
                        "success": false,
                        "error": e.to_string(),
                    }));
                }
            }
        }
        Ok(Response::new(ExecuteBatchQueryResponse {
            success,
            results_json: serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string()),
            error: String::new(),
        }))
    }

    pub(crate) async fn handle_list_queries(
        &self,
        _request: Request<ListQueriesRequest>,
    ) -> Result<Response<ListQueriesResponse>, Status> {
        let graph_service = self.app_state.server.get_graph_service();
        match graph_service.serve_show_queries() {
            Ok(result) => {
                let columns = result.columns().to_vec();
                let rows: Vec<Vec<String>> = result
                    .rows()
                    .iter()
                    .map(|row| row.iter().map(|v| format!("{v:?}")).collect())
                    .collect();
                let payload = serde_json::json!({
                    "columns": columns,
                    "queries": rows,
                });
                Ok(Response::new(ListQueriesResponse {
                    success: true,
                    queries_json: payload.to_string(),
                    error: String::new(),
                }))
            }
            Err(e) => Ok(Response::new(ListQueriesResponse {
                success: false,
                queries_json: String::new(),
                error: e.to_string(),
            })),
        }
    }

    pub(crate) async fn handle_kill_query(
        &self,
        request: Request<KillQueryRequest>,
    ) -> Result<Response<KillQueryResponse>, Status> {
        let req = request.into_inner();
        let graph_service = self.app_state.server.get_graph_service();
        match graph_service.serve_kill_query(req.session_id, req.query_id) {
            Ok(_) => Ok(Response::new(KillQueryResponse {
                success: true,
                session_id: req.session_id,
                query_id: req.query_id,
                status: "killed".to_string(),
                error: String::new(),
            })),
            Err(e) => {
                let message = e.to_string();
                if message.contains("does not exist") {
                    return Err(Status::not_found(message));
                }
                Ok(Response::new(KillQueryResponse {
                    success: false,
                    session_id: req.session_id,
                    query_id: req.query_id,
                    status: String::new(),
                    error: message,
                }))
            }
        }
    }
}

fn http_error_to_status(error: crate::http::error::HttpError) -> Status {
    use crate::http::error::HttpError;
    match error {
        HttpError::BadRequest(message) => Status::invalid_argument(message),
        HttpError::NotFound(message) => Status::not_found(message),
        HttpError::Conflict(message) => Status::already_exists(message),
        HttpError::Unauthorized(message) => Status::unauthenticated(message),
        HttpError::Forbidden(message) => Status::permission_denied(message),
        HttpError::InternalError(message) => Status::internal(message),
    }
}

/// Render a core `QueryResult` into the proto result/metadata pair.
///
/// Rows come from the engine `ExecutionResult` unchanged (column order
/// preserved); non-dataset results yield empty columns and rows.
pub(crate) fn query_result_to_proto(
    result: &linkrs_api::api_core::QueryResult,
) -> (
    Option<super::proto::QueryResult>,
    Option<super::proto::ExecutionMetadata>,
) {
    use std::collections::HashMap;
    let rows: Vec<super::proto::Row> = result
        .rows()
        .iter()
        .map(|row| super::proto::Row {
            values: row.iter().cloned().map(value_to_proto_value).collect(),
        })
        .collect();
    let query_result = super::proto::QueryResult {
        column_names: result.columns().to_vec(),
        rows,
        plan_descriptions: HashMap::new(),
    };
    let metadata = super::proto::ExecutionMetadata {
        rows_returned: result.rows().len() as u64,
        execution_time_ms: result.metadata.execution_time_ms,
        rows_scanned: result.metadata.rows_scanned,
        custom_stats: HashMap::new(),
    };
    (Some(query_result), Some(metadata))
}
