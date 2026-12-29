//! Server startup functions
//!
//! Orchestrates storage, sync, transaction manager, and graph service initialization.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use log::{error, info, warn};

use crate::config::Config;
use crate::storage::{
    GraphStorage, MetricsStorage, PersistenceConfig, PropertyGraphConfig, ResourceConfig,
    StorageCommitOps, StorageGcOps, StorageTtlPurgeOps, SyncWrapper,
};
use crate::{GraphService, HttpServer};
use linkrs_core::error::DBResult;
use linkrs_core::types::set_bcrypt_cost;
#[cfg(feature = "vector")]
use linkrs_sync::backend::VectorBackend;
use linkrs_transaction::{TransactionConfig, TransactionManager, TransactionManagerConfig};

/// Start the service using the user configuration directory.
pub async fn start_service() -> DBResult<()> {
    let (config, config_path) = match Config::load_user_config() {
        Ok(config) => {
            let path = Config::user_config_path().ok().filter(|p| p.exists());
            (config, path)
        }
        Err(e) => {
            error!("Failed to load user config, using default config: {}", e);
            (Config::default(), None)
        }
    };
    start_service_with_config_path(config, config_path).await
}

/// Start the service using the configuration object.
pub async fn start_service_with_config(config: Config) -> DBResult<()> {
    start_service_with_config_path(config, None).await
}

/// Start the service using the configuration object, retaining the config
/// file path so config-write endpoints can persist updates.
pub async fn start_service_with_config_path(
    config: Config,
    config_path: Option<PathBuf>,
) -> DBResult<()> {
    info!("Initializing Linkrs service...");

    config.validate().map_err(|error| {
        linkrs_core::DBError::validation(format!("Invalid configuration: {}", error))
    })?;

    let mut config = config;
    match config.resolve_bootstrap_password() {
        Ok(source) => info!(
            "Bootstrap account '{}' password source: {:?}",
            config.server.auth.default_username, source
        ),
        Err(error) => {
            return Err(linkrs_core::DBError::validation(format!(
                "Failed to resolve the bootstrap password: {}",
                error
            )));
        }
    }
    info!(
        "Listeners: http {}:{}, grpc {}:{}",
        config.http_bind_address(),
        config.http_port(),
        config.grpc_bind_address(),
        config.grpc_port()
    );

    // Apply the bcrypt cost factor before any password hashing happens.
    // The cost lives in a global atomic; hot updates via UPDATE CONFIGS
    // re-store it, so later calls take effect for subsequent hashes.
    set_bcrypt_cost(config.server.auth.bcrypt_cost);

    info!(
        "Log system has been initialized: {}/{}",
        config.log_dir(),
        config.log_basename()
    );

    // Create shared StatsManager for all components before wiring storage decorators.
    let slow_query_config = config.to_slow_query_config();
    let m = &config.monitoring;
    // A disabled or unopenable slow query log degrades to in-memory statistics;
    // the manager logs the reason instead of failing startup.
    let stats_manager = Arc::new(linkrs_metrics::StatsManager::with_slow_query_logger(
        m.enabled,
        m.memory_cache_size,
        m.slow_query_threshold_ms * 1000,
        slow_query_config,
    ));
    stats_manager.set_timeseries_capacity(m.timeseries_retention_secs);
    stats_manager.set_histogram_buckets_per_decade(m.histogram_buckets_per_decade);

    let storage_path = PathBuf::from(config.storage_path());

    // Layers below the server (storage, transaction, query) report through
    // this handle, so it is installed before any of them can run a statement.
    linkrs_metrics::global::install(stats_manager.clone());
    stats_manager.set_scope_limits(m.space_metric_limit, m.index_metric_limit);

    // Cumulative counters survive a restart when a snapshot exists; a stale or
    // unreadable file only costs the history, never the startup.
    let snapshot_path = linkrs_metrics::persistence::snapshot_path(&storage_path);
    match stats_manager.load_snapshot(&snapshot_path) {
        Ok(0) => info!("No statistics snapshot to restore"),
        Ok(restored) => info!("Restored {} statistics counters from snapshot", restored),
        Err(error) => warn!("Ignoring unreadable statistics snapshot: {}", error),
    }
    if m.stats_persistence_interval_secs > 0 {
        linkrs_metrics::persistence::spawn_snapshot_writer(
            stats_manager.clone(),
            snapshot_path.clone(),
            std::time::Duration::from_secs(m.stats_persistence_interval_secs),
        );
    }

    // Host/process sampling runs on its own cadence; dashboards only read the
    // latest snapshot, so the sample rate no longer depends on open pages.
    crate::observability::resource_sampler::ResourceSampler::start(
        stats_manager.clone(),
        storage_path.clone(),
        m.resource_sample_interval_secs,
    );

    // Hold an exclusive advisory lock on <work_dir>/LOCK for the whole
    // service lifetime so embedded shells (and other servers) cannot open
    // the same work dir concurrently. Released automatically on exit.
    let _db_lock = match linkrs_core::lock::acquire_db_lock(config.storage_path(), false) {
        Ok(guard) => guard,
        Err(error) => {
            return Err(linkrs_core::DBError::new(
                linkrs_core::error::ErrorKind::Io,
                format!("failed to acquire database lock: {}", error),
            ));
        }
    };
    let pid_file_path = storage_path.join("linkrs.pid");
    let _ = std::fs::write(&pid_file_path, std::process::id().to_string());
    let mut persistence_config = PersistenceConfig::for_work_dir(&storage_path)
        .with_property_graph_config(property_graph_config_from_config(&config.storage));
    persistence_config.sync_policy = Some(config.storage.sync_mode.to_sync_policy());
    if config.storage.checkpoint_interval_secs > 0 {
        persistence_config.auto_checkpoint_interval =
            Duration::from_secs(config.storage.checkpoint_interval_secs);
    }
    persistence_config.async_checkpoint_executor_threads =
        config.storage.checkpoint_executor_threads.max(1);
    persistence_config.checkpoint_on_close = config.storage.checkpoint_on_close;
    let mut graph_storage =
        GraphStorage::open_with_persistence_config(storage_path, persistence_config)?;
    graph_storage = graph_storage.set_stats_manager(stats_manager.clone());
    let close_storage = graph_storage.clone();
    let version_manager = graph_storage.version_manager();
    let inner_storage = Arc::new(MetricsStorage::new(graph_storage));
    info!(
        "Storage initialized (persistent mode at {}, metrics enabled)",
        config.storage_path()
    );

    // Build the shared vector backend from configuration (Local or Qdrant).
    //
    // Configuration is validated before this point, so a failure here is an
    // environment problem (unwritable directory, unreachable server) and
    // aborts startup: a silently disabled vector subsystem turns every later
    // vector query into a confusing "index missing" error. Which engine to
    // build — and whether there is one at all — is resolved by the backend
    // assembler, so this path cannot drift from the embedded one.
    #[cfg(feature = "vector")]
    let vector_backend: Option<VectorBackend> = {
        // The local engine takes its directory from the resolved deployment
        // default when `[vector.local].data_dir` is unset.
        let mut engine_config = config.vector_config().clone();
        if engine_config.local.data_dir.is_none() {
            engine_config.local.data_dir = Some(config.vector_data_dir());
        }
        let backend = VectorBackend::from_config(&engine_config)
            .await
            .map_err(|error| {
                linkrs_core::DBError::validation(format!("Vector subsystem: {error}"))
            })?;
        if let Some(backend) = backend.as_ref() {
            info!(
                "Vector backend initialized: {} ({})",
                backend.engine_name(),
                engine_config
                    .local
                    .data_dir
                    .as_ref()
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_default()
            );
        }
        backend
    };
    #[cfg(feature = "vector")]
    let local_engine_handle = vector_backend
        .as_ref()
        .and_then(|backend| backend.as_local());

    // Forward local vector engine metrics into the shared StatsManager.
    #[cfg(feature = "vector")]
    if let Some(engine) = local_engine_handle {
        crate::vector_metrics::spawn_vector_metrics_sampler(engine, stats_manager.clone());
        info!("vector metrics sampling enabled");
    }

    // Forward remote (Qdrant) vector engine metrics into the shared StatsManager.
    #[cfg(feature = "vector-qdrant")]
    if let Some(manager) = vector_backend.as_ref().and_then(|b| b.as_qdrant_manager()) {
        let conn = &manager.config().connection;
        let http_port = conn.http_port.unwrap_or(6333);
        crate::vector_metrics::spawn_remote_vector_metrics_sampler(
            conn.host.clone(),
            http_port,
            conn.api_key.clone(),
            stats_manager.clone(),
        );
        info!(
            "remote vector metrics sampling enabled ({}:{})",
            conn.host, http_port
        );
    }

    let mut sync_manager = if config.fulltext.enabled || config.is_vector_enabled() {
        use linkrs_sync::SyncManager;

        let sync_manager = if config.fulltext.enabled {
            #[cfg(feature = "fulltext")]
            {
                use linkrs_fulltext::manager::FulltextIndexManager;

                let manager = Arc::new(
                    FulltextIndexManager::new(config.fulltext.clone())
                        .expect("Failed to create FulltextIndexManager"),
                );

                let sync_coordinator = Arc::new(
                    linkrs_sync::fulltext_sync::FulltextSyncCoordinator::new(manager.clone()),
                );

                let sync_manager = SyncManager::new(sync_coordinator);

                // Attach vector coordinator if a backend is available
                #[cfg(feature = "vector")]
                let sync_manager = if let Some(backend) = &vector_backend {
                    attach_vector_coordinator(sync_manager, backend.clone(), &config).map_err(
                        |error| {
                            linkrs_core::DBError::storage(format!(
                                "Invalid vector embedding configuration: {}",
                                error
                            ))
                        },
                    )?
                } else {
                    sync_manager
                };

                Some(Arc::new(sync_manager))
            }
            #[cfg(not(feature = "fulltext"))]
            {
                let sync_manager = SyncManager::new_without_fulltext();

                // Attach vector coordinator if a backend is available
                #[cfg(feature = "vector")]
                let sync_manager = if let Some(backend) = &vector_backend {
                    attach_vector_coordinator(sync_manager, backend.clone(), &config).map_err(
                        |error| {
                            linkrs_core::DBError::storage(format!(
                                "Invalid vector embedding configuration: {}",
                                error
                            ))
                        },
                    )?
                } else {
                    sync_manager
                };

                Some(Arc::new(sync_manager))
            }
        } else {
            let sync_manager = SyncManager::new_without_fulltext();

            // Attach vector coordinator if a backend is available
            #[cfg(feature = "vector")]
            let sync_manager = if let Some(backend) = &vector_backend {
                attach_vector_coordinator(sync_manager, backend.clone(), &config).map_err(
                    |error| {
                        linkrs_core::DBError::storage(format!(
                            "Invalid vector embedding configuration: {}",
                            error
                        ))
                    },
                )?
            } else {
                sync_manager
            };

            Some(Arc::new(sync_manager))
        };

        if sync_manager.is_some() {
            info!("SyncManager initialized");
        }

        sync_manager
    } else {
        None
    };

    if let Some(manager) = sync_manager.as_mut().and_then(Arc::get_mut) {
        manager.set_stats_manager(stats_manager.clone());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            manager.set_runtime_handle(runtime);
        }
        let outbox_path = PathBuf::from(config.storage_path()).join("outbox/outbox.sqlite");
        if let Err(error) = manager.configure_outbox(outbox_path) {
            return Err(linkrs_core::DBError::storage(format!(
                "Failed to initialize sync outbox: {}",
                error
            )));
        }
        if let Err(error) = manager.retry_outbox_sync() {
            error!("Initial outbox delivery will be retried later: {}", error);
        }
        let recovered = inner_storage
            .recover_outbox_projection(manager)
            .map_err(|error| {
                linkrs_core::DBError::storage(format!(
                    "Failed to recover the SQLite outbox projection: {}",
                    error
                ))
            })?;
        if recovered > 0 {
            info!("Recovered {} outbox intents from committed WAL", recovered);
        }
    }

    if let Some(manager) = sync_manager.as_ref() {
        manager.start().await.map_err(|error| {
            linkrs_core::DBError::storage(format!("Failed to start sync manager: {}", error))
        })?;
        // Fail stranded rebuild generations and collect rebuild scratch
        // state left by a previous process. Idempotent; a failure is logged
        // without blocking startup (recovery is re-runnable on demand).
        match manager.recover_stale_rebuilds().await {
            Ok(0) => {}
            Ok(failed) => info!(
                "Rebuild startup recovery failed {} stranded generation(s)",
                failed
            ),
            Err(error) => log::warn!(
                "Rebuild startup recovery reported an error: {}; continuing startup",
                error
            ),
        }
        // Retention loop (hourly by default, driven by OutboxRetentionConfig).
        #[cfg(feature = "vector")]
        {
            let retention = config.vector.retention.clone();
            if retention.enabled {
                let interval_secs = retention.prune_interval_secs;
                let grace = retention.grace_lsn_distance;
                let max_age = retention.max_applied_age_ms;
                info!(
                    "Outbox retention enabled interval={}s grace={} max_age_ms={}",
                    interval_secs, grace, max_age
                );
                let mgr = manager.clone();
                tokio::spawn(async move {
                    let interval = std::time::Duration::from_secs(interval_secs.max(60));
                    loop {
                        tokio::time::sleep(interval).await;
                        match mgr.run_retention_once(grace, max_age) {
                            Ok((pruned, archived, lsn)) if pruned + archived > 0 => {
                                info!(
                                    "Outbox retention pruned {} archived {} retention_lsn={}",
                                    pruned, archived, lsn
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                log::warn!("Outbox retention cycle failed: {}", e);
                            }
                        }
                    }
                });
            }
        }
    }

    let storage = if let Some(ref sync_manager) = sync_manager {
        let sync_storage =
            SyncWrapper::with_sync_manager((*inner_storage).clone(), sync_manager.clone());
        info!("Sync enabled for fulltext and vector indexes");
        Arc::new(sync_storage)
    } else {
        let sync_storage = SyncWrapper::new((*inner_storage).clone());
        Arc::new(sync_storage)
    };

    // Opt-in background TTL purge. Off by default so deployments keep the
    // explicit `PURGE EXPIRED` contract; a zero interval stays off too.
    if config.storage.ttl_purge_enabled && config.storage.ttl_purge_interval_secs > 0 {
        storage.start_ttl_purge(Duration::from_secs(config.storage.ttl_purge_interval_secs));
        info!(
            "Background TTL purge enabled (interval {}s)",
            config.storage.ttl_purge_interval_secs
        );
    } else {
        info!("Background TTL purge disabled (explicit PURGE EXPIRED only)");
    }

    // Opt-in periodic GC loops. Off by default (opportunistic-only): index
    // GC still runs on the write path, vertex GC stays idle. Read-heavy
    // deployments should enable these; the loop handles are retained inside
    // the GC managers so shutdown joins them.
    if config.storage.index_gc_background_enabled {
        storage.start_index_gc();
        info!("Background index GC loop enabled (plus opportunistic write-path GC)");
    } else {
        info!("Background index GC loop disabled (opportunistic write-path GC only)");
    }
    if config.storage.vertex_gc_background_enabled {
        storage.start_vertex_gc();
        info!("Background vertex GC loop enabled");
    } else {
        info!("Background vertex GC loop disabled (no periodic vertex reclamation)");
    }
    if config.storage.background_gc_auto_start_enabled {
        info!("Background GC auto-start enabled (pressure-triggered, manual stop suppresses)");
    } else {
        info!("Background GC auto-start disabled (pressure warnings only)");
    }

    // Create a transaction manager
    let txn_config = TransactionManagerConfig {
        default_timeout: std::time::Duration::from_secs(config.transaction.default_timeout),
        max_concurrent_transactions: config.transaction.max_concurrent_transactions,
        auto_cleanup: true,
        commit_retry_attempts: 3,
        abort_retry_attempts: 3,
        txn_config: TransactionConfig {
            auto_commit: config.transaction.auto_commit,
            ..TransactionConfig::default()
        },
        ..TransactionManagerConfig::default()
    };

    let mut transaction_manager = TransactionManager::with_shared_version_manager(
        txn_config,
        stats_manager.clone(),
        version_manager,
    );
    if let Some(ref sync_manager) = sync_manager {
        transaction_manager = transaction_manager.with_sync_manager(sync_manager.clone());
    }
    transaction_manager = transaction_manager.with_commit_sink(storage.clone());
    let transaction_manager = Arc::new(transaction_manager);
    // Storage checkpoint quiesce pauses this gate so explicit
    // transactions cannot begin or slip writes past a flush. The clone
    // shares the storage context, so the wiring reaches the live handle.
    close_storage.set_txn_checkpoint_gate(transaction_manager.checkpoint_gate().clone());
    let _cleanup_task = transaction_manager.start_auto_cleanup_task();
    info!("Transaction manager initialized with StatsManager");

    // Re-drive durable-but-unfinalized commits left by a previous process.
    // Storage WAL replay already ran during `GraphStorage::open...` above,
    // so page-level redo is complete; this completes the transaction-level
    // half (storage finalization + commit-timestamp allocation) from the
    // sidecar file next to the WAL directory. A failure is logged without
    // blocking startup: recovery is re-runnable on demand.
    transaction_manager.set_recovery_sidecar_path(
        PathBuf::from(config.storage_path())
            .join("wal")
            .join("pending.sidecar"),
    );
    match transaction_manager.startup_recovery() {
        Ok(0) => {}
        Ok(recovered) => info!(
            "Transaction startup recovery completed {} commit(s)",
            recovered
        ),
        Err(error) => log::warn!(
            "Transaction startup recovery reported an error: {}; continuing startup",
            error
        ),
    }

    // Create GraphService with shared VectorBackend to avoid duplicate initialization
    #[cfg(feature = "vector")]
    let graph_service = if let Some(backend) = &vector_backend {
        GraphService::with_shared_vector_backend(
            config.clone(),
            storage.clone(),
            transaction_manager.clone(),
            stats_manager.clone(),
            backend.clone(),
        )
        .await
    } else {
        GraphService::new_with_transaction_manager_and_stats(
            config.clone(),
            storage.clone(),
            transaction_manager.clone(),
            stats_manager.clone(),
        )
        .await
    };

    #[cfg(not(feature = "vector"))]
    let graph_service = GraphService::new_with_transaction_manager_and_stats(
        config.clone(),
        storage.clone(),
        transaction_manager.clone(),
        stats_manager.clone(),
    )
    .await;
    info!("Graph service initialized with transaction management");

    // Inject StatsManager into FulltextIndexManager to enable search metrics
    #[cfg(feature = "fulltext")]
    if let Some(sync_api) = graph_service.sync_api() {
        let fulltext_manager = sync_api.sync_manager().fulltext_manager();
        let stats_manager = graph_service.get_stats_manager().clone();
        fulltext_manager.set_stats_manager(stats_manager);
        info!("StatsManager injected into FulltextIndexManager for search metrics");
    }

    // Create HTTP server
    let http_server = Arc::new(HttpServer::new(
        graph_service.clone(),
        Arc::new(parking_lot::RwLock::new((*storage).clone())),
        transaction_manager,
        &config,
        config_path,
    ));
    info!("HTTP server created");

    // Batch task snapshots live next to the storage data so finished tasks
    // stay queryable and interrupted runs are marked after a restart.
    {
        let snapshot_dir = std::path::PathBuf::from(config.common.database.storage_path.as_str())
            .join("batch_tasks");
        let manager = http_server.get_batch_manager();
        manager.set_snapshot_dir(snapshot_dir).map_err(|error| {
            linkrs_core::DBError::storage(format!("Cannot enable batch snapshots: {error}"))
        })?;
        let loaded = manager.load_snapshots().map_err(|error| {
            linkrs_core::DBError::storage(format!("Cannot load batch snapshots: {error}"))
        })?;
        if loaded > 0 {
            info!("Restored {} batch tasks from snapshots", loaded);
        }
    }

    let http_enabled = config.server.http.enabled;
    let grpc_enabled = {
        #[cfg(feature = "grpc")]
        {
            config.server.grpc.enabled
        }
        #[cfg(not(feature = "grpc"))]
        {
            false
        }
    };
    if !http_enabled && !grpc_enabled {
        return Err(linkrs_core::DBError::validation(
            "at least one of http.enabled and grpc.enabled must be true",
        ));
    }

    if http_enabled {
        info!(
            "Starting HTTP server on {}:{}",
            config.http_bind_address(),
            config.http_port()
        );
    }
    if grpc_enabled {
        info!(
            "Starting gRPC server on {}:{}",
            config.grpc_bind_address(),
            config.grpc_port()
        );
    }

    // Readiness is reported by the HTTP/gRPC bootstrap once listeners are
    // bound, so nothing is notified here before serving starts.

    #[cfg(feature = "grpc")]
    if let Err(e) = super::start_http_and_grpc_servers(http_server, &config).await {
        error!("HTTP/gRPC server error: {}", e);
    }
    #[cfg(not(feature = "grpc"))]
    if let Err(e) = super::start_http_server(http_server, &config).await {
        error!("HTTP server error: {}", e);
    }

    super::shutdown_signal().await;
    crate::http::handlers::health::set_ready(false);
    crate::http::handlers::health::set_stopping(true);
    crate::platform::notify_stopping();

    info!("Shutting down Linkrs service...");
    let shutdown_timeout = config.shutdown_timeout();
    let watchdog = tokio::spawn(async move {
        tokio::time::sleep(shutdown_timeout).await;
        error!(
            "Graceful shutdown timed out after {}s; forcing exit",
            shutdown_timeout.as_secs()
        );
        std::process::exit(1);
    });
    // Final statistics write: the periodic writer runs every N seconds, and
    // the interval between the last tick and this point is exactly the window a
    // dashboard would otherwise lose.
    if config.monitoring.stats_persistence_interval_secs > 0 {
        linkrs_metrics::persistence::save_on_shutdown(&stats_manager, &snapshot_path);
    }
    graph_service.shutdown();
    close_storage.close();
    let _ = std::fs::remove_file(&pid_file_path);
    watchdog.abort();
    Ok(())
}

/// Attach a vector sync coordinator backed by `backend` to a SyncManager.
#[cfg(feature = "vector")]
fn attach_vector_coordinator(
    sync_manager: linkrs_sync::SyncManager,
    backend: VectorBackend,
    _config: &Config,
) -> Result<linkrs_sync::SyncManager, String> {
    let handle = tokio::runtime::Handle::current();
    let vector_coordinator = Arc::new(linkrs_sync::vector_sync::VectorSyncCoordinator::new(
        backend.clone(),
        handle,
    ));
    {
        let granularity = _config.vector_config().collection.granularity;
        vector_coordinator
            .index_manager()
            .set_granularity(granularity);
        info!("Vector collection granularity: {:?}", granularity);
    }
    info!("Vector index sync enabled");
    let mut manager = sync_manager.with_vector_coordinator(vector_coordinator);
    // Backend-aware delivery policy: batch / lease / retries / concurrency
    // derived from `VectorConfig` so `manager.rs` does not branch on `is_local`.
    let policy = linkrs_sync::backend::BackendDeliveryPolicy::from_config(_config.vector_config());
    info!(
        "Vector delivery policy: {} batch={} lease_ms={} retries={} concurrency={}",
        policy.policy_name,
        policy.batch_size,
        policy.lease_ms,
        policy.max_retries,
        policy.max_concurrency
    );
    manager.configure_backend_policy(policy);
    info!(
        "Vector fast-path deployment: {} (frontier marker still requires a configured outbox)",
        if backend.is_local() {
            "all-local direct apply with frontier marker"
        } else {
            "durable outbox claim-apply-ack"
        }
    );
    Ok(manager)
}

fn property_graph_config_from_config(
    storage: &crate::config::StorageConfig,
) -> PropertyGraphConfig {
    let mut config = PropertyGraphConfig::default();
    config.cache_memory =
        usize::try_from(storage.cache_memory_bytes).unwrap_or(config.cache_memory);
    config.freeze = linkrs_storage::FreezeConfig {
        delta_edge_threshold: storage.freeze_delta_edge_threshold,
        delta_memory_threshold_bytes: storage.freeze_delta_memory_threshold_bytes,
        deletion_threshold: storage.freeze_deletion_threshold,
    };
    config.auto_compact = linkrs_core::types::AutoCompactConfig {
        min_holes: storage.auto_compact_min_holes,
        min_hole_ratio: storage.auto_compact_min_hole_ratio as f32,
        min_interval_secs: storage.auto_compact_min_interval_secs,
        ..config.auto_compact
    };
    config.edge_max_mutable_csr_bytes = usize::try_from(storage.edge_max_mutable_csr_bytes)
        .unwrap_or(config.edge_max_mutable_csr_bytes);
    config.encoding_thresholds = linkrs_storage::EncodingThresholds {
        string_min_rows: storage.string_min_rows,
        avg_length_threshold: storage.avg_length_threshold,
        cardinality_ratio_threshold: storage.cardinality_ratio_threshold,
        fsst_rebuild_threshold: storage.fsst_rebuild_threshold,
        ..linkrs_storage::EncodingThresholds::default()
    };
    config.resources = ResourceConfig {
        max_memory_bytes: storage.max_memory_bytes,
        index_memory_bytes: storage.index_memory_bytes,
        memory_soft_ratio: storage.memory_soft_ratio,
        memory_hard_ratio: storage.memory_hard_ratio,
        max_active_snapshots: storage.max_active_snapshots,
        max_snapshot_age: Duration::from_secs(storage.max_snapshot_age_secs),
        max_tombstones: storage.max_tombstones,
        max_tombstone_bytes: storage.max_tombstone_bytes,
        index_gc_batch: storage.index_gc_batch,
        operation_timeout: Duration::from_secs(storage.operation_timeout_secs),
        dirty_flush_operations: storage.dirty_flush_operations,
        dirty_flush_bytes: storage.dirty_flush_bytes,
        cache_ttl: (storage.cache_ttl_secs > 0)
            .then(|| Duration::from_secs(storage.cache_ttl_secs)),
        cache_tti: (storage.cache_tti_secs > 0)
            .then(|| Duration::from_secs(storage.cache_tti_secs)),
        index_pool_capacity_bytes: storage.index_pool_capacity_bytes,
        index_eviction_enabled: storage.index_eviction_enabled,
        index_eviction_high_ratio: storage.index_eviction_high_ratio,
        index_eviction_low_ratio: storage.index_eviction_low_ratio,
        background_gc_auto_start_enabled: storage.background_gc_auto_start_enabled,
        background_idle_maintenance_interval: Duration::from_secs(
            storage.background_idle_maintenance_secs,
        ),
        ..config.resources
    };
    config
}

/// Execute a single query directly (for CLI / quick testing).
pub async fn execute_query(query_str: &str) -> DBResult<()> {
    info!("Executing query: {}", query_str);

    let config = crate::config::Config::default();
    let inner_storage = Arc::new(GraphStorage::new()?);

    let sync_storage = SyncWrapper::new((*inner_storage).clone());
    let storage = Arc::new(sync_storage);

    let graph_service =
        GraphService::<SyncWrapper<GraphStorage>>::new_for_test(config, storage).await;

    let session = match graph_service
        .get_session_manager()
        .create_session("anonymous".into(), "127.0.0.1".to_string())
        .await
    {
        Ok(session) => session,
        Err(e) => {
            error!("Failed to create session: {}", e);
            return Err(linkrs_core::error::DBError::from(
                crate::session::SessionError::manager_error(format!(
                    "Failed to create session: {}",
                    e
                )),
            ));
        }
    };

    let session_id = session.id();

    match graph_service.execute(session_id, query_str).await {
        Ok(result) => {
            info!("Query executed successfully: {:?}", result);
        }
        Err(e) => {
            error!("Query execution error: {}", e);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_idle_maintenance_mapping_defaults_to_30s() {
        let storage = crate::config::StorageConfig::default();
        assert_eq!(storage.background_idle_maintenance_secs, 30);
        assert!(storage.checkpoint_on_close);
        let mapped = property_graph_config_from_config(&storage);
        assert_eq!(
            mapped.resources.background_idle_maintenance_interval,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn test_idle_maintenance_mapping_zero_disables() {
        let storage = crate::config::StorageConfig {
            background_idle_maintenance_secs: 0,
            ..crate::config::StorageConfig::default()
        };
        let mapped = property_graph_config_from_config(&storage);
        assert!(mapped
            .resources
            .background_idle_maintenance_interval
            .is_zero());
    }

    #[test]
    fn test_idle_maintenance_mapping_custom_value() {
        let storage = crate::config::StorageConfig {
            background_idle_maintenance_secs: 60,
            ..crate::config::StorageConfig::default()
        };
        let mapped = property_graph_config_from_config(&storage);
        assert_eq!(
            mapped.resources.background_idle_maintenance_interval,
            Duration::from_secs(60)
        );
    }

    #[test]
    fn test_encoding_thresholds_mapping_custom_values() {
        let storage = crate::config::StorageConfig {
            string_min_rows: 10,
            avg_length_threshold: 8,
            cardinality_ratio_threshold: 0.3,
            fsst_rebuild_threshold: 0.5,
            ..crate::config::StorageConfig::default()
        };
        let mapped = property_graph_config_from_config(&storage);
        assert_eq!(mapped.encoding_thresholds.string_min_rows, 10);
        assert_eq!(mapped.encoding_thresholds.avg_length_threshold, 8);
        assert!(
            (mapped.encoding_thresholds.cardinality_ratio_threshold - 0.3).abs() < f64::EPSILON
        );
        assert!((mapped.encoding_thresholds.fsst_rebuild_threshold - 0.5).abs() < f64::EPSILON);
    }

    fn open_service_storage(
        dir: &std::path::Path,
        storage_config: &crate::config::StorageConfig,
    ) -> GraphStorage {
        let mut persistence_config = PersistenceConfig::for_work_dir(dir)
            .with_property_graph_config(property_graph_config_from_config(storage_config));
        persistence_config.checkpoint_on_close = storage_config.checkpoint_on_close;
        GraphStorage::open_with_persistence_config(dir.to_path_buf(), persistence_config)
            .expect("service storage open must succeed")
    }

    #[test]
    fn test_service_close_writes_checkpoint_when_enabled() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let storage_config = crate::config::StorageConfig {
            checkpoint_on_close: true,
            background_idle_maintenance_secs: 0,
            ..crate::config::StorageConfig::default()
        };
        let storage = open_service_storage(temp.path(), &storage_config);
        let close_storage = storage.clone();
        close_storage.close();
        close_storage.close();
        assert!(
            temp.path().join("checkpoint").join("checkpoint_1").is_dir(),
            "close with the flag must persist one final checkpoint"
        );
    }

    #[test]
    fn test_service_close_skips_checkpoint_when_disabled() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let storage_config = crate::config::StorageConfig {
            checkpoint_on_close: false,
            background_idle_maintenance_secs: 0,
            ..crate::config::StorageConfig::default()
        };
        assert!(!storage_config.checkpoint_on_close);
        let storage = open_service_storage(temp.path(), &storage_config);
        let close_storage = storage.clone();
        close_storage.close();
        assert!(
            !temp.path().join("checkpoint").join("checkpoint_1").exists(),
            "close without the flag must not write a checkpoint"
        );
    }
}
