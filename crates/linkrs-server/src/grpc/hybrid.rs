//! Hybrid search RPC (parity with `/v1/search/hybrid`).

use tonic::{Request, Response, Status};

use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};

use super::proto::*;
use super::service::LinkrsService;

impl<
        S: StorageClient
            + StorageSchemaContextOps
            + StorageSyncContextOps
            + StorageOperationContextOps
            + Clone
            + Send
            + Sync
            + 'static,
    > LinkrsService<S>
{
    pub(crate) async fn handle_search_hybrid(
        &self,
        request: Request<SearchHybridRequest>,
    ) -> Result<Response<SearchHybridResponse>, Status> {
        #[cfg(all(feature = "fulltext", feature = "vector"))]
        {
            use crate::http::error::HttpError;
            use crate::http::handlers::hybrid::{HybridSearchRequestBody, HybridSearchResponse};
            let req = request.into_inner();
            let session_id = super::error::require_session_id(&req.session_id)?;
            let body = HybridSearchRequestBody {
                space_id: req.space_id,
                tag_name: req.tag_name,
                field_name: req.field_name,
                query: req.query,
                query_vector: req.query_vector,
                strategy: if req.strategy.is_empty() {
                    None
                } else {
                    Some(req.strategy)
                },
                alpha: req.alpha,
                rrf_k: req.rrf_k,
                normalize: if req.normalize.is_empty() {
                    None
                } else {
                    Some(req.normalize)
                },
                per_branch_limit: if req.per_branch_limit == 0 {
                    None
                } else {
                    Some(req.per_branch_limit as usize)
                },
                fused_limit: if req.fused_limit == 0 {
                    None
                } else {
                    Some(req.fused_limit as usize)
                },
                yield_fields: if req.yield_fields.is_empty() {
                    None
                } else {
                    Some(req.yield_fields)
                },
                // The proto carries no graph-branch fields yet; gRPC
                // callers get the two-branch fusion (server-config
                // freshness still applies in the HTTP handler).
                graph: None,
            };
            match crate::http::handlers::hybrid::search(
                axum::extract::State(self.app_state.clone()),
                axum::extract::Extension(session_id),
                axum::Json(body),
            )
            .await
            {
                Ok(axum::Json(HybridSearchResponse { results, count })) => {
                    let hits = results
                        .into_iter()
                        .map(|hit| HybridSearchHit {
                            id: hit.id,
                            score: hit.score,
                            highlights: hit.highlights.unwrap_or_default(),
                            payload_json: hit
                                .payload
                                .and_then(|payload| serde_json::to_string(&payload).ok())
                                .unwrap_or_else(|| "{}".to_string()),
                            source_json: hit
                                .source
                                .and_then(|source| serde_json::to_string(&source).ok())
                                .unwrap_or_else(|| "{}".to_string()),
                            reasons: hit.reasons,
                        })
                        .collect();
                    Ok(Response::new(SearchHybridResponse {
                        results: hits,
                        total_hits: count as u64,
                        error: String::new(),
                    }))
                }
                Err(error) => Err(match error {
                    HttpError::BadRequest(msg) => Status::invalid_argument(msg),
                    HttpError::Unauthorized(msg) => Status::unauthenticated(msg),
                    HttpError::Forbidden(msg) => Status::permission_denied(msg),
                    HttpError::NotFound(msg) => Status::not_found(msg),
                    HttpError::Conflict(msg) => Status::already_exists(msg),
                    HttpError::InternalError(msg) => Status::internal(msg),
                }),
            }
        }
        #[cfg(not(all(feature = "fulltext", feature = "vector")))]
        {
            let _ = request;
            Err(Status::unimplemented(
                "hybrid search requires fulltext and vector features",
            ))
        }
    }
}
