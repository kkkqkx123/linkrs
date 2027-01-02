//! `CALL hybrid.search(...)` execution.
//!
//! Bridges the scalar `CALL` surface to the validated hybrid fusion contract.
//! Arguments arrive as JSON literals: query text, query vector, and an options
//! map (`tag`, `field`, `strategy`, `alpha`, `rrf_k`, `normalize`,
//! `per_branch_limit`, `fused_limit`, `yield_fields`).

use std::sync::Arc;

use parking_lot::RwLock;

use crate::executor::streaming::chunk::{ColumnInfo, DataChunk, Schema};
use crate::executor::streaming::runtime::ExecutionRuntime;
use crate::storage::QueryStorage;
use linkrs_core::error::QueryError;
use linkrs_core::value::list::List;
use linkrs_core::Value;

// Module-level imports keep the option-parsing helpers below compilable;
// a function-local import would not cover their signatures.
#[cfg(all(feature = "fulltext", feature = "vector"))]
use crate::fusion::{
    search_hybrid_with_graph, FreshnessParams, FusionStrategy, HybridFusionRequest,
    NormalizeStrategy,
};
#[cfg(all(feature = "fulltext", feature = "vector"))]
use crate::ppr::PprParams;

const DEFAULT_COLUMNS: [&str; 4] = ["id", "score", "highlights", "reasons"];

/// Execute `hybrid.search(query, vector, options)` and project requested
/// YIELD columns. Returns one row per fused hit.
pub(super) fn execute_hybrid_call(
    runtime: Option<&ExecutionRuntime>,
    storage: &Option<Arc<RwLock<dyn QueryStorage>>>,
    space_name: &str,
    args_json: &str,
    yield_items: &[(String, String)],
) -> Result<DataChunk, QueryError> {
    #[cfg(all(feature = "fulltext", feature = "vector"))]
    {
        execute_hybrid_call_enabled(runtime, storage, space_name, args_json, yield_items)
    }
    #[cfg(not(all(feature = "fulltext", feature = "vector")))]
    {
        let _ = (runtime, storage, space_name, args_json, yield_items);
        Err(QueryError::execution(
            "CALL hybrid.search requires the fulltext and vector features",
        ))
    }
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn execute_hybrid_call_enabled(
    runtime: Option<&ExecutionRuntime>,
    storage: &Option<Arc<RwLock<dyn QueryStorage>>>,
    space_name: &str,
    args_json: &str,
    yield_items: &[(String, String)],
) -> Result<DataChunk, QueryError> {
    let args: Vec<serde_json::Value> = serde_json::from_str(args_json).map_err(|e| {
        QueryError::execution(format!("CALL hybrid.search arguments are invalid: {e}"))
    })?;
    if args.len() < 2 || args.len() > 3 {
        return Err(QueryError::execution(
            "CALL hybrid.search expects (query, vector[, options])",
        ));
    }
    let query_text = args[0]
        .as_str()
        .ok_or_else(|| QueryError::execution("CALL hybrid.search query must be a string"))?
        .to_string();
    let query_vector = args[1]
        .as_array()
        .ok_or_else(|| QueryError::execution("CALL hybrid.search vector must be a number list"))?
        .iter()
        .map(|value| {
            value
                .as_f64()
                .filter(|number| number.is_finite())
                .map(|number| number as f32)
                .ok_or_else(|| {
                    QueryError::execution(
                        "CALL hybrid.search vector entries must be finite numbers",
                    )
                })
        })
        .collect::<Result<Vec<f32>, QueryError>>()?;
    let options = match args.get(2) {
        Some(serde_json::Value::Object(map)) => Some(map),
        Some(_) => {
            return Err(QueryError::execution(
                "CALL hybrid.search options must be a map",
            ))
        }
        None => None,
    };

    let tag = option_string(options, &["tag", "tag_name"])?
        .ok_or_else(|| QueryError::execution("CALL hybrid.search requires option 'tag'"))?;
    let field = option_string(options, &["field", "field_name"])?
        .ok_or_else(|| QueryError::execution("CALL hybrid.search requires option 'field'"))?;
    let strategy_name = option_string(options, &["strategy"])?
        .unwrap_or_else(|| "rrf".to_string())
        .trim()
        .to_ascii_lowercase();
    let alpha = option_f64(options, &["alpha"])?.unwrap_or(0.5) as f32;
    let rrf_k = option_u64(options, &["rrf_k", "k"])?.unwrap_or(60) as u32;
    let normalize_name = option_string(options, &["normalize"])?
        .unwrap_or_else(|| "minmax".to_string())
        .trim()
        .to_ascii_lowercase();
    let strategy = match strategy_name.as_str() {
        "rrf" => FusionStrategy::Rrf { k: rrf_k },
        "weighted" => {
            let normalize = match normalize_name.as_str() {
                "minmax" | "min_max" | "min-max" => NormalizeStrategy::MinMax,
                "rank_log" | "ranklog" | "rank-log" => NormalizeStrategy::RankLog,
                "zscore" | "z_score" | "z-score" => NormalizeStrategy::ZScore,
                "none" => NormalizeStrategy::None,
                other => {
                    return Err(QueryError::execution(format!(
                        "unknown hybrid normalize strategy '{other}'"
                    )))
                }
            };
            FusionStrategy::Weighted { alpha, normalize }
        }
        other => {
            return Err(QueryError::execution(format!(
                "unknown hybrid strategy '{other}', expected rrf or weighted"
            )))
        }
    };
    let per_branch_limit =
        option_u64(options, &["per_branch_limit", "recall_depth"])?.unwrap_or(20) as usize;
    let fused_limit = option_u64(options, &["fused_limit", "limit"])?.unwrap_or(10) as usize;
    let yield_fields =
        option_string_array(options, &["yield_fields"])?.unwrap_or_else(|| vec!["*".to_string()]);
    if per_branch_limit == 0 {
        return Err(QueryError::execution(
            "CALL hybrid.search per_branch_limit must be > 0",
        ));
    }
    if fused_limit == 0 {
        return Err(QueryError::execution(
            "CALL hybrid.search fused_limit must be > 0",
        ));
    }
    let mut fusion = HybridFusionRequest::new(
        tag.clone(),
        field,
        strategy,
        per_branch_limit,
        fused_limit,
        yield_fields,
    );
    fusion.graph = graph_params_from_options(options)?;
    fusion.freshness = freshness_params_from_options(options)?;
    fusion.validate().map_err(QueryError::execution)?;

    let runtime = runtime
        .ok_or_else(|| QueryError::execution("CALL hybrid.search requires an execution runtime"))?;
    let fulltext_manager = runtime.search.fulltext_manager.clone().ok_or_else(|| {
        QueryError::execution("CALL hybrid.search requires a fulltext index manager")
    })?;
    let vector_coordinator =
        runtime.search.vector_coordinator.clone().ok_or_else(|| {
            QueryError::execution("CALL hybrid.search requires a vector coordinator")
        })?;

    let (space_id, vid_type) = {
        let lock = storage
            .as_ref()
            .ok_or_else(|| QueryError::execution("No storage available for CALL hybrid.search"))?;
        let reader = lock.read();
        let info = reader
            .get_space(space_name)
            .map_err(|e| QueryError::execution(format!("Failed to resolve space: {e}")))?
            .ok_or_else(|| QueryError::execution(format!("Space '{}' not found", space_name)))?;
        (info.space_id, info.vid_type)
    };

    // Storage-backed sources for the optional graph/freshness
    // branches; inert when the request carries neither.
    let storage_arc = storage
        .clone()
        .ok_or_else(|| QueryError::execution("No storage available for CALL hybrid.search"))?;
    let fetch_space = space_name.to_string();
    let fetch_storage = storage_arc.clone();
    let fetch_edges = move |vid: &linkrs_core::types::VertexId| {
        let guard = fetch_storage.read();
        guard
            .get_node_edges(
                &fetch_space,
                vid,
                linkrs_core::types::EdgeDirection::Both,
                &[],
            )
            .map_err(|e| format!("Storage error: {e}"))
    };
    let property_space = space_name.to_string();
    let property_storage = storage_arc;
    let property_of = move |vid: &linkrs_core::types::VertexId, property: &str| {
        let guard = property_storage.read();
        guard
            .get_vertex(&property_space, &tag, vid)
            .ok()
            .flatten()
            .and_then(|vertex| vertex.get_property(property).cloned())
    };

    let hits = crate::executor::streaming::helpers::runtime_bridge::wait(
        "CALL hybrid.search",
        search_hybrid_with_graph(
            &fulltext_manager,
            &vector_coordinator,
            space_id,
            &vid_type,
            &fusion,
            &query_text,
            query_vector,
            Some(&fetch_edges),
            Some(&property_of),
        ),
    )?;

    build_projecting_chunk(&hits, yield_items)
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn option_value<'a>(
    options: Option<&'a serde_json::Map<String, serde_json::Value>>,
    names: &[&str],
) -> Option<&'a serde_json::Value> {
    let options = options?;
    names.iter().find_map(|name| options.get(*name))
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn option_string(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
    names: &[&str],
) -> Result<Option<String>, QueryError> {
    match option_value(options, names) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(QueryError::execution(format!(
            "CALL hybrid.search option '{}' must be a string",
            names[0]
        ))),
    }
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn option_f64(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
    names: &[&str],
) -> Result<Option<f64>, QueryError> {
    match option_value(options, names) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(value)) => value.as_f64().map(Some).ok_or_else(|| {
            QueryError::execution(format!(
                "CALL hybrid.search option '{}' must be a finite number",
                names[0]
            ))
        }),
        Some(_) => Err(QueryError::execution(format!(
            "CALL hybrid.search option '{}' must be a number",
            names[0]
        ))),
    }
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn option_u64(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
    names: &[&str],
) -> Result<Option<u64>, QueryError> {
    match option_value(options, names) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(value)) => value.as_u64().map(Some).ok_or_else(|| {
            QueryError::execution(format!(
                "CALL hybrid.search option '{}' must be a non-negative integer",
                names[0]
            ))
        }),
        Some(_) => Err(QueryError::execution(format!(
            "CALL hybrid.search option '{}' must be a non-negative integer",
            names[0]
        ))),
    }
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn option_string_array(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
    names: &[&str],
) -> Result<Option<Vec<String>>, QueryError> {
    match option_value(options, names) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| {
                value.as_str().map(str::to_string).ok_or_else(|| {
                    QueryError::execution(format!(
                        "CALL hybrid.search option '{}' must be a string array",
                        names[0]
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(QueryError::execution(format!(
            "CALL hybrid.search option '{}' must be a string array",
            names[0]
        ))),
    }
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
/// Parse the optional `graph` object into diffusion parameters.
///
/// Keys mirror the HTTP graph body: `restart`/`alpha`, `max_hops`,
/// `max_iter`, `tolerance`, `reverse_factor`, `edge_types`,
/// `edge_type_weights`, `weight_attribute`, `min_score`, `limit`,
/// `seed_limit`, `max_vertices`. Parameter validation runs through
/// the fusion contract, not here.
#[cfg(all(feature = "fulltext", feature = "vector"))]
fn graph_params_from_options(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<Option<PprParams>, QueryError> {
    let Some(graph) = option_value(options, &["graph"]) else {
        return Ok(None);
    };
    if graph.is_null() {
        return Ok(None);
    }
    let graph = graph.as_object().ok_or_else(|| {
        QueryError::execution("CALL hybrid.search option 'graph' must be an object")
    })?;
    let mut params = PprParams::default();
    if let Some(restart) = option_f64(Some(graph), &["restart", "alpha"])? {
        params.restart = restart;
    }
    if let Some(max_hops) = option_u64(Some(graph), &["max_hops", "hops"])? {
        params.max_hops = max_hops as usize;
    }
    if let Some(max_iter) = option_u64(Some(graph), &["max_iter", "max_iterations"])? {
        params.max_iterations = max_iter as usize;
    }
    if let Some(tolerance) = option_f64(Some(graph), &["tolerance"])? {
        params.tolerance = tolerance;
    }
    if let Some(reverse_factor) = option_f64(Some(graph), &["reverse_factor"])? {
        params.reverse_factor = reverse_factor;
    }
    if let Some(edge_types) = option_string_array(Some(graph), &["edge_types"])? {
        params.edge_types = Some(edge_types);
    }
    if let Some(weights) = option_value(Some(graph), &["edge_type_weights"]) {
        let weights = weights.as_object().ok_or_else(|| {
            QueryError::execution(
                "CALL hybrid.search option 'graph.edge_type_weights' must be an object",
            )
        })?;
        for (edge_type, weight) in weights {
            let weight = weight.as_f64().filter(|w| w.is_finite()).ok_or_else(|| {
                QueryError::execution(format!(
                    "CALL hybrid.search graph.edge_type_weights['{edge_type}'] must be a finite number"
                ))
            })?;
            params.edge_type_weights.insert(edge_type.clone(), weight);
        }
    }
    if let Some(weight_attribute) = option_string(Some(graph), &["weight_attribute", "weight"])? {
        params.weight_attribute = Some(weight_attribute);
    }
    if let Some(min_score) = option_f64(Some(graph), &["min_score"])? {
        params.min_score = min_score;
    }
    if let Some(limit) = option_u64(Some(graph), &["limit"])? {
        params.limit = limit as usize;
    }
    if let Some(seed_limit) = option_u64(Some(graph), &["seed_limit"])? {
        params.seed_limit = seed_limit as usize;
    }
    if let Some(max_vertices) = option_u64(Some(graph), &["max_vertices"])? {
        params.max_vertices = max_vertices as usize;
    }
    Ok(Some(params))
}

/// Parse the optional top-level `freshness: true` switch plus
/// `half_life_days`, `decay_floor`/`floor`, `stale_days`, and
/// `date_property` overrides.
#[cfg(all(feature = "fulltext", feature = "vector"))]
fn freshness_params_from_options(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<Option<FreshnessParams>, QueryError> {
    let enabled = match option_value(options, &["freshness"]) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(_) => {
            return Err(QueryError::execution(
                "CALL hybrid.search option 'freshness' must be a boolean",
            ))
        }
    };
    if !enabled {
        return Ok(None);
    }
    let mut params = FreshnessParams::default();
    if let Some(half_life) = option_f64(options, &["half_life_days"])? {
        params.half_life_days = half_life;
    }
    if let Some(floor) = option_f64(options, &["decay_floor", "floor"])? {
        params.floor = floor;
    }
    if let Some(stale_days) = option_u64(options, &["stale_days"])? {
        params.stale_days = stale_days;
    }
    if let Some(date_property) = option_string(options, &["date_property"])? {
        params.date_property = date_property;
    }
    Ok(Some(params))
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
fn build_projecting_chunk(
    hits: &[linkrs_core::types::search::SearchHit],
    yield_items: &[(String, String)],
) -> Result<DataChunk, QueryError> {
    let columns: Vec<(String, String)> = if yield_items.is_empty() {
        DEFAULT_COLUMNS
            .iter()
            .map(|name| (name.to_string(), name.to_string()))
            .collect()
    } else {
        yield_items.to_vec()
    };

    let mut schema_columns = Vec::with_capacity(columns.len());
    let mut source_indices = Vec::with_capacity(columns.len());
    for (output_name, source_name) in &columns {
        let (index, data_type) = match source_name.trim().to_ascii_lowercase().as_str() {
            "id" | "doc_id" => (0usize, "string"),
            "score" => (1usize, "float"),
            "highlights" => (2usize, "list"),
            "reasons" => (3usize, "list"),
            other => {
                return Err(QueryError::execution(format!(
                    "CALL hybrid.search has no column '{}'",
                    other
                )))
            }
        };
        schema_columns.push(ColumnInfo {
            name: output_name.clone(),
            data_type: data_type.to_string(),
        });
        source_indices.push(index);
    }
    let schema = Arc::new(Schema::new(schema_columns));

    let rows = hits
        .iter()
        .map(|hit| {
            source_indices
                .iter()
                .map(|index| match index {
                    0 => Value::string(hit.id.clone()),
                    1 => Value::Double(hit.score as f64),
                    2 => Value::list(List::from(
                        hit.highlights
                            .clone()
                            .unwrap_or_default()
                            .into_iter()
                            .map(Value::string)
                            .collect::<Vec<_>>(),
                    )),
                    _ => Value::list(List::from(
                        hit.reasons
                            .iter()
                            .cloned()
                            .map(Value::string)
                            .collect::<Vec<_>>(),
                    )),
                })
                .collect::<Vec<_>>()
        })
        .collect();

    Ok(DataChunk::new(rows, schema))
}
