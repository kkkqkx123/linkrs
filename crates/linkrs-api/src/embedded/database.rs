//! Database main module
//!
//! Provide the GraphDatabase structure as the main entry point for the embedded API.

use crate::api_core::{CoreError, CoreResult, QueryApi, SchemaApi, SpaceConfig};
use crate::embedded::config::DatabaseConfig;
use crate::embedded::result::QueryResult;
use crate::embedded::session::{GraphDatabaseInner, Session};
use linkrs_config::fulltext::FulltextConfig;
use linkrs_config::ParallelConfig;
use linkrs_core::Value;
#[cfg(feature = "fulltext")]
use linkrs_fulltext::FulltextIndexManager;
use linkrs_metrics::StatsManager;
use linkrs_query::executor::streaming::pool::SharedScheduler;
use linkrs_query::optimizer::PartitioningConfig;
use linkrs_query::OptimizerEngine;
use linkrs_storage::{
    GraphStorage, PersistenceConfig, PersistenceDiagnostics, PropertyGraphConfig, StorageClient,
    SyncWrapper,
};
#[cfg(feature = "vector")]
use linkrs_sync::backend::VectorBackend;
use linkrs_sync::SyncManager;
use linkrs_transaction::wal::SyncPolicy;
use linkrs_transaction::{TransactionManager, TransactionManagerConfig};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[cfg(test)]
use linkrs_storage::MockStorage;

/// Build the vector backend from the embedded database configuration.
///
/// Returns `Ok(None)` only for explicit disablement (master switch off, or an
/// in-memory database without an explicit local directory); a contradictory
/// engine selection and engine construction failures are hard errors.
#[cfg(feature = "vector")]
fn create_vector_backend(
    config: &DatabaseConfig,
    #[cfg_attr(not(feature = "vector-qdrant"), allow(unused_variables))]
    runtime: &tokio::runtime::Handle,
) -> CoreResult<Option<VectorBackend>> {
    // Which engine to build, and whether to build one at all, is decided by
    // the shared assembler; this path only translates the embedded path rules
    // into the configuration it reads.
    let Some(engine_config) = config.vector.to_engine_config(config.path()) else {
        return Ok(None);
    };
    runtime
        .block_on(VectorBackend::from_config(&engine_config))
        .map_err(|error| {
            CoreError::Internal(format!("Failed to initialize vector backend: {error}"))
        })
}

/// Build the vector sync coordinator, or `None` when the vector
/// subsystem is disabled or has no usable backend.
#[cfg(feature = "vector")]
fn create_vector_coordinator(
    config: &DatabaseConfig,
    runtime: Option<&tokio::runtime::Handle>,
) -> CoreResult<Option<Arc<linkrs_sync::vector_sync::VectorSyncCoordinator>>> {
    let Some(runtime) = runtime else {
        return Ok(None);
    };
    let Some(backend) = create_vector_backend(config, runtime)? else {
        return Ok(None);
    };
    Ok(Some(Arc::new(
        linkrs_sync::vector_sync::VectorSyncCoordinator::new_without_embedding(
            backend,
            runtime.clone(),
        ),
    )))
}

/// Secondary subsystem managers assembled when the database opens.
///
/// The fulltext index manager exists only when the fulltext feature is
/// compiled in and enabled by configuration; the sync manager exists only
/// when at least one coordinator (fulltext or vector) was attached. An
/// in-memory database without an explicit vector directory therefore ends
/// up with neither.
#[cfg(feature = "fulltext")]
struct SecondaryManagers {
    fulltext: Option<Arc<FulltextIndexManager>>,
    sync: Option<Arc<SyncManager>>,
}

#[cfg(not(feature = "fulltext"))]
struct SecondaryManagers {
    sync: Option<Arc<SyncManager>>,
}

/// Build the fulltext and vector managers for one open.
fn build_secondary_managers(
    #[cfg_attr(not(feature = "vector"), allow(unused_variables))] config: &DatabaseConfig,
    #[cfg_attr(not(feature = "fulltext"), allow(unused_variables))]
    fulltext_config: &FulltextConfig,
    #[cfg_attr(not(feature = "vector"), allow(unused_variables))] vector_runtime: Option<
        &tokio::runtime::Handle,
    >,
) -> CoreResult<SecondaryManagers> {
    #[cfg(feature = "fulltext")]
    if fulltext_config.enabled {
        let manager: Arc<FulltextIndexManager> = Arc::new(
            FulltextIndexManager::new(fulltext_config.clone())
                .map_err(|e| CoreError::FulltextError(e.to_string()))?,
        );
        let sync_coordinator = Arc::new(linkrs_sync::fulltext_sync::FulltextSyncCoordinator::new(
            manager.clone(),
        ));
        #[cfg_attr(not(feature = "vector"), allow(unused_mut))]
        let mut sync = SyncManager::new(sync_coordinator);
        if let Some(runtime) = vector_runtime {
            sync.set_runtime_handle(runtime.clone());
        }
        #[cfg(feature = "vector")]
        if let Some(coordinator) = create_vector_coordinator(config, vector_runtime)? {
            log::info!(
                "Vector fast-path deployment: {} (frontier marker still requires a configured outbox)",
                if coordinator.backend().is_local() {
                    "all-local direct apply with frontier marker"
                } else {
                    "durable outbox claim-apply-ack"
                }
            );
            sync = sync.with_vector_coordinator(coordinator);
        }
        return Ok(SecondaryManagers {
            fulltext: Some(manager),
            sync: Some(Arc::new(sync)),
        });
    }

    // Fulltext is off (or not compiled in): the sync manager exists only to
    // host the vector coordinator.
    #[cfg(feature = "vector")]
    {
        let Some(coordinator) = create_vector_coordinator(config, vector_runtime)? else {
            return Ok(SecondaryManagers {
                #[cfg(feature = "fulltext")]
                fulltext: None,
                sync: None,
            });
        };
        let mut sync = SyncManager::new_without_fulltext();
        if let Some(runtime) = vector_runtime {
            sync.set_runtime_handle(runtime.clone());
        }
        log::info!(
            "Vector fast-path deployment: {} (frontier marker still requires a configured outbox)",
            if coordinator.backend().is_local() {
                "all-local direct apply with frontier marker"
            } else {
                "durable outbox claim-apply-ack"
            }
        );
        sync = sync.with_vector_coordinator(coordinator);
        return Ok(SecondaryManagers {
            #[cfg(feature = "fulltext")]
            fulltext: None,
            sync: Some(Arc::new(sync)),
        });
    }
    #[cfg(not(feature = "vector"))]
    {
        Ok(SecondaryManagers {
            #[cfg(feature = "fulltext")]
            fulltext: None,
            sync: None,
        })
    }
}

/// Embedded Linkrs database
///
/// This is the main entry point for the embedded API, offering a simple way of use similar to that of SQLite.
/// The sqlite3 structure corresponding to SQLite.
///
/// # Example
///
/// ```rust
/// use linkrs_api::embedded::{GraphDatabase, DatabaseConfig};
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
// Open the database
/// let db = GraphDatabase::open("my_database")?;
///
// Create a session
/// let mut session = db.session()?;
///
// Switch to the image space
/// session.use_space("test_space")?;
///
// Execute the query
/// let result = session.execute("MATCH (n) RETURN n")?;
///
// Using a transaction
/// let txn = session.begin_transaction()?;
/// txn.execute("CREATE TAG user(name string)")?;
/// txn.commit()?;
///
// The database is automatically closed when the `db` variable goes out of scope.
///
/// # Ok(())
/// # }
/// ```
pub struct GraphDatabase<S: StorageClient + Clone + Send + Sync + 'static> {
    inner: Arc<GraphDatabaseInner<S>>,
    config: Arc<RwLock<DatabaseConfig>>,
}

fn partitioning_config_from(parallel: &ParallelConfig) -> PartitioningConfig {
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

impl GraphDatabase<GraphStorage> {
    /// Open or create a database (in file mode).
    ///
    /// # Parameters
    /// `path` – The path to the database file
    ///
    /// # Back
    /// Return the GraphDatabase instance upon successful completion.
    /// - Return error on failure
    pub fn open(path: impl AsRef<Path>) -> CoreResult<Self> {
        let config = DatabaseConfig::file(path);
        Self::open_with_config(config)
    }

    /// Create a memory database
    ///
    /// # Back
    /// - Returns the GraphDatabase instance on success
    /// - Return error on failure
    pub fn open_in_memory() -> CoreResult<Self> {
        let config = DatabaseConfig::memory();
        Self::open_with_config(config)
    }

    /// Open the database using the configuration settings.
    ///
    /// # Parameters
    /// `config` – Database configuration
    ///
    /// # Return
    /// - Returns GraphDatabase instance on success
    /// - Return error on failure
    pub fn open_with_config(config: DatabaseConfig) -> CoreResult<Self> {
        // Create a dedicated tokio runtime for vector operations in embedded mode.
        // This runtime lives for the lifetime of the GraphDatabase and is stored
        // to prevent it from being dropped.
        #[cfg(feature = "vector")]
        let vector_runtime =
            Arc::new(tokio::runtime::Runtime::new().map_err(|e| {
                CoreError::Internal(format!("Failed to create tokio runtime: {}", e))
            })?);

        let budget_config = config.memory_budget_mb.map(|budget_mb| {
            let max_memory_bytes = (budget_mb as u64)
                .saturating_mul(1024 * 1024)
                .max(64 * 1024 * 1024);
            PropertyGraphConfig::default().with_memory_budget(max_memory_bytes)
        });

        let (storage, _enable_wal, _sync_policy) = if config.is_memory() {
            let property_config = budget_config.clone().unwrap_or_default();
            let storage = GraphStorage::new_with_config(property_config).map_err(|e| {
                CoreError::StorageError(format!("Failed to initialize memory store: {}", e))
            })?;
            (storage, true, Some(SyncPolicy::EveryWrite))
        } else {
            let path = config
                .path()
                .ok_or_else(|| CoreError::StorageError("Database path is empty".to_string()))?;
            let enable_wal = config.enable_wal;
            let sync_policy = Some(config.sync_mode.to_sync_policy());
            let mut persistence_config = PersistenceConfig::for_work_dir(path);
            persistence_config.enable_wal = enable_wal;
            persistence_config.sync_policy = sync_policy;
            persistence_config.checkpoint_on_close = config.checkpoint_on_close;
            persistence_config.enable_snapshots = config.enable_snapshots;
            persistence_config.snapshot_retention_count = config.snapshot_retention_count;
            if let Some(interval) = config.snapshot_interval {
                persistence_config.snapshot_interval = interval;
            }
            if let Some(threshold) = config.checkpoint_threshold_bytes {
                persistence_config.checkpoint_threshold = threshold;
            }
            if let Some(interval) = config.auto_checkpoint_interval {
                persistence_config.auto_checkpoint_interval = interval;
            }
            if let Some(interval) = config.auto_flush_interval {
                persistence_config.auto_flush_interval = interval;
            }
            if let Some(cap) = config.max_wal_bytes {
                persistence_config.max_wal_size = cap;
            }
            if let Some(property_config) = budget_config {
                persistence_config = persistence_config.with_property_graph_config(property_config);
            }
            let storage =
                GraphStorage::open_with_persistence_config(path.to_path_buf(), persistence_config)
                    .map_err(|e| {
                        CoreError::StorageError(format!("Failed to initialize storage: {}", e))
                    })?;
            (storage, enable_wal, sync_policy)
        };

        let version_manager = storage.version_manager();
        let storage = Arc::new(RwLock::new(storage));

        let managers = {
            #[cfg(feature = "vector")]
            let vector_runtime = Some(vector_runtime.handle());
            #[cfg(not(feature = "vector"))]
            let vector_runtime = None::<&tokio::runtime::Handle>;
            build_secondary_managers(&config, &FulltextConfig::default(), vector_runtime)?
        };
        #[cfg(feature = "fulltext")]
        let fulltext_manager = managers.fulltext;
        let mut sync_manager = managers.sync;

        if let (Some(path), Some(manager)) = (
            config.path(),
            sync_manager
                .as_mut()
                .and_then(|m| Arc::<SyncManager>::get_mut(m)),
        ) {
            manager
                .configure_outbox(path.join("outbox/outbox.sqlite"))
                .map_err(|error| CoreError::StorageError(error.to_string()))?;
            let _ = manager.retry_outbox_sync();
            // Fail stranded rebuild generations and collect rebuild scratch
            // state left by a previous process. Idempotent; best-effort here
            // (recovery is re-runnable on demand).
            if let Err(error) = manager.recover_stale_rebuilds_sync() {
                log::warn!("Rebuild startup recovery reported an error: {}", error);
            }
        }

        let txn_manager_config = TransactionManagerConfig::default();

        // Create shared StatsManager for all components (before TransactionManager to enable wiring)
        let stats_manager = Arc::new(StatsManager::new());
        if let Some(manager) = sync_manager.as_mut().and_then(Arc::get_mut) {
            manager.set_stats_manager(stats_manager.clone());
        }

        let mut txn_manager = TransactionManager::with_shared_version_manager(
            txn_manager_config,
            stats_manager.clone(),
            version_manager,
        );
        if let Some(ref sync) = sync_manager {
            txn_manager = txn_manager.with_sync_manager(sync.clone());
        }
        // Explicit-transaction COMMIT must apply the staging buffer through
        // the storage commit sink (mirrors production startup and the e2e
        // harness); without it staged writes would never become visible.
        txn_manager =
            txn_manager.with_commit_sink(Arc::new(SyncWrapper::new(storage.read().clone())));
        let txn_manager = Arc::new(txn_manager);
        // Storage checkpoint quiesce pauses this gate so explicit
        // transactions cannot begin or slip writes past a flush.
        storage
            .read()
            .set_txn_checkpoint_gate(txn_manager.checkpoint_gate().clone());

        let mut optimizer_engine = OptimizerEngine::default();
        optimizer_engine.set_partitioning_config(partitioning_config_from(&config.parallel));
        optimizer_engine.set_ordered_existence_batch_limit(config.ordered_existence_batch_limit);
        let optimizer_engine = Arc::new(optimizer_engine);
        let query_api = if let Some(ref sync) = sync_manager {
            QueryApi::with_optimizer_engine(
                storage.clone(),
                stats_manager.clone(),
                optimizer_engine,
                None,
            )
            .with_sync_manager(sync.clone())
        } else {
            QueryApi::with_optimizer_engine(
                storage.clone(),
                stats_manager.clone(),
                optimizer_engine,
                None,
            )
        };
        let query_api = query_api.with_query_resources(&config.query_resources);
        let query_api = if config.parallel.workers > 1 {
            query_api.with_shared_scheduler(Arc::new(SharedScheduler::new(config.parallel.workers)))
        } else {
            query_api
        };
        let query_api = Arc::new(RwLock::new(query_api));
        let schema_api = SchemaApi::new(storage.clone());

        let hooks = crate::embedded::hooks::HookBus::with_txn_manager(
            &txn_manager,
            Some(storage.read().shared_schema_callbacks()),
        );
        // Aggregate leaf registries so one bus subscription covers the whole
        // backend. Each attach is best-effort: backends without a coordinator
        // (in-memory) simply leave the domain unattached (`has_*_registry`).
        if let Some(shared) = storage.read().shared_storage_callbacks() {
            hooks.attach_storage_registry(shared);
        }
        #[cfg(feature = "fulltext")]
        if let Some(ref manager) = fulltext_manager {
            hooks.attach_index_registry(manager.shared_index_callbacks());
        }

        let inner = Arc::new(GraphDatabaseInner {
            query_api,
            schema_api,
            txn_manager,
            storage,
            sync_manager,
            stats_manager,
            hooks,
            #[cfg(feature = "vector")]
            vector_runtime,
            read_only: config.read_only,
        });

        Ok(Self {
            inner,
            config: Arc::new(RwLock::new(config)),
        })
    }

    /// Idempotent close: quiesce background loops and, when
    /// `checkpoint_on_close` is configured, persist one final checkpoint.
    ///
    /// Forwards to the storage close with a read lock; close failures are
    /// logged inside storage and never surface. After close, operations fail
    /// with the storage-not-open error.
    pub fn close(&self) {
        self.inner.storage.read().close();
    }
}

impl<S: StorageClient + Clone + Send + Sync + 'static> GraphDatabase<S> {
    /// Create a new session.
    ///
    /// # Return
    /// Return the Session instance upon successful completion.
    /// - Return error on failure
    pub fn session(&self) -> CoreResult<Session<S>> {
        Ok(Session::new(self.inner.clone()))
    }

    /// Perform simple queries (a convenient method)
    ///
    /// This method creates a temporary session to execute the query, which is suitable for simple, one-time query scenarios.
    /// For complex scenarios, it is recommended to use session() to create a session.
    ///
    /// # Parameters
    /// `query` – A string representing the query statement.
    ///
    /// # Return
    /// Return the query results when successful.
    /// - Return error on failure
    pub fn execute(&self, query: &str) -> CoreResult<QueryResult> {
        let session = self.session()?;
        session.execute(query)
    }

    /// Executing parameterized queries (a convenient method)
    ///
    /// # Parameters
    /// - `query` - query statement string
    /// - `params` – Query parameters
    ///
    /// # Return
    /// - Returns query results on success
    /// - Return error on failure
    pub fn execute_with_params(
        &self,
        query: &str,
        params: HashMap<String, Value>,
    ) -> CoreResult<QueryResult> {
        let session = self.session()?;
        session.execute_with_params(query, params)
    }

    /// Creating a graphical space (an easy method)
    ///
    /// # Parameters
    /// - `name' - space name
    /// `config` – Space configuration
    ///
    /// # Return
    /// - Returns on success ()
    /// - Return error on failure
    pub fn create_space(&self, name: &str, space_config: SpaceConfig) -> CoreResult<()> {
        let session = self.session()?;
        session.create_space(name, space_config)
    }

    /// Deletion of map space (convenient method)
    ///
    /// # Parameters
    /// - `name' - space name
    ///
    /// # Return
    /// - Returns on success ()
    /// - Return error on failure
    pub fn drop_space(&self, name: &str) -> CoreResult<()> {
        let session = self.session()?;
        session.drop_space(name)
    }

    /// List all graph spaces (convenience method)
    pub fn list_spaces(&self) -> CoreResult<Vec<String>> {
        let session = self.session()?;
        session.list_spaces()
    }

    /// Create a tag in `space` (convenience method over `Session::create_tag`).
    pub fn create_tag(
        &self,
        space: &str,
        name: &str,
        properties: Vec<crate::api_core::types::PropertyDef>,
    ) -> CoreResult<()> {
        let session = self.session()?;
        session.create_tag(space, name, properties)
    }

    /// Drop a tag from `space` (convenience method).
    pub fn drop_tag(&self, space: &str, name: &str) -> CoreResult<()> {
        let session = self.session()?;
        session.drop_tag(space, name)
    }

    /// List tag names in `space` (convenience method).
    pub fn list_tags(&self, space: &str) -> CoreResult<Vec<String>> {
        let session = self.session()?;
        session.list_tags(space)
    }

    /// Create an edge type in `space` (convenience method).
    pub fn create_edge_type(
        &self,
        space: &str,
        name: &str,
        properties: Vec<crate::api_core::types::PropertyDef>,
    ) -> CoreResult<()> {
        let session = self.session()?;
        session.create_edge_type(space, name, properties)
    }

    /// Drop an edge type from `space` (convenience method).
    pub fn drop_edge_type(&self, space: &str, name: &str) -> CoreResult<()> {
        let session = self.session()?;
        session.drop_edge_type(space, name)
    }

    /// List edge type names in `space` (convenience method).
    pub fn list_edge_types(&self, space: &str) -> CoreResult<Vec<String>> {
        let session = self.session()?;
        session.list_edge_types(space)
    }

    /// Fetch full descriptor for `space` (`None` when missing).
    ///
    /// Embedded equivalent of `GET /v1/spaces/{name}` and gRPC `GetSpace`.
    pub fn get_space(&self, space: &str) -> CoreResult<Option<linkrs_core::types::SpaceInfo>> {
        let session = self.session()?;
        session.get_space(space)
    }

    /// Fetch full descriptor for tag `name` in `space` (`None` when missing).
    pub fn get_tag(
        &self,
        space: &str,
        name: &str,
    ) -> CoreResult<Option<linkrs_core::types::TagInfo>> {
        let session = self.session()?;
        session.get_tag(space, name)
    }

    /// Fetch full descriptor for edge type `name` in `space` (`None` when missing).
    pub fn get_edge_type(
        &self,
        space: &str,
        name: &str,
    ) -> CoreResult<Option<linkrs_core::types::EdgeTypeInfo>> {
        let session = self.session()?;
        session.get_edge_type(space, name)
    }

    /// Fetch schema version history for a label (convenience method).
    ///
    /// Embedded equivalent of `GET /v1/schema/versions/{space}/{label}` and
    /// gRPC `GetVersionHistory`.
    pub fn get_label_version_history(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> CoreResult<Option<linkrs_storage::LabelVersionHistory>> {
        let session = self.session()?;
        session.get_label_version_history(space, label, is_edge)
    }

    /// List schema versions applied to a label (convenience method).
    ///
    /// Embedded equivalent of the `applied_versions` field of
    /// `GET /v1/migration/{space}/{label}/status`.
    pub fn get_applied_versions(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> CoreResult<Vec<u64>> {
        let session = self.session()?;
        session.get_applied_versions(space, label, is_edge)
    }

    /// Validate query text without executing it (convenience method).
    ///
    /// Mirrors `POST /v1/query/validate`: parses and binds the statement,
    /// returning parameter names on success.
    pub fn validate_query(
        &self,
        query: &str,
    ) -> CoreResult<crate::embedded::session::validate::QueryValidation> {
        let session = self.session()?;
        session.validate_query(query)
    }

    /// Plan a statement via `EXPLAIN` without executing it (convenience method).
    ///
    /// Mirrors `POST /v1/query/explain`.
    pub fn explain_query(&self, query: &str) -> CoreResult<QueryResult> {
        let session = self.session()?;
        session.explain_query(query)
    }

    /// List currently active transactions (convenience method).
    ///
    /// Embedded equivalent of `GET /v1/transactions`.
    pub fn list_transactions(&self) -> Vec<linkrs_transaction::TransactionInfo> {
        self.inner.txn_manager.list_transactions()
    }

    /// Abort another transaction by id (convenience method).
    ///
    /// Embedded equivalent of `POST /v1/transactions/{id}/kill`.
    pub fn kill_transaction(&self, txn_id: u64) -> CoreResult<()> {
        let session = self.session()?;
        session.kill_transaction(txn_id)
    }

    /// Execute `query` and write the result to `path` as `csv`/`jsonl`.
    ///
    /// Embedded equivalent of `GET /v1/export`. Returns rows written.
    pub fn export_query_to_file(
        &self,
        query: &str,
        path: impl AsRef<std::path::Path>,
        format: crate::embedded::session::export::ExportFormat,
    ) -> CoreResult<usize> {
        let session = self.session()?;
        session.export_query_to_file(query, path, format)
    }

    /// Simplified database overview for embedded use (subset of
    /// `GET /v1/statistics/overview`).
    ///
    /// Combines space count, live transaction metrics, and the shared
    /// `StatsManager` query counters so single-process users get the same
    /// top-level signals as the server overview without the system/storage
    /// sections (which need a server runtime).
    pub fn database_overview(&self) -> serde_json::Value {
        let spaces = self.list_spaces().map(|names| names.len()).unwrap_or(0);
        let metrics = self.transaction_metrics();
        let counters = self.inner.stats_manager.get_all_metrics();
        let counters: std::collections::HashMap<String, u64> = counters
            .into_iter()
            .map(|(k, v)| (format!("{k:?}"), v))
            .collect();
        let persistence = self.persistence_diagnostics().map(|diagnostics| {
            serde_json::json!({
                "reclaim_failures": diagnostics.reclaim_failures,
            })
        });
        serde_json::json!({
            "spaces": spaces,
            "transactions": {
                "begun": metrics.begun,
                "active": metrics.active,
                "committed": metrics.committed,
                "aborted": metrics.aborted,
                "active_statements": metrics.active_statements,
                "active_snapshots": metrics.active_snapshots,
                "pending_writes": metrics.pending_writes,
            },
            "counters": counters,
            "persistence": persistence,
            "in_memory": self.is_memory(),
        })
    }

    /// Snapshot persistence retention and reclaim diagnostics.
    ///
    /// Returns `None` for storage implementations without a persistence
    /// coordinator. The value is a point-in-time copy; reading it has no
    /// side effects on checkpoint or WAL scheduling.
    pub fn persistence_diagnostics(&self) -> Option<PersistenceDiagnostics> {
        self.inner.storage.read().persistence_diagnostics()
    }

    /// Snapshot transaction counters and resource gauges (convenience method).
    ///
    /// Embedded equivalent of `GET /v1/transactions/metrics`.
    pub fn transaction_metrics(&self) -> crate::embedded::transaction::TransactionMetrics {
        use std::sync::atomic::Ordering;
        let stats = self.inner.txn_manager.stats();
        let resources = self.inner.txn_manager.resource_metrics();
        crate::embedded::transaction::TransactionMetrics {
            begun: stats.total_transactions.load(Ordering::Relaxed),
            active: stats.active_transactions.load(Ordering::Relaxed),
            committed: stats.committed_transactions.load(Ordering::Relaxed),
            aborted: stats.aborted_transactions.load(Ordering::Relaxed),
            active_statements: stats.active_statements.load(Ordering::Relaxed),
            active_snapshots: resources.active_snapshots,
            pending_writes: resources.pending_writes,
            staged_wal_bytes: resources.staged_wal_bytes,
            undo_bytes: resources.undo_bytes,
        }
    }

    /// Get Configuration (read guard; derefs to `&DatabaseConfig`).
    ///
    /// The guard keeps the existing `db.config().field` call style working
    /// while allowing live updates via `update_config_value` /
    /// `bulk_update_config` on the same instance.
    pub fn config(&self) -> parking_lot::RwLockReadGuard<'_, DatabaseConfig> {
        self.config.read()
    }

    /// Snapshot the current configuration (cloned value).
    pub fn config_snapshot(&self) -> DatabaseConfig {
        self.config.read().clone()
    }

    /// Read one `section.key` value as a string.
    ///
    /// Embedded equivalent of `GET /v1/config/{section}/{key}`.
    /// Supported keys: `cache.size_mb`, `timeout.default_ms`,
    /// `wal.enabled`, `sync.mode`, `storage.read_only`,
    /// `storage.create_if_missing`, `storage.checkpoint_on_close`.
    /// Returns `None` for unknown keys.
    pub fn get_config_value(&self, section: &str, key: &str) -> Option<String> {
        let config = self.config.read();
        Some(match (section, key) {
            ("cache", "size_mb") => config.cache_size_mb.to_string(),
            ("timeout", "default_ms") => config.default_timeout.as_millis().to_string(),
            ("wal", "enabled") => config.enable_wal.to_string(),
            ("sync", "mode") => format!("{:?}", config.sync_mode).to_lowercase(),
            ("storage", "read_only") => config.read_only.to_string(),
            ("storage", "create_if_missing") => config.create_if_missing.to_string(),
            ("storage", "checkpoint_on_close") => config.checkpoint_on_close.to_string(),
            _ => return None,
        })
    }

    /// Update one `section.key` value from its string form.
    ///
    /// Embedded equivalent of `PUT /v1/config/{section}/{key}`.
    /// Applied fields take effect immediately for session admission
    /// (`storage.read_only`) and for newly created sessions/transactions
    /// (`cache.size_mb`, `timeout.default_ms`); WAL/sync/persistence flags
    /// are recorded and apply on the next open (same as server restart
    /// semantics for those flags).
    pub fn update_config_value(&self, section: &str, key: &str, value: &str) -> CoreResult<()> {
        let mut config = self.config.write();
        match (section, key) {
            ("cache", "size_mb") => {
                config.cache_size_mb = value.parse::<usize>().map_err(|_| {
                    CoreError::InvalidParameter(format!("invalid cache.size_mb: {value}"))
                })?;
            }
            ("timeout", "default_ms") => {
                let ms = value.parse::<u64>().map_err(|_| {
                    CoreError::InvalidParameter(format!("invalid timeout.default_ms: {value}"))
                })?;
                config.default_timeout = std::time::Duration::from_millis(ms);
            }
            ("wal", "enabled") => {
                config.enable_wal = value.parse::<bool>().map_err(|_| {
                    CoreError::InvalidParameter(format!("invalid wal.enabled: {value}"))
                })?;
            }
            ("sync", "mode") => {
                config.sync_mode = match value.to_lowercase().as_str() {
                    "normal" => linkrs_config::SyncMode::Normal,
                    "full" => linkrs_config::SyncMode::Full,
                    _ => {
                        return Err(CoreError::InvalidParameter(format!(
                            "invalid sync.mode: {value} (expected normal|full)"
                        )));
                    }
                };
            }
            ("storage", "read_only") => {
                config.read_only = value.parse::<bool>().map_err(|_| {
                    CoreError::InvalidParameter(format!("invalid storage.read_only: {value}"))
                })?;
            }
            ("storage", "create_if_missing") => {
                config.create_if_missing = value.parse::<bool>().map_err(|_| {
                    CoreError::InvalidParameter(format!(
                        "invalid storage.create_if_missing: {value}"
                    ))
                })?;
            }
            ("storage", "checkpoint_on_close") => {
                config.checkpoint_on_close = value.parse::<bool>().map_err(|_| {
                    CoreError::InvalidParameter(format!(
                        "invalid storage.checkpoint_on_close: {value}"
                    ))
                })?;
            }
            _ => {
                return Err(CoreError::InvalidParameter(format!(
                    "unknown config key {section}.{key}"
                )));
            }
        }
        Ok(())
    }

    /// Reset one `section.key` to its compiled default.
    ///
    /// Embedded equivalent of `DELETE /v1/config/{section}/{key}`
    /// (server `ResetConfig`).
    pub fn reset_config_value(&self, section: &str, key: &str) -> CoreResult<()> {
        let defaults = DatabaseConfig::default();
        let fallback = match (section, key) {
            ("cache", "size_mb") => defaults.cache_size_mb.to_string(),
            ("timeout", "default_ms") => defaults.default_timeout.as_millis().to_string(),
            ("wal", "enabled") => defaults.enable_wal.to_string(),
            ("sync", "mode") => format!("{:?}", defaults.sync_mode).to_lowercase(),
            ("storage", "read_only") => defaults.read_only.to_string(),
            ("storage", "create_if_missing") => defaults.create_if_missing.to_string(),
            ("storage", "checkpoint_on_close") => defaults.checkpoint_on_close.to_string(),
            _ => {
                return Err(CoreError::InvalidParameter(format!(
                    "unknown config key {section}.{key}"
                )));
            }
        };
        self.update_config_value(section, key, &fallback)
    }

    /// Apply many `section.key -> value` updates atomically (best effort
    /// order; first failure aborts and returns the error).
    ///
    /// Embedded equivalent of `PUT /v1/config` (bulk) and gRPC
    /// `BulkUpdateConfig`.
    pub fn bulk_update_config(
        &self,
        updates: std::collections::HashMap<String, String>,
    ) -> CoreResult<()> {
        for (dotted, value) in &updates {
            let (section, key) = dotted.split_once('.').ok_or_else(|| {
                CoreError::InvalidParameter(format!(
                    "invalid config key {dotted:?} (expected section.key)"
                ))
            })?;
            self.update_config_value(section, key, value)?;
        }
        Ok(())
    }

    /// Checking for in-memory databases
    pub fn is_memory(&self) -> bool {
        self.config.read().is_memory()
    }

    /// Getting a reference to the storage client
    ///
    /// # Return
    /// - RwLockReadGuard for Storage Clients
    pub fn storage(&self) -> parking_lot::RwLockReadGuard<'_, S> {
        self.inner.storage.read()
    }

    /// Getting a mutable reference to the storage client
    ///
    /// # Return
    /// - RwLockWriteGuard for Storage Clients
    pub fn storage_mut(&self) -> parking_lot::RwLockWriteGuard<'_, S> {
        self.inner.storage.write()
    }

    /// Get stats manager
    pub fn stats_manager(&self) -> Arc<StatsManager> {
        self.inner.stats_manager.clone()
    }

    /// Get transaction manager for online coordination (drain fences, etc).
    /// Only needed by the optional migration orchestration.
    #[cfg(feature = "migration")]
    pub(crate) fn txn_manager(&self) -> Arc<TransactionManager> {
        self.inner.txn_manager.clone()
    }

    /// Central event-hook facade: one subscription point for schema and
    /// transaction notifications (notification hooks only; the C-API
    /// `commit_hook` veto is separate).
    pub fn hooks(&self) -> &crate::embedded::hooks::HookBus {
        &self.inner.hooks
    }
}

#[cfg(test)]
impl GraphDatabase<MockStorage> {
    /// Create database for testing (using Mock storage)
    ///
    /// Note: This method is for testing only, should use `GraphDatabase::open()` in production
    #[cfg(test)]
    pub fn open_test() -> CoreResult<Self> {
        let storage = MockStorage::new().map_err(|e| {
            CoreError::StorageError(format!("Failed to initialize Mock store: {}", e))
        })?;

        let storage = Arc::new(RwLock::new(storage));

        let txn_manager_config = TransactionManagerConfig::default();
        let txn_manager = Arc::new(TransactionManager::new(txn_manager_config));

        let stats_manager = Arc::new(StatsManager::new());
        let query_api = Arc::new(RwLock::new(QueryApi::new(
            storage.clone(),
            stats_manager.clone(),
        )));
        let schema_api = SchemaApi::new(storage.clone());

        #[cfg(feature = "vector")]
        let vector_runtime =
            Arc::new(tokio::runtime::Runtime::new().expect("Failed to create tokio runtime"));

        let hooks = crate::embedded::hooks::HookBus::with_txn_manager(&txn_manager, None);

        let inner = Arc::new(GraphDatabaseInner {
            query_api,
            schema_api,
            txn_manager,
            storage,
            sync_manager: None,
            stats_manager,
            hooks,
            #[cfg(feature = "vector")]
            vector_runtime,
            read_only: false,
        });

        Ok(Self {
            inner,
            config: Arc::new(RwLock::new(DatabaseConfig::default())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_database_config() {
        let config = DatabaseConfig::memory();
        assert!(config.is_memory());

        let config = DatabaseConfig::file("/tmp/test.db");
        assert!(!config.is_memory());
    }

    #[test]
    fn memory_database_applies_configured_memory_budget() {
        let db = GraphDatabase::<GraphStorage>::open_with_config(
            DatabaseConfig::memory().with_memory_budget_mb(96),
        )
        .unwrap();
        let max = 96u64 * 1024 * 1024;
        let snapshot = db.inner.storage.read().resource_snapshot();
        assert_eq!(snapshot.budget.max_memory_bytes, max);
        assert_eq!(
            snapshot.budget.soft_limit_bytes,
            (max as f64 * 0.80).round() as u64
        );
        assert_eq!(
            snapshot.budget.hard_limit_bytes,
            (max as f64 * 0.95).round() as u64
        );
    }

    #[test]
    fn persistence_diagnostics_is_read_only_for_file_database() {
        let directory = tempfile::TempDir::new().unwrap();
        let db = GraphDatabase::<GraphStorage>::open_with_config(DatabaseConfig::file(
            directory.path().join("graph.db"),
        ))
        .unwrap();

        let first = db
            .persistence_diagnostics()
            .expect("file database must expose persistence diagnostics");
        let second = db
            .persistence_diagnostics()
            .expect("diagnostics accessor must be repeatable");
        assert_eq!(first.reclaim_failures, 0);
        assert_eq!(second.reclaim_failures, 0);
        assert!(db.database_overview()["persistence"]["reclaim_failures"].is_number());
    }

    #[test]
    fn test_label_version_history_reads() {
        let db = GraphDatabase::open_with_config(DatabaseConfig::memory()).unwrap();
        db.create_space("vh_space", SpaceConfig::default()).unwrap();
        let mut session = db.session().unwrap();
        session.use_space("vh_space").unwrap();
        session.execute("CREATE TAG vh_tag(name string)").unwrap();

        let history = db
            .get_label_version_history("vh_space", "vh_tag", false)
            .unwrap();
        assert!(history.is_some(), "created tag must expose version history");

        let missing = db
            .get_label_version_history("vh_space", "nosuch", false)
            .unwrap();
        assert!(missing.is_none(), "unknown labels have no version history");

        let applied = db
            .get_applied_versions("vh_space", "vh_tag", false)
            .unwrap();
        assert!(applied.is_empty(), "no migrations applied yet");
    }

    #[test]
    fn test_close_with_checkpoint_on_close_writes_baseline() {
        let directory = tempfile::TempDir::new().unwrap();
        let db_path = directory.path().join("close.db");
        let db = GraphDatabase::open_with_config(
            DatabaseConfig::file(&db_path).with_checkpoint_on_close(true),
        )
        .unwrap();
        let mut session = db.session().unwrap();
        db.create_space("close_space", SpaceConfig::default())
            .unwrap();
        session.use_space("close_space").unwrap();
        session
            .execute("CREATE TAG close_probe(name string)")
            .unwrap();
        db.close();
        db.close();
        assert!(
            db_path.join("checkpoint").join("checkpoint_1").is_dir(),
            "close with the flag must persist one final checkpoint"
        );
        assert!(
            db.session()
                .unwrap()
                .execute("CREATE TAG after_close(name string)")
                .is_err(),
            "operations after close must fail with storage-not-open"
        );
    }

    #[test]
    fn test_close_without_checkpoint_on_close_skips_checkpoint() {
        let directory = tempfile::TempDir::new().unwrap();
        let db_path = directory.path().join("close.db");
        let db = GraphDatabase::open_with_config(DatabaseConfig::file(&db_path)).unwrap();
        assert!(!db.config().checkpoint_on_close);
        db.close();
        db.close();
        assert!(
            !db_path.join("checkpoint").join("checkpoint_1").exists(),
            "close without the flag must not write a checkpoint"
        );
    }

    #[test]
    fn test_read_only_database_rejects_writes() {
        let directory = tempfile::TempDir::new().unwrap();
        let db_path = directory.path().join("ro.db");

        let db =
            GraphDatabase::open_with_config(DatabaseConfig::file(&db_path).with_read_only(true))
                .unwrap();
        let session = db.session().unwrap();

        let err = session.execute("DROP SPACE nosuch").unwrap_err();
        assert!(
            err.to_string().contains("read-only"),
            "unexpected error: {}",
            err
        );

        assert!(session.execute("RETURN 1").is_ok());

        assert!(session.begin_transaction().is_err());
        let txn = session
            .begin_transaction_with_config(crate::embedded::TransactionConfig::new().read_only())
            .unwrap();
        txn.rollback().unwrap();
    }

    #[cfg(feature = "fulltext")]
    #[test]
    fn secondary_managers_skip_fulltext_when_disabled() {
        let directory = tempfile::TempDir::new().unwrap();
        let config = DatabaseConfig::file(directory.path().join("graph.db"));
        let managers = build_secondary_managers(&config, &FulltextConfig::default(), None).unwrap();
        assert!(
            managers.fulltext.is_none(),
            "default fulltext config is disabled"
        );
    }

    #[cfg(feature = "fulltext")]
    #[test]
    fn secondary_managers_surface_setup_failures() {
        let directory = tempfile::TempDir::new().unwrap();
        // A regular file cannot host the index directory, so fulltext setup
        // must fail loudly instead of being silently skipped.
        let regular_file = directory.path().join("not-a-dir");
        std::fs::write(&regular_file, b"x").unwrap();
        let mut fulltext_config = FulltextConfig::default();
        fulltext_config.enabled = true;
        fulltext_config.index_path = regular_file.join("index");
        let config = DatabaseConfig::file(directory.path().join("graph.db"));

        let err = build_secondary_managers(&config, &fulltext_config, None)
            .err()
            .expect("invalid index path must fail the setup");
        assert!(
            matches!(err, CoreError::FulltextError(ref msg) if !msg.is_empty()),
            "setup failure must surface as a fulltext error: {err}"
        );
    }

    #[cfg(feature = "vector")]
    #[test]
    fn vector_backend_respects_explicit_disable() {
        let config = DatabaseConfig::file("/tmp/some.db").with_vector_enabled(false);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let backend = create_vector_backend(&config, runtime.handle()).unwrap();
        assert!(backend.is_none(), "master switch off must disable vectors");
    }

    #[cfg(feature = "vector")]
    #[test]
    fn vector_backend_derives_local_dir_from_database_path() {
        let directory = tempfile::TempDir::new().unwrap();
        let db_path = directory.path().join("graph.db");
        let config = DatabaseConfig::file(&db_path);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let backend = create_vector_backend(&config, runtime.handle())
            .expect("local engine construction must succeed");
        assert!(
            backend.as_ref().and_then(|b| b.as_local()).is_some(),
            "file databases default to the local engine"
        );

        let expected_dir = directory.path().join("graph.db_vector");
        assert!(
            expected_dir.exists(),
            "the local engine data directory must be derived as <db_file>_vector"
        );
    }

    #[cfg(feature = "vector")]
    #[test]
    fn vector_backend_stays_off_for_memory_database_without_directory() {
        let config = DatabaseConfig::memory();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let backend = create_vector_backend(&config, runtime.handle()).unwrap();
        assert!(
            backend.is_none(),
            "in-memory databases have no on-disk home for vectors unless configured explicitly"
        );
    }
}
