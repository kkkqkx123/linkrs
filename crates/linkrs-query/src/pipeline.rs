mod compiler;
mod diagnostics;
mod execution;
mod frontend;
mod merge_conditional;
pub mod prepared;

use crate::cache::bounded_lru::BoundedLru;
use crate::cache::prebind_plan_memo::{PrebindPlanKey, PrebindPlanMemo};
use crate::cache::{ParameterizedQueryHandler, PlanCacheConfig, PlanCacheContext, QueryPlanCache};
use crate::executor::streaming::pool::SharedScheduler;
use crate::executor::streaming::query_registry::QueryRegistry;
use crate::executor::streaming::SessionTransactionController;
use crate::optimizer::OptimizerEngine;
use crate::query_manager::QueryManager;
use crate::storage::QueryStorage;
use crate::QueryContext;
use linkrs_core::metadata::index_manager::IndexMetadataManager;
use linkrs_core::metadata::SchemaManager;
#[cfg(feature = "fulltext")]
use linkrs_fulltext::manager::FulltextIndexManager;
use linkrs_metrics::StatsManager;
#[cfg(feature = "fulltext")]
use linkrs_sync::fulltext_sync::FulltextSyncCoordinator;
#[cfg(feature = "vector")]
use linkrs_sync::vector_sync::VectorSyncCoordinator;
use linkrs_sync::SyncManager;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Query pipeline chain (sole ordering reference): parse, DML shape templating,
/// template cache lookup, read/write branch binding, request finalization,
/// general scheduling, compile cache, physical build, execution. The stages
/// are split across `frontend`, `compiler` and `execution` by responsibility
/// and must not be reordered or duplicated; later refactors keep this order.
///
/// Capacity of the DML template AST cache. Single-entry caching thrashed on
/// alternating shapes (A,B,A,B re-parsed every time); a small bounded map
/// keeps the common bulk-load shapes resident while bounding memory.
pub(crate) const DML_SHAPE_CACHE_CAP: usize = 16;

/// Capacity of the exact-text read-query AST cache. Repeat executions of
/// one query text share the immutable parse tree and skip the parser;
/// binding still runs per execution so parameters and session state stay
/// exact. Cleared together with the plan cache.
pub(crate) const READ_AST_CACHE_CAP: usize = 64;

/// Capacities of the two independent pre-bind memo instances. Lookup is a
/// linear scan, which is cheap at this size.
pub(crate) const DML_PLAN_MEMO_CAP: usize = DML_SHAPE_CACHE_CAP;
pub(crate) const COMPILED_PLAN_MEMO_CAP: usize = 16;

pub struct QueryPipelineManager<S: QueryStorage + 'static> {
    pub(crate) stats_manager: Arc<StatsManager>,
    pub(crate) optimizer_engine: Arc<OptimizerEngine>,
    pub(crate) plan_cache: Arc<QueryPlanCache>,
    pub(crate) param_handler: ParameterizedQueryHandler,
    pub(crate) schema_manager: Option<Arc<SchemaManager>>,
    pub(crate) index_manager: Option<Arc<dyn IndexMetadataManager>>,
    #[cfg(feature = "fulltext")]
    pub(crate) fulltext_manager: Option<Arc<FulltextIndexManager>>,
    /// Coordinator hosting the same fulltext manager for read-your-writes
    /// search. Present only when a sync layer is wired; management statements
    /// need the manager alone.
    #[cfg(feature = "fulltext")]
    pub(crate) fulltext_coordinator: Option<Arc<FulltextSyncCoordinator>>,
    #[cfg(feature = "vector")]
    pub(crate) vector_coordinator: Option<Arc<VectorSyncCoordinator>>,
    pub(crate) storage: Option<Arc<RwLock<S>>>,
    pub(crate) sync_manager: Option<Arc<SyncManager>>,
    pub(crate) schema_generation: Arc<AtomicU64>,
    pub(crate) index_generation: Arc<AtomicU64>,
    pub(crate) query_registry: Option<Arc<QueryRegistry>>,
    /// Optional global QueryManager shared with the server so per-query runtimes
    /// can forward KILL/finish/progress events into one registry. None until the
    /// assembly installs it after the pipeline is built.
    pub(crate) query_manager: Option<Arc<QueryManager>>,
    /// Engine-level shared scheduler, created once and reused across queries.
    pub(crate) shared_scheduler: Option<Arc<SharedScheduler>>,
    /// Lazily created shared scheduler for direct-pipeline execution
    /// (no explicitly installed scheduler): created once on first
    /// parallel execution instead of spawning a worker pool per query.
    pub(crate) shared_scheduler_lazy: Arc<std::sync::OnceLock<Arc<SharedScheduler>>>,
    pub(crate) session_controller: parking_lot::RwLock<Option<Arc<SessionTransactionController>>>,
    /// Shared macro catalog (user-defined macros), engine-wide.
    ///
    /// Created once with the pipeline manager and shared with every query
    /// through the binder (expansion), parser-adjacent planning and the
    /// execution runtime (DDL). Persistence/WAL backends can be attached by
    /// replacing this instance before serving queries.
    pub macro_manager: Arc<linkrs_core::metadata::MacroManager>,
    /// Shared type-alias catalog (user-defined types), engine-wide.
    ///
    /// Threaded the same way as [`Self::macro_manager`].
    pub type_alias_manager: Arc<linkrs_core::metadata::TypeAliasManager>,
    /// Shared sequence catalog (named sequences for `curr_val`/`next_val`),
    /// engine-wide.
    ///
    /// Threaded the same way as [`Self::macro_manager`].
    pub sequence_manager: Arc<linkrs_core::metadata::SequenceManager>,
    /// Serializes statistics collection to prevent concurrent re-collection.
    pub(crate) statistics_collect_lock: Arc<parking_lot::Mutex<()>>,
    /// True while a background cold-start collection is in flight, so
    /// concurrent first queries do not spawn duplicate collectors.
    pub(crate) statistics_collect_inflight: Arc<AtomicBool>,
    /// Microseconds spent in the last statistics collection pass.
    pub(crate) last_statistics_collection_us: Arc<AtomicU64>,
    /// Times a non-forced collection was skipped due to lock contention.
    pub(crate) statistics_collection_skips: Arc<AtomicU64>,
    /// Sample cap for per-tag/per-edge-type degree estimation during collection.
    pub(crate) statistics_sample_limit: usize,
    /// Minimum data-epoch advance that triggers an automatic refresh.
    ///
    /// The epoch bumps on every write, so without a threshold any commit
    /// invalidates statistics and the next query pays a full re-collection.
    /// Smaller advances reuse the last collection; explicit ANALYZE still
    /// forces a refresh.
    pub(crate) statistics_min_epoch_delta: u64,
    /// Display label of the global cost profile (e.g. `Ssd`); empty until
    /// the assembly provides one. Only used for EXPLAIN observability.
    pub(crate) default_cost_profile_label: String,
    /// Display labels of per-space cost profile overrides (space -> label).
    pub(crate) space_cost_profile_labels: HashMap<String, String>,
    pub(crate) dml_shape_cache_enabled: bool,
    /// Pre-bind identity for shape-normalized DML. Serving validates the
    /// layout separately because the key carries no partition fingerprint.
    pub(crate) dml_plan_memo: PrebindPlanMemo<PrebindPlanKey>,
    /// Read-only pre-bind identity extended with the optimizer epochs that
    /// are only known after planning. Kept in its own instance so hot DML
    /// shapes cannot evict read plans.
    pub(crate) compiled_plan_memo: PrebindPlanMemo<CompiledPlanMemoKey>,
    /// Bumped by every statistics collection so an explicit ANALYZE retires
    /// plans priced under the previous statistics snapshot.
    pub(crate) plan_stats_epoch: Arc<AtomicU64>,
    /// Parsed ASTs of normalized DML templates (`INSERT ... VALUES
    /// (@__dml_0, ...)`), avoiding a re-parse per execution. Bounded
    /// multi-entry map keyed by exact normalized text. Unlike plan memos it
    /// survives DDL because templates carry no schema references.
    pub(crate) dml_template_ast: BoundedLru<String, Arc<crate::parser::ast::stmt::Ast>>,
    pub(crate) dml_template_ast_parse_count: std::sync::atomic::AtomicU64,
    pub(crate) dml_template_ast_hit_count: std::sync::atomic::AtomicU64,
    /// Parsed ASTs of read-query texts, keyed by exact query text. Shares
    /// the immutable parse tree across repeat executions to skip the
    /// parser on the warm path; binding still runs per execution. Unlike
    /// DML templates it is dropped on any DDL/catalog change because read
    /// texts may embed macro expansions and type aliases.
    pub(crate) read_ast_cache: BoundedLru<String, Arc<crate::parser::ast::stmt::Ast>>,
    pub(crate) read_ast_parse_count: std::sync::atomic::AtomicU64,
    pub(crate) read_ast_hit_count: std::sync::atomic::AtomicU64,
    /// Retained password-history depth threaded into every query context so
    /// user-management plans rotate history uniformly across channels.
    pub(crate) password_history_depth: usize,
}

/// Identity of a compiled read-only plan that can be served before binding.
///
/// The plan-cache component carries the pre-bind catalog and runtime
/// identity. The remaining fields cover optimizer inputs that are only known
/// after planning: the statistics snapshot, the folded feedback watermark,
/// and the storage layout version. A partition fingerprint is deliberately
/// absent; checked-serve is the single layout validator on the hit path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CompiledPlanMemoKey {
    pub(crate) identity: PrebindPlanKey,
    pub(crate) stats_stamp: Option<(u64, u64)>,
    pub(crate) stats_epoch: u64,
    pub(crate) feedback_fingerprint: u64,
    pub(crate) layout_version: Option<u64>,
}

impl<S: QueryStorage + 'static> QueryPipelineManager<S> {
    /// Fallback sampling window used when the server assembly did not pass
    /// an explicit `statistics_sample_limit` (mirrors the config default).
    pub const DEFAULT_STATISTICS_SAMPLE_LIMIT: usize = 10_000;
    /// Fallback epoch delta used when the server assembly did not pass an
    /// explicit `statistics_min_epoch_delta` (mirrors the config default).
    pub const DEFAULT_STATISTICS_MIN_EPOCH_DELTA: u64 = 100;
    /// Floor for the statistics freshness delta on pure-write shapes.
    /// Write executors are fixed-shape and do not consume fresh
    /// statistics, so write-heavy workloads reuse a scoped collection
    /// across far more epochs than the read default allows. A following
    /// read still judges the same stamp by the configured read delta,
    /// so read-side staleness is unchanged.
    pub const WRITE_STATISTICS_MIN_EPOCH_DELTA: u64 = 10_000;

    pub fn with_optimizer(
        storage: Arc<RwLock<S>>,
        stats_manager: Arc<StatsManager>,
        optimizer_engine: Arc<OptimizerEngine>,
    ) -> Self {
        let plan_cache =
            Arc::new(QueryPlanCache::default().with_stats_manager(stats_manager.clone()));
        let param_handler = ParameterizedQueryHandler;

        optimizer_engine.set_cte_cache_stats_manager(stats_manager.clone());

        log::info!("Query pipeline manager created, using optimizer engine and query plan cache");

        Self {
            stats_manager,
            optimizer_engine,
            plan_cache,
            param_handler,
            schema_manager: None,
            index_manager: None,
            #[cfg(feature = "fulltext")]
            fulltext_manager: None,
            #[cfg(feature = "fulltext")]
            fulltext_coordinator: None,
            #[cfg(feature = "vector")]
            vector_coordinator: None,
            storage: Some(storage),
            sync_manager: None,
            schema_generation: Arc::new(AtomicU64::new(1)),
            index_generation: Arc::new(AtomicU64::new(1)),
            query_registry: None,
            shared_scheduler: None,
            shared_scheduler_lazy: Arc::new(std::sync::OnceLock::new()),
            query_manager: None,
            macro_manager: Arc::new(linkrs_core::metadata::MacroManager::new()),
            type_alias_manager: Arc::new(linkrs_core::metadata::TypeAliasManager::new()),
            sequence_manager: Arc::new(linkrs_core::metadata::SequenceManager::new()),
            session_controller: parking_lot::RwLock::new(None),
            statistics_collect_lock: Arc::new(parking_lot::Mutex::new(())),
            statistics_collect_inflight: Arc::new(AtomicBool::new(false)),
            last_statistics_collection_us: Arc::new(AtomicU64::new(0)),
            statistics_collection_skips: Arc::new(AtomicU64::new(0)),
            statistics_sample_limit: Self::DEFAULT_STATISTICS_SAMPLE_LIMIT,
            statistics_min_epoch_delta: Self::DEFAULT_STATISTICS_MIN_EPOCH_DELTA,
            default_cost_profile_label: String::new(),
            space_cost_profile_labels: HashMap::new(),
            dml_shape_cache_enabled: true,
            dml_plan_memo: PrebindPlanMemo::new(DML_PLAN_MEMO_CAP, "dml"),
            compiled_plan_memo: PrebindPlanMemo::new(COMPILED_PLAN_MEMO_CAP, "read"),
            plan_stats_epoch: Arc::new(AtomicU64::new(0)),
            dml_template_ast: BoundedLru::new(DML_SHAPE_CACHE_CAP),
            dml_template_ast_parse_count: std::sync::atomic::AtomicU64::new(0),
            dml_template_ast_hit_count: std::sync::atomic::AtomicU64::new(0),
            read_ast_cache: BoundedLru::new(READ_AST_CACHE_CAP),
            read_ast_parse_count: std::sync::atomic::AtomicU64::new(0),
            read_ast_hit_count: std::sync::atomic::AtomicU64::new(0),
            password_history_depth: 0,
        }
    }

    pub fn with_statistics_sample_limit(mut self, sample_limit: usize) -> Self {
        self.statistics_sample_limit = sample_limit.max(1);
        self
    }

    pub fn with_statistics_min_epoch_delta(mut self, delta: u64) -> Self {
        self.statistics_min_epoch_delta = delta;
        self
    }

    /// Set the retained password-history depth for user-management
    /// operations (assembly-time only).
    pub fn with_password_history_depth(mut self, depth: usize) -> Self {
        self.password_history_depth = depth;
        self
    }

    /// Replace the optimizer engine (assembly-time only).
    ///
    /// Re-runs the post-construction injection so the replacement behaves
    /// like an engine passed to [`Self::with_optimizer`]. Callers must swap
    /// before the first query; execution-time replacement is unsupported.
    pub fn set_optimizer_engine(&mut self, optimizer_engine: Arc<OptimizerEngine>) {
        optimizer_engine.set_cte_cache_stats_manager(self.stats_manager.clone());
        self.optimizer_engine = optimizer_engine;
    }

    /// Effective sampling window currently in force for statistics
    /// collection (server config value or the fallback default).
    pub fn statistics_sample_limit(&self) -> usize {
        self.statistics_sample_limit
    }

    /// Effective epoch delta currently in force for automatic refresh.
    pub fn statistics_min_epoch_delta(&self) -> u64 {
        self.statistics_min_epoch_delta
    }

    /// One-line summary of the effective statistics settings, surfaced in
    /// EXPLAIN diagnostics so operators can verify which sampling window
    /// and refresh threshold produced the statistics behind a plan.
    pub fn statistics_settings_summary(&self) -> String {
        format!(
            "sample_limit={}, min_epoch_delta={}",
            self.statistics_sample_limit, self.statistics_min_epoch_delta
        )
    }

    /// Install per-space cost model overrides on the engine, with display
    /// labels for EXPLAIN observability (assembly-time only).
    pub fn set_space_cost_configs(
        &mut self,
        configs: HashMap<String, crate::optimizer::CostModelConfig>,
        labels: HashMap<String, String>,
    ) {
        self.optimizer_engine.set_space_cost_configs(configs);
        self.space_cost_profile_labels = labels;
    }

    /// Display label of the global cost profile (assembly-time only).
    pub fn set_default_cost_profile_label(&mut self, label: String) {
        self.default_cost_profile_label = label;
    }

    /// Effective cost profile label for a space, if the assembly provided
    /// one: the space override when present, else the global label.
    /// Empty global label means unassembled: no label at all.
    pub fn cost_profile_label_for(&self, space: Option<&str>) -> Option<String> {
        if self.default_cost_profile_label.is_empty() {
            return None;
        }
        let label = space
            .and_then(|name| self.space_cost_profile_labels.get(name))
            .unwrap_or(&self.default_cost_profile_label);
        Some(label.clone())
    }

    /// Collect (or serve cached) statistics for a space into the optimizer's
    /// `StatisticsManager`.
    ///
    /// `force` bypasses the version gate so an explicit ANALYZE always
    /// refreshes the statistics. Collection is serialized internally; a
    /// non-forced pass that loses the `try_lock` race skips collection and
    /// returns a cached summary instead of blocking the query thread.
    pub fn collect_statistics(
        &self,
        space: &str,
        force: bool,
    ) -> Result<crate::optimizer::stats::CollectedSummary, String> {
        self.collect_statistics_inner(space, force, None, None)
    }

    /// Full collection with an optional property allowlist for query-scoped
    /// sampling. The public entry stays unpruned (ANALYZE and manual
    /// refreshes always cover every column); the planning gate passes the
    /// query's referenced columns so a wide projection samples narrowly.
    fn collect_statistics_inner(
        &self,
        space: &str,
        force: bool,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<crate::optimizer::stats::CollectedSummary, String> {
        // Per-query wall time for this collection call. Hits and skips
        // report zero so hot probes show no wait on this path.
        let start = std::time::Instant::now();
        let _guard = if force {
            self.statistics_collect_lock.lock()
        } else {
            match self.statistics_collect_lock.try_lock() {
                Some(guard) => guard,
                None => {
                    self.statistics_collection_skips
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    log::debug!(
                        "Statistics collection for space '{}' skipped: collector busy",
                        space
                    );
                    return Ok(crate::optimizer::stats::CollectedSummary {
                        cached: true,
                        ..Default::default()
                    });
                }
            }
        };
        self.plan_stats_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stats_manager = self.optimizer_engine.stats_manager().clone();
        let schema_version = self
            .schema_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        if force {
            stats_manager.mark_space_dirty(space);
            self.optimizer_engine.invalidate_space_feedback(Some(space));
        }
        let storage: Arc<RwLock<dyn QueryStorage>> = self
            .storage
            .as_ref()
            .ok_or_else(|| "No storage binding available for statistics collection".to_string())?
            .clone();
        let data_epoch = storage.read().stats_epoch();
        let mut result = crate::optimizer::stats::StatisticsCollector::collect_space(
            &stats_manager,
            &storage,
            space,
            schema_version,
            data_epoch,
            self.statistics_sample_limit,
            property_allowlist,
            table_allowlist,
        );
        let elapsed_us = start.elapsed().as_micros() as u64;
        if let Ok(summary) = result.as_mut() {
            summary.elapsed_us = if summary.cached { 0 } else { elapsed_us };
        }
        // Global last-collection gauge stays for operator visibility.
        // Per-query probes must use the returned elapsed value instead.
        self.last_statistics_collection_us
            .store(elapsed_us, std::sync::atomic::Ordering::Relaxed);
        match &result {
            Ok(summary) => {
                log::info!(
                    "Statistics collection for space '{}': {} tags, {} edge types{}",
                    space,
                    summary.tags,
                    summary.edge_types,
                    if summary.cached { " (cached)" } else { "" }
                );
            }
            Err(error) => {
                log::warn!(
                    "Statistics collection failed for space '{}': {}",
                    space,
                    error
                );
            }
        }
        result
    }

    /// Plan-aware statistics gate: count-shaped plans (bare scans feeding a
    /// distinct-free, group-free aggregate) consult the counts-only stamp
    /// and collect counts alone, skipping the property phase that dominates
    /// wide-table collection cost. Fixed-shape management and write plans
    /// (DDL, COPY, transaction control, inspection) skip collection
    /// entirely: their executors never consult statistics. All other plans
    /// take the full path.
    /// Returns the wall time spent collecting for this query.
    pub(crate) fn ensure_statistics_for_plan(
        &self,
        space: &str,
        plan: &crate::planning::plan::ExecutionPlan,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
        min_epoch_delta: u64,
    ) -> u64 {
        if crate::optimizer::stats::plan_skips_statistics(plan) {
            return 0;
        }
        self.ensure_statistics_inner(
            space,
            crate::optimizer::stats::plan_is_counts_only(plan),
            property_allowlist,
            table_allowlist,
            min_epoch_delta,
        )
    }

    /// Effective freshness delta for pure-write shapes: the configured
    /// read delta raised to the write floor, never lowered by config.
    pub(crate) fn write_min_epoch_delta(&self) -> u64 {
        self.statistics_min_epoch_delta
            .max(Self::WRITE_STATISTICS_MIN_EPOCH_DELTA)
    }

    /// Shared freshness gate: missing stamps trigger one best-effort
    /// collection; small data-epoch advances below `min_epoch_delta`
    /// reuse the last collection so write-heavy workloads do not
    /// re-sample on every commit. Failures degrade to no-statistics
    /// fallbacks and never block the query.
    fn ensure_statistics_inner(
        &self,
        space: &str,
        counts_only: bool,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
        min_epoch_delta: u64,
    ) -> u64 {
        let stats_manager = self.optimizer_engine.stats_manager();
        let schema_version = self
            .schema_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let data_epoch = match self.storage.as_ref() {
            Some(storage) => storage.read().stats_epoch(),
            None => return 0,
        };
        // Cold start (no stamp at all) collects in the background: the
        // first query on a freshly opened database must not pay the
        // full-space sampling pass, and statistics only steer planning,
        // so early queries plan over the previous (or empty) snapshot
        // while the collector runs. A stamp that exists but went stale
        // beyond the delta keeps the synchronous refresh, preserving
        // the established freshness semantics for warm workloads.
        let mut cold_start = true;
        if schema_version != 0 && data_epoch != 0 {
            let stamp = if counts_only {
                stats_manager.counts_stamp(space)
            } else {
                stats_manager.space_stamp(space)
            };
            match stamp {
                None => {}
                Some((stamped_schema, stamped_epoch))
                    if stamped_schema == schema_version && stamped_epoch == data_epoch =>
                {
                    return 0;
                }
                Some((stamped_schema, stamped_epoch))
                    if stamped_schema == schema_version
                        && data_epoch > stamped_epoch
                        && data_epoch - stamped_epoch < min_epoch_delta =>
                {
                    return 0;
                }
                Some(_) => {
                    cold_start = false;
                }
            }
        }
        if cold_start {
            self.spawn_statistics_collect(space, counts_only, property_allowlist, table_allowlist);
            return 0;
        }
        let result = if counts_only {
            self.collect_counts(space, table_allowlist)
        } else {
            self.collect_statistics_inner(space, false, property_allowlist, table_allowlist)
        };
        match result {
            Ok(summary) => summary.elapsed_us,
            Err(error) => {
                log::warn!(
                    "Statistics refresh for space '{}' failed, degrading to no-stats: {}",
                    space,
                    error
                );
                0
            }
        }
    }

    /// Counts-only collection for count-shaped plans: per-tag/per-edge
    /// counts, table snapshots and per-tag degree means, without the
    /// property phase. Contention on the shared collection lock skips like
    /// the full path; failures degrade to no-stats fallbacks upstream.
    pub fn collect_counts(
        &self,
        space: &str,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<crate::optimizer::stats::CollectedSummary, String> {
        let start = std::time::Instant::now();
        let _guard = match self.statistics_collect_lock.try_lock() {
            Some(guard) => guard,
            None => {
                self.statistics_collection_skips
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                log::debug!(
                    "Counts collection for space '{}' skipped: collector busy",
                    space
                );
                return Ok(crate::optimizer::stats::CollectedSummary {
                    cached: true,
                    ..Default::default()
                });
            }
        };
        self.plan_stats_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stats_manager = self.optimizer_engine.stats_manager().clone();
        let schema_version = self
            .schema_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let storage: Arc<RwLock<dyn QueryStorage>> = self
            .storage
            .as_ref()
            .ok_or_else(|| "No storage binding available for counts collection".to_string())?
            .clone();
        let data_epoch = storage.read().stats_epoch();
        let mut result = crate::optimizer::stats::StatisticsCollector::collect_counts_only(
            &stats_manager,
            &storage,
            space,
            schema_version,
            data_epoch,
            self.statistics_sample_limit,
            table_allowlist,
        );
        let elapsed_us = start.elapsed().as_micros() as u64;
        if let Ok(summary) = result.as_mut() {
            summary.elapsed_us = if summary.cached { 0 } else { elapsed_us };
        }
        self.last_statistics_collection_us
            .store(elapsed_us, std::sync::atomic::Ordering::Relaxed);
        match &result {
            Ok(summary) => {
                log::info!(
                    "Counts collection for space '{}': {} tags, {} edge types{}",
                    space,
                    summary.tags,
                    summary.edge_types,
                    if summary.cached { " (cached)" } else { "" }
                );
            }
            Err(error) => {
                log::warn!("Counts collection for space '{}' failed: {}", space, error);
            }
        }
        result
    }

    /// Spawn the one background cold-start collector for this space.
    /// The in-flight flag dedupes concurrent first queries; the shared
    /// collection lock inside the runner serializes against foreground
    /// ANALYZE and refresh passes. Failures degrade to no-statistics
    /// fallbacks on the next query, which re-arms the spawn.
    fn spawn_statistics_collect(
        &self,
        space: &str,
        counts_only: bool,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) {
        if self
            .statistics_collect_inflight
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let Some(storage) = self.storage.clone() else {
            self.statistics_collect_inflight
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        let lock = Arc::clone(&self.statistics_collect_lock);
        let plan_epoch = Arc::clone(&self.plan_stats_epoch);
        let skips = Arc::clone(&self.statistics_collection_skips);
        let last_us = Arc::clone(&self.last_statistics_collection_us);
        let schema_generation = Arc::clone(&self.schema_generation);
        let stats_manager = self.optimizer_engine.stats_manager().clone();
        let sample_limit = self.statistics_sample_limit;
        let space = space.to_string();
        let property_allowlist = property_allowlist.cloned();
        let table_allowlist = table_allowlist.cloned();
        let inflight = Arc::clone(&self.statistics_collect_inflight);
        log::debug!(
            "Statistics cold-start collection deferred to background for space '{}'",
            space
        );
        let spawned = std::thread::Builder::new()
            .name("stats-collect".to_string())
            .spawn(move || {
                struct InflightGuard(Arc<AtomicBool>);
                impl Drop for InflightGuard {
                    fn drop(&mut self) {
                        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let _guard = InflightGuard(inflight);
                Self::run_background_statistics_collect(
                    lock,
                    plan_epoch,
                    skips,
                    last_us,
                    stats_manager,
                    storage,
                    schema_generation,
                    sample_limit,
                    &space,
                    counts_only,
                    property_allowlist.as_ref(),
                    table_allowlist.as_ref(),
                );
            });
        if spawned.is_err() {
            self.statistics_collect_inflight
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Background twin of the foreground collection bodies: same lock,
    /// same plan-epoch bump, same collector entry points. Runs detached;
    /// the in-flight flag owned by the closure resets on drop.
    #[allow(clippy::too_many_arguments)]
    fn run_background_statistics_collect(
        lock: Arc<parking_lot::Mutex<()>>,
        plan_epoch: Arc<AtomicU64>,
        skips: Arc<AtomicU64>,
        last_us: Arc<AtomicU64>,
        stats_manager: Arc<crate::optimizer::stats::StatisticsManager>,
        storage: Arc<RwLock<S>>,
        schema_generation: Arc<AtomicU64>,
        sample_limit: usize,
        space: &str,
        counts_only: bool,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) {
        let start = std::time::Instant::now();
        let _guard = match lock.try_lock() {
            Some(guard) => guard,
            None => {
                skips.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
        };
        plan_epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let schema_version = schema_generation.load(std::sync::atomic::Ordering::Relaxed);
        let storage_dyn: Arc<RwLock<dyn QueryStorage>> = storage;
        let data_epoch = storage_dyn.read().stats_epoch();
        let result = if counts_only {
            crate::optimizer::stats::StatisticsCollector::collect_counts_only(
                &stats_manager,
                &storage_dyn,
                space,
                schema_version,
                data_epoch,
                sample_limit,
                table_allowlist,
            )
        } else {
            crate::optimizer::stats::StatisticsCollector::collect_space(
                &stats_manager,
                &storage_dyn,
                space,
                schema_version,
                data_epoch,
                sample_limit,
                property_allowlist,
                table_allowlist,
            )
        };
        last_us.store(
            start.elapsed().as_micros() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        match result {
            Ok(summary) => {
                log::info!(
                    "Background statistics collection for space '{}': {} tags, {} edge types{}",
                    space,
                    summary.tags,
                    summary.edge_types,
                    if summary.cached { " (cached)" } else { "" }
                );
            }
            Err(error) => {
                log::warn!(
                    "Background statistics collection for space '{}' failed: {}",
                    space,
                    error
                );
            }
        }
    }

    pub fn with_query_registry(mut self, registry: Arc<QueryRegistry>) -> Self {
        self.query_registry = Some(registry);
        self
    }

    pub fn with_shared_scheduler(mut self, scheduler: Arc<SharedScheduler>) -> Self {
        self.shared_scheduler = Some(scheduler);
        self
    }

    /// Set the shared scheduler (used when the pipeline is built before the
    /// scheduler is created, e.g. the vector-enabled server path).
    pub fn set_shared_scheduler(&mut self, scheduler: Option<Arc<SharedScheduler>>) {
        self.shared_scheduler = scheduler;
    }

    /// Set the query registry (used when the pipeline is built before the
    /// registry is created, e.g. the vector-enabled server path).
    pub fn set_query_registry(&mut self, registry: Option<Arc<QueryRegistry>>) {
        self.query_registry = registry;
    }

    /// Access the shared scheduler instance, if any.
    pub fn shared_scheduler(&self) -> Option<Arc<SharedScheduler>> {
        self.shared_scheduler.clone()
    }

    /// Scheduler for one execution: the explicitly installed instance when
    /// present, otherwise a lazily created pipeline-wide pool sized by the
    /// partitioning config. Serial configs (workers <= 1) stay pool-free.
    pub(crate) fn resolve_shared_scheduler(&self) -> Option<Arc<SharedScheduler>> {
        if let Some(scheduler) = &self.shared_scheduler {
            return Some(scheduler.clone());
        }
        let workers = self.optimizer_engine.partitioning_config().max_workers;
        if workers <= 1 {
            return None;
        }
        Some(
            self.shared_scheduler_lazy
                .get_or_init(|| Arc::new(SharedScheduler::new(workers)))
                .clone(),
        )
    }

    /// Access the query registry instance, if any.
    pub fn query_registry(&self) -> Option<Arc<QueryRegistry>> {
        self.query_registry.clone()
    }

    /// Set the global QueryManager (used when the pipeline is built before the
    /// manager is created, e.g. the server startup path).
    pub fn set_query_manager(&mut self, manager: Option<Arc<QueryManager>>) {
        self.query_manager = manager;
    }

    /// Access the global QueryManager instance, if installed.
    pub fn query_manager(&self) -> Option<Arc<QueryManager>> {
        self.query_manager.clone()
    }

    pub fn with_optimizer_and_cache(
        storage: Arc<RwLock<S>>,
        stats_manager: Arc<StatsManager>,
        optimizer_engine: Arc<OptimizerEngine>,
        plan_cache_config: PlanCacheConfig,
    ) -> Self {
        let plan_cache = Arc::new(
            QueryPlanCache::new(plan_cache_config).with_stats_manager(stats_manager.clone()),
        );
        let param_handler = ParameterizedQueryHandler;

        optimizer_engine.set_cte_cache_stats_manager(stats_manager.clone());

        log::info!(
            "Query pipeline manager created, using optimizer engine and custom query plan cache"
        );

        Self {
            stats_manager,
            optimizer_engine,
            plan_cache,
            param_handler,
            schema_manager: None,
            index_manager: None,
            #[cfg(feature = "fulltext")]
            fulltext_manager: None,
            #[cfg(feature = "fulltext")]
            fulltext_coordinator: None,
            #[cfg(feature = "vector")]
            vector_coordinator: None,
            storage: Some(storage),
            sync_manager: None,
            schema_generation: Arc::new(AtomicU64::new(1)),
            index_generation: Arc::new(AtomicU64::new(1)),
            query_registry: None,
            shared_scheduler: None,
            shared_scheduler_lazy: Arc::new(std::sync::OnceLock::new()),
            query_manager: None,
            macro_manager: Arc::new(linkrs_core::metadata::MacroManager::new()),
            type_alias_manager: Arc::new(linkrs_core::metadata::TypeAliasManager::new()),
            sequence_manager: Arc::new(linkrs_core::metadata::SequenceManager::new()),
            session_controller: parking_lot::RwLock::new(None),
            statistics_collect_lock: Arc::new(parking_lot::Mutex::new(())),
            statistics_collect_inflight: Arc::new(AtomicBool::new(false)),
            last_statistics_collection_us: Arc::new(AtomicU64::new(0)),
            statistics_collection_skips: Arc::new(AtomicU64::new(0)),
            statistics_sample_limit: Self::DEFAULT_STATISTICS_SAMPLE_LIMIT,
            statistics_min_epoch_delta: Self::DEFAULT_STATISTICS_MIN_EPOCH_DELTA,
            default_cost_profile_label: String::new(),
            space_cost_profile_labels: HashMap::new(),
            dml_shape_cache_enabled: true,
            dml_plan_memo: PrebindPlanMemo::new(DML_PLAN_MEMO_CAP, "dml"),
            compiled_plan_memo: PrebindPlanMemo::new(COMPILED_PLAN_MEMO_CAP, "read"),
            plan_stats_epoch: Arc::new(AtomicU64::new(0)),
            dml_template_ast: BoundedLru::new(DML_SHAPE_CACHE_CAP),
            dml_template_ast_parse_count: std::sync::atomic::AtomicU64::new(0),
            dml_template_ast_hit_count: std::sync::atomic::AtomicU64::new(0),
            read_ast_cache: BoundedLru::new(READ_AST_CACHE_CAP),
            read_ast_parse_count: std::sync::atomic::AtomicU64::new(0),
            read_ast_hit_count: std::sync::atomic::AtomicU64::new(0),
            password_history_depth: 0,
        }
    }

    pub fn optimizer_engine(&self) -> &OptimizerEngine {
        &self.optimizer_engine
    }

    pub fn with_schema_manager(mut self, schema_manager: Arc<SchemaManager>) -> Self {
        self.schema_manager = Some(schema_manager);
        self
    }

    pub fn with_index_manager(mut self, index_manager: Arc<dyn IndexMetadataManager>) -> Self {
        self.index_manager = Some(index_manager);
        self
    }

    #[cfg(feature = "fulltext")]
    pub fn with_fulltext_manager(mut self, fulltext_manager: Arc<FulltextIndexManager>) -> Self {
        self.fulltext_manager = Some(fulltext_manager);
        self
    }

    /// Install the coordinator that serves read-your-writes fulltext search.
    ///
    /// Management statements (`CREATE` / `DROP` / `SHOW` / `DESCRIBE` /
    /// `ALTER`) work with [`Self::with_fulltext_manager`] alone; `SEARCH INDEX`
    /// additionally needs the coordinator, because it resolves the index
    /// snapshot through the sync layer.
    #[cfg(feature = "fulltext")]
    pub fn with_fulltext_coordinator(
        mut self,
        fulltext_coordinator: Arc<FulltextSyncCoordinator>,
    ) -> Self {
        self.fulltext_coordinator = Some(fulltext_coordinator);
        self
    }

    #[cfg(feature = "vector")]
    pub fn with_vector_coordinator(
        mut self,
        vector_coordinator: Arc<VectorSyncCoordinator>,
    ) -> Self {
        self.vector_coordinator = Some(vector_coordinator);
        self
    }

    pub fn plan_cache(&self) -> &QueryPlanCache {
        &self.plan_cache
    }

    pub fn plan_cache_metrics(&self) -> Arc<crate::cache::PlanCacheStats> {
        self.plan_cache.stats()
    }

    /// Clear both pre-bind memo instances and the read-query AST cache.
    /// DDL and full cache clears share this single entry point. The DML
    /// template AST cache survives here because normalized templates carry
    /// no schema references; read texts may embed macro expansions and
    /// type aliases, so their parse cache is dropped with the memos.
    pub(crate) fn clear_prebind_memos(&self) {
        self.dml_plan_memo.clear();
        self.compiled_plan_memo.clear();
        self.read_ast_cache.clear();
    }

    pub fn clear_plan_cache(&self) {
        self.plan_cache.clear();
        self.clear_prebind_memos();
        // Templates are derived from text only, but a full cache clear also
        // drops their parse cache so the next execution starts from scratch.
        self.dml_template_ast.clear();
        log::info!("Query plan cache cleared");
    }

    pub fn with_sync_manager(mut self, sync_manager: Arc<SyncManager>) -> Self {
        // The fulltext SQL path (planning + management) reads the manager;
        // surface it from the sync manager so `SEARCH INDEX` resolves.
        #[cfg(feature = "fulltext")]
        if let Some(coordinator) = sync_manager.fulltext_coordinator() {
            self.fulltext_manager = Some(coordinator.fulltext_manager().clone());
            self.fulltext_coordinator = Some(coordinator.clone());
        }
        // Prefer the sync-manager-hosted vector coordinator so the query
        // plan and the HTTP/gRPC vector APIs share one source of truth.
        // A coordinator installed directly on the pipeline stays only as a
        // fallback when the sync manager has none.
        #[cfg(feature = "vector")]
        if let Some(coordinator) = sync_manager.vector_coordinator() {
            self.vector_coordinator = Some(coordinator.clone());
        }
        self.sync_manager = Some(sync_manager);
        self
    }

    /// Vector coordinator currently backing query planning, if any.
    #[cfg(feature = "vector")]
    pub fn vector_coordinator(&self) -> Option<Arc<VectorSyncCoordinator>> {
        self.vector_coordinator.clone()
    }

    /// Toggle DML shape plan caching (independent switch / rollback path).
    pub fn with_dml_shape_cache(mut self, enabled: bool) -> Self {
        self.dml_shape_cache_enabled = enabled;
        self
    }

    /// Whether DML shape plan caching is enabled.
    pub fn dml_shape_cache_enabled(&self) -> bool {
        self.dml_shape_cache_enabled
    }

    pub fn dml_template_ast_parse_count(&self) -> u64 {
        self.dml_template_ast_parse_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn dml_template_ast_hit_count(&self) -> u64 {
        self.dml_template_ast_hit_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hits on the shape-normalized DML pre-bind memo.
    pub fn dml_plan_memo_hits(&self) -> u64 {
        self.dml_plan_memo.hits()
    }

    /// Number of shape-normalized plans currently memoized.
    pub fn dml_plan_memo_len(&self) -> usize {
        self.dml_plan_memo.len()
    }

    /// Checked-serve rejections attributed to the DML namespace.
    pub fn dml_plan_memo_failure_count(&self) -> u64 {
        self.dml_plan_memo.failures()
    }

    /// Bind steps skipped because the DML memo carried a usable identity.
    pub fn dml_bind_skipped_count(&self) -> u64 {
        self.dml_plan_memo.bind_skips()
    }

    /// Hits on the read-only compiled physical-plan memo.
    pub fn compiled_plan_memo_hits(&self) -> u64 {
        self.compiled_plan_memo.hits()
    }

    /// Checked-serve rejections attributed to the read namespace.
    pub fn compiled_plan_memo_failure_count(&self) -> u64 {
        self.compiled_plan_memo.failures()
    }

    /// Bind steps skipped because a read plan was already available, either
    /// in the compiled memo or in the plain plan cache.
    pub fn compiled_plan_bind_skipped_count(&self) -> u64 {
        self.compiled_plan_memo.bind_skips()
    }

    /// Number of compiled physical plans currently memoized.
    pub fn compiled_plan_memo_len(&self) -> usize {
        self.compiled_plan_memo.len()
    }

    /// Build the pre-bind identity of a compiled read-only plan.
    ///
    /// `LINKRS_NO_COMPILED_PLAN_MEMO` is a measurement gate: disabling the
    /// memo exercises the complete compile path on the same binary.
    pub(crate) fn compiled_plan_memo_key(
        &self,
        query_text: &str,
        query_context: &QueryContext,
        param_type_signature: Option<u64>,
    ) -> Option<CompiledPlanMemoKey> {
        if std::env::var_os("LINKRS_NO_COMPILED_PLAN_MEMO").is_some() {
            return None;
        }
        let request = query_context.request_context();
        let space_name = query_context
            .space_name()
            .or_else(|| request.space_name.clone());
        let in_write_context =
            crate::context::staged_writes_visible(request.operation_context.as_ref());
        let context =
            self.plan_cache_context(space_name.clone(), param_type_signature, in_write_context);
        let stats_epoch = context.stats_epoch;
        let feedback_fingerprint = context.feedback_fingerprint;
        let stats_stamp = space_name
            .as_deref()
            .and_then(|space| self.optimizer_engine.stats_manager().space_stamp(space));
        let layout_version = self
            .storage
            .as_ref()
            .map(|storage| storage.read().layout_version());
        Some(CompiledPlanMemoKey {
            identity: self.prebind_key(query_text, context),
            stats_stamp,
            stats_epoch,
            feedback_fingerprint,
            layout_version,
        })
    }

    /// Microseconds spent in the last statistics collection pass.
    pub fn last_statistics_collection_us(&self) -> u64 {
        self.last_statistics_collection_us
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Times a non-forced collection was skipped due to lock contention.
    pub fn statistics_collection_skips(&self) -> u64 {
        self.statistics_collection_skips
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The underlying storage binding, if any.
    pub fn storage(&self) -> Option<Arc<RwLock<S>>> {
        self.storage.clone()
    }

    /// Planning configuration snapshot used for DML memo keys. Must stay
    /// identical to the config built in `compile_or_get_cached`; both sides
    /// of the memo (prepare-time lookup, compile-time store) derive their
    /// `optimizer_version` / `planning_config_hash` from here so the keys
    /// stay comparable.
    pub(crate) fn dml_planning_config(
        &self,
    ) -> crate::executor::streaming::plan::context::PlanningConfig {
        crate::executor::streaming::plan::context::PlanningConfig {
            max_partitions: self
                .optimizer_engine
                .partitioning_config()
                .max_workers
                .max(1),
            config_hash: Self::partitioning_config_hash(
                self.optimizer_engine.partitioning_config(),
            ),
            // Any cost configuration change (global or per-space) retires
            // cached plans priced under the old configuration.
            optimizer_version: self.optimizer_engine.cost_epoch(),
            ..Default::default()
        }
    }

    /// Extract parameter positions for a (possibly shape-normalized) query
    /// text and fill each position's expected type from the request
    /// parameters. Shared by the plan cache put path and the memo signature
    /// so both derive from one construction.
    pub(crate) fn typed_param_positions(
        &self,
        normalized_text: &str,
        parameters: &std::collections::HashMap<String, linkrs_core::Value>,
    ) -> Vec<crate::cache::ParamPosition> {
        let mut positions = self.param_handler.extract_params(normalized_text);
        for position in &mut positions {
            let name = position
                .name
                .clone()
                .unwrap_or_else(|| position.index.to_string());
            position.expected_type = parameters.get(&name).map(|value| value.data_type());
        }
        positions
    }

    /// Parameter type signature for a (possibly shape-normalized) query text,
    /// using the same extract + `compute_param_type_signature` path as the
    /// plan cache so memo and plan keys share one construction.
    pub(crate) fn memo_param_signature(
        &self,
        normalized_text: &str,
        parameters: &std::collections::HashMap<String, linkrs_core::Value>,
    ) -> Option<u64> {
        let positions = self.typed_param_positions(normalized_text, parameters);
        crate::cache::plan_cache::QueryPlanCache::compute_param_type_signature(&positions)
    }

    /// Construction of the plan-cache identity context shared by the memo
    /// key, the plan-cache lookup and the plan-cache put paths, so every
    /// cache key derives its dimensions from one place.
    pub(crate) fn plan_cache_context(
        &self,
        space_name: Option<String>,
        param_type_signature: Option<u64>,
        in_write_context: bool,
    ) -> crate::cache::PlanCacheContext {
        self.plan_cache_context_with_epochs(
            space_name,
            param_type_signature,
            in_write_context,
            true,
        )
    }

    /// DML plans stay independent of statistics and feedback epochs so an
    /// ANALYZE run does not retire a hot write template.
    pub(crate) fn plan_cache_context_with_epochs(
        &self,
        space_name: Option<String>,
        param_type_signature: Option<u64>,
        in_write_context: bool,
        include_optimizer_epochs: bool,
    ) -> crate::cache::PlanCacheContext {
        let planning_config = self.dml_planning_config();
        let (stats_epoch, feedback_fingerprint) = if include_optimizer_epochs {
            (
                self.plan_stats_epoch.load(Ordering::Relaxed),
                self.optimizer_engine.feedback_state_fingerprint(),
            )
        } else {
            (0, 0)
        };
        crate::cache::PlanCacheContext {
            space_name,
            schema_version: Some(
                self.schema_generation
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            index_version: Some(
                self.index_generation
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            param_type_signature,
            optimizer_version: planning_config.optimizer_version,
            planning_config_hash: planning_config.config_hash,
            stats_epoch,
            feedback_fingerprint,
            in_write_context,
        }
    }

    /// Single fingerprint-less identity constructor for both pre-bind memos.
    /// Read keys extend it with optimizer epochs; DML keys use it directly.
    pub(crate) fn prebind_key(
        &self,
        query_text: &str,
        context: PlanCacheContext,
    ) -> PrebindPlanKey {
        PrebindPlanKey::from_context(query_text, context)
    }

    /// Construct the DML pre-bind identity shared by the prepare-time probe
    /// and the compile-time serve/store paths.
    pub(crate) fn dml_memo_key_for(
        &self,
        normalized_text: String,
        space_name: Option<String>,
        parameters: &std::collections::HashMap<String, linkrs_core::Value>,
        in_write_context: bool,
    ) -> PrebindPlanKey {
        let param_sig = self.memo_param_signature(&normalized_text, parameters);
        self.prebind_key(
            &normalized_text,
            self.plan_cache_context_with_epochs(space_name, param_sig, in_write_context, false),
        )
    }

    /// Look up a parsed normalized-DML template AST. Hits are moved to the
    /// front (cheap LRU approximation for the linear-scan map).
    pub(crate) fn lookup_dml_template(
        &self,
        normalized_text: &str,
    ) -> Option<Arc<crate::parser::ast::stmt::Ast>> {
        let ast = self.dml_template_ast.get(normalized_text)?;
        self.dml_template_ast_hit_count
            .fetch_add(1, Ordering::Relaxed);
        Some(ast)
    }

    /// Store a parsed normalized-DML template AST, evicting the least
    /// recently used entry beyond [`DML_SHAPE_CACHE_CAP`].
    pub(crate) fn store_dml_template(
        &self,
        normalized_text: String,
        ast: Arc<crate::parser::ast::stmt::Ast>,
    ) {
        self.dml_template_ast.store(normalized_text, ast);
    }

    /// Look up a parsed read-query AST by exact query text. Hits are moved
    /// to the front (cheap LRU approximation for the linear-scan map).
    pub(crate) fn lookup_read_ast(
        &self,
        query_text: &str,
    ) -> Option<Arc<crate::parser::ast::stmt::Ast>> {
        let ast = self.read_ast_cache.get(query_text)?;
        self.read_ast_hit_count.fetch_add(1, Ordering::Relaxed);
        Some(ast)
    }

    /// Store a parsed read-query AST, evicting the least recently used
    /// entry beyond [`READ_AST_CACHE_CAP`]. Parse failures are never
    /// stored; only a successfully parsed tree enters the cache.
    pub(crate) fn store_read_ast(
        &self,
        query_text: String,
        ast: Arc<crate::parser::ast::stmt::Ast>,
    ) {
        self.read_ast_cache.store(query_text, ast);
    }
}
