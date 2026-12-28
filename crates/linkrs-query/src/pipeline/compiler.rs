use super::{PrebindPlanKey, QueryPipelineManager};
use crate::binder::BoundStatement;
use crate::executor::streaming::plan::{
    PhysicalPlan, PhysicalPlanBuildContext, PhysicalPlanBuilder, PhysicalPlanValidator,
};
use crate::optimizer::PartitioningConfig;
use crate::parser::ast::Stmt;
use crate::storage::QueryStorage;
use crate::QueryContext;
use linkrs_core::error::{DBError, DBResult, QueryError};
use std::sync::Arc;

use crate::executor::streaming::parameters::{ParameterDesc, ParameterSchema, ParameterSlot};

/// Per-query compile cost split.
///
/// Wired into metrics/profile like `statistics_us`: cache hits report
/// all zeros, cold queries report the actual stage times.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CompileTimes {
    pub statistics_us: u64,
    pub plan_us: u64,
    pub optimize_us: u64,
    pub cache_probe_us: u64,
    pub snapshot_us: u64,
    pub assemble_us: u64,
    /// Operation-storage binding inside request preparation.
    pub binding_us: u64,
    /// Query-context assembly inside request preparation.
    pub context_us: u64,
    /// Statement binding (binder pass) inside request preparation.
    pub bind_us: u64,
    pub plan_cache_hit: bool,
    pub compiled_plan_memo_hit: bool,
    pub dml_plan_memo_hit: bool,
}

impl CompileTimes {
    fn cache_hit(probe_us: u64) -> Self {
        Self {
            statistics_us: 0,
            plan_us: 0,
            optimize_us: 0,
            cache_probe_us: probe_us,
            snapshot_us: 0,
            assemble_us: 0,
            binding_us: 0,
            context_us: 0,
            bind_us: 0,
            plan_cache_hit: true,
            compiled_plan_memo_hit: false,
            dml_plan_memo_hit: false,
        }
    }

    fn compiled_memo_hit(probe_us: u64) -> Self {
        Self {
            compiled_plan_memo_hit: true,
            ..Self::cache_hit(probe_us)
        }
    }

    fn dml_memo_hit(probe_us: u64) -> Self {
        Self {
            dml_plan_memo_hit: true,
            ..Self::cache_hit(probe_us)
        }
    }
}

/// Deterministic hash of the live partitioning configuration, shared by the
/// plan-cache key and its unit tests.
fn partitioning_config_hash_inner(config: &PartitioningConfig) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config.enabled.hash(&mut hasher);
    config.min_rows_per_partition.hash(&mut hasher);
    config.max_partitions.hash(&mut hasher);
    config.max_workers.hash(&mut hasher);
    config.fixed_overhead_rows.hash(&mut hasher);
    config.scan_fixed_overhead_rows.hash(&mut hasher);
    config.per_partition_rows.hash(&mut hasher);
    config.exchange_row_per_mille.hash(&mut hasher);
    config.allow_pure_count_chain.hash(&mut hasher);
    config.allow_global_aggregate.hash(&mut hasher);
    config.allow_ordered_parallel_expand.hash(&mut hasher);
    config.allow_parallel_count_frontier.hash(&mut hasher);
    match &config.vertex_id_range {
        Some(range) => {
            range.start.hash(&mut hasher);
            range.end.hash(&mut hasher);
        }
        None => {
            hasher.write_u8(0);
        }
    }
    hasher.finish()
}

impl<S: QueryStorage + 'static> QueryPipelineManager<S> {
    pub(crate) fn optimize_execution_plan(
        &mut self,
        plan: crate::planning::plan::ExecutionPlan,
        space_name: Option<&str>,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
        min_epoch_delta: u64,
    ) -> DBResult<(crate::planning::plan::ExecutionPlan, CompileTimes)> {
        // Statistics freshness gate: missing or stale stamps trigger one
        // best-effort collection, never blocking the query on failure.
        // Count-shaped plans collect counts alone, skipping the property
        // phase; other plans sample only the referenced properties, falling
        // back to full-width sampling when the shape is unknown (`None`).
        // The elapsed time belongs to this query only; cache hits that
        // never reach this gate report zero through the caller.
        let statistics_us = if let Some(space) = space_name {
            self.ensure_statistics_for_plan(
                space,
                &plan,
                property_allowlist,
                table_allowlist,
                min_epoch_delta,
            )
        } else {
            0
        };
        let optimize_start = std::time::Instant::now();
        // Read the storage-provided layout information (monotonic layout
        // version + self-proven vertex-id domain) so partitioning can be
        // enabled safely when evidence exists. Without storage access the
        // default (config-only) layout is used.
        let layout_info = match &self.storage {
            Some(storage) => {
                let guard = storage.read();
                crate::optimizer::partitioning::PartitioningLayoutInfo {
                    layout_version: guard.layout_version(),
                    vertex_id_range: space_name.and_then(|space| guard.vertex_id_domain(space)),
                }
            }
            None => crate::optimizer::partitioning::PartitioningLayoutInfo::default(),
        };
        let mut optimized = self
            .optimizer_engine
            .optimize_with_layout(plan, space_name, &layout_info)
            .map_err(|e| DBError::from(QueryError::pipeline_optimization_error(e)))?;
        // Record the effective cost profile so EXPLAIN shows which pricing
        // produced the plan. Unassembled pipelines carry no label and stay
        // silent.
        if let Some(label) = self.cost_profile_label_for(space_name) {
            optimized.diagnostics.notes.push(format!(
                "cost_profile: {} (space '{}')",
                label,
                space_name.unwrap_or_default()
            ));
        }
        let cfg = self.optimizer_engine.partitioning_config();
        optimized.set_max_workers(cfg.max_workers.max(1));
        optimized.set_max_buffered_chunks(cfg.max_buffered_chunks.max(1));
        Ok((
            optimized,
            CompileTimes {
                statistics_us,
                plan_us: 0,
                optimize_us: optimize_start.elapsed().as_micros() as u64,
                cache_probe_us: 0,
                snapshot_us: 0,
                assemble_us: 0,
                binding_us: 0,
                context_us: 0,
                bind_us: 0,
                plan_cache_hit: false,
                compiled_plan_memo_hit: false,
                dml_plan_memo_hit: false,
            },
        ))
    }

    /// Bind + plan + optimize only, returning the optimized logical plan
    /// without materializing the physical plan.
    ///
    /// Callers can inspect the partition layout and serve a cached physical
    /// plan before building it.
    pub(crate) fn optimize_from_bound(
        &mut self,
        query_context: Arc<QueryContext>,
        bound: &BoundStatement,
        ast: &Arc<crate::parser::ast::stmt::Ast>,
    ) -> DBResult<(crate::planning::plan::ExecutionPlan, CompileTimes)> {
        let plan_start = std::time::Instant::now();
        let execution_plan =
            self.generate_execution_plan_from_bound(query_context.clone(), bound, ast)?;
        let plan_us = plan_start.elapsed().as_micros() as u64;
        let space_name = query_context
            .space_name()
            .or_else(|| query_context.request_context().space_name.clone());
        // Column-pruned stats sampling: the referenced properties scope
        // statistics sampling so a wide projection does not pay full-row
        // decode. Unknown shapes pass `None` (full sampling). The stats
        // variant additionally resolves write shapes (the metadata path
        // keeps them unknown); write executors ignore pruned metadata.
        let referenced = referenced_property_names(bound, true);
        // Table-scoped degree sampling shares the unknown-shape fallback
        // with column pruning: only a fully introspected statement narrows
        // the sampled tables. Counts and snapshots still refresh for all.
        // Write shapes opt in directly: their targets are exact by
        // construction (referenced_schema_objects resolves them), and
        // gating them on property pruning would force write-heavy
        // workloads (single-row MERGE) through full-space sampling on
        // every epoch-threshold crossing.
        let tables = if bound_is_write_shape(bound) {
            stats_table_allowlist(bound)
        } else {
            referenced
                .as_ref()
                .and_then(|_| stats_table_allowlist(bound))
        };
        // Pure writes reuse a scoped collection across far more epochs
        // than reads tolerate; any read-bearing shape keeps the
        // configured read delta against the same stamp.
        let min_epoch_delta = if bound_is_pure_write_shape(bound) {
            self.write_min_epoch_delta()
        } else {
            self.statistics_min_epoch_delta
        };
        let (optimized, mut times) = self.optimize_execution_plan(
            execution_plan,
            space_name.as_deref(),
            referenced.as_ref(),
            tables.as_ref(),
            min_epoch_delta,
        )?;
        times.plan_us = plan_us;
        Ok((optimized, times))
    }

    pub(crate) fn generate_execution_plan_from_bound(
        &mut self,
        query_context: Arc<QueryContext>,
        bound: &BoundStatement,
        ast: &Arc<crate::parser::ast::stmt::Ast>,
    ) -> DBResult<crate::planning::plan::ExecutionPlan> {
        use crate::planning::planner::PlannerError;

        let sub_plan = {
            let mut planner_enum = crate::planning::planner::PlannerEnum::from_bound_statement(
                bound,
            )
            .ok_or_else(|| {
                DBError::from(QueryError::pipeline_planning_error(
                    PlannerError::NoSuitablePlanner(format!(
                        "No planner for bound statement: {}",
                        bound.kind()
                    )),
                ))
            })?;

            let metadata = self.build_metadata_context(&query_context, bound);

            let space_for_stats = query_context
                .space_name()
                .or_else(|| query_context.request_context().space_name.clone());
            let join_stats = space_for_stats.as_deref().map(|space| {
                crate::planning::join_order::JoinOrderStats::from_manager(
                    self.optimizer_engine.stats_manager(),
                    space,
                )
            });
            let mut ctx = crate::planning::context::PlanContext::new(
                bound,
                query_context.clone(),
                metadata.as_ref(),
            )
            .with_ast(std::sync::Arc::clone(ast));
            if let Some(stats) = join_stats {
                ctx = ctx.with_join_order_stats(stats);
            }
            planner_enum
                .plan_bound(&ctx)
                .map_err(|e| DBError::from(QueryError::pipeline_planning_error(e)))?
        };

        let root = sub_plan.root().clone();
        let mut execution_plan = crate::planning::plan::ExecutionPlan::new(root);

        // Attach the natively produced logical tree when the planner emitted
        // one. Physical-only plans are left as-is here; the optimizer owns
        // the single reverse-conversion bridge and records its decision.
        // The warning below keeps the silent fallback visible: physical-only
        // output is supported, but new planners must emit both trees.
        if let Some(logical_root) = sub_plan.logical_root().cloned() {
            let mut logical = crate::planning::plan::logical_plan::LogicalPlan::new(logical_root);
            // A user join hint pins the join shape: flag the logical plan so
            // the cost-based reviewer skips it instead of overturning the
            // requested order. A statistics-backed planning enumeration
            // skips re-enumeration the same way; default-statistics products
            // stay unflagged and always go through review.
            if let crate::binder::BoundStatement::Match(match_stmt) = bound {
                logical.join_order_hinted = match_stmt.join_hint.is_some();
            }
            logical.stats_backed = sub_plan.join_order_stats_backed;
            execution_plan.set_logical_plan(logical);
        } else {
            log::warn!(
                "Planner emitted physical-only plan without logical tree: {}",
                bound.kind()
            );
        }

        Ok(execution_plan)
    }

    pub(crate) fn compile_or_get_cached(
        &mut self,
        query_text: &str,
        query_context: Arc<QueryContext>,
        bound: Option<&BoundStatement>,
        stmt: &Stmt,
        ast: &Arc<crate::parser::ast::stmt::Ast>,
        dml_shape_cacheable: bool,
    ) -> DBResult<(Arc<PhysicalPlan>, CompileTimes)> {
        let request = query_context.request_context();
        let space_name = query_context
            .space_name()
            .or_else(|| request.space_name.clone());
        let schema_version = Some(
            self.schema_generation
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        // Shared extract + type-fill path; the positions also feed the plan
        // cache put below, and the signature feeds the memo key.
        let param_positions = self.typed_param_positions(query_text, &request.parameters);
        let param_signature =
            crate::cache::plan_cache::QueryPlanCache::compute_param_type_signature(
                &param_positions,
            );

        // Memo key: fingerprint-less plan key over the normalized text,
        // built from the shared plan-cache identity context. The partition
        // fingerprint is not computable before binding; memo hits use the
        // single checked exit before being served.
        // Include the write context so a plan compiled outside a transaction
        // (which may use metadata counts) is not reused inside one, where
        // staged rows are invisible to those counts.
        let in_write_context =
            crate::context::staged_writes_visible(request.operation_context.as_ref());
        let optimizer_epochs = super::prepared::is_read_only_cacheable(stmt);
        let cache_context = self.plan_cache_context_with_epochs(
            space_name.clone(),
            param_signature,
            in_write_context,
            optimizer_epochs,
        );
        let compiled_key = if optimizer_epochs {
            self.compiled_plan_memo_key(query_text, &query_context, param_signature)
        } else {
            None
        };
        let dml_memo_key = if dml_shape_cacheable {
            Some(self.prebind_key(query_text, cache_context.clone()))
        } else {
            None
        };

        let cache_start = std::time::Instant::now();
        if let Some(key) = compiled_key.as_ref() {
            if let Some(plan) =
                self.compiled_plan_memo
                    .serve_prebind(key, &self.plan_cache, schema_version)
            {
                return Ok((
                    plan,
                    CompileTimes::compiled_memo_hit(cache_start.elapsed().as_micros() as u64),
                ));
            }
        }
        if let Some(key) = dml_memo_key.as_ref() {
            if let Some(plan) =
                self.dml_plan_memo
                    .serve_prebind(key, &self.plan_cache, schema_version)
            {
                return Ok((
                    plan,
                    CompileTimes::dml_memo_hit(cache_start.elapsed().as_micros() as u64),
                ));
            }
        }

        if let Some(plan) = self.serve_plain_cache(
            query_text,
            &cache_context,
            dml_memo_key.clone(),
            schema_version,
        ) {
            return Ok((
                plan,
                CompileTimes::cache_hit(cache_start.elapsed().as_micros() as u64),
            ));
        }

        let owned_bound;
        let bound: &BoundStatement = match bound {
            Some(b) => b,
            None => {
                owned_bound = self
                    .bind_parsed_statement(ast.clone(), query_context.clone())?
                    .ok_or_else(|| {
                        DBError::from(QueryError::execution("No bound statement".to_string()))
                    })?;
                &owned_bound
            }
        };
        let (optimized_plan, mut times) =
            self.optimize_from_bound(query_context.clone(), bound, ast)?;
        times.cache_probe_us = cache_start.elapsed().as_micros() as u64;
        let cache_context = self.plan_cache_context_with_epochs(
            space_name.clone(),
            param_signature,
            in_write_context,
            optimizer_epochs,
        );
        let dml_memo_key = if dml_shape_cacheable {
            Some(self.prebind_key(query_text, cache_context.clone()))
        } else {
            None
        };
        if let Some(spec) = optimized_plan.partition_spec() {
            if let Some(cached) =
                self.plan_cache
                    .get_with_partition_context(query_text, spec, cache_context.clone())
            {
                if self
                    .plan_cache
                    .serve_checked(&cached.plan, schema_version)
                    .is_ok()
                {
                    if let Some(key) = dml_memo_key.clone() {
                        self.dml_plan_memo.store(key, cached.plan.clone());
                    }
                    // Statistics and feedback may have advanced while the
                    // optimized plan cache was being reused; re-arm the
                    // pre-bind memo under the current epochs.
                    if optimizer_epochs {
                        if let Some(key) =
                            self.compiled_plan_memo_key(query_text, &query_context, param_signature)
                        {
                            self.compiled_plan_memo.store(key, cached.plan.clone());
                        }
                    }
                    times.plan_cache_hit = true;
                    return Ok((cached.plan.clone(), times));
                }
                self.record_shared_checked_failure(dml_memo_key.is_some());
            }
        }

        let (plan, snapshot_us, assemble_us) =
            self.build_physical_plan(&optimized_plan, &query_context)?;
        times.snapshot_us = snapshot_us;
        times.assemble_us = assemble_us;
        // The key is rebuilt after optimization because statistics collection
        // and feedback folding may have advanced their epochs on this compile.
        if optimizer_epochs && plan.partition_spec().is_some() {
            if let Some(key) =
                self.compiled_plan_memo_key(query_text, &query_context, param_signature)
            {
                self.compiled_plan_memo.store(key, plan.clone());
            }
        }
        let cacheable = super::prepared::is_plan_cacheable(stmt);
        let is_dml = super::prepared::dml_op_from_stmt(stmt).is_some();
        if cacheable {
            if let Some(key) = dml_memo_key.clone() {
                self.dml_plan_memo.store(key, plan.clone());
            }
            if let Some(spec) = plan.partition_spec() {
                let dependent_tables = collect_dependent_tables(bound);
                self.plan_cache.put_with_partition(
                    query_text,
                    spec,
                    plan.clone(),
                    param_positions,
                    crate::cache::plan_cache::PlanCachePutContext::from_identity(
                        cache_context,
                        dependent_tables,
                        is_dml,
                        false,
                    ),
                );
            } else {
                let dependent_tables = collect_dependent_tables(bound);
                self.plan_cache.put_with_context(
                    query_text,
                    plan.clone(),
                    param_positions,
                    crate::cache::plan_cache::PlanCachePutContext::from_identity(
                        cache_context,
                        dependent_tables,
                        is_dml,
                        false,
                    ),
                );
            }
        }
        Ok((plan, times))
    }

    /// Attribute a checked-serve rejection on a shared plan-cache path to
    /// the namespace that owns the candidate. Both paths still fall through
    /// to a fresh compile.
    fn record_shared_checked_failure(&self, dml_namespace: bool) {
        if dml_namespace {
            self.dml_plan_memo.record_failure();
        } else {
            self.compiled_plan_memo.record_failure();
        }
    }

    /// Serve a plain (non-partitioned) plan-cache hit.
    ///
    /// Memo backfill keeps the bind-skip fast path warm when the plan cache
    /// serves a shape-normalized entry first. Partitioned entries are
    /// resolved separately after optimization when the partition spec exists.
    /// Checked-serve failures are attributed to the owning namespace and
    /// fall through to replan.
    pub(crate) fn serve_plain_cache(
        &self,
        query_text: &str,
        cache_context: &crate::cache::PlanCacheContext,
        dml_memo_key: Option<PrebindPlanKey>,
        schema_version: Option<u64>,
    ) -> Option<Arc<PhysicalPlan>> {
        let dml_namespace = dml_memo_key.is_some();
        let cached = self
            .plan_cache
            .get_with_context(query_text, cache_context.clone())?;
        if self
            .plan_cache
            .serve_checked(&cached.plan, schema_version)
            .is_ok()
        {
            if let Some(key) = dml_memo_key {
                self.dml_plan_memo.store(key, cached.plan.clone());
            }
            return Some(cached.plan.clone());
        }
        self.record_shared_checked_failure(dml_namespace);
        None
    }

    /// Deterministic hash of the live partitioning configuration used to
    /// scope plan-cache entries.  Toggling/enabling partitioning, changing
    /// worker count, thresholds, or the trusted vertex-id range produces a
    /// different hash so cached plans cannot be reused under a
    /// different layout policy.
    pub(crate) fn partitioning_config_hash(config: &PartitioningConfig) -> u64 {
        partitioning_config_hash_inner(config)
    }

    /// Build a `MetadataContext` for the current space scoped to the schema
    /// objects referenced by the bound statement.
    ///
    /// Only the referenced tags, edge types, and their indexes are loaded, so
    /// planning does not pay the cost of the full space schema on every query.
    fn build_metadata_context(
        &self,
        query_context: &QueryContext,
        bound: &BoundStatement,
    ) -> Option<crate::metadata::MetadataContext> {
        use crate::metadata::{
            EdgeTypeMetadata, IndexMetadata, IndexType, MetadataContext, PropertyDefinition,
            PropertyType, TagMetadata,
        };

        let space_name = query_context
            .space_name()
            .or_else(|| query_context.request_context().space_name.clone())?;
        let space_id = query_context.space_id().unwrap_or(0);

        let (referenced_tags, referenced_edges, full_load) = referenced_schema_objects(bound);

        let mut metadata = MetadataContext::new();

        if let Some(schema_manager) = &self.schema_manager {
            if full_load {
                if let Ok(tags) = schema_manager.list_tags(&space_name) {
                    for tag in tags {
                        let mut tag_metadata = TagMetadata::new(tag.tag_name.clone(), space_id)
                            .with_tag_id(tag.tag_id);
                        for prop in &tag.properties {
                            tag_metadata.properties.push(PropertyDefinition::new(
                                prop.name.clone(),
                                PropertyType::from(prop.data_type.clone()),
                            ));
                        }
                        metadata.set_tag_metadata(tag.tag_name.clone(), tag_metadata);
                    }
                }
                if let Ok(edge_types) = schema_manager.list_edge_types(&space_name) {
                    for edge_type in edge_types {
                        let mut edge_metadata =
                            EdgeTypeMetadata::new(edge_type.edge_type_name.clone(), space_id);
                        for prop in &edge_type.properties {
                            edge_metadata.properties.push(PropertyDefinition::new(
                                prop.name.clone(),
                                PropertyType::from(prop.data_type.clone()),
                            ));
                        }
                        metadata.set_edge_type_metadata(
                            edge_type.edge_type_name.clone(),
                            edge_metadata,
                        );
                    }
                }
            } else {
                let pruned_props = referenced_property_names(bound, false);
                for tag_name in &referenced_tags {
                    if let Ok(Some(tag)) = schema_manager.get_tag(&space_name, tag_name) {
                        let mut tag_metadata = TagMetadata::new(tag.tag_name.clone(), space_id)
                            .with_tag_id(tag.tag_id);
                        for prop in &tag.properties {
                            let keep = match pruned_props.as_ref() {
                                None => true,
                                Some(set) if set.is_empty() => false,
                                Some(set) => set.contains(&prop.name) || prop.name == "id",
                            };
                            if keep {
                                tag_metadata.properties.push(PropertyDefinition::new(
                                    prop.name.clone(),
                                    PropertyType::from(prop.data_type.clone()),
                                ));
                            }
                        }
                        metadata.set_tag_metadata(tag.tag_name.clone(), tag_metadata);
                    }
                }
                for edge_type_name in &referenced_edges {
                    if let Ok(Some(edge_type)) =
                        schema_manager.get_edge_type(&space_name, edge_type_name)
                    {
                        let mut edge_metadata =
                            EdgeTypeMetadata::new(edge_type.edge_type_name.clone(), space_id);
                        for prop in &edge_type.properties {
                            let keep = match pruned_props.as_ref() {
                                None => true,
                                Some(set) if set.is_empty() => false,
                                Some(set) => set.contains(&prop.name),
                            };
                            if keep {
                                edge_metadata.properties.push(PropertyDefinition::new(
                                    prop.name.clone(),
                                    PropertyType::from(prop.data_type.clone()),
                                ));
                            }
                        }
                        metadata.set_edge_type_metadata(
                            edge_type.edge_type_name.clone(),
                            edge_metadata,
                        );
                    }
                }
            }
        }

        let index_manager = self.index_manager.clone().or_else(|| {
            self.storage
                .as_ref()
                .and_then(|storage| storage.read().get_index_metadata_manager())
        });
        if let Some(index_manager) = index_manager {
            if let Ok(indexes) = index_manager.list_tag_indexes(space_id) {
                for index in indexes {
                    if !full_load
                        && !referenced_tags
                            .iter()
                            .any(|t| t.as_str() == index.schema_name.as_str())
                    {
                        continue;
                    }
                    let field_name = index
                        .fields
                        .first()
                        .map(|f| f.name.clone())
                        .unwrap_or_default();
                    let mut index_metadata = IndexMetadata::new(
                        index.name.clone(),
                        space_id,
                        index.schema_name.clone(),
                        field_name,
                        IndexType::Property,
                    );
                    index_metadata.index_id = index.id;
                    metadata.set_index_metadata(index.name.clone(), index_metadata);
                }
            }
            if let Ok(indexes) = index_manager.list_edge_indexes(space_id) {
                for index in indexes {
                    if !full_load
                        && !referenced_edges
                            .iter()
                            .any(|e| e.as_str() == index.schema_name.as_str())
                    {
                        continue;
                    }
                    let field_name = index
                        .fields
                        .first()
                        .map(|f| f.name.clone())
                        .unwrap_or_default();
                    let mut index_metadata = IndexMetadata::new(
                        index.name.clone(),
                        space_id,
                        index.schema_name.clone(),
                        field_name,
                        IndexType::Property,
                    );
                    index_metadata.index_id = index.id;
                    index_metadata.is_edge = true;
                    metadata.set_index_metadata(index.name.clone(), index_metadata);
                }
            }
        }

        // Vector indexes live in the sync coordinator's logical-index registry,
        // not in the storage property-index manager. Statement-level names are
        // recorded there at CREATE time so they can be resolved back to their
        // (space_id, tag, field) location during planning.
        #[cfg(feature = "vector")]
        if let Some(coordinator) = &self.vector_coordinator {
            for wrapper in coordinator.list_indexes() {
                if let Some(name) = wrapper.index_name {
                    if wrapper.space_id != space_id || wrapper.tag_name.is_empty() {
                        continue;
                    }
                    let index_metadata = IndexMetadata::new(
                        name.clone(),
                        space_id,
                        wrapper.tag_name,
                        wrapper.field_name,
                        IndexType::Vector,
                    );
                    metadata.set_index_metadata(name, index_metadata);
                }
            }
        }

        // Fulltext indexes live in the FulltextIndexManager's in-memory registry.
        // Statement-level names are recorded there at CREATE time so they can be
        // resolved back to their (space_id, tag, field) location during planning.
        #[cfg(feature = "fulltext")]
        if let Some(manager) = &self.fulltext_manager {
            for ft_meta in manager.list_indexes() {
                if ft_meta.space_id != space_id || ft_meta.tag_name.is_empty() {
                    continue;
                }
                let index_metadata = IndexMetadata::new(
                    ft_meta.index_name.clone(),
                    space_id,
                    ft_meta.tag_name,
                    ft_meta.field_name,
                    IndexType::Fulltext,
                );
                metadata.set_index_metadata(ft_meta.index_name, index_metadata);
            }
        }

        let tag_names: Vec<String> = metadata
            .get_all_tags()
            .map(|t| t.tag_name.clone())
            .collect();
        for tag_name in tag_names {
            let indexes: Vec<String> = metadata
                .get_all_indexes()
                .filter(|i| !i.is_edge && i.tag_name == tag_name)
                .map(|i| i.index_name.clone())
                .collect();
            if let Some(tag_metadata) = metadata.get_tag_metadata_mut(&tag_name) {
                tag_metadata.indexes = indexes;
            }
        }

        let edge_type_names: Vec<String> = metadata
            .get_all_edge_types()
            .map(|t| t.edge_type.clone())
            .collect();
        for edge_type_name in edge_type_names {
            let indexes: Vec<String> = metadata
                .get_all_indexes()
                .filter(|i| i.is_edge && i.tag_name == edge_type_name)
                .map(|i| i.index_name.clone())
                .collect();
            if let Some(edge_metadata) = metadata.get_edge_type_metadata_mut(&edge_type_name) {
                edge_metadata.indexes = indexes;
            }
        }

        // Register the index catalog for cost-based index selection. The
        // optimizer engine has no schema access, so the per-query metadata
        // context (which only loads referenced objects) feeds the catalog.
        let stats_manager = self.optimizer_engine.stats_manager();
        for tag_metadata in metadata.get_all_tags() {
            let mut indexes = Vec::new();
            for index_name in &tag_metadata.indexes {
                if let Some(index_meta) = metadata.get_index_metadata(index_name) {
                    indexes.push(linkrs_core::types::Index {
                        id: index_meta.index_id,
                        name: index_meta.index_name.clone(),
                        space_id,
                        schema_name: index_meta.tag_name.clone(),
                        fields: Vec::new(),
                        properties: vec![index_meta.field_name.clone()],
                        index_type: linkrs_core::types::IndexType::TagIndex,
                        status: linkrs_core::types::IndexStatus::Active,
                        is_unique: false,
                        comment: None,
                        covering: false,
                        partial_condition: None,
                    });
                }
            }
            stats_manager.register_tag_indexes(
                &space_name,
                &tag_metadata.tag_name,
                tag_metadata.tag_id as i32,
                indexes,
            );
        }

        Some(metadata)
    }

    pub(crate) fn build_physical_plan(
        &self,
        plan: &crate::planning::plan::ExecutionPlan,
        query_context: &QueryContext,
    ) -> DBResult<(Arc<PhysicalPlan>, u64, u64)> {
        let root_node = plan.root.as_ref().ok_or_else(|| {
            DBError::from(QueryError::execution("Empty execution plan".to_string()))
        })?;

        let snapshot_start = std::time::Instant::now();
        let exec_ctx = self.build_execution_context(query_context);
        let snapshot_us = snapshot_start.elapsed().as_micros() as u64;
        let assemble_start = std::time::Instant::now();
        let mut build_ctx = PhysicalPlanBuildContext::from_execution_context(&exec_ctx);
        if let Some(schema) = build_ctx.schema.as_mut() {
            schema.layout_version = self
                .schema_generation
                .load(std::sync::atomic::Ordering::Relaxed);
        }
        build_ctx.parameter_schema = self.parameter_schema(query_context);
        build_ctx.partition_spec = plan.partition_spec().cloned();
        build_ctx.diagnostics = plan.diagnostics.clone();
        build_ctx.statistics_summary = self.statistics_settings_summary();
        let physical_plan = PhysicalPlanBuilder::build(root_node, &mut build_ctx, &exec_ctx)
            .map_err(|e| DBError::from(QueryError::execution(e.to_string())))?;

        PhysicalPlanValidator::validate(&physical_plan)
            .map_err(|e| DBError::from(QueryError::execution(e.to_string())))?;

        let assemble_us = assemble_start.elapsed().as_micros() as u64;
        Ok((Arc::new(physical_plan), snapshot_us, assemble_us))
    }

    fn parameter_schema(&self, query_context: &QueryContext) -> ParameterSchema {
        let request = query_context.request_context();
        let mut seen = std::collections::HashSet::new();
        let params = self
            .param_handler
            .extract_params(&request.query)
            .into_iter()
            .filter_map(|position| {
                let name = position.name.unwrap_or_else(|| position.index.to_string());
                if !seen.insert(name.clone()) {
                    return None;
                }
                let value_type = request.parameters.get(&name).map(|value| value.data_type());
                Some(ParameterDesc {
                    name,
                    slot: ParameterSlot(seen.len() - 1),
                    value_type,
                    nullable: false,
                    default: None,
                })
            })
            .collect();
        ParameterSchema::new(params)
    }
}

/// Property names referenced by a bound statement, for early projection pruning.
///
/// Returns `None` when the statement may need whole entities (bare variable
/// returns, star projections, or unintrospectable shapes) so the caller
/// keeps the full property list. Returns `Some(set)` (possibly empty for
/// pure `COUNT`) when only the listed top-level properties are observed.
/// Unknown nodes and subqueries fall back to `None` (full load).
/// Property names referenced by a bound statement, for column pruning.
///
/// `include_write_shapes` selects the caller semantics. The metadata path
/// passes `false`: write shapes stay unknown (`None`) there so execution
/// metadata keeps its established full-shape behavior. The statistics path
/// passes `true`: write shapes resolve their touched columns exactly, so
/// write-heavy workloads skip full-width property sampling on every
/// epoch-threshold crossing.
pub(crate) fn referenced_property_names(
    bound: &crate::binder::BoundStatement,
    include_write_shapes: bool,
) -> Option<std::collections::HashSet<String>> {
    use crate::binder::bound::BoundExpression;
    use crate::binder::bound::BoundStatement;
    fn collect_expr(
        expr: &BoundExpression,
        out: &mut std::collections::HashSet<String>,
        bare_var: &mut bool,
        include_write_shapes: bool,
    ) {
        match expr {
            BoundExpression::Property {
                object, property, ..
            } => {
                out.insert(property.clone());
                collect_expr_nobare(object, out, bare_var, include_write_shapes);
            }
            BoundExpression::TagProperty { property, .. }
            | BoundExpression::EdgeProperty { property, .. } => {
                out.insert(property.clone());
            }
            BoundExpression::StructField { base, .. } => {
                collect_expr(base, out, bare_var, include_write_shapes);
            }
            BoundExpression::Variable(_, _) => {
                *bare_var = true;
            }
            BoundExpression::BinaryOp { left, right, .. } => {
                collect_expr(left, out, bare_var, include_write_shapes);
                collect_expr(right, out, bare_var, include_write_shapes);
            }
            BoundExpression::UnaryOp { operand, .. }
            | BoundExpression::Cast { expr: operand, .. } => {
                collect_expr(operand, out, bare_var, include_write_shapes);
            }
            BoundExpression::Function(f) => {
                for arg in &f.args {
                    collect_expr(arg, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Aggregate(a) => {
                for arg in &a.arguments {
                    collect_expr(arg, out, bare_var, include_write_shapes);
                }
                if let Some(filter) = &a.filter {
                    collect_expr(filter, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::List(items, _) => {
                for item in items {
                    collect_expr(item, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Map(entries, _) => {
                for (_, value) in entries {
                    collect_expr(value, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Case {
                expr,
                when_then,
                else_expr,
                ..
            } => {
                if let Some(e) = expr {
                    collect_expr(e, out, bare_var, include_write_shapes);
                }
                for (when, then) in when_then {
                    collect_expr(when, out, bare_var, include_write_shapes);
                    collect_expr(then, out, bare_var, include_write_shapes);
                }
                if let Some(e) = else_expr {
                    collect_expr(e, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Subscript {
                collection, index, ..
            } => {
                collect_expr(collection, out, bare_var, include_write_shapes);
                collect_expr(index, out, bare_var, include_write_shapes);
            }
            BoundExpression::WindowFunction {
                args,
                over_partition_by,
                over_order_by,
                ..
            } => {
                for e in args.iter().chain(over_partition_by).chain(over_order_by) {
                    collect_expr(e, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Predicate { args, .. } => {
                for arg in args {
                    collect_expr(arg, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::ListComprehension {
                source,
                filter,
                map,
                ..
            } => {
                collect_expr(source, out, bare_var, include_write_shapes);
                if let Some(f) = filter {
                    collect_expr(f, out, bare_var, include_write_shapes);
                }
                if let Some(m) = map {
                    collect_expr(m, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Reduce {
                initial,
                source,
                mapping,
                ..
            } => {
                collect_expr(initial, out, bare_var, include_write_shapes);
                collect_expr(source, out, bare_var, include_write_shapes);
                collect_expr(mapping, out, bare_var, include_write_shapes);
            }
            BoundExpression::Path(items, _) | BoundExpression::PathBuild(items, _) => {
                for item in items {
                    collect_expr(item, out, bare_var, include_write_shapes);
                }
            }
            BoundExpression::Subquery { query, .. }
            | BoundExpression::Exists { query, .. }
            | BoundExpression::In {
                subquery: query, ..
            }
            | BoundExpression::CountSubquery { query, .. } => {
                if collect_stmt(query, out, include_write_shapes).is_none() {
                    *bare_var = true;
                }
            }
            BoundExpression::Lambda { body, .. } => {
                collect_expr(body, out, bare_var, include_write_shapes);
            }
            BoundExpression::Literal(..)
            | BoundExpression::Label(_)
            | BoundExpression::ParameterRef(..)
            | BoundExpression::SessionVariable(..)
            | BoundExpression::Vector(_)
            | BoundExpression::Pattern(_) => {}
        }
    }
    fn collect_expr_nobare(
        expr: &BoundExpression,
        out: &mut std::collections::HashSet<String>,
        bare_var: &mut bool,
        include_write_shapes: bool,
    ) {
        match expr {
            BoundExpression::Variable(_, _) => {}
            _ => collect_expr(expr, out, bare_var, include_write_shapes),
        }
    }
    fn collect_projection(
        items: &[crate::binder::bound::BoundProjectionItem],
        out: &mut std::collections::HashSet<String>,
        bare_var: &mut bool,
        pure_count: &mut bool,
        include_write_shapes: bool,
    ) {
        for item in items {
            match &item.expression {
                BoundExpression::Aggregate(_) => {}
                _ => {
                    *pure_count = false;
                }
            }
            collect_expr(&item.expression, out, bare_var, include_write_shapes);
        }
    }
    fn collect_stmt(
        stmt: &BoundStatement,
        out: &mut std::collections::HashSet<String>,
        include_write_shapes: bool,
    ) -> Option<bool> {
        let mut bare_var = false;
        let mut pure_count = true;
        match stmt {
            BoundStatement::Match(m) => {
                if let Some(w) = &m.where_clause {
                    pure_count = false;
                    collect_expr(&w.condition, out, &mut bare_var, include_write_shapes);
                }
                if let Some(r) = &m.return_clause {
                    collect_projection(
                        &r.items,
                        out,
                        &mut bare_var,
                        &mut pure_count,
                        include_write_shapes,
                    );
                    if let Some(w) = &r.where_clause {
                        pure_count = false;
                        collect_expr(w, out, &mut bare_var, include_write_shapes);
                    }
                } else {
                    pure_count = false;
                }
                if m.order_by.is_some() || m.limit.is_some() || m.skip.is_some() {
                    pure_count = false;
                }
            }
            BoundStatement::Return(r) => {
                collect_projection(
                    &r.items,
                    out,
                    &mut bare_var,
                    &mut pure_count,
                    include_write_shapes,
                );
            }
            BoundStatement::With(w) => {
                collect_projection(
                    &w.items,
                    out,
                    &mut bare_var,
                    &mut pure_count,
                    include_write_shapes,
                );
                if let Some(c) = &w.condition {
                    collect_expr(c, out, &mut bare_var, include_write_shapes);
                    pure_count = false;
                }
            }
            BoundStatement::Unwind(u) => {
                collect_expr(&u.expression, out, &mut bare_var, include_write_shapes);
                pure_count = false;
            }
            BoundStatement::GroupBy(g) => {
                for k in &g.keys {
                    collect_expr(k, out, &mut bare_var, include_write_shapes);
                }
                for a in &g.aggregates {
                    for arg in &a.arguments {
                        collect_expr(arg, out, &mut bare_var, include_write_shapes);
                    }
                }
                pure_count = false;
            }
            BoundStatement::Filter(f) => {
                collect_expr(&f.condition, out, &mut bare_var, include_write_shapes);
                pure_count = false;
            }
            BoundStatement::Yield(y) => {
                collect_projection(
                    &y.items,
                    out,
                    &mut bare_var,
                    &mut pure_count,
                    include_write_shapes,
                );
            }
            BoundStatement::Collect(c) => {
                collect_projection(
                    &c.items,
                    out,
                    &mut bare_var,
                    &mut pure_count,
                    include_write_shapes,
                );
            }
            BoundStatement::Pipe(p) => {
                for s in &p.statements {
                    if collect_stmt(s, out, include_write_shapes).is_none() {
                        return None;
                    }
                }
                return Some(true);
            }
            BoundStatement::SetOperation(s) => {
                if collect_stmt(&s.left, out, include_write_shapes).is_none()
                    || collect_stmt(&s.right, out, include_write_shapes).is_none()
                {
                    return None;
                }
                return Some(true);
            }
            BoundStatement::Assignment(a) => {
                if collect_stmt(&a.statement, out, include_write_shapes).is_none() {
                    return None;
                }
                return Some(true);
            }
            // Write shapes scope property sampling to the columns they
            // touch: their targets resolve exactly, and leaving them at
            // `None` forces write-heavy workloads (single-row MERGE)
            // through full-width property sampling on every
            // epoch-threshold crossing. Value expressions still
            // contribute their referenced properties; shapes with nothing
            // to name fall through to the shared tail (empty set skips,
            // bare variables fall back to full).
            BoundStatement::Merge(m) => {
                if !include_write_shapes {
                    return None;
                }
                fn collect_pattern_vertex(
                    vertex: &crate::binder::bound::BoundPatternVertex,
                    out: &mut std::collections::HashSet<String>,
                    bare_var: &mut bool,
                    include_write_shapes: bool,
                ) {
                    if let Some(props) = &vertex.properties {
                        for (name, value) in props {
                            out.insert(name.clone());
                            collect_expr(value, out, bare_var, include_write_shapes);
                        }
                    }
                }
                match &m.pattern {
                    crate::binder::bound::BoundMergePattern::Node(vertex) => {
                        collect_pattern_vertex(vertex, out, &mut bare_var, include_write_shapes)
                    }
                    crate::binder::bound::BoundMergePattern::Edge { src, edge, dst } => {
                        collect_pattern_vertex(src, out, &mut bare_var, include_write_shapes);
                        collect_pattern_vertex(dst, out, &mut bare_var, include_write_shapes);
                        if let Some(props) = &edge.properties {
                            for (name, value) in props {
                                out.insert(name.clone());
                                collect_expr(value, out, &mut bare_var, include_write_shapes);
                            }
                        }
                    }
                }
                for assignment in m.on_create.iter().chain(m.on_match.iter()) {
                    out.insert(assignment.property.clone());
                    collect_expr(&assignment.value, out, &mut bare_var, include_write_shapes);
                    if let Some(target) = &assignment.target {
                        collect_expr(target, out, &mut bare_var, include_write_shapes);
                    }
                    if let Some(object) = &assignment.object {
                        collect_expr(object, out, &mut bare_var, include_write_shapes);
                    }
                }
                pure_count = false;
            }
            BoundStatement::Set(set) => {
                if !include_write_shapes {
                    return None;
                }
                for assignment in &set.assignments {
                    out.insert(assignment.property.clone());
                    collect_expr(&assignment.value, out, &mut bare_var, include_write_shapes);
                    if let Some(target) = &assignment.target {
                        collect_expr(target, out, &mut bare_var, include_write_shapes);
                    }
                    if let Some(object) = &assignment.object {
                        collect_expr(object, out, &mut bare_var, include_write_shapes);
                    }
                }
                pure_count = false;
            }
            BoundStatement::Remove(remove) => {
                if !include_write_shapes {
                    return None;
                }
                for item in &remove.items {
                    collect_expr(item, out, &mut bare_var, include_write_shapes);
                }
                pure_count = false;
            }
            BoundStatement::Insert(insert) => {
                if !include_write_shapes {
                    return None;
                }
                match &insert.target {
                    crate::binder::bound::BoundInsertTarget::Vertices { tag, values } => {
                        for name in &tag.prop_names {
                            out.insert(name.clone());
                        }
                        for row in values {
                            collect_expr(&row.vid, out, &mut bare_var, include_write_shapes);
                            for value in &row.values {
                                collect_expr(value, out, &mut bare_var, include_write_shapes);
                            }
                        }
                    }
                    crate::binder::bound::BoundInsertTarget::Edge {
                        prop_names, edges, ..
                    } => {
                        for name in prop_names {
                            out.insert(name.clone());
                        }
                        for (src, dst, rank, props) in edges {
                            collect_expr(src, out, &mut bare_var, include_write_shapes);
                            collect_expr(dst, out, &mut bare_var, include_write_shapes);
                            if let Some(rank) = rank {
                                collect_expr(rank, out, &mut bare_var, include_write_shapes);
                            }
                            for prop in props {
                                collect_expr(prop, out, &mut bare_var, include_write_shapes);
                            }
                        }
                    }
                }
                pure_count = false;
            }
            BoundStatement::Update(update) => {
                if !include_write_shapes {
                    return None;
                }
                match &update.target {
                    crate::binder::bound::BoundUpdateTarget::Vertex(expr) => {
                        collect_expr(expr, out, &mut bare_var, include_write_shapes);
                    }
                    crate::binder::bound::BoundUpdateTarget::Edge(edge_target) => {
                        collect_expr(&edge_target.src, out, &mut bare_var, include_write_shapes);
                        collect_expr(&edge_target.dst, out, &mut bare_var, include_write_shapes);
                        if let Some(rank) = &edge_target.rank {
                            collect_expr(rank, out, &mut bare_var, include_write_shapes);
                        }
                    }
                    crate::binder::bound::BoundUpdateTarget::TagOnVertex { vid, .. } => {
                        collect_expr(vid, out, &mut bare_var, include_write_shapes);
                    }
                    crate::binder::bound::BoundUpdateTarget::Tag(_) => {}
                }
                for assignment in &update.assignments {
                    out.insert(assignment.property.clone());
                    collect_expr(&assignment.value, out, &mut bare_var, include_write_shapes);
                    if let Some(target) = &assignment.target {
                        collect_expr(target, out, &mut bare_var, include_write_shapes);
                    }
                    if let Some(object) = &assignment.object {
                        collect_expr(object, out, &mut bare_var, include_write_shapes);
                    }
                }
                if let Some(where_clause) = &update.where_clause {
                    collect_expr(where_clause, out, &mut bare_var, include_write_shapes);
                }
                pure_count = false;
            }
            BoundStatement::Delete(delete) => {
                if !include_write_shapes {
                    return None;
                }
                match &delete.target {
                    crate::binder::bound::BoundDeleteTarget::Vertices { ids, .. } => {
                        for id in ids {
                            collect_expr(id, out, &mut bare_var, include_write_shapes);
                        }
                    }
                    crate::binder::bound::BoundDeleteTarget::Edges { edges, .. } => {
                        for (src, dst, rank) in edges {
                            collect_expr(src, out, &mut bare_var, include_write_shapes);
                            collect_expr(dst, out, &mut bare_var, include_write_shapes);
                            if let Some(rank) = rank {
                                collect_expr(rank, out, &mut bare_var, include_write_shapes);
                            }
                        }
                    }
                    crate::binder::bound::BoundDeleteTarget::Index(_) => {}
                }
                pure_count = false;
            }
            _ => return None,
        }
        if bare_var && out.is_empty() && !pure_count {
            return None;
        }
        Some(pure_count)
    }
    let mut out = std::collections::HashSet::new();
    match collect_stmt(bound, &mut out, include_write_shapes) {
        None => None,
        Some(_) => Some(out),
    }
}

/// Table names referenced by a bound statement, for query-scoped degree sampling.
///
/// Returns `None` when the shape cannot be scoped exactly (untyped node
/// patterns, full-space loads) so the caller samples every table.
/// Returns `Some(set)` otherwise; an empty set means the query touches no
/// table and skips all degree sampling. Expression-subquery tables are not
/// tracked here; unknown shapes are already excluded by the caller through
/// the column-pruning fallback.
pub(crate) fn stats_table_allowlist(
    bound: &crate::binder::BoundStatement,
) -> Option<std::collections::HashSet<String>> {
    if bound_has_untyped_node(bound) {
        return None;
    }
    let (tags, edges, full_load) = referenced_schema_objects(bound);
    if full_load {
        return None;
    }
    let mut out = std::collections::HashSet::new();
    out.extend(tags);
    out.extend(edges);
    Some(out)
}

/// Whether any match pattern in the statement leaves a node untyped: such
/// shapes may touch any tag, so table-scoped sampling falls back to full.
fn bound_has_untyped_node(bound: &crate::binder::BoundStatement) -> bool {
    use crate::binder::bound::{BoundMergePattern, BoundStatement};
    match bound {
        BoundStatement::Match(match_stmt) => match_stmt
            .query_graph
            .nodes
            .iter()
            .any(|node| node.tags.is_empty()),
        BoundStatement::Merge(merge) => match &merge.pattern {
            BoundMergePattern::Node(vertex) => vertex.labels.is_empty(),
            BoundMergePattern::Edge { src, edge, dst } => {
                src.labels.is_empty() || dst.labels.is_empty() || edge.edge_types.is_empty()
            }
        },
        BoundStatement::Pipe(pipe) => pipe.statements.iter().any(bound_has_untyped_node),
        BoundStatement::SetOperation(set_op) => {
            bound_has_untyped_node(&set_op.left) || bound_has_untyped_node(&set_op.right)
        }
        BoundStatement::Assignment(assignment) => bound_has_untyped_node(&assignment.statement),
        _ => false,
    }
}

/// Whether the bound shape writes through exact schema targets
/// (Insert/Update/Delete/Merge), possibly nested in clause pipes. Such
/// shapes take the table allowlist without the property-pruning gate:
/// referenced_schema_objects resolves their targets exactly, and any
/// untyped pattern inside still falls back to full sampling through
/// bound_has_untyped_node.
/// Whether every clause of the bound shape writes and none reads:
/// the write delta applies only here, because a single read clause
/// (a pipe sibling, a set-operation arm) must keep read freshness.
fn bound_is_pure_write_shape(bound: &crate::binder::BoundStatement) -> bool {
    use crate::binder::bound::BoundStatement;
    match bound {
        BoundStatement::Insert(_)
        | BoundStatement::Update(_)
        | BoundStatement::Delete(_)
        | BoundStatement::Merge(_)
        | BoundStatement::Set(_)
        | BoundStatement::Remove(_) => true,
        BoundStatement::Pipe(pipe) => {
            !pipe.statements.is_empty() && pipe.statements.iter().all(bound_is_pure_write_shape)
        }
        BoundStatement::Assignment(assignment) => bound_is_pure_write_shape(&assignment.statement),
        _ => false,
    }
}

fn bound_is_write_shape(bound: &crate::binder::BoundStatement) -> bool {
    use crate::binder::bound::BoundStatement;
    match bound {
        BoundStatement::Insert(_)
        | BoundStatement::Update(_)
        | BoundStatement::Delete(_)
        | BoundStatement::Merge(_)
        | BoundStatement::Set(_)
        | BoundStatement::Remove(_) => true,
        BoundStatement::Pipe(pipe) => pipe.statements.iter().any(bound_is_write_shape),
        BoundStatement::SetOperation(set_op) => {
            bound_is_write_shape(&set_op.left) || bound_is_write_shape(&set_op.right)
        }
        BoundStatement::Assignment(assignment) => bound_is_write_shape(&assignment.statement),
        _ => false,
    }
}

/// Collect dependent table names from a BoundStatement for cache invalidation.
fn collect_dependent_tables(bound: &crate::binder::BoundStatement) -> Vec<String> {
    let (tags, edges, _) = referenced_schema_objects(bound);
    let mut tables = tags;
    tables.extend(edges);
    tables
}

/// Split the schema objects referenced by a bound statement into referenced
/// tag names and edge-type names, used to scope lazy metadata loading.
///
/// DQL references must be exact because planners consume the metadata
/// context. DML references are extracted from the bound targets so
/// single-tag writes avoid full-space loading; DML planners ignore the
/// metadata context today, so precise scoping only reduces load. For
/// composite statements (`Pipe` / `SetOperation`) the references are merged
/// from the child statements. Statements bound as [`BoundStatement::Other`]
/// (DDL / management / fulltext / vector / EXPLAIN) cannot be
/// introspected and must fall back to full-space metadata loading.
fn referenced_schema_objects(
    bound: &crate::binder::BoundStatement,
) -> (Vec<String>, Vec<String>, bool) {
    use crate::binder::bound::{
        BoundDeleteTarget, BoundInsertTarget, BoundLookupTarget, BoundMergePattern, BoundStatement,
        BoundUpdateTarget,
    };

    fn push_unique(target: &mut Vec<String>, name: &str) {
        if !target.iter().any(|t| t.as_str() == name) {
            target.push(name.to_string());
        }
    }

    fn merge(
        tags: &mut Vec<String>,
        edges: &mut Vec<String>,
        other: &(Vec<String>, Vec<String>, bool),
    ) -> bool {
        for name in &other.0 {
            push_unique(tags, name);
        }
        for name in &other.1 {
            push_unique(edges, name);
        }
        other.2
    }

    let mut tags: Vec<String> = Vec::new();
    let mut edges: Vec<String> = Vec::new();

    match bound {
        BoundStatement::Match(match_stmt) => {
            for node in &match_stmt.query_graph.nodes {
                for tag in &node.tags {
                    push_unique(&mut tags, tag.tag_name.as_ref());
                }
            }
            for edge in &match_stmt.query_graph.edges {
                for edge_type in &edge.edge_types {
                    push_unique(&mut edges, edge_type.edge_type_name.as_ref());
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Lookup(lookup) => match &lookup.target {
            BoundLookupTarget::Tag(name) => {
                push_unique(&mut tags, name);
                (tags, edges, false)
            }
            BoundLookupTarget::Edge(name) => {
                push_unique(&mut edges, name);
                (tags, edges, false)
            }
        },
        BoundStatement::Go(go) => {
            if let Some(over) = &go.over {
                for name in over {
                    push_unique(&mut edges, name);
                }
            }
            (tags, edges, false)
        }
        BoundStatement::FetchVertices(fetch) => {
            if let Some(name) = &fetch.tag_name {
                push_unique(&mut tags, name);
            }
            (tags, edges, false)
        }
        BoundStatement::FetchEdges(fetch) => {
            push_unique(&mut edges, &fetch.edge_type);
            (tags, edges, false)
        }
        BoundStatement::FindPath(path) => {
            if let Some((over, _)) = &path.over {
                for name in over {
                    push_unique(&mut edges, name);
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Subgraph(subgraph) => {
            if let Some((over, _)) = &subgraph.over {
                for name in over {
                    push_unique(&mut edges, name);
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Pipe(pipe) => {
            let mut full = false;
            for stmt in &pipe.statements {
                full |= merge(&mut tags, &mut edges, &referenced_schema_objects(stmt));
            }
            (tags, edges, full)
        }
        BoundStatement::SetOperation(set_op) => {
            let full = merge(
                &mut tags,
                &mut edges,
                &referenced_schema_objects(&set_op.left),
            ) | merge(
                &mut tags,
                &mut edges,
                &referenced_schema_objects(&set_op.right),
            );
            (tags, edges, full)
        }
        BoundStatement::Assignment(assignment) => referenced_schema_objects(&assignment.statement),
        BoundStatement::Return(_)
        | BoundStatement::With(_)
        | BoundStatement::Unwind(_)
        | BoundStatement::GroupBy(_)
        | BoundStatement::Filter(_)
        | BoundStatement::Yield(_)
        | BoundStatement::Collect(_)
        | BoundStatement::AssignVariable(_) => (tags, edges, false),
        BoundStatement::Insert(insert) => {
            match &insert.target {
                BoundInsertTarget::Vertices { tag, .. } => {
                    push_unique(&mut tags, &tag.tag_name);
                }
                BoundInsertTarget::Edge { edge_name, .. } => {
                    push_unique(&mut edges, edge_name);
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Update(update) => {
            match &update.target {
                BoundUpdateTarget::Tag(name) => {
                    push_unique(&mut tags, name);
                }
                BoundUpdateTarget::TagOnVertex { tag_name, .. } => {
                    push_unique(&mut tags, tag_name);
                }
                BoundUpdateTarget::Edge(edge) => {
                    if let Some(name) = &edge.edge_type {
                        push_unique(&mut edges, name);
                    }
                }
                BoundUpdateTarget::Vertex(_) => {}
            }
            (tags, edges, false)
        }
        BoundStatement::Delete(delete) => {
            match &delete.target {
                BoundDeleteTarget::Vertices { tag, .. } => {
                    push_unique(&mut tags, tag);
                }
                BoundDeleteTarget::Edges { edge_type, .. } => {
                    if let Some(name) = edge_type {
                        push_unique(&mut edges, name);
                    }
                }
                BoundDeleteTarget::Index(_) => {}
            }
            (tags, edges, false)
        }
        BoundStatement::Merge(merge) => {
            match &merge.pattern {
                BoundMergePattern::Node(vertex) => {
                    for label in &vertex.labels {
                        push_unique(&mut tags, label);
                    }
                }
                BoundMergePattern::Edge { src, edge, dst } => {
                    for label in &src.labels {
                        push_unique(&mut tags, label);
                    }
                    for label in &dst.labels {
                        push_unique(&mut tags, label);
                    }
                    for edge_type in &edge.edge_types {
                        push_unique(&mut edges, edge_type);
                    }
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Copy(copy) => {
            match &copy.target {
                crate::parser::ast::CopyTarget::Vertex(name) => {
                    push_unique(&mut tags, name);
                }
                crate::parser::ast::CopyTarget::Edge(name) => {
                    push_unique(&mut edges, name);
                }
            }
            (tags, edges, false)
        }
        BoundStatement::Set(_) | BoundStatement::Remove(_) => (tags, edges, false),
        // Access-control statements address users, roles and spaces; they
        // never reference a tag or an edge type.
        BoundStatement::CreateUser(_)
        | BoundStatement::DropUser(_)
        | BoundStatement::AlterUser(_)
        | BoundStatement::ChangePassword(_)
        | BoundStatement::Grant(_)
        | BoundStatement::Revoke(_)
        | BoundStatement::DescribeUser(_)
        | BoundStatement::ShowUsers(_)
        | BoundStatement::ShowRoles(_) => (tags, edges, false),
        BoundStatement::Drop(_)
        | BoundStatement::Alter(_)
        | BoundStatement::Show(_)
        | BoundStatement::ShowCreate(_)
        | BoundStatement::Desc(_)
        | BoundStatement::ClearSpace(_)
        | BoundStatement::CreateFulltextIndex(_)
        | BoundStatement::CreateVectorIndex(_)
        | BoundStatement::Explain(_)
        | BoundStatement::Profile(_)
        | BoundStatement::Use(_)
        | BoundStatement::BeginTransaction(_)
        | BoundStatement::Commit(_)
        | BoundStatement::Rollback(_)
        | BoundStatement::Savepoint(_)
        | BoundStatement::ReleaseSavepoint(_) => (tags, edges, true),
        BoundStatement::Other(_) => (tags, edges, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::bound::{BoundMerge, BoundMergePattern, BoundPatternVertex};

    fn merge_node(labels: Vec<String>) -> BoundStatement {
        BoundStatement::Merge(BoundMerge {
            pattern: BoundMergePattern::Node(BoundPatternVertex {
                variable: None,
                labels,
                properties: None,
            }),
            on_create: Vec::new(),
            on_match: Vec::new(),
        })
    }

    #[test]
    fn merge_shape_scopes_stats_properties_but_not_metadata() {
        use crate::binder::bound::BoundAssignment;
        use crate::binder::bound::BoundExpression;
        use linkrs_core::{DataType, Value};
        let merge = BoundStatement::Merge(BoundMerge {
            pattern: BoundMergePattern::Node(BoundPatternVertex {
                variable: None,
                labels: vec!["Person".to_string()],
                properties: Some(vec![(
                    "id".to_string(),
                    BoundExpression::Literal(Value::Int(933), DataType::Int),
                )]),
            }),
            on_create: Vec::new(),
            on_match: vec![BoundAssignment {
                property: "firstName".to_string(),
                value: BoundExpression::Literal(Value::String("ProbeM".into()), DataType::String),
                target: None,
                object: None,
                is_map_overwrite: false,
            }],
        });
        let stats = referenced_property_names(&merge, true).expect("write shape scoped");
        assert!(stats.contains("id"));
        assert!(stats.contains("firstName"));
        assert!(referenced_property_names(&merge, false).is_none());
    }

    #[test]
    fn merge_shape_takes_table_allowlist_untyped_falls_back() {
        let typed = merge_node(vec!["Person".to_string()]);
        assert!(bound_is_write_shape(&typed));
        let allowlist = stats_table_allowlist(&typed).expect("typed merge scoped");
        assert!(allowlist.contains("Person"));
        assert_eq!(allowlist.len(), 1);
        // Untyped merge pattern may touch any tag: full sampling fallback.
        let untyped = merge_node(Vec::new());
        assert!(bound_has_untyped_node(&untyped));
        assert!(stats_table_allowlist(&untyped).is_none());
    }

    #[test]
    fn pure_write_shape_requires_every_clause_writing() {
        use crate::binder::bound::{
            BoundPipeStatement, BoundReturnStatement, BoundSet, BoundSetOperationStatement,
            SetOperationKind,
        };
        let merge = merge_node(vec!["Person".to_string()]);
        assert!(bound_is_pure_write_shape(&merge));
        assert!(bound_is_write_shape(&merge));
        let set = BoundStatement::Set(BoundSet {
            assignments: Vec::new(),
        });
        assert!(bound_is_pure_write_shape(&BoundStatement::Pipe(
            BoundPipeStatement {
                statements: vec![merge.clone(), set],
            }
        )));
        let ret = BoundStatement::Return(BoundReturnStatement {
            items: Vec::new(),
            distinct: false,
            order_by: None,
            skip: None,
            limit: None,
        });
        assert!(!bound_is_pure_write_shape(&BoundStatement::Pipe(
            BoundPipeStatement {
                statements: vec![merge.clone(), ret],
            }
        )));
        assert!(!bound_is_pure_write_shape(&BoundStatement::SetOperation(
            BoundSetOperationStatement {
                left: Box::new(merge.clone()),
                right: Box::new(merge),
                operation: SetOperationKind::Union,
            }
        )));
    }

    #[test]
    fn partitioning_config_hash_covers_economic_gate_terms() {
        let base = PartitioningConfig::default();
        let base_hash = partitioning_config_hash_inner(&base);

        let fixed = PartitioningConfig {
            fixed_overhead_rows: 1,
            scan_fixed_overhead_rows: 0,
            ..base.clone()
        };
        let per_partition = PartitioningConfig {
            per_partition_rows: 1,
            ..base.clone()
        };
        let exchange = PartitioningConfig {
            exchange_row_per_mille: 1,
            ..base.clone()
        };
        let scan_fixed = PartitioningConfig {
            scan_fixed_overhead_rows: 1,
            ..base.clone()
        };

        assert_ne!(base_hash, partitioning_config_hash_inner(&fixed));
        assert_ne!(base_hash, partitioning_config_hash_inner(&per_partition));
        assert_ne!(base_hash, partitioning_config_hash_inner(&exchange));
        assert_ne!(base_hash, partitioning_config_hash_inner(&scan_fixed));
    }
}
