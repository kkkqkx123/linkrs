//! Hybrid fulltext + vector retrieval for an embedded session.
//!
//! Runs both secondary-index branches against the same `(tag, field)` index
//! and fuses them through the validated `HybridFusionRequest` contract.
//! Vector point ID normalization lives inside the fusion entry; this module
//! only converts each backend's native result type into `SearchHit`.
//!
//! When the request carries a graph or freshness branch, this module
//! additionally supplies the storage-backed edge/property sources that
//! [`linkrs_query::fuse_hybrid_branches`] needs; both branches require a
//! selected space and fail fast without one.

use super::Session;
use crate::api_core::{CoreError, CoreResult};
use linkrs_core::types::search::SearchHit;
use linkrs_core::types::{EdgeDirection, VertexId};
use linkrs_core::vertex_edge_path::Edge;
use linkrs_core::Value;
use linkrs_query::{fuse_hybrid_branches, HybridFusionRequest};
use linkrs_storage::{StorageClient, StorageReader};

#[cfg(all(feature = "fulltext", feature = "vector"))]
impl<S: StorageClient + Clone + Send + Sync + 'static + linkrs_storage::UndoTarget> Session<S> {
    /// Hybrid fulltext + vector search fused by the validated contract.
    ///
    /// # Parameters
    /// - `request` - fusion contract (branch limits, strategy, yield fields,
    ///   optional graph-diffusion and freshness branches)
    /// - `query_text` - fulltext query string for the fulltext branch
    /// - `query_vector` - query embedding for the vector branch
    ///
    /// # Return
    /// - Returns fused hits sorted by fused score descending, truncated to
    ///   the contract's `fused_limit`
    /// - Return error on failure
    pub async fn hybrid_search(
        &self,
        request: HybridFusionRequest,
        query_text: &str,
        query_vector: Vec<f32>,
    ) -> CoreResult<Vec<SearchHit>> {
        let recall_depth = request.per_branch_limit;
        let fulltext_results = self
            .search_fulltext(&request.tag, &request.field, query_text, recall_depth)
            .await?;
        let vector_results = self
            .simvec(&request.tag, &request.field, query_vector, recall_depth)
            .await?;

        let fulltext_hits = fulltext_results
            .into_iter()
            .map(|r| {
                let id = r.doc_id.string_value().ok_or_else(|| {
                    CoreError::InvalidParameter("fulltext doc_id is not a string value".to_string())
                })?;
                let mut hit = SearchHit::new(id, r.score);
                hit.highlights = r.highlights;
                Ok(hit)
            })
            .collect::<CoreResult<Vec<_>>>()?;

        let vector_hits = vector_results
            .into_iter()
            .map(linkrs_core::types::search::IntoSearchHit::into_search_hit)
            .collect();

        if request.graph.is_none() && request.freshness.is_none() {
            return request
                .execute(fulltext_hits, vector_hits)
                .map_err(CoreError::InvalidParameter);
        }

        let space_name = self.space_name.read().clone().ok_or_else(|| {
            CoreError::InvalidParameter(
                "hybrid graph/freshness branches require a selected space".to_string(),
            )
        })?;
        // Hit ids carry only the vid display form; resolving them
        // back to storage vids requires the space vid type.
        let vid_type = self
            .get_space(&space_name)?
            .ok_or_else(|| CoreError::InvalidParameter(format!("space '{space_name}' not found")))?
            .vid_type;
        let storage = self.db.storage.clone();
        let tag = request.tag.clone();

        let fetch_space = space_name.clone();
        let fetch_storage = storage.clone();
        let fetch_edges = move |vid: &VertexId| -> Result<Vec<Edge>, String> {
            let guard = fetch_storage.read();
            guard
                .get_node_edges(&fetch_space, vid, EdgeDirection::Both, &[])
                .map_err(|e| format!("Storage error: {e}"))
        };
        let property_space = space_name;
        let property_storage = storage;
        let property_of = move |vid: &VertexId, property: &str| -> Option<Value> {
            let guard = property_storage.read();
            guard
                .get_vertex(&property_space, &tag, vid)
                .ok()
                .flatten()
                .and_then(|vertex| vertex.get_property(property).cloned())
        };

        fuse_hybrid_branches(
            &request,
            &vid_type,
            fulltext_hits,
            vector_hits,
            Some(&fetch_edges),
            Some(&property_of),
        )
        .map_err(CoreError::InvalidParameter)
    }
}
