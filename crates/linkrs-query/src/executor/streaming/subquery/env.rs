//! Per-evaluation environment threaded into batch expression evaluation.

use std::collections::HashMap;
use std::sync::Arc;

use linkrs_core::Value;

use super::executor::SubqueryExecutor;
use crate::executor::expression::evaluation_context::graph_storage::GraphStorageRef;

/// Bundle of per-evaluation-environment state threaded into batch expression
/// evaluation. Replaces the old standalone `params` argument so
/// future operator kinds only need to add their facility to the env.
#[derive(Debug, Clone, Default)]
pub struct EvalEnv {
    /// Query parameter values (`@name` references).
    pub params: Option<Arc<HashMap<String, Value>>>,
    /// Session variable snapshot (`$name` references), captured once per
    /// statement at the API layer.
    pub session_variables: Option<Arc<HashMap<String, Value>>>,
    /// Expression-level subquery executor of the hosting operator, if any.
    pub subquery_executor: Option<Arc<SubqueryExecutor>>,
    /// Sequence catalog manager for `curr_val` / `next_val`, shared
    /// engine-wide. Populated from the execution runtime at operator open.
    pub sequence_manager: Option<Arc<linkrs_core::metadata::SequenceManager>>,
    /// Graph storage handle for global graph functions (pagerank,
    /// connected components, ...). Populated from the execution runtime
    /// at operator open; absent contexts keep the old behavior.
    pub storage: Option<GraphStorageRef>,
}

impl EvalEnv {
    /// Build an env carrying only parameter values.
    pub fn from_params(params: Option<Arc<HashMap<String, Value>>>) -> Self {
        Self {
            params,
            session_variables: None,
            subquery_executor: None,
            sequence_manager: None,
            storage: None,
        }
    }
}
