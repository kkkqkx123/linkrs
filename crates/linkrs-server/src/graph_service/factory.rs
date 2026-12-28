use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};
use parking_lot::RwLock;

#[cfg(feature = "fulltext")]
use linkrs_api::api_core::FulltextApi;
#[cfg(feature = "vector")]
use linkrs_api::api_core::VectorApi;
use linkrs_api::api_core::{QueryApi, SyncApi};
use linkrs_core::event_dispatch::EventSubscriptions;
use linkrs_core::metadata::SchemaManager;
use linkrs_metrics::StatsManager;
use linkrs_query::query_manager::QueryManager;
use linkrs_query::SessionEvent;
#[cfg(feature = "vector")]
use linkrs_sync::backend::VectorBackend;
use linkrs_transaction::TransactionManager;

use super::GraphService;
use crate::auth::AuthenticatorFactory;
use crate::config::Config;
use crate::permission::{PermissionManager, GOD_SPACE_ID};
use crate::query::executor::streaming::pool::SharedScheduler;
use crate::query::executor::streaming::query_registry::QueryRegistry;
use crate::query::optimizer::PartitioningConfig;
use crate::session::GraphSessionManager;
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};

impl<
        S: StorageClient
            + StorageSchemaContextOps
            + StorageSyncContextOps
            + StorageOperationContextOps
            + Clone
            + 'static,
    > GraphService<S>
{
    /// Create a new GraphService (without a transaction manager, for use in a production environment).
    pub async fn new(config: Config, storage: Arc<S>) -> Arc<Self> {
        #[cfg(feature = "vector")]
        return Self::create_service(config, storage, None, true, None, None).await;
        #[cfg(not(feature = "vector"))]
        return Self::create_service(config, storage, None, true, None).await;
    }

    /// Create a new GraphService (without a transaction manager and without starting any background tasks, for testing purposes).
    pub async fn new_for_test(config: Config, storage: Arc<S>) -> Arc<Self> {
        #[cfg(feature = "vector")]
        return Self::create_service(config, storage, None, false, None, None).await;
        #[cfg(not(feature = "vector"))]
        return Self::create_service(config, storage, None, false, None).await;
    }

    /// Use the transaction manager to create a GraphService.
    pub async fn new_with_transaction_manager(
        config: Config,
        storage: Arc<S>,
        transaction_manager: Arc<TransactionManager>,
    ) -> Arc<Self> {
        #[cfg(feature = "vector")]
        return Self::create_service(config, storage, Some(transaction_manager), true, None, None)
            .await;
        #[cfg(not(feature = "vector"))]
        return Self::create_service(config, storage, Some(transaction_manager), true, None).await;
    }

    /// Use the transaction manager and external StatsManager to create a GraphService.
    pub async fn new_with_transaction_manager_and_stats(
        config: Config,
        storage: Arc<S>,
        transaction_manager: Arc<TransactionManager>,
        stats_manager: Arc<StatsManager>,
    ) -> Arc<Self> {
        #[cfg(feature = "vector")]
        {
            Self::create_service(
                config,
                storage,
                Some(transaction_manager),
                true,
                Some(stats_manager),
                None,
            )
            .await
        }
        #[cfg(not(feature = "vector"))]
        {
            Self::create_service(
                config,
                storage,
                Some(transaction_manager),
                true,
                Some(stats_manager),
            )
            .await
        }
    }

    /// Use the transaction manager, external StatsManager, and shared VectorBackend to create a GraphService.
    #[cfg(feature = "vector")]
    pub async fn with_shared_vector_backend(
        config: Config,
        storage: Arc<S>,
        transaction_manager: Arc<TransactionManager>,
        stats_manager: Arc<StatsManager>,
        backend: VectorBackend,
    ) -> Arc<Self> {
        Self::create_service(
            config,
            storage,
            Some(transaction_manager),
            true,
            Some(stats_manager),
            Some(backend),
        )
        .await
    }

    /// Internal constructor: Extracts the common logic
    ///
    /// # Parameters
    /// `start_cleanup_task` – Whether to initiate the background task for session cleanup
    /// `shared_vector_backend` – Optional shared VectorBackend to avoid duplicate initialization
    async fn create_service(
        config: Config,
        storage: Arc<S>,
        transaction_manager: Option<Arc<TransactionManager>>,
        start_cleanup_task: bool,
        external_stats_manager: Option<Arc<StatsManager>>,
        #[cfg(feature = "vector")] shared_vector_backend: Option<VectorBackend>,
    ) -> Arc<Self> {
        crate::query::executor::streaming::operators::source_operator::set_column_block_enabled(
            config.common.columnar.column_block_enabled,
        );

        let session_idle_timeout =
            Duration::from_secs(config.server.auth.session_idle_timeout_secs.max(1));
        let session_events = Arc::new(EventSubscriptions::<SessionEvent>::new());
        let query_manager = Arc::new(QueryManager::new_with_shared(session_events.clone()));
        query_manager.set_slow_query_threshold_ms(config.monitoring.slow_query_threshold_ms as i64);
        let session_manager = GraphSessionManager::new_with_shared(
            format!("{}:{}", config.database.host, config.database.port),
            config.database.max_sessions,
            session_idle_timeout,
            session_events.clone(),
        );
        session_manager.set_default_auto_commit(config.common.transaction.auto_commit);

        if start_cleanup_task {
            session_manager.start_cleanup_task().await;
        }

        let schema_manager: Option<Arc<SchemaManager>> = storage.get_schema_manager();

        let stats_manager = if let Some(ext_stats) = external_stats_manager {
            ext_stats
        } else {
            let slow_query_config = config.to_slow_query_config();
            let m = &config.monitoring;
            // A disabled or unopenable slow query log degrades to in-memory
            // statistics; the manager logs the reason instead of failing here.
            Arc::new(StatsManager::with_slow_query_logger(
                m.enabled,
                m.memory_cache_size,
                m.slow_query_threshold_ms * 1000,
                slow_query_config,
            ))
        };

        // Embedded shells build their own manager; installing it here keeps
        // the storage/transaction/query instrumentation live without a server.
        let _ = linkrs_metrics::global::install(stats_manager.clone());
        stats_manager.set_scope_limits(
            config.monitoring.space_metric_limit,
            config.monitoring.index_metric_limit,
        );

        let runtime = crate::config::RuntimeConfig::file(config.storage_path());
        let cost_profile = config
            .common
            .optimizer
            .storage_cost_profile
            .resolve_for_runtime(&runtime);
        let cost_config = linkrs_api::api_core::cost_config_for_profile(cost_profile);
        info!(
            "Optimizer cost profile resolved to {:?} (random_page_cost={})",
            cost_profile, cost_config.random_page_cost,
        );
        let mut optimizer_engine = crate::query::OptimizerEngine::new(cost_config);
        optimizer_engine.set_partitioning_config(Self::partitioning_config_from(&config));
        optimizer_engine.set_ordered_existence_batch_limit(
            config.common.optimizer.ordered_existence_batch_limit,
        );
        {
            let rules = &config.common.optimizer.rules;
            for name in rules
                .disabled_rules
                .iter()
                .chain(rules.enabled_rules.iter())
            {
                if !Self::is_known_optimizer_rule(name) {
                    log::warn!("Unknown optimizer rule name '{name}' in [optimizer.rules]");
                }
            }
            optimizer_engine.set_rule_selection(&rules.disabled_rules, &rules.enabled_rules);
        }
        let shared_scheduler = Arc::new(SharedScheduler::new(
            optimizer_engine.partitioning_config().max_workers.max(1),
        ));
        let optimizer_engine = Arc::new(optimizer_engine);
        let query_registry = Arc::new(QueryRegistry::new());
        query_manager.set_query_registry(Arc::clone(&query_registry));
        info!(
            "Shared query scheduler created with {} worker(s)",
            shared_scheduler.max_workers()
        );

        #[cfg(feature = "vector")]
        let (query_api, vector_api) = if config.is_vector_enabled() {
            let backend = match shared_vector_backend {
                Some(backend) => backend,
                None => {
                    // This constructor has no error channel (it returns the
                    // service directly), so an unusable vector subsystem can
                    // only fail fast. The assembly itself is shared with
                    // `startup.rs` and the embedded factory so all paths apply
                    // identical tuning and engine selection.
                    let mut engine_config = config.vector_config().clone();
                    if engine_config.local.data_dir.is_none() {
                        engine_config.local.data_dir = Some(config.vector_data_dir());
                    }
                    linkrs_sync::backend::VectorBackend::from_config(&engine_config)
                        .await
                        .unwrap_or_else(|error| panic!("Vector subsystem unavailable: {error}"))
                        .unwrap_or_else(|| {
                            panic!("Vector subsystem is enabled but its engine resolved to none")
                        })
                }
            };

            // One coordinator serves both the statement pipeline and the
            // standalone vector API: two of them would keep separate index
            // registries, so `CREATE VECTOR INDEX` through SQL and `SHOW`
            // through the API would disagree about the same catalog.
            let coordinator = Arc::new(
                linkrs_sync::vector_sync::VectorSyncCoordinator::new_without_embedding(
                    backend.clone(),
                    tokio::runtime::Handle::current(),
                ),
            );

            let mut api = QueryApi::with_vector_coordinator(
                Arc::new(RwLock::new((*storage).clone())),
                stats_manager.clone(),
                Arc::clone(&coordinator),
                schema_manager.clone(),
            );
            api = api
                .with_query_resources(&config.query_resource)
                .with_statistics_settings(
                    config.common.optimizer.statistics_sample_limit,
                    config.common.optimizer.statistics_min_epoch_delta,
                )
                .with_default_cost_profile_label(format!("{cost_profile:?}"))
                .with_space_cost_profiles(&config.common.optimizer.space_cost_profiles, &runtime)
                .with_password_history_depth(config.server.security.password_policy.history_size);
            api.install_shared_scheduler(shared_scheduler.clone(), query_registry.clone());
            api.install_query_manager(Arc::clone(&query_manager));
            if let Some(sync_manager) = storage.get_sync_manager() {
                api = api.with_sync_manager(sync_manager);
            }
            // The vector API writes through a sync manager. A
            // service assembled with a storage that carries one (the
            // production path) reuses it; a directly constructed
            // service hosts the coordinator in a private manager so
            // the catalog API is not silently absent.
            let sync_manager = storage
                .get_sync_manager()
                .filter(|manager| manager.vector_coordinator().is_some())
                .unwrap_or_else(|| {
                    Arc::new(
                        linkrs_sync::SyncManager::new_without_fulltext()
                            .with_vector_coordinator(Arc::clone(&coordinator)),
                    )
                });
            let vector_api = Some(Arc::new(VectorApi::new(backend, coordinator, sync_manager)));
            (Arc::new(RwLock::new(api)), vector_api)
        } else {
            let mut api = Self::build_query_api(
                &storage,
                &stats_manager,
                schema_manager.as_ref(),
                optimizer_engine.clone(),
                &config.common.optimizer,
                &config.query_resource,
                cost_profile,
                &runtime,
                config.server.security.password_policy.history_size,
            );
            api.install_shared_scheduler(shared_scheduler.clone(), query_registry.clone());
            api.install_query_manager(Arc::clone(&query_manager));
            (Arc::new(RwLock::new(api)), None)
        };

        #[cfg(not(feature = "vector"))]
        let query_api = {
            let mut api = Self::build_query_api(
                &storage,
                &stats_manager,
                schema_manager.as_ref(),
                optimizer_engine.clone(),
                &config.common.optimizer,
                &config.query_resource,
                cost_profile,
                &runtime,
                config.server.security.password_policy.history_size,
            );
            api.install_shared_scheduler(shared_scheduler.clone(), query_registry.clone());
            api.install_query_manager(Arc::clone(&query_manager));
            Arc::new(RwLock::new(api))
        };

        if start_cleanup_task {
            Self::spawn_startup_statistics_load(query_api.clone(), storage.clone());
        }

        let permission_manager = Arc::new(PermissionManager::new());
        Self::ensure_admin_seed_and_rebuild(&storage, &permission_manager, &config);

        let authenticator =
            AuthenticatorFactory::create_with_storage(&config.server.auth, Arc::clone(&storage));

        let sync_api = storage
            .get_sync_manager()
            .map(|sync_manager| Arc::new(SyncApi::new(sync_manager)));

        #[cfg(feature = "fulltext")]
        let fulltext_api = storage.get_sync_manager().and_then(|sync_manager| {
            sync_manager.sync_coordinator().cloned().map(|coordinator| {
                Arc::new(FulltextApi::new(
                    coordinator.fulltext_manager().clone(),
                    coordinator,
                    sync_manager,
                ))
            })
        });

        let service = Self {
            session_manager,
            query_api,
            authenticator,
            permission_manager,
            stats_manager,
            storage,
            #[cfg(feature = "fulltext")]
            fulltext_api,
            #[cfg(feature = "vector")]
            vector_api,
            sync_api,
            transaction_manager,
            shared_scheduler,
            query_registry,
            query_manager,
            progress_rows_interval: config.monitoring.progress_report_rows_interval,
            next_query_id: std::sync::atomic::AtomicU64::new(1),
            bootstrap_config: config.server.bootstrap.clone(),
            security_config: config.server.security.clone(),
        };
        Arc::new(service)
    }

    /// Shared helper: build a QueryApi with optional SchemaManager, reusing the
    /// server-level optimizer engine so `[parallel]` settings take effect.
    #[allow(clippy::too_many_arguments)]
    fn build_query_api(
        storage: &Arc<S>,
        stats_manager: &Arc<StatsManager>,
        schema_manager: Option<&Arc<SchemaManager>>,
        optimizer_engine: Arc<crate::query::OptimizerEngine>,
        optimizer_config: &crate::config::OptimizerConfig,
        query_resources: &crate::config::QueryResourceConfig,
        cost_profile: crate::config::StorageCostProfile,
        runtime: &crate::config::RuntimeConfig,
        password_history_depth: usize,
    ) -> QueryApi<S> {
        let inner = Arc::new(RwLock::new((**storage).clone()));
        let api = QueryApi::with_optimizer_engine(
            inner,
            stats_manager.clone(),
            optimizer_engine,
            schema_manager.cloned(),
        )
        .with_query_resources(query_resources)
        .with_statistics_settings(
            optimizer_config.statistics_sample_limit,
            optimizer_config.statistics_min_epoch_delta,
        )
        .with_default_cost_profile_label(format!("{cost_profile:?}"))
        .with_space_cost_profiles(&optimizer_config.space_cost_profiles, runtime)
        .with_password_history_depth(password_history_depth);
        // Surface the sync manager so fulltext/vector secondary-index SQL
        // paths (planning + management) resolve their backends.
        match storage.get_sync_manager() {
            Some(sync_manager) => api.with_sync_manager(sync_manager),
            None => api,
        }
    }

    /// Whether a rule name is known to the physical heuristic registry.
    ///
    /// Accepts the type name with or without the `Rule` suffix, matching
    /// `RuleRegistry::filtered`.
    fn is_known_optimizer_rule(name: &str) -> bool {
        let trimmed = name.strip_suffix("Rule").unwrap_or(name);
        let registry = crate::query::optimizer::heuristic::rule_enum::RuleRegistry::default();
        let known = registry
            .iter()
            .any(|rule| rule.name().strip_suffix("Rule") == Some(trimmed));
        known
    }

    /// Map the `[parallel]` config section onto the query optimizer's
    /// partitioning configuration.
    fn partitioning_config_from(config: &Config) -> PartitioningConfig {
        let parallel = &config.common.parallel;
        PartitioningConfig {
            enabled: parallel.enabled,
            min_rows_per_partition: parallel.min_rows_per_partition,
            max_partitions: parallel.max_partitions,
            vertex_id_range: parallel.vertex_id_range(),
            max_workers: parallel.workers,
            max_buffered_chunks: parallel.max_buffered_chunks,
            fixed_overhead_rows: parallel.fixed_overhead_rows,
            scan_fixed_overhead_rows: parallel.scan_fixed_overhead_rows,
            per_partition_rows: parallel.per_partition_rows,
            exchange_row_per_mille: parallel.exchange_row_per_mille,
            allow_pure_count_chain: parallel.allow_pure_count_chain,
            allow_global_aggregate: parallel.allow_global_aggregate,
            allow_ordered_parallel_expand: parallel.allow_ordered_parallel_expand,
            allow_parallel_count_frontier: parallel.allow_parallel_count_frontier,
        }
    }

    /// Spawn a background task that collects optimizer statistics for all
    /// loaded spaces. Failure of any space is a warning only.
    fn spawn_startup_statistics_load(query_api: Arc<RwLock<QueryApi<S>>>, storage: Arc<S>) {
        tokio::spawn(async move {
            let spaces = match storage.list_spaces() {
                Ok(spaces) => spaces,
                Err(error) => {
                    warn!("Startup statistics load: failed to list spaces: {}", error);
                    return;
                }
            };
            for space in spaces {
                let result = query_api
                    .read()
                    .collect_statistics(&space.space_name, false);
                match result {
                    Ok(()) => info!("Startup statistics loaded for space '{}'", space.space_name),
                    Err(error) => warn!(
                        "Startup statistics load failed for space '{}': {}",
                        space.space_name, error
                    ),
                }
            }
        });
    }

    /// Seed the default admin on first start and rebuild role mappings.
    ///
    /// When the user table is empty, the resolved bootstrap credentials are
    /// hashed into a new admin with the global God role; the plaintext
    /// password is never compared afterwards. Otherwise permission state is
    /// rebuilt from the persisted role segment so restarts keep grants.
    ///
    /// The seed credentials are intentionally exempt from the password
    /// policy: the bootstrap password may be weak for local bootstrap and
    /// the account is forced through the must-change flow on first login
    /// instead.
    fn ensure_admin_seed_and_rebuild(
        storage: &Arc<S>,
        permission_manager: &Arc<PermissionManager>,
        config: &Config,
    ) {
        let mut handle = (**storage).clone();
        if handle.list_users().is_empty() {
            let username = config.server.auth.default_username.clone();
            let password = config.server.auth.bootstrap_password.clone();
            if !username.is_empty() && !password.is_empty() {
                match linkrs_core::types::UserInfo::new(username.clone(), password) {
                    Ok(info) => {
                        if let Err(error) = handle.create_user(&info) {
                            warn!("Admin seed failed for '{}': {}", username, error);
                        } else if let Err(error) =
                            handle.grant_role(&username, GOD_SPACE_ID, linkrs_core::RoleType::God)
                        {
                            warn!("Admin seed grant failed for '{}': {}", username, error);
                        } else {
                            info!("Seeded default admin '{}'", username);
                        }
                    }
                    Err(error) => warn!("Admin seed hashing failed: {}", error),
                }
            }
        }
        let roles = handle.list_all_user_roles();
        if !roles.is_empty() {
            permission_manager.rebuild_from_snapshot(roles);
        }
    }
}
