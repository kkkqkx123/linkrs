//! Hybrid fulltext + vector search HTTP handler.
//!
//! Runs both secondary-index branches against the same `(tag, field)` index
//! and fuses results through the shared contract in `linkrs-query`.

use axum::{
    extract::{Extension, State},
    response::Json as JsonResponse,
    Json,
};
use linkrs_query::{
    search_hybrid, FusionStrategy, HybridFusionRequest, NormalizeStrategy as FusionNormalize,
};

use crate::http::{error::HttpError, state::AppState};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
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
    let fusion = HybridFusionRequest::new(
        request.tag_name.clone(),
        request.field_name.clone(),
        strategy,
        per_branch_limit,
        fused_limit,
        yield_fields,
    );
    fusion.validate().map_err(HttpError::bad_request)?;

    let fulltext_api = graph_service
        .fulltext_api()
        .ok_or_else(|| HttpError::InternalError("Fulltext API is not available".to_string()))?;
    let vector_api = graph_service
        .vector_api()
        .ok_or_else(|| HttpError::InternalError("Vector API is not available".to_string()))?;

    let hits = search_hybrid(
        fulltext_api.manager(),
        vector_api.coordinator(),
        request.space_id,
        &fusion,
        &request.query,
        request.query_vector,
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
