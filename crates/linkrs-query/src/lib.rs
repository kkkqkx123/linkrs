// Query module for the graph database
//
// This module provides the complete query processing pipeline including:
// - Parsing query strings into AST
// - Planning and optimizing execution plans
// - Executing queries against the storage engine
// - Managing query contexts and validation

// Sub-modules
pub mod attached;
pub mod binder;
pub mod cache;
pub mod context;
pub mod cte;
pub mod dml_events;
pub mod executor;
pub mod fusion;
pub mod metadata;
pub mod optimizer;
pub mod parser;
pub mod pipeline;
pub mod planning;
pub mod ppr;
pub mod query_core;
pub mod query_manager;
pub mod session_events;
pub mod vector_ddl;

// Re-export DataSet for convenience
pub use linkrs_core::DataSet;
// Re-export error types from core module
pub use linkrs_core::{DBResult, QueryError};
// Re-export execution result from executor module
pub use executor::base::ExecutionResult;
// Re-export QueryPipelineManager
pub use pipeline::QueryPipelineManager;
// Re-export context types from context module
pub use context::{QueryContext, QueryContextBuilder, QueryRequestContext};
// Re-export QueryManager
pub use query_manager::{
    QueryInfo, QueryManager, QueryProgress, QueryProgressCallback, QueryStatus,
};
// Re-export pipeline extensions.
//
// Unstable experimental API: the extension surface may evolve while the
// pipeline integration matures. Graduation requires stable callback
// signatures plus production consumers; until then no new hook kinds
// are added.
pub use dml_events::{DmlOp, DmlStatementCallback, DmlStatementEvent};
pub use pipeline::prepared::{dml_op_from_stmt, OwnedOperationGuard, StatementClass};
pub use session_events::{SessionEvent, SessionEventCallback};
// Re-export OptimizerEngine
pub use optimizer::OptimizerEngine;

// Application-layer hybrid retrieval helpers. Both search paths emit
// identifier plus score rows independently; the operator-level entry point
// (`fusion::fuse_fulltext_and_vector`) normalizes vector point IDs before
// fusion because vector and fulltext ID spaces differ — prefer it over
// wiring the raw core helpers by hand.
pub use fusion::{
    fuse_fulltext_and_vector, fuse_hybrid_branches, fuse_multi, FreshnessParams, FusionStrategy,
    HybridFusionRequest, NormalizeStrategy,
};
#[cfg(all(feature = "fulltext", feature = "vector"))]
pub use fusion::{search_hybrid, search_hybrid_with_graph};
pub use linkrs_core::fusion::{
    normalize_vector_hits, normalize_vector_point_id, rrf_fuse, weighted_fuse,
    weighted_fuse_with_normalize,
};
pub use linkrs_core::types::search::SearchHit;
pub use ppr::{run_ppr, PprHit, PprParams};

pub mod storage {
    pub use linkrs_storage::*;

    #[cfg(test)]
    pub use linkrs_storage::MockStorage;
}
