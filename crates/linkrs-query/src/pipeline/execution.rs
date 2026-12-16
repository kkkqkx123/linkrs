use super::QueryPipelineManager;
use crate::executor::base::{ExecutionContext, ExecutionResult, MemoryBudget};
use crate::executor::streaming::instance::{QueryBindings, QueryExecutionInstance, ResultSink};
use crate::executor::streaming::plan::PhysicalPlan;
use crate::executor::streaming::transaction_scope::TransactionScope;
use crate::executor::streaming::StreamingQueryResult;
use crate::storage::QueryStorage;
use crate::QueryContext;
use crate::QueryRequestContext;
use linkrs_core::error::{DBError, DBResult, QueryError};
use linkrs_core::types::SpaceInfo;
use linkrs_core::types::TransactionId;
use linkrs_metrics::{
    ErrorInfo, ErrorType, MetricType, QueryMetrics, QueryPhase, QueryProfile, StatsManager,
};
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Instant;


/// Keeps the active-query gauges (global and per space) in step with execution.
///
/// Owns the counter for the whole statement, so cancellation, early return and
/// panics all release it exactly once. Nothing outside this guard may decrement
/// the same counter.
struct ActiveQueryGuard {
    stats_manager: Arc<StatsManager>,
    space_key: Option<String>,
}

impl ActiveQueryGuard {
    fn new(stats_manager: Arc<StatsManager>, space_name: Option<&str>) -> Self {
        let space_key = space_name.map(StatsManager::space_key_for_name);
        stats_manager.add_value(MetricType::NumActiveQueries);
        if let Some(key) = space_key.as_deref() {
            stats_manager.add_space_metric(key, MetricType::NumActiveQueries);
        }
        Self {
            stats_manager,
            space_key,
        }
    }
}

impl Drop for ActiveQueryGuard {
    fn drop(&mut self) {
        self.stats_manager.dec_value(MetricType::NumActiveQueries);
        if let Some(key) = self.space_key.as_deref() {
            self.stats_manager
                .dec_space_metric(key, MetricType::NumActiveQueries);
        }
    }
}

impl<S: QueryStorage + 'static> QueryPipelineManager<S> {
    pub fn execute_query(&mut self, query_text: &str) -> DBResult<ExecutionResult> {
        self.execute_query_with_space(query_text, None)
    }

    /// Convenience entry: parse, bind auto-commit storage for DML, compile,
    /// execute, and finalize in one call.  Used by tests and the embedded API.
    ///
    /// Finalization of the auto-bound operation storage is performed by
    /// [`execute_prepared_materialized`].
    pub fn execute_query_with_space(
        &mut self,
        query_text: &str,
        space_info: Option<SpaceInfo>,
    ) -> DBResult<ExecutionResult> {
        let request = self.prepare_request_with_auto_commit(query_text, space_info)?;
        match self.execute_prepared(&request, None, ResultSink::Materialize)? {
            (super::prepared::PreparedOutcome::Materialized(result), _) => Ok(result),
            _ => unreachable!("materialize sink cannot stream"),
        }
    }

    pub fn execute_query_stream_with_request(
        &mut self,
        query_text: &str,
        rctx: Arc<QueryRequestContext>,
        space_info: Option<SpaceInfo>,
    ) -> DBResult<StreamingQueryResult> {
        self.execute_query_stream_with_request_scope(query_text, rctx, space_info, None)
    }

    pub fn execute_query_stream_with_request_scope(
        &mut self,
        query_text: &str,
        rctx: Arc<QueryRequestContext>,
        space_info: Option<SpaceInfo>,
        transaction_id: Option<TransactionId>,
    ) -> DBResult<StreamingQueryResult> {
        let request = self.prepare_request(query_text, rctx, space_info)?;
        match self.execute_prepared(&request, transaction_id, ResultSink::Stream)? {
            (super::prepared::PreparedOutcome::Stream(stream), _) => Ok(stream),
            _ => unreachable!("stream sink cannot materialize"),
        }
    }

    pub fn execute_query_with_request(
        &mut self,
        query_text: &str,
        rctx: Arc<QueryRequestContext>,
        space_info: Option<SpaceInfo>,
    ) -> DBResult<ExecutionResult> {
        self.execute_query_with_request_scope(query_text, rctx, space_info, None)
    }

    pub fn execute_query_with_request_scope(
        &mut self,
        query_text: &str,
        rctx: Arc<QueryRequestContext>,
        space_info: Option<SpaceInfo>,
        transaction_id: Option<TransactionId>,
    ) -> DBResult<ExecutionResult> {
        Ok(self
            .execute_query_with_request_scope_profiled(
                query_text,
                rctx,
                space_info,
                transaction_id,
            )?
            .0)
    }

    /// Request-scoped variant of [`execute_query_with_profile`](Self::execute_query_with_profile).
    ///
    /// Uses the caller-bound request preparation (no auto-commit binding;
    /// the API layer passes its operation storage through `rctx`) so the
    /// embedded and server paths share one profile assembly. The only
    /// profile producer stays [`execute_query_with_profile`](Self::execute_query_with_profile)
    /// for the auto-commit path; this method mirrors its stage accounting
    /// for the request-scoped path instead of duplicating it elsewhere.
    pub fn execute_query_with_request_scope_profiled(
        &mut self,
        query_text: &str,
        rctx: Arc<QueryRequestContext>,
        space_info: Option<SpaceInfo>,
        transaction_id: Option<TransactionId>,
    ) -> DBResult<(ExecutionResult, QueryProfile)> {
        let _guard = ActiveQueryGuard::new(
            self.stats_manager.clone(),
            rctx.space_name.as_deref(),
        );

        let total_start = Instant::now();
        let mut metrics = QueryMetrics::new();
        let mut profile = QueryProfile::new(rctx.session_id.unwrap_or(0), query_text.to_string());

        let prepare_start = Instant::now();
        let request = match self.prepare_request(query_text, rctx, space_info) {
            Ok(req) => {
                profile.stages.parse_us = prepare_start.elapsed().as_micros() as u64;
                profile.stages.validate_us = 0;
                metrics.record_parse_time(prepare_start.elapsed());
                req
            }
            Err(e) => {
                profile.stages.parse_us = prepare_start.elapsed().as_micros() as u64;
                let error_info =
                    ErrorInfo::new(ErrorType::ParseError, QueryPhase::Parse, e.to_string());
                profile.mark_failed_with_info(error_info.clone());
                profile.total_duration_us = total_start.elapsed().as_micros() as u64;
                self.stats_manager
                    .record_failed_query(profile.clone(), error_info);
                return Err(e);
            }
        };

        self.record_query_type_counter(&request.stmt);

        let execute_start = Instant::now();
        let (result, times) =
            match self.execute_prepared(&request, transaction_id, ResultSink::Materialize) {
                Ok((super::prepared::PreparedOutcome::Materialized(result), times)) => {
                    (result, times)
                }
                Ok(_) => unreachable!("materialize sink cannot stream"),
                Err(e) => {
                    profile.stages.execute_us = execute_start.elapsed().as_micros() as u64;
                    profile.stages.statistics_us = 0;
                    profile.stages.plan_us = 0;
                    profile.stages.optimize_us = 0;
                    profile.stages.snapshot_us = 0;
                    profile.stages.assemble_us = 0;
                    let error_info = ErrorInfo::new(
                        ErrorType::ExecutionError,
                        QueryPhase::Execute,
                        e.to_string(),
                    );
                    profile.mark_failed_with_info(error_info.clone());
                    profile.total_duration_us = total_start.elapsed().as_micros() as u64;
                    self.stats_manager
                        .record_failed_query(profile.clone(), error_info);
                    return Err(e);
                }
            };

        profile.stages.execute_us = execute_start.elapsed().as_micros() as u64;
        profile.stages.statistics_us = times.statistics_us;
        profile.stages.plan_us = times.plan_us;
        profile.stages.optimize_us = times.optimize_us;
        profile.stages.snapshot_us = times.snapshot_us;
        profile.stages.assemble_us = times.assemble_us;
        profile.stages.binding_us = times.binding_us;
        profile.stages.context_us = times.context_us;
        profile.stages.bind_us = times.bind_us;
        profile.stages.cache_probe_us = times.cache_probe_us;
        profile.stages.plan_cache_hit = times.plan_cache_hit;
        profile.stages.compiled_plan_memo_hit = times.compiled_plan_memo_hit;
        profile.stages.dml_plan_memo_hit = times.dml_plan_memo_hit;
        profile.result_count = result.count();
        metrics.set_result_row_count(result.count());
        metrics.record_execute_time(execute_start.elapsed());
        metrics.statistics_time_us = times.statistics_us;
        metrics.snapshot_time_us = times.snapshot_us;
        metrics.assemble_time_us = times.assemble_us;
        metrics.binding_time_us = times.binding_us;
        metrics.context_time_us = times.context_us;
        metrics.bind_time_us = times.bind_us;
        metrics.record_plan_time(std::time::Duration::from_micros(times.plan_us));
        metrics.record_optimize_time(std::time::Duration::from_micros(times.optimize_us));

        profile.total_duration_us = total_start.elapsed().as_micros() as u64;
        metrics.record_total_time(total_start.elapsed());

        self.stats_manager.record_query_metrics(&metrics);
        self.stats_manager.record_query_profile(profile.clone());

        Ok((result, profile))
    }

    /// Execute a statement end to end and report its stage profile.
    ///
    /// The only entry that produces a [`QueryProfile`]: stage timings and the
    /// metric counters are recorded here so embedded and API callers get the
    /// same picture the transport layer shows, with no second profile
    /// assembly anywhere else. `space_info` selects the target space and is
    /// `None` for statements that do not need one.
    pub fn execute_query_with_profile(
        &mut self,
        query_text: &str,
        session_id: i64,
        space_info: Option<SpaceInfo>,
    ) -> DBResult<(ExecutionResult, QueryMetrics, QueryProfile)> {
        // Active-query guard only. The completed-query count is recorded once
        // in record_query_metrics so hot probes do not double count. The
        // auto-commit entry has no request context, hence no space dimension.
        let _guard = ActiveQueryGuard::new(self.stats_manager.clone(), None);

        let total_start = Instant::now();
        let mut metrics = QueryMetrics::new();
        let mut profile = QueryProfile::new(session_id, query_text.to_string());

        // Use prepared lifecycle for parse + validate
        let prepare_start = Instant::now();
        let request = match self.prepare_request_with_auto_commit(query_text, space_info) {
            Ok(req) => {
                profile.stages.parse_us = prepare_start.elapsed().as_micros() as u64;
                profile.stages.validate_us = 0;
                metrics.record_parse_time(prepare_start.elapsed());
                req
            }
            Err(e) => {
                profile.stages.parse_us = prepare_start.elapsed().as_micros() as u64;
                let error_info =
                    ErrorInfo::new(ErrorType::ParseError, QueryPhase::Parse, e.to_string());
                profile.mark_failed_with_info(error_info.clone());
                profile.total_duration_us = total_start.elapsed().as_micros() as u64;
                self.stats_manager
                    .record_failed_query(profile.clone(), error_info);
                return Err(e);
            }
        };

        self.record_query_type_counter(&request.stmt);

        // Dedicated compile + execute: `execute_prepared` runs the generated
        // diagnostic/analyze/DDL paths internally and uses the shared plan
        // cache.  Compilation is folded into the execute phase for profiling
        // (optimization happens inside the cache-compile step).
        let execute_start = Instant::now();
        let (result, times) = match self.execute_prepared(&request, None, ResultSink::Materialize) {
            Ok((super::prepared::PreparedOutcome::Materialized(result), times)) => (result, times),
            Ok(_) => unreachable!("materialize sink cannot stream"),
            Err(e) => {
                profile.stages.execute_us = execute_start.elapsed().as_micros() as u64;
                profile.stages.statistics_us = 0;
                profile.stages.plan_us = 0;
                profile.stages.optimize_us = 0;
                profile.stages.snapshot_us = 0;
                profile.stages.assemble_us = 0;
                profile.stages.cache_probe_us = 0;
                profile.stages.plan_cache_hit = false;
                profile.stages.compiled_plan_memo_hit = false;
                profile.stages.dml_plan_memo_hit = false;
                let error_info = ErrorInfo::new(
                    ErrorType::ExecutionError,
                    QueryPhase::Execute,
                    e.to_string(),
                );
                profile.mark_failed_with_info(error_info.clone());
                profile.total_duration_us = total_start.elapsed().as_micros() as u64;
                self.stats_manager
                    .record_failed_query(profile.clone(), error_info);
                return Err(e);
            }
        };

        profile.stages.execute_us = execute_start.elapsed().as_micros() as u64;
        // Per-query compile times from the planning gate. Cache hits and
        // freshness skips report zero; only real work reports time.
        // Metrics share these same values so probe and counters stay aligned.
        profile.stages.statistics_us = times.statistics_us;
        profile.stages.plan_us = times.plan_us;
        profile.stages.optimize_us = times.optimize_us;
        profile.stages.snapshot_us = times.snapshot_us;
        profile.stages.assemble_us = times.assemble_us;
        profile.stages.binding_us = times.binding_us;
        profile.stages.context_us = times.context_us;
        profile.stages.bind_us = times.bind_us;
        profile.stages.cache_probe_us = times.cache_probe_us;
        profile.stages.plan_cache_hit = times.plan_cache_hit;
        profile.stages.compiled_plan_memo_hit = times.compiled_plan_memo_hit;
        profile.stages.dml_plan_memo_hit = times.dml_plan_memo_hit;
        profile.result_count = result.count();
        metrics.set_result_row_count(result.count());
        metrics.record_execute_time(execute_start.elapsed());
        metrics.statistics_time_us = times.statistics_us;
        metrics.snapshot_time_us = times.snapshot_us;
        metrics.assemble_time_us = times.assemble_us;
        metrics.binding_time_us = times.binding_us;
        metrics.context_time_us = times.context_us;
        metrics.bind_time_us = times.bind_us;
        metrics.record_plan_time(std::time::Duration::from_micros(times.plan_us));
        metrics.record_optimize_time(std::time::Duration::from_micros(times.optimize_us));

        profile.total_duration_us = total_start.elapsed().as_micros() as u64;
        metrics.record_total_time(total_start.elapsed());

        self.stats_manager.record_query_metrics(&metrics);
        self.stats_manager.record_query_profile(profile.clone());

        Ok((result, metrics, profile))
    }

    pub(crate) fn execute_compiled_with_scope(
        &self,
        physical_plan: Arc<PhysicalPlan>,
        query_context: Arc<QueryContext>,
        sink: ResultSink,
        transaction_scope: TransactionScope,
    ) -> DBResult<ExecutionResult> {
        if matches!(sink, ResultSink::Stream) {
            return Err(DBError::from(QueryError::execution(
                "Use execute_compiled_stream_with_scope for streaming sink".to_string(),
            )));
        }

        let exec_ctx = self.build_execution_context(&query_context);
        validate_snapshot_consistency(&query_context, &exec_ctx)?;
        reject_writes_outside_transaction_scope(&physical_plan, &transaction_scope)?;
        let is_command_scope = matches!(transaction_scope, TransactionScope::CommandScope);
        let mut bindings = QueryBindings::from_context(&exec_ctx, transaction_scope);
        bindings.query_id = exec_ctx.query_id;
        // Diagnostics identity is only consumed by the query registry path.
        // Single-row hot queries without a registry skip these clones.
        if self.query_registry.is_some() || self.query_manager.is_some() {
            bindings.query_text = Some(query_context.request_context().query.clone());
            bindings.session_id = query_context
                .request_context()
                .session_id
                .map(|id| id.to_string());
            bindings.user_name = query_context.request_context().user_name.clone();
        }

        let mut instance = QueryExecutionInstance::instantiate_plan(
            physical_plan,
            bindings,
            sink,
            self.query_registry.clone(),
            self.query_manager.clone(),
        )
        .map_err(|e| DBError::from(QueryError::execution(e.to_string())))?;

        if is_command_scope {
            let mut ctrl_guard = self.session_controller.write();
            let controller = if ctrl_guard.as_ref().is_some_and(|c| c.is_active()) {
                ctrl_guard.clone().unwrap()
            } else {
                let ctrl =
                    Arc::new(crate::executor::streaming::SessionTransactionController::new());
                if let Some(txn_id) = query_context.request_context().transaction_id {
                    let read_write = !query_context.request_context().read_only;
                    ctrl.begin_tracking(txn_id, read_write)
                        .map_err(|error| DBError::from(QueryError::execution(error.to_string())))?;
                }
                *ctrl_guard = Some(ctrl.clone());
                ctrl
            };
            drop(ctrl_guard);
            instance.runtime().set_session_controller(controller);
        }

        match sink {
            ResultSink::Materialize => instance
                .execute()
                .map_err(|e| DBError::from(QueryError::execution(e.to_string()))),
            ResultSink::Discard => {
                instance
                    .execute_discard()
                    .map_err(|e| DBError::from(QueryError::execution(e.to_string())))?;
                Ok(ExecutionResult::Empty)
            }
            ResultSink::Stream => unreachable!("stream sink is rejected before instantiation"),
        }
    }

    pub(crate) fn execute_compiled_stream_with_scope(
        &self,
        physical_plan: Arc<PhysicalPlan>,
        query_context: Arc<QueryContext>,
        transaction_scope: TransactionScope,
    ) -> DBResult<StreamingQueryResult> {
        let exec_ctx = self.build_execution_context(&query_context);
        validate_snapshot_consistency(&query_context, &exec_ctx)?;
        reject_writes_outside_transaction_scope(&physical_plan, &transaction_scope)?;
        let mut bindings = QueryBindings::from_context(&exec_ctx, transaction_scope);
        bindings.query_id = exec_ctx.query_id;
        if self.query_registry.is_some() || self.query_manager.is_some() {
            bindings.query_text = Some(query_context.request_context().query.clone());
            bindings.session_id = query_context
                .request_context()
                .session_id
                .map(|id| id.to_string());
            bindings.user_name = query_context.request_context().user_name.clone();
        }

        let instance = QueryExecutionInstance::instantiate_plan(
            physical_plan,
            bindings,
            ResultSink::Stream,
            self.query_registry.clone(),
            self.query_manager.clone(),
        )
        .map_err(|e| DBError::from(QueryError::execution(e.to_string())))?;

        instance
            .into_stream()
            .map_err(|e| DBError::from(QueryError::execution(e.to_string())))
    }

    pub(crate) fn build_execution_context(&self, query_context: &QueryContext) -> ExecutionContext {
        use std::collections::HashMap;

        let request = query_context.request_context();
        let params: HashMap<String, linkrs_core::Value> = request.parameters.clone();
        let session_variables: HashMap<String, linkrs_core::Value> =
            request.session_variables.clone();

        let mut context = ExecutionContext {
            max_workers: self
                .optimizer_engine
                .partitioning_config()
                .max_workers
                .max(1),
            max_buffered_chunks: self
                .optimizer_engine
                .partitioning_config()
                .max_buffered_chunks
                .max(1),
            ordered_existence_batch_limit: self
                .optimizer_engine
                .ordered_existence_batch_limit()
                .max(1),
            parameters: Arc::new(params),
            session_variables: Arc::new(session_variables),
            ..ExecutionContext::default()
        };
        context.memory_budget = if request.memory_budget_bytes > 0 {
            MemoryBudget::new_tracked(request.memory_budget_bytes as usize)
        } else {
            MemoryBudget::default_budget_tracked()
        };
        context.spill_config = request.spill_config.clone().unwrap_or_default();
        context.shared_scheduler = self.shared_scheduler.clone();
        context.macro_manager = Some(self.macro_manager.clone());
        context.type_alias_manager = Some(self.type_alias_manager.clone());
        context.sequence_manager = Some(self.sequence_manager.clone());
        if let Some(ref storage) = self.storage {
            let dyn_storage: Arc<RwLock<dyn QueryStorage>> = if let Some(operation_storage) =
                query_context.request_context().operation_storage.clone()
            {
                operation_storage
            } else if let Some(operation) =
                query_context.request_context().operation_context.clone()
            {
                let bound_storage = storage.read().bind_operation_context(operation);
                Arc::new(RwLock::new(bound_storage))
            } else {
                storage.clone()
            };
            // surface the snapshot pinned by the per-query bound storage.
            // Read-only statements bind a fixed read timestamp; DML binds its
            // write timestamp. Unbound raw storage reports None.
            context.bound_snapshot = dyn_storage.read().snapshot_handle();
            context.storage = Some(dyn_storage);
        }
        #[cfg(feature = "fulltext")]
        {
            context.search.fulltext_manager = self.fulltext_manager.clone();
            context.search.fulltext_coordinator = self.fulltext_coordinator.clone().or_else(|| {
                self.sync_manager
                    .as_ref()
                    .and_then(|m| m.fulltext_coordinator().cloned())
            });
        }
        #[cfg(feature = "vector")]
        {
            context.search.vector_coordinator = self.vector_coordinator.clone();
        }
        // Populate unified search providers for discovery
        {
            #[cfg_attr(not(any(feature = "fulltext", feature = "vector")), allow(unused_mut))]
            let mut providers: Vec<
                Arc<dyn crate::executor::base::traits::SearchProvider>,
            > = Vec::new();
            #[cfg(feature = "fulltext")]
            if let Some(ref manager) = self.fulltext_manager {
                providers.push(Arc::new(
                    crate::executor::base::traits::FulltextProvider::new(manager.clone()),
                ));
            }
            #[cfg(feature = "vector")]
            if let Some(ref coordinator) = self.vector_coordinator {
                providers.push(Arc::new(
                    crate::executor::base::traits::VectorProvider::new(coordinator.clone()),
                ));
            }
            context.search.search_providers = providers;
        }
        if let Some(ref space_name) = query_context.space_name() {
            context.space_name = Some(space_name.clone());
        }
        if let Some(query_id) = query_context.request_context().query_id {
            context.query_id = query_id;
        }
        context.cancel_token = Some(query_context.cancel_token());
        context.isolation_level = query_context.isolation_level();
        context.ryw_config = query_context.request_context().ryw_config;
        if query_context.has_arena() {
            context.arena = Some(Arc::new(parking_lot::Mutex::new(linkrs_core::Arena::new())));
        }
        // Stats feedback loop: share the engine's feedback history
        // with every execution so estimated-vs-actual operator feedback is
        // recorded after the query completes.
        context.feedback_history = Some(self.optimizer_engine.feedback_history());
        // Columnar auto-detection: share the engine's policy so the
        // typed columnar layout adapts to the learned hit rate; each query
        // merges its columnar stats back at completion.
        context.columnar_policy = Some(self.optimizer_engine.columnar_policy());
        context
    }
}

/// Validate that the query context and the bound storage agree on the MVCC
/// snapshot for explicit-transaction reads.
///
/// All storage access of one execution instance must observe a single
/// snapshot (blocking-operator rescans, CTE reuse, correlated-apply
/// re-execution included). This check centralizes the invariant at runtime
/// construction instead of trusting every operator to pin the same timestamp.
fn validate_snapshot_consistency(
    query_context: &QueryContext,
    exec_ctx: &ExecutionContext,
) -> DBResult<()> {
    let Some(snapshot_ts) = query_context.snapshot_ts() else {
        return Ok(());
    };
    match exec_ctx.bound_snapshot {
        Some(handle) if handle.ts != snapshot_ts => {
            Err(DBError::from(QueryError::execution(format!(
                "snapshot consistency violation: query context pins ts {snapshot_ts} \
                 but bound storage reads ts {}",
                handle.ts
            ))))
        }
        Some(_) => Ok(()),
        None => {
            log::debug!(
                "bound storage did not expose a snapshot handle for pinned ts {snapshot_ts}; \
                 skipping consistency validation"
            );
            Ok(())
        }
    }
}

/// Reject plans that contain write operators when the transaction scope
/// forbids writes (read-only snapshot, finished scope, etc.).
///
/// The sink operator keeps its runtime `check_write_permission` as a backstop;
/// this check fails the statement right after physical compilation, before any
/// pipeline stage starts executing.
fn reject_writes_outside_transaction_scope(
    plan: &PhysicalPlan,
    transaction_scope: &TransactionScope,
) -> DBResult<()> {
    if !transaction_scope.allows_write() && plan.contains_write_operator() {
        return Err(DBError::from(QueryError::execution(
            "write operations are not allowed in the current read-only transaction scope"
                .to_string(),
        )));
    }
    Ok(())
}
