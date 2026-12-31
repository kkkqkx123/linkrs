use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::engine::cache_manager::CacheManager;
use crate::engine::config::PropertyGraphConfig;
use crate::engine::data_store::GraphDataStore;
use crate::engine::paths::StoragePaths;
use crate::engine::persistence_coordinator::PersistenceCoordinator;
use crate::engine::resource_budget::{MemoryAccounting, MemoryBudget};
use crate::engine::spiller::Spiller;
use crate::index::IndexDataManagerImpl;
use crate::vertex::IdKey;
use linkrs_core::event_dispatch::EventSubscriptions;
use linkrs_core::metadata::SchemaChangeEvent;
use linkrs_core::metadata::{IndexManager, SchemaManager};
use linkrs_core::types::{LabelId, TableTracker, TableTrackerConfig};
use linkrs_core::UserStorage;
use linkrs_metrics::StatsManager;
use linkrs_transaction::VersionManager;

use super::evidence::{LayoutVersion, VertexIdDomainEvidence};

type LastCompactedVertices = Arc<Mutex<Vec<(LabelId, Vec<IdKey>)>>>;
type CoreComponents = (
    Arc<GraphDataStore>,
    Arc<CacheManager>,
    Arc<TableTracker>,
    Arc<AtomicBool>,
    LastCompactedVertices,
    Arc<RwLock<IndexDataManagerImpl>>,
    Arc<SchemaManager>,
    Arc<IndexManager>,
    Arc<VersionManager>,
    Arc<UserStorage>,
    Arc<MemoryAccounting>,
);

#[derive(Clone)]
pub(crate) struct GraphStoragePersistent {
    pub(crate) data_store: Arc<GraphDataStore>,
    pub(crate) cache_manager: Arc<CacheManager>,
    pub(crate) table_tracker: Arc<TableTracker>,
    pub(crate) config: PropertyGraphConfig,
    pub(crate) is_open: Arc<AtomicBool>,
    pub(crate) last_compacted_vertices: LastCompactedVertices,
    pub(crate) index_data_manager: Arc<RwLock<IndexDataManagerImpl>>,
    pub(crate) schema_manager: Arc<SchemaManager>,
    pub(crate) index_metadata_manager: Arc<IndexManager>,
    pub(crate) version_manager: Arc<VersionManager>,
    pub(crate) user_storage: Arc<UserStorage>,
    pub(crate) persistence: Option<Arc<RwLock<PersistenceCoordinator>>>,
    pub(crate) resource_accounting: Arc<MemoryAccounting>,
    pub(crate) spiller: Arc<Spiller>,
    pub(crate) layout: super::GraphStorageLayout,
    pub(crate) stats_manager: Option<Arc<StatsManager>>,
    pub(crate) next_auto_transaction_id: Arc<AtomicU64>,
    /// Serializes auto-commit DML statements (see [`super::autocommit::AutoCommitWriteGate`]).
    pub(crate) auto_commit_write_gate: Arc<super::autocommit::AutoCommitWriteGate>,
    pub(crate) staged_wal: Arc<
        dashmap::DashMap<
            linkrs_core::types::TransactionId,
            Vec<linkrs_transaction::wal::TransactionWalEntry>,
        >,
    >,
    /// Transaction-level vertex write staging, same lifecycle anchor as
    /// `staged_wal` (created on first stage, dropped at commit publish or
    /// rollback together with the staged WAL).
    pub(crate) txn_staging:
        Arc<dashmap::DashMap<linkrs_core::types::TransactionId, Arc<Mutex<super::TxnStaging>>>>,
    /// Monotonic physical layout version for stale-plan detection.
    pub(crate) layout_version: LayoutVersion,
    /// Self-proven vertex-id domains keyed by label (see
    /// [`VertexIdDomainEvidence`]).
    pub(crate) vertex_id_domains:
        Arc<RwLock<std::collections::HashMap<LabelId, Arc<VertexIdDomainEvidence>>>>,
    /// SERIAL column allocators (one counter per space + table).
    pub(crate) serial_allocator: crate::engine::graph_storage::serial::SerialAllocator,
    pub(crate) migration_history: Arc<RwLock<crate::migration_history::MigrationHistoryManager>>,
    /// Recently committed auto-commit write sets for commit-time conflict
    /// certification (auto-commit bypasses the transaction manager).
    pub(crate) committed_write_sets: Arc<super::conflict::CommittedWriteSetWindow>,
    /// Edge types whose dangling-free status is unproven. Absence means
    /// proven dangling-free: inserts validate endpoints, so only plain
    /// vertex deletes (which keep incident edges) can introduce dangling
    /// endpoints, plus TTL purges which route through the same delete path.
    /// New spaces start proven; restarts re-seed lazily on first check.
    pub(crate) dangling_unproven: Arc<dashmap::DashSet<(String, String)>>,
    /// Spaces whose edge types were already seeded into `dangling_unproven`
    /// after a restart. Guards the one-time lazy seeding in the token check.
    pub(crate) dangling_seed_done: Arc<dashmap::DashSet<String>>,
    /// Restart certificate of proven dangling-free `(space, edge_type)`
    /// pairs loaded from the restored snapshot (`dangling_proven.tsv`).
    /// Empty when the snapshot carries no certificate: the lazy seeding
    /// then marks every edge type unproven, preserving the legacy proof.
    pub(crate) dangling_proven_cert: Arc<
        RwLock<
            std::collections::HashMap<String, std::collections::HashSet<String>>,
        >,
    >,
    /// Per-table used-bytes atomics backing admission snapshots. Exact
    /// walks (public snapshots, relief refreshes) reconcile the counters;
    /// admission reads the maintained total between refreshes, bounded by
    /// an admission-age counter so staleness stays limited. See
    /// `refresh_table_bytes_counters` in `resource_admission.rs`.
    pub(crate) table_bytes_vertex: Arc<
        dashmap::DashMap<LabelId, Arc<std::sync::atomic::AtomicU64>>,
    >,
    pub(crate) table_bytes_edge: Arc<
        dashmap::DashMap<
            crate::engine::data_store::EdgeTableKey,
            Arc<std::sync::atomic::AtomicU64>,
        >,
    >,
    pub(crate) table_bytes_total: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) table_bytes_initialized: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) table_bytes_admission_age: Arc<std::sync::atomic::AtomicU64>,
    /// Write timestamp and background-maintenance progress recorded at the
    /// last completed data flush. The zero-dirty checkpoint short-circuit
    /// compares both: any later write or maintenance pass changes the
    /// epoch and forces a full checkpoint publish.
    pub(crate) last_checkpoint_flush_ts: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) last_checkpoint_flush_progress: Arc<std::sync::atomic::AtomicU64>,
}

impl GraphStoragePersistent {
    pub(crate) fn dirty_flush_threshold(config: &PropertyGraphConfig) -> usize {
        match usize::try_from(config.resources.dirty_flush_operations) {
            Ok(value) => value,
            Err(_) => usize::MAX,
        }
    }

    pub(crate) fn build_core_components(
        config: &PropertyGraphConfig,
        index_root: Option<PathBuf>,
    ) -> CoreComponents {
        let resource_accounting = Self::new_resource_accounting(config);
        let cache_manager = Arc::new(CacheManager::new(
            config.enable_cache,
            config.cache_memory,
            &config.resources,
            resource_accounting.clone(),
        ));
        let table_tracker = Arc::new(TableTracker::with_config(TableTrackerConfig {
            flush_threshold: Self::dirty_flush_threshold(config),
            flush_interval: config.flush_config.flush_interval,
        }));

        // Single shared schema-event registry: SchemaManager emits table/space
        // DDL, IndexManager emits index DDL; observers subscribe once.
        let shared_schema_callbacks = Arc::new(EventSubscriptions::<SchemaChangeEvent>::new());
        (
            Arc::new(GraphDataStore::new()),
            cache_manager,
            table_tracker,
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(RwLock::new(
                index_root.map_or_else(IndexDataManagerImpl::new, |root| {
                    IndexDataManagerImpl::new_with_root(root)
                }),
            )),
            Arc::new(SchemaManager::with_shared_schema_callbacks(Arc::clone(
                &shared_schema_callbacks,
            ))),
            Arc::new(IndexManager::with_shared_schema_callbacks(
                shared_schema_callbacks,
            )),
            Arc::new(VersionManager::new()),
            Arc::new(UserStorage::new()),
            resource_accounting,
        )
    }

    pub fn new_with_config(config: PropertyGraphConfig) -> linkrs_core::StorageResult<Self> {
        config.validate()?;
        Ok(Self::from_validated_config(config))
    }

    /// Seed process-wide engine templates from the validated budget:
    /// the edge-table creation template (write backpressure plus
    /// property clean-cache bounds) and the decoded-shell/clean-cache
    /// process totals. Every construction path must run this before
    /// any table is created, or file-backed opens silently fall back
    /// to test-scale defaults regardless of the configured memory
    /// budget.
    ///
    /// Engine page budgets are declared per gate: only the gates whose
    /// prerequisites are verified receive this context's soft limit
    /// (vertex decode eviction and recovery spill); write spill, open
    /// convergence and index hot cache stay disarmed until separately
    /// activated. Maintenance convergence derives its threshold directly
    /// from this context's live resources, equal to the same soft limit.
    fn seed_engine_templates(config: &PropertyGraphConfig) {
        use crate::engine::page_frames::{set_gate_budget, BudgetGate};
        let soft_limit = (config.resources.max_memory_bytes as f64
            * config.resources.memory_soft_ratio)
            .round() as u64;
        set_gate_budget(BudgetGate::VertexDecodeEviction, soft_limit);
        set_gate_budget(BudgetGate::RecoverySpill, soft_limit);
        // Process-wide decoded-shell budget: every edge table and
        // direction shares this total, so multi-type databases stay
        // bounded by the configured budget instead of a multiple.
        crate::edge::node_group::shell::set_shell_cache_total_budget(
            config.resources.max_memory_bytes as usize,
        );
        // Process-wide clean property-group budget: every edge
        // table shares this total instead of receiving the full
        // budget as a per-table clean-cache bound.
        crate::edge::edge_table::property_store::set_property_clean_total_budget(
            config.resources.max_memory_bytes as usize,
        );
        crate::edge::edge_table::config::set_default_template(
            crate::edge::edge_table::config::EdgeTableConfig {
                max_mutable_csr_bytes: config.edge_max_mutable_csr_bytes,
                property_clean_cache_bytes: config.resources.max_memory_bytes as usize,
                group_shell_cache_bytes: config.resources.max_memory_bytes as usize,
                // Default spill seed is disabled (zero): replay stays
                // resident at baseline speed unless the tail-size
                // estimate in recovery orchestration proves the
                // resident heap would dwarf the budget, in which case
                // adaptive spilling arms with its own ceiling. An
                // explicit positive threshold always overrides this.
                recovery_spill_threshold_bytes: 0,
                ..Default::default()
            },
        );
    }

    pub(crate) fn from_validated_config(config: PropertyGraphConfig) -> Self {
        Self::seed_engine_templates(&config);
        let resource_accounting = Self::new_resource_accounting(&config);
        let cache_manager = CacheManager::new(
            config.enable_cache,
            config.cache_memory,
            &config.resources,
            resource_accounting.clone(),
        );
        let table_tracker = Arc::new(TableTracker::with_config(TableTrackerConfig {
            flush_threshold: Self::dirty_flush_threshold(&config),
            flush_interval: config.flush_config.flush_interval,
        }));
        let data_store = Arc::new(GraphDataStore::new());
        let cache_manager = Arc::new(cache_manager);
        let spiller = Self::new_spiller(&config, &resource_accounting, &data_store, &cache_manager);
        // Single shared schema-event registry for SchemaManager + IndexManager.
        let shared_schema_callbacks = Arc::new(EventSubscriptions::<SchemaChangeEvent>::new());

        Self {
            data_store,
            cache_manager,
            table_tracker,
            is_open: Arc::new(AtomicBool::new(true)),
            last_compacted_vertices: Arc::new(Mutex::new(Vec::new())),
            index_data_manager: {
                let dm = IndexDataManagerImpl::new();
                dm.set_memory_limit_bytes(config.resources.index_memory_bytes);
                dm.set_pool_capacity(config.resources.index_pool_capacity_bytes);
                dm.set_eviction_config(
                    config.resources.index_eviction_enabled,
                    config.resources.index_eviction_high_ratio,
                    config.resources.index_eviction_low_ratio,
                );
                Arc::new(RwLock::new(dm))
            },
            config,
            schema_manager: Arc::new(SchemaManager::with_shared_schema_callbacks(Arc::clone(
                &shared_schema_callbacks,
            ))),
            index_metadata_manager: Arc::new(IndexManager::with_shared_schema_callbacks(
                shared_schema_callbacks,
            )),
            version_manager: Arc::new(VersionManager::new()),
            user_storage: Arc::new(UserStorage::new()),
            persistence: None,
            resource_accounting,
            spiller,
            layout: super::GraphStorageLayout::new(),
            stats_manager: None,
            // SQLite stores transaction IDs in signed INTEGER columns for the
            // durable outbox. Keep auto-generated IDs in the non-negative
            // i64 domain while leaving room below the high bit for callers.
            next_auto_transaction_id: Arc::new(AtomicU64::new(1 << 62)),
            auto_commit_write_gate: super::autocommit::AutoCommitWriteGate::new(),
            staged_wal: Arc::new(dashmap::DashMap::new()),
            txn_staging: Arc::new(dashmap::DashMap::new()),
            layout_version: LayoutVersion::new(),
            vertex_id_domains: Arc::new(RwLock::new(std::collections::HashMap::new())),
            serial_allocator: crate::engine::graph_storage::serial::SerialAllocator::new(),
            migration_history: Arc::new(RwLock::new(
                crate::migration_history::MigrationHistoryManager::new(),
            )),
            committed_write_sets: Arc::new(super::conflict::CommittedWriteSetWindow::new()),
            dangling_unproven: Arc::new(dashmap::DashSet::new()),
            dangling_seed_done: Arc::new(dashmap::DashSet::new()),
            dangling_proven_cert: Arc::new(RwLock::new(std::collections::HashMap::new())),
            table_bytes_vertex: Arc::new(dashmap::DashMap::new()),
            table_bytes_edge: Arc::new(dashmap::DashMap::new()),
            table_bytes_total: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            table_bytes_initialized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            table_bytes_admission_age: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_checkpoint_flush_ts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_checkpoint_flush_progress: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub(crate) fn new() -> Self {
        Self::from_validated_config(PropertyGraphConfig::default())
    }

    pub(crate) fn new_resource_accounting(config: &PropertyGraphConfig) -> Arc<MemoryAccounting> {
        let resources = &config.resources;
        let budget = MemoryBudget::from_validated(
            resources.max_memory_bytes,
            resources.index_memory_bytes,
            resources.memory_soft_ratio,
            resources.memory_hard_ratio,
        );
        // Keep the process-wide query watermark aligned with the storage
        // instance so query accelerations degrade before admission rejects.
        crate::memory_watermark::set_process_budget(resources.max_memory_bytes);
        if let Err(reason) = crate::memory_watermark::configure_from_instance_ratios(
            resources.memory_soft_ratio,
            resources.memory_hard_ratio,
        ) {
            log::warn!("memory watermark not aligned with instance ratios: {reason}");
        }
        Arc::new(MemoryAccounting::new(budget))
    }

    pub(crate) fn new_spiller(
        config: &PropertyGraphConfig,
        accounting: &Arc<MemoryAccounting>,
        data_store: &Arc<GraphDataStore>,
        cache_manager: &Arc<CacheManager>,
    ) -> Arc<Spiller> {
        let _ = config;
        let spill_dir = super::GraphStorageLayout::new().spill_dir();
        Arc::new(Spiller::new(
            spill_dir,
            Arc::clone(accounting),
            Arc::clone(data_store),
            Arc::clone(cache_manager),
        ))
    }

    pub(crate) fn new_with_persistence(
        path: PathBuf,
        config: crate::engine::PersistenceConfig,
    ) -> linkrs_core::StorageResult<Self> {
        let property_graph_config = config.property_graph_config.clone();
        property_graph_config.validate()?;
        Self::seed_engine_templates(&property_graph_config);
        let (
            data_store,
            cache_manager,
            table_tracker,
            is_open,
            last_compacted_vertices,
            index_data_manager,
            schema_manager,
            index_metadata_manager,
            version_manager,
            user_storage,
            resource_accounting,
        ) = Self::build_core_components(
            &property_graph_config,
            Some(StoragePaths::new(path.clone()).indexes_dir()),
        );

        let checkpoint_pin_checkpoint_dir = config.checkpoint_dir.clone();
        let checkpoint_pin_snapshot_dir = config.snapshot_dir.clone();
        let persistence = PersistenceCoordinator::new(config).map(|p| Arc::new(RwLock::new(p)))?;
        index_data_manager
            .read()
            .set_checkpoint_pin_roots(checkpoint_pin_checkpoint_dir, checkpoint_pin_snapshot_dir);
        let barrier_registry = index_data_manager.read().barrier_registry();
        persistence
            .write()
            .set_index_barrier_registry(barrier_registry);

        let layout = super::GraphStorageLayout::new_with_path(path);
        let spill_dir = layout.spill_dir();
        let spiller = Arc::new(Spiller::new(
            spill_dir,
            Arc::clone(&resource_accounting),
            Arc::clone(&data_store),
            Arc::clone(&cache_manager),
        ));

        Ok(Self {
            data_store,
            cache_manager,
            table_tracker,
            config: property_graph_config,
            is_open,
            last_compacted_vertices,
            index_data_manager,
            schema_manager,
            index_metadata_manager,
            version_manager,
            user_storage,
            persistence: Some(persistence),
            resource_accounting,
            spiller,
            layout,
            stats_manager: None,
            next_auto_transaction_id: Arc::new(AtomicU64::new(1 << 62)),
            auto_commit_write_gate: super::autocommit::AutoCommitWriteGate::new(),
            staged_wal: Arc::new(dashmap::DashMap::new()),
            txn_staging: Arc::new(dashmap::DashMap::new()),
            layout_version: LayoutVersion::new(),
            vertex_id_domains: Arc::new(RwLock::new(std::collections::HashMap::new())),
            serial_allocator: crate::engine::graph_storage::serial::SerialAllocator::new(),
            migration_history: Arc::new(RwLock::new(
                crate::migration_history::MigrationHistoryManager::new(),
            )),
            committed_write_sets: Arc::new(super::conflict::CommittedWriteSetWindow::new()),
            dangling_unproven: Arc::new(dashmap::DashSet::new()),
            dangling_seed_done: Arc::new(dashmap::DashSet::new()),
            dangling_proven_cert: Arc::new(RwLock::new(std::collections::HashMap::new())),
            table_bytes_vertex: Arc::new(dashmap::DashMap::new()),
            table_bytes_edge: Arc::new(dashmap::DashMap::new()),
            table_bytes_total: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            table_bytes_initialized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            table_bytes_admission_age: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_checkpoint_flush_ts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_checkpoint_flush_progress: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }
}
