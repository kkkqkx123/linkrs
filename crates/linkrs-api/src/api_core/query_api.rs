//! Query Execution API – Core Layer
//!
//! Provides transport layer independent query execution.
//!
//! The original single `query_api.rs` (≈802 lines) mixed the execution core
//! with ~20 `with_*` builder / configuration methods. The builders now live in
//! the sibling `query_api_builder` module (declared alongside this file in
//! `api_core.rs`); this file keeps the type, the constructor, the execution
//! core, the batch helpers, and the unit tests.

use crate::api_core::error::{CoreError, CoreResult};
use crate::api_core::types::{ExecutionMetadata, QueryRequest, QueryResult};
use linkrs_metrics::StatsManager;
use linkrs_query::executor::base::ExecutionResult;
use linkrs_query::executor::streaming::spill::SpillConfig;
use linkrs_query::executor::streaming::StreamingQueryResult;
use linkrs_query::{OptimizerEngine, QueryPipelineManager};
use linkrs_storage::{
    AutoCommitBatchOps, AutoCommitGroupOps, QueryStorage, StorageClient, StorageOperationContext,
};
use linkrs_transaction::TransactionExecution;
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Instant;

/// Universal Query API – Core Layer
pub struct QueryApi<S: StorageClient + 'static> {
    pub(crate) pipeline_manager: QueryPipelineManager<S>,
    pub(crate) max_memory_per_query: u64,
    pub(crate) spill_config: SpillConfig,
    /// Runtime admission gate for concurrent statements. `None` means the
    /// configured limit is disabled.
    pub(crate) query_limiter: Option<Arc<QueryConcurrencyLimiter>>,
}

/// Non-blocking concurrency admission for statements executed through one
/// [`QueryApi`].
///
/// The limit is enforced as admission control (reject when full) rather than
/// queueing: callers run on async transports and must not block a worker
/// thread waiting for a slot.
#[derive(Debug)]
pub(crate) struct QueryConcurrencyLimiter {
    limit: usize,
    in_flight: std::sync::atomic::AtomicUsize,
}

impl QueryConcurrencyLimiter {
    /// Build a limiter, or `None` when the configured limit disables gating.
    pub(crate) fn new(limit: usize) -> Option<Arc<Self>> {
        if limit == 0 || limit == usize::MAX {
            return None;
        }
        Some(Arc::new(Self {
            limit,
            in_flight: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    fn try_acquire(self: &Arc<Self>) -> Option<QueryConcurrencyPermit> {
        use std::sync::atomic::Ordering;
        let acquired = self
            .in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < self.limit).then_some(current + 1)
            })
            .is_ok();
        acquired.then(|| QueryConcurrencyPermit {
            limiter: Arc::clone(self),
        })
    }
}

/// RAII permit held for the lifetime of one statement.
pub(crate) struct QueryConcurrencyPermit {
    limiter: Arc<QueryConcurrencyLimiter>,
}

impl Drop for QueryConcurrencyPermit {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        let previous = self.limiter.in_flight.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "query concurrency permit underflow");
    }
}

impl<S: StorageClient + Clone + 'static> QueryApi<S> {
    /// Acquire one concurrency slot for a statement.
    ///
    /// `Ok(None)` means no gate is configured. The returned permit must live
    /// until the statement (or streaming handle) is finished.
    fn try_acquire_query_permit(&self) -> CoreResult<Option<QueryConcurrencyPermit>> {
        match &self.query_limiter {
            None => Ok(None),
            Some(limiter) => limiter.try_acquire().map(Some).ok_or_else(|| {
                CoreError::QueryExecutionFailed(format!(
                    "too many concurrent queries: limit {} reached",
                    limiter.limit
                ))
            }),
        }
    }

    /// Shared assembly core: every public constructor delegates here so the
    /// optimizer engine wiring cannot drift between constructors.
    pub(crate) fn pipeline_with_engine(
        storage: Arc<RwLock<S>>,
        stats_manager: Arc<StatsManager>,
        optimizer_engine: Arc<OptimizerEngine>,
    ) -> QueryPipelineManager<S> {
        let pipeline =
            QueryPipelineManager::with_optimizer(storage, stats_manager, optimizer_engine);
        // Query-side caches are optional accelerations: mirror their resident
        // bytes into the process watermark for every real API instance.
        pipeline.plan_cache().enable_memory_accounting();
        pipeline
            .optimizer_engine()
            .cte_cache_manager()
            .enable_memory_accounting();
        pipeline
    }

    /// Create a new QueryApi instance with external StatsManager
    pub fn new(storage: Arc<RwLock<S>>, stats_manager: Arc<StatsManager>) -> Self {
        let optimizer_engine = Arc::new(OptimizerEngine::default());
        Self {
            pipeline_manager: Self::pipeline_with_engine(storage, stats_manager, optimizer_engine),
            max_memory_per_query: 0,
            spill_config: SpillConfig::default(),
            query_limiter: None,
        }
    }

    /// Execute a query with an explicit transaction execution binding.
    ///
    /// The `execution` parameter carries the full transaction identity
    /// (ID, timestamps, mode, owner) from `TransactionManager`.
    /// This is the preferred entry point for all transactional DML.
    pub fn execute_with_execution(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        execution: &TransactionExecution,
    ) -> CoreResult<QueryResult> {
        let op_ctx = StorageOperationContext::transaction_with_timestamps(
            execution.transaction_id(),
            execution.read_timestamp(),
            execution.write_timestamp(),
            execution.read_only(),
            execution.auto_commit(),
        );
        let op_ctx = execution
            .mutation_recorder()
            .map_or(op_ctx.clone(), |recorder| {
                op_ctx.with_mutation_recorder(recorder)
            });
        let mut ctx = ctx;
        ctx.transaction_id = Some(execution.transaction_id());
        ctx.auto_commit = execution.auto_commit();
        ctx.isolation_level = Some(execution.isolation_level());
        self.execute_with_operation_context_and_storage(query, ctx, Some(op_ctx), None)
    }

    /// Execute a query with the given query request
    ///
    /// # Parameters
    /// `query`: The query statement
    /// - `ctx`: query request
    ///
    /// # Return
    /// Structured Search Results
    pub fn execute(&mut self, query: &str, ctx: QueryRequest) -> CoreResult<QueryResult> {
        self.execute_with_operation_context_and_storage(query, ctx, None, None)
    }

    pub fn execute_with_operation_storage(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        storage: S,
    ) -> CoreResult<QueryResult> {
        let operation_context = storage.operation_context().as_deref().cloned();
        self.execute_with_operation_context_and_storage(
            query,
            ctx,
            operation_context,
            Some(storage),
        )
    }

    fn finalize_caller_storage(storage: Option<&S>, committed: bool) -> CoreResult<()> {
        if let Some(storage) = storage {
            storage
                .finalize_operation(committed)
                .map_err(|error| CoreError::StorageError(error.to_string()))?;
        }
        Ok(())
    }

    fn execute_with_operation_context_and_storage(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        operation_context: Option<StorageOperationContext>,
        operation_storage: Option<S>,
    ) -> CoreResult<QueryResult> {
        // Admission control is held for the whole statement; the permit is
        // released on every return path.
        let _permit = self.try_acquire_query_permit()?;
        let start_time = Instant::now();
        let operation_finalizer = operation_storage.clone();

        // A request without an explicit transaction runs on the caller-bound
        // storage handle. When that handle is an auto-commit binding, the
        // storage protocol stages writes and requires the finalize step to
        // install them; the request flag alone must not skip it, otherwise
        // bare writes are staged and silently dropped.
        let bound_auto_commit = ctx.transaction_id.is_none()
            && operation_storage.as_ref().is_some_and(|storage| {
                storage
                    .operation_context()
                    .is_some_and(|context| context.auto_commit)
            });
        let auto_commit = ctx.auto_commit || bound_auto_commit;

        // Constructing a QueryRequestContext
        let mut request_context = linkrs_query::QueryRequestContext::new(query.to_string());
        request_context.query_id = ctx.query_id;
        request_context.transaction_id = ctx.transaction_id.or_else(|| {
            operation_context
                .as_ref()
                .and_then(|context| context.transaction_id)
        });
        request_context.auto_commit = auto_commit;
        request_context.parameters = ctx.parameters.clone().unwrap_or_default();
        request_context.session_variables = ctx.session_variables.clone().unwrap_or_default();
        request_context.parsed_statement = ctx.parsed_statement.clone();
        request_context.read_only = operation_context
            .as_ref()
            .is_some_and(|context| context.read_only);
        request_context.isolation_level = ctx.isolation_level;
        request_context.ryw_config = ctx.consistency.read_your_writes().copied();
        request_context.memory_budget_bytes = self.max_memory_per_query;
        request_context.spill_config = Some(self.spill_config.clone());
        request_context.operation_context = operation_context;
        request_context.operation_storage = operation_storage
            .map(|storage| Arc::new(RwLock::new(storage)) as Arc<RwLock<dyn QueryStorage>>);
        let rctx = Arc::new(request_context);

        // Build space info from request context if space_id is provided
        let space_info = ctx.space_id.map(|id| {
            let space_name = ctx.space_name.clone().unwrap_or_default();
            let mut space_info = linkrs_core::types::SpaceInfo::new(space_name);
            space_info.space_id = id;
            space_info
        });

        // Execute the query (using the new execute_query_with_request method).
        // The profiled variant reports stage timings so the API metadata
        // can split compile (parse/validate/plan/optimize) from execute.
        let (execution_result, profile) = match self
            .pipeline_manager
            .execute_query_with_request_scope_profiled(query, rctx, space_info, ctx.transaction_id)
        {
            Ok(result) => result,
            Err(error) => {
                if auto_commit {
                    Self::finalize_caller_storage(operation_finalizer.as_ref(), false)?;
                }
                return Err(CoreError::from(error));
            }
        };

        if auto_commit {
            Self::finalize_caller_storage(operation_finalizer.as_ref(), true)?;
        }

        // Wrap the engine execution result with API-layer metadata.
        let mut result = Self::attach_metadata(execution_result, &profile)?;
        result.metadata.execution_time_ms = start_time.elapsed().as_millis() as u64;

        Ok(result)
    }

    /// Execute a query with an explicit transaction execution binding (streaming).
    pub fn execute_stream_with_execution(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        execution: &TransactionExecution,
    ) -> CoreResult<StreamingQueryResult> {
        let op_ctx = StorageOperationContext::transaction_with_timestamps(
            execution.transaction_id(),
            execution.read_timestamp(),
            execution.write_timestamp(),
            execution.read_only(),
            execution.auto_commit(),
        );
        let op_ctx = execution
            .mutation_recorder()
            .map_or(op_ctx.clone(), |recorder| {
                op_ctx.with_mutation_recorder(recorder)
            });
        let mut ctx = ctx;
        ctx.transaction_id = Some(execution.transaction_id());
        ctx.auto_commit = execution.auto_commit();
        ctx.isolation_level = Some(execution.isolation_level());
        self.execute_stream_with_operation_context_and_storage(query, ctx, Some(op_ctx), None)
    }

    /// Execute a query and return a [`StreamingQueryResult`] for chunk-at-a-time consumption.
    ///
    /// Unlike [`execute`] which materialises the full result set, this method
    /// returns a thread-safe streaming handle that lets the caller pull chunks
    /// one at a time.  Useful for SSE / gRPC streaming endpoints.
    pub fn execute_stream(
        &mut self,
        query: &str,
        ctx: QueryRequest,
    ) -> CoreResult<StreamingQueryResult> {
        self.execute_stream_with_operation_context_and_storage(query, ctx, None, None)
    }

    pub fn execute_stream_with_operation_storage(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        storage: S,
    ) -> CoreResult<StreamingQueryResult> {
        let operation_context = storage.operation_context().as_deref().cloned();
        self.execute_stream_with_operation_context_and_storage(
            query,
            ctx,
            operation_context,
            Some(storage),
        )
    }

    fn execute_stream_with_operation_context_and_storage(
        &mut self,
        query: &str,
        ctx: QueryRequest,
        operation_context: Option<StorageOperationContext>,
        operation_storage: Option<S>,
    ) -> CoreResult<StreamingQueryResult> {
        // The streaming permit moves into the result and is released when the
        // last handle is dropped, after consumption or client disconnect.
        let permit = self.try_acquire_query_permit()?;
        // Same degenerate case as the materialized path: a bound auto-commit
        // handle without an explicit transaction still needs its finalizer.
        let operation_owned = operation_storage.is_some()
            && (ctx.auto_commit
                || ctx.transaction_id.is_none()
                    && operation_storage.as_ref().is_some_and(|storage| {
                        storage
                            .operation_context()
                            .is_some_and(|context| context.auto_commit)
                    }));
        let mut request_context = linkrs_query::QueryRequestContext::new(query.to_string());
        request_context.query_id = ctx.query_id;
        request_context.transaction_id = ctx.transaction_id.or_else(|| {
            operation_context
                .as_ref()
                .and_then(|context| context.transaction_id)
        });
        request_context.auto_commit = ctx.auto_commit;
        request_context.parameters = ctx.parameters.clone().unwrap_or_default();
        request_context.session_variables = ctx.session_variables.clone().unwrap_or_default();
        request_context.parsed_statement = ctx.parsed_statement.clone();
        request_context.read_only = operation_context
            .as_ref()
            .is_some_and(|context| context.read_only);
        request_context.isolation_level = ctx.isolation_level;
        request_context.ryw_config = ctx.consistency.read_your_writes().copied();
        request_context.memory_budget_bytes = self.max_memory_per_query;
        request_context.spill_config = Some(self.spill_config.clone());
        request_context.operation_context = operation_context;
        request_context.operation_storage = operation_storage
            .map(|storage| Arc::new(RwLock::new(storage)) as Arc<RwLock<dyn QueryStorage>>);
        let rctx = Arc::new(request_context);

        let space_info = ctx.space_id.map(|id| {
            let space_name = ctx.space_name.clone().unwrap_or_default();
            let mut space_info = linkrs_core::types::SpaceInfo::new(space_name);
            space_info.space_id = id;
            space_info
        });

        let result = self
            .pipeline_manager
            .execute_query_stream_with_request_scope(query, rctx, space_info, ctx.transaction_id)
            .map_err(CoreError::from)?;

        if operation_owned {
            if let Some(storage) = result.runtime().storage.clone() {
                let commit_storage = storage.clone();
                let abort_storage = storage;
                result.set_transaction_finalizer_with_result(
                    Box::new(move || {
                        commit_storage
                            .write()
                            .finalize_operation(true)
                            .map_err(|error| error.to_string())
                    }),
                    Box::new(move || {
                        abort_storage
                            .write()
                            .finalize_operation(false)
                            .map_err(|error| error.to_string())
                    }),
                );
            }
        }
        if let Some(permit) = permit {
            result.set_on_drop(Box::new(move || drop(permit)));
        }
        Ok(result)
    }

    /// Attach API-layer metadata to an engine execution result.
    ///
    /// The engine result is carried through unchanged (no row conversion):
    /// the API core layer adds only timing / count metadata. `ExecutionResult::Error`
    /// is surfaced as an internal error, all other variants pass through.
    /// Scanned rows stay zero here because the true scan volume is owned by
    /// executor statistics, not by the returned row count.
    ///
    /// The stage profile splits the Ladybug compiling/executing pair:
    /// parse, validate, plan, and optimize accumulate to `compile_time_ms`,
    /// the execute stage to `execute_time_ms`.
    fn attach_metadata(
        execution: ExecutionResult,
        profile: &linkrs_metrics::QueryProfile,
    ) -> CoreResult<QueryResult> {
        let rows_returned = match &execution {
            ExecutionResult::DataSet { data, .. } => data.row_count(),
            _ => 0,
        };
        let compile_us = profile
            .stages
            .parse_us
            .saturating_add(profile.stages.validate_us)
            .saturating_add(profile.stages.plan_us)
            .saturating_add(profile.stages.optimize_us)
            .saturating_add(profile.stages.statistics_us)
            .saturating_add(profile.stages.snapshot_us)
            .saturating_add(profile.stages.assemble_us)
            .saturating_add(profile.stages.binding_us)
            .saturating_add(profile.stages.context_us)
            .saturating_add(profile.stages.bind_us);
        match execution {
            ExecutionResult::Error(msg) => Err(CoreError::Internal(msg)),
            other => Ok(QueryResult::new(
                other,
                ExecutionMetadata {
                    execution_time_ms: 0,
                    compile_time_us: compile_us,
                    execute_time_us: profile.stages.execute_us,
                    rows_scanned: 0,
                    rows_returned: rows_returned as u64,
                    cache_hit: profile.stages.plan_cache_hit,
                    parse_us: profile.stages.parse_us,
                    plan_us: profile.stages.plan_us,
                    optimize_us: profile.stages.optimize_us,
                    statistics_us: profile.stages.statistics_us,
                    cache_probe_us: profile.stages.cache_probe_us,
                    snapshot_us: profile.stages.snapshot_us,
                    assemble_us: profile.stages.assemble_us,
                    binding_us: profile.stages.binding_us,
                    context_us: profile.stages.context_us,
                    bind_us: profile.stages.bind_us,
                    plan_cache_hit: profile.stages.plan_cache_hit,
                    compiled_plan_memo_hit: profile.stages.compiled_plan_memo_hit,
                    dml_plan_memo_hit: profile.stages.dml_plan_memo_hit,
                    trace_id: Some(profile.trace_id.clone()),
                },
            )),
        }
    }
}

impl<S> QueryApi<S>
where
    S: StorageClient + Clone + AutoCommitBatchOps + 'static,
{
    pub fn execute_batch(
        &mut self,
        queries: &[String],
        ctx: QueryRequest,
    ) -> Vec<Result<QueryResult, CoreError>> {
        let mut results = Vec::with_capacity(queries.len());
        let base_storage = match self.pipeline_manager.storage() {
            Some(storage) => storage,
            None => {
                for _ in queries {
                    results.push(Err(CoreError::Internal("No storage binding".to_string())));
                }
                return results;
            }
        };

        let window = match base_storage.read().begin_auto_commit_batch() {
            Ok(window) => window,
            Err(error) => {
                for _ in queries {
                    results.push(Err(CoreError::StorageError(error.to_string())));
                }
                return results;
            }
        };

        for query in queries {
            let stmt_storage = match base_storage.read().bind_auto_commit_statement(&window) {
                Ok(storage) => storage,
                Err(error) => {
                    results.push(Err(CoreError::StorageError(error.to_string())));
                    continue;
                }
            };
            let mut batch_ctx = ctx.clone();
            batch_ctx.auto_commit = true;
            batch_ctx.transaction_id = None;
            results.push(self.execute_with_operation_storage(query, batch_ctx, stmt_storage));
        }

        // The batch window carries no commit semantics of its own: every
        // statement already committed through its bound storage, and the
        // finalize step only releases the shared gate. Its outcome must not
        // change the per-statement results, so a failure here leaves the
        // vector untouched and preserves the one-result-per-statement shape.
        let _ = base_storage.read().finalize_auto_commit_batch(&window);
        results
    }

    pub fn dml_plan_memo_hits(&self) -> u64 {
        self.pipeline_manager.dml_plan_memo_hits()
    }

    /// Hits on the read-only compiled physical-plan memo.
    pub fn compiled_plan_memo_hits(&self) -> u64 {
        self.pipeline_manager.compiled_plan_memo_hits()
    }

    /// Checked-serve rejections on the compiled physical-plan memo.
    pub fn compiled_plan_memo_failure_count(&self) -> u64 {
        self.pipeline_manager.compiled_plan_memo_failure_count()
    }

    /// Checked-serve rejections on the DML pre-bind plan memo.
    pub fn dml_plan_memo_failure_count(&self) -> u64 {
        self.pipeline_manager.dml_plan_memo_failure_count()
    }

    pub fn dml_template_ast_parse_count(&self) -> u64 {
        self.pipeline_manager.dml_template_ast_parse_count()
    }

    pub fn dml_template_ast_hit_count(&self) -> u64 {
        self.pipeline_manager.dml_template_ast_hit_count()
    }
}

impl<S> QueryApi<S>
where
    S: StorageClient + Clone + AutoCommitBatchOps + AutoCommitGroupOps + 'static,
{
    /// Execute a batch of auto-commit DML statements in group-commit windows.
    /// `group_size` is clamped to >= 1; each consecutive group of statements
    /// shares one write timestamp, one commit point, and one durability barrier.
    /// Statement results are returned per statement, in order, exactly like
    /// `execute_batch`; failed statements roll back only their own writes,
    /// while a group commit failure rolls the whole group back and marks
    /// every statement of that group failed. DDL / transaction statements /
    /// USE must not be mixed in (same contract as `execute_batch`).
    /// Durability is explicit per call: Sync fsyncs once per group, sub-Sync
    /// levels skip the fsyncs and trade crash durability for ingest speed.
    pub fn execute_batch_grouped(
        &mut self,
        queries: &[String],
        ctx: QueryRequest,
        group_size: usize,
        durability: linkrs_core::types::DurabilityLevel,
    ) -> Vec<Result<QueryResult, CoreError>> {
        let group_size = group_size.max(1);
        let mut results = Vec::with_capacity(queries.len());
        let base_storage = match self.pipeline_manager.storage() {
            Some(storage) => storage,
            None => {
                for _ in queries {
                    results.push(Err(CoreError::Internal("No storage binding".to_string())));
                }
                return results;
            }
        };

        for chunk in queries.chunks(group_size) {
            let window = match base_storage.read().begin_auto_commit_group() {
                Ok(window) => window,
                Err(error) => {
                    for _ in chunk {
                        results.push(Err(CoreError::StorageError(error.to_string())));
                    }
                    continue;
                }
            };

            for query in chunk {
                let stmt_storage = match base_storage.read().bind_auto_commit_statement(&window) {
                    Ok(storage) => storage,
                    Err(error) => {
                        results.push(Err(CoreError::StorageError(error.to_string())));
                        continue;
                    }
                };
                let mut batch_ctx = ctx.clone();
                batch_ctx.auto_commit = true;
                batch_ctx.transaction_id = None;
                results.push(self.execute_with_operation_storage(query, batch_ctx, stmt_storage));
            }

            // A group finalize failure rolls the whole group back, so every
            // statement of the group that looked successful must surface the
            // finalize error instead; per-statement errors stay untouched.
            // The vector length always matches the input chunk.
            if let Err(error) = base_storage
                .read()
                .finalize_auto_commit_group(&window, durability)
            {
                let message = error.to_string();
                let chunk_start = results.len() - chunk.len();
                for slot in results.iter_mut().skip(chunk_start) {
                    if matches!(slot, Ok(_)) {
                        *slot = Err(CoreError::StorageError(message.clone()));
                    }
                }
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_config::{RuntimeConfig, StorageCostProfile};
    use linkrs_storage::MockStorage;

    fn create_mock_storage() -> Arc<RwLock<MockStorage>> {
        Arc::new(RwLock::new(
            MockStorage::new().expect("Failed to create MockStorage"),
        ))
    }

    #[test]
    fn concurrency_limiter_admits_until_limit_then_releases() {
        let limiter = QueryConcurrencyLimiter::new(2).expect("gate enabled");
        let first = limiter.try_acquire().expect("first slot");
        let second = limiter.try_acquire().expect("second slot");
        assert!(
            limiter.try_acquire().is_none(),
            "limit must reject admission"
        );
        drop(first);
        assert!(
            limiter.try_acquire().is_some(),
            "a released slot must be reusable"
        );
        drop(second);
    }

    #[test]
    fn concurrency_limiter_disables_for_zero_limit() {
        assert!(QueryConcurrencyLimiter::new(0).is_none());
    }

    #[test]
    fn statistics_settings_default_to_pipeline_fallbacks() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()));
        assert_eq!(
            api.statistics_sample_limit(),
            linkrs_query::QueryPipelineManager::<MockStorage>::DEFAULT_STATISTICS_SAMPLE_LIMIT
        );
        assert_eq!(
            api.statistics_min_epoch_delta(),
            linkrs_query::QueryPipelineManager::<MockStorage>::DEFAULT_STATISTICS_MIN_EPOCH_DELTA
        );
    }

    #[test]
    fn statistics_settings_override_reaches_pipeline() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_statistics_settings(500, 10);
        assert_eq!(api.statistics_sample_limit(), 500);
        assert_eq!(api.statistics_min_epoch_delta(), 10);
    }

    #[test]
    fn statistics_sample_limit_clamps_to_one() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_statistics_settings(0, 0);
        assert_eq!(api.statistics_sample_limit(), 1);
        assert_eq!(api.statistics_min_epoch_delta(), 0);
    }

    #[test]
    fn cost_config_defaults_to_engine_default() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()));
        assert_eq!(
            api.cost_config().random_page_cost,
            linkrs_query::optimizer::CostModelConfig::default().random_page_cost
        );
    }

    #[test]
    fn cost_profile_memory_runtime_reaches_engine() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_cost_profile(StorageCostProfile::Auto, &RuntimeConfig::memory());
        assert_eq!(
            api.cost_config().random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_in_memory().random_page_cost
        );
    }

    #[test]
    fn space_overrides_reach_engine_calculators() {
        use std::collections::HashMap;

        let mut profiles = HashMap::new();
        profiles.insert("cold".into(), StorageCostProfile::Hdd);
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_cost_profile(StorageCostProfile::Ssd, &RuntimeConfig::memory())
            .with_space_cost_profiles(&profiles, &RuntimeConfig::memory());
        // Memory runtime short-circuits the Hdd override to in-memory.
        assert_eq!(
            api.cost_config().random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_in_memory().random_page_cost
        );
        let engine = api.pipeline_manager.optimizer_engine();
        assert_eq!(
            engine
                .cost_calculator_for(Some("cold"))
                .config()
                .random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_in_memory().random_page_cost
        );
    }

    #[test]
    fn cost_config_rebuild_preserves_space_overrides() {
        use std::collections::HashMap;

        let mut profiles = HashMap::new();
        profiles.insert("cold".into(), StorageCostProfile::Hdd);
        let runtime = RuntimeConfig::file("/tmp/linkrs-test-data");
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_space_cost_profiles(&profiles, &runtime)
            .with_cost_config(linkrs_query::optimizer::CostModelConfig::for_ssd());
        let engine = api.pipeline_manager.optimizer_engine();
        // Undetectable dir falls back to Ssd; the Hdd space override survives
        // the engine rebuild and still prices random pages at 4.0.
        assert_eq!(
            engine
                .cost_calculator_for(Some("cold"))
                .config()
                .random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_hdd().random_page_cost
        );
        assert_eq!(
            engine
                .cost_calculator_for(Some("hot"))
                .config()
                .random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_ssd().random_page_cost
        );
    }
    #[test]
    fn memory_runtime_short_circuits_explicit_preset() {
        let api = QueryApi::new(create_mock_storage(), Arc::new(StatsManager::new()))
            .with_cost_profile(StorageCostProfile::Hdd, &RuntimeConfig::memory());
        assert_eq!(
            api.cost_config().random_page_cost,
            linkrs_query::optimizer::CostModelConfig::for_in_memory().random_page_cost
        );
    }
}
