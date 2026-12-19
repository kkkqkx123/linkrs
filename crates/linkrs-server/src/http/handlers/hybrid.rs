//! Hybrid fulltext + vector search HTTP handler.
//!
//! Runs both secondary-index branches against the same `(tag, field)` index
//! and fuses results through the shared contract in `linkrs-query`.

use axum::{
    extract::{Extension, State},
    response::Json as JsonResponse,
    Json,
};
use linkrs_core::types::{EdgeDirection, VertexId};
use linkrs_core::vertex_edge_path::Edge;
use linkrs_core::Value;
use linkrs_query::{
    search_hybrid_with_graph, FreshnessParams, FusionStrategy, HybridFusionRequest,
    NormalizeStrategy as FusionNormalize, PprParams,
};

use crate::http::{error::HttpError, state::AppState};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageReader, StorageSchemaContextOps,
    StorageSyncContextOps,
};

/// Hybrid search request body.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct HybridSearchRequestBody {
    pub space_id: u64,
    pub tag_name: String,
    pub field_name: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub query_vector: Vec<f32>,
    /// `rrf` (default) or `weighted`.
    #[serde(default)]
    pub strategy: Option<String>,
    /// Weight of the vector branch for `weighted` fusion, in `[0, 1]`.
    #[serde(default)]
    pub alpha: Option<f32>,
    /// Rank constant for `rrf` fusion; defaults to `60`.
    #[serde(default)]
    pub rrf_k: Option<u32>,
    /// Normalization for `weighted` fusion: `minmax` (default), `rank_log`,
    /// `zscore`, or `none`.
    #[serde(default)]
    pub normalize: Option<String>,
    #[serde(default)]
    pub per_branch_limit: Option<usize>,
    #[serde(default)]
    pub fused_limit: Option<usize>,
    #[serde(default)]
    pub yield_fields: Option<Vec<String>>,
    /// Optional personalized-PageRank graph branch. When present, the
    /// top recall hits seed a graph diffusion whose expansion hits
    /// join the fusion as a third branch. Freshness decay is not
    /// request-controlled here: it follows the server `[recall]`
    /// policy for the requested `(tag, field)`.
    #[serde(default)]
    pub graph: Option<HybridGraphRequestBody>,
}

/// Graph-diffusion tunables for the hybrid graph branch.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct HybridGraphRequestBody {
    /// Restart probability in `(0, 1)`; defaults to `0.15`.
    #[serde(default)]
    pub restart: Option<f64>,
    #[serde(default)]
    pub max_hops: Option<usize>,
    #[serde(default)]
    pub max_iter: Option<usize>,
    #[serde(default)]
    pub tolerance: Option<f64>,
    #[serde(default)]
    pub reverse_factor: Option<f64>,
    #[serde(default)]
    pub edge_types: Option<Vec<String>>,
    #[serde(default)]
    pub edge_type_weights: Option<std::collections::HashMap<String, f64>>,
    #[serde(default)]
    pub weight_attribute: Option<String>,
    #[serde(default)]
    pub min_score: Option<f64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub seed_limit: Option<usize>,
    #[serde(default)]
    pub max_vertices: Option<usize>,
}

impl HybridGraphRequestBody {
    pub fn to_params(&self) -> PprParams {
        let mut params = PprParams::default();
        if let Some(restart) = self.restart {
            params.restart = restart;
        }
        if let Some(max_hops) = self.max_hops {
            params.max_hops = max_hops;
        }
        if let Some(max_iter) = self.max_iter {
            params.max_iterations = max_iter;
        }
        if let Some(tolerance) = self.tolerance {
            params.tolerance = tolerance;
        }
        if let Some(reverse_factor) = self.reverse_factor {
            params.reverse_factor = reverse_factor;
        }
        if let Some(edge_types) = &self.edge_types {
            params.edge_types = Some(edge_types.clone());
        }
        if let Some(weights) = &self.edge_type_weights {
            params.edge_type_weights = weights.clone();
        }
        if let Some(weight_attribute) = &self.weight_attribute {
            params.weight_attribute = Some(weight_attribute.clone());
        }
        if let Some(min_score) = self.min_score {
            params.min_score = min_score;
        }
        if let Some(limit) = self.limit {
            params.limit = limit;
        }
        if let Some(seed_limit) = self.seed_limit {
            params.seed_limit = seed_limit;
        }
        if let Some(max_vertices) = self.max_vertices {
            params.max_vertices = max_vertices;
        }
        params
    }
}

/// Hybrid search response body.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct HybridSearchResponse {
    pub results: Vec<HybridSearchHit>,
    pub count: usize,
}

/// One fused hybrid search hit.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct HybridSearchHit {
    pub id: String,
    pub score: f32,
    pub highlights: Option<Vec<String>>,
    #[schema(value_type = Option<std::collections::HashMap<String, linkrs_wire::query::CellValue>>)]
    pub payload: Option<serde_json::Map<String, serde_json::Value>>,
    #[schema(value_type = Option<std::collections::HashMap<String, linkrs_wire::query::CellValue>>)]
    pub source: Option<serde_json::Map<String, serde_json::Value>>,
    pub reasons: Vec<String>,
}

fn parse_normalize(value: Option<&str>) -> Result<FusionNormalize, String> {
    match value.unwrap_or("minmax").trim().to_ascii_lowercase().as_str() {
        "minmax" | "min_max" | "min-max" => Ok(FusionNormalize::MinMax),
        "rank_log" | "ranklog" | "rank-log" => Ok(FusionNormalize::RankLog),
        "zscore" | "z_score" | "z-score" => Ok(FusionNormalize::ZScore),
        "none" => Ok(FusionNormalize::None),
        other => Err(format!(
            "unknown hybrid normalize strategy '{other}', expected minmax, rank_log, zscore, or none"
        )),
    }
}

fn parse_strategy(
    strategy: Option<&str>,
    alpha: Option<f32>,
    rrf_k: Option<u32>,
    normalize: Option<&str>,
) -> Result<FusionStrategy, String> {
    match strategy
        .unwrap_or("rrf")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "rrf" => Ok(FusionStrategy::Rrf {
            k: rrf_k.unwrap_or(60),
        }),
        "weighted" => Ok(FusionStrategy::Weighted {
            alpha: alpha.unwrap_or(0.5),
            normalize: parse_normalize(normalize)?,
        }),
        other => Err(format!(
            "unknown hybrid strategy '{other}', expected rrf or weighted"
        )),
    }
}

fn map_to_json_map(
    map: std::collections::HashMap<String, linkrs_core::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    serde_json::to_value(map)
        .ok()
        .and_then(|value| value.as_object().cloned())
}

#[utoipa::path(
    post,
    operation_id = "post_v1_search_hybrid",
    path = "/v1/search/hybrid",
    tag = "Hybrid",
    request_body = HybridSearchRequestBody,
    responses(
        (status = 200, body = HybridSearchResponse, description = "Hybrid search results"),
        (status = 400, description = "Invalid fusion parameters"),
        (status = 500, description = "Internal error")
    )
)]
/// Search fulltext and vector indexes and fuse their results.
pub async fn search<
    S: StorageClient
        + StorageSchemaContextOps
        + StorageSyncContextOps
        + StorageOperationContextOps
        + Clone
        + Send
        + Sync
        + 'static,
>(
    State(state): State<AppState<S>>,
    Extension(session_id): Extension<i64>,
    Json(request): Json<HybridSearchRequestBody>,
) -> Result<JsonResponse<HybridSearchResponse>, HttpError> {
    super::authz::require_space_read(&state, session_id, request.space_id as i64)?;
    let graph_service = state.server.get_graph_service();

    let strategy = parse_strategy(
        request.strategy.as_deref(),
        request.alpha,
        request.rrf_k,
        request.normalize.as_deref(),
    )
    .map_err(HttpError::bad_request)?;
    let per_branch_limit = request.per_branch_limit.unwrap_or(20);
    let fused_limit = request.fused_limit.unwrap_or(10);
    let yield_fields = request
        .yield_fields
        .clone()
        .filter(|fields| !fields.is_empty())
        .unwrap_or_else(|| vec!["*".to_string()]);
    let mut fusion = HybridFusionRequest::new(
        request.tag_name.clone(),
        request.field_name.clone(),
        strategy,
        per_branch_limit,
        fused_limit,
        yield_fields,
    );
    if let Some(graph) = &request.graph {
        fusion.graph = Some(graph.to_params());
    }
    // Freshness follows server policy: volatile `(tag, field)` pairs
    // decay at read time whenever the `[recall]` section enables it.
    {
        let live_config = state.server.get_config();
        let freshness = &live_config.common.recall.freshness;
        if freshness.is_volatile(&request.tag_name, &request.field_name) {
            fusion.freshness = Some(FreshnessParams {
                half_life_days: freshness.half_life_days,
                floor: freshness.decay_floor,
                stale_days: freshness.stale_days,
                date_property: freshness.date_property.clone(),
            });
        }
    }
    fusion.validate().map_err(HttpError::bad_request)?;

    let fulltext_api = graph_service
        .fulltext_api()
        .ok_or_else(|| HttpError::InternalError("Fulltext API is not available".to_string()))?;
    let vector_api = graph_service
        .vector_api()
        .ok_or_else(|| HttpError::InternalError("Vector API is not available".to_string()))?;

    // Storage-backed sources for the optional graph/freshness
    // branches. Both closures are inert when the request does not
    // carry the corresponding branch.
    let storage = state.server.get_storage();
    let (space_name, vid_type) = {
        let guard = storage.read();
        let info = guard
            .get_space_by_id(request.space_id)
            .map_err(|e| HttpError::InternalError(format!("failed to resolve space: {e}")))?
            .ok_or_else(|| HttpError::bad_request("space not found"))?;
        (info.space_name, info.vid_type)
    };
    let fetch_space = space_name.clone();
    let fetch_storage = storage.clone();
    let fetch_edges = move |vid: &VertexId| -> Result<Vec<Edge>, String> {
        let guard = fetch_storage.read();
        guard
            .get_node_edges(&fetch_space, vid, EdgeDirection::Both, &[])
            .map_err(|e| format!("Storage error: {e}"))
    };
    let tag = request.tag_name.clone();
    let property_storage = storage;
    let property_of = move |vid: &VertexId, property: &str| -> Option<Value> {
        let guard = property_storage.read();
        guard
            .get_vertex(&space_name, &tag, vid)
            .ok()
            .flatten()
            .and_then(|vertex| vertex.get_property(property).cloned())
    };

    let hits = search_hybrid_with_graph(
        fulltext_api.manager(),
        vector_api.coordinator(),
        request.space_id,
        &vid_type,
        &fusion,
        &request.query,
        request.query_vector,
        Some(&fetch_edges),
        Some(&property_of),
    )
    .await
    .map_err(HttpError::InternalError)?;

    let count = hits.len();
    let results = hits
        .into_iter()
        .map(|hit| HybridSearchHit {
            id: hit.id,
            score: hit.score,
            highlights: hit.highlights,
            payload: hit.payload.and_then(map_to_json_map),
            source: hit.source.and_then(map_to_json_map),
            reasons: hit.reasons,
        })
        .collect();

    Ok(JsonResponse(HybridSearchResponse { results, count }))
}
