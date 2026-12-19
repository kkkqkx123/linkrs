//! Operator-level hybrid retrieval fusion.
//!
//! The fulltext and vector search paths each emit `(id, score)` rows with
//! different identifier spaces: fulltext vertex docs carry the raw vertex
//! display form while vector point IDs use a `{vertex}#tag#field` encoding.
//! Raw fusion helpers alone (`rrf_fuse` / `weighted_fuse`) rely on every
//! call site remembering to normalize vector IDs first; the entry point in
//! this module encapsulates that step so hybrid search cannot skip it.
//!
//! Parser status: no `SEARCH HYBRID` statement exists; fulltext and vector
//! remain independent planning paths. Hybrid fusion enters the main chain
//! only through [`HybridFusionRequest::execute`] (operator-level, validated
//! contract below), not through parser syntax or app-layer helpers. The
//! wired callers are the embedded `Session::hybrid_search` on `linkrs-api`,
//! the HTTP/gRPC endpoints, and the `CALL hybrid.search(...)` function.
//! A dedicated syntax is deferred until both retrieval paths are stable
//! and call volume justifies it; until then no new syntax is added.

use linkrs_core::fusion::{normalize_vector_hits, rrf_fuse, weighted_fuse_multi};
use linkrs_core::types::search::SearchHit;

pub use linkrs_core::fusion::NormalizeStrategy;

/// Fusion strategy for a hybrid fulltext + vector search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FusionStrategy {
    /// Reciprocal rank fusion with the standard rank constant.
    Rrf { k: u32 },
    /// Weighted blend of normalized scores: `alpha * first +
    /// (1 - alpha) * second` for two lists; with more lists, the first list
    /// takes `alpha` and the remaining lists share `1 - alpha` equally.
    Weighted {
        alpha: f32,
        normalize: NormalizeStrategy,
    },
}

impl Default for FusionStrategy {
    fn default() -> Self {
        FusionStrategy::Rrf { k: 60 }
    }
}

/// Validated contract for one hybrid fulltext + vector fusion.
///
/// Semantics:
/// - Pairing: both branches must target the same `(tag, field)` vector index;
///   vector hits outside that index are dropped during normalization, edge
///   fulltext docs pass through for caller-side filtering.
/// - Recall vs return: `per_branch_limit` caps each input list (recall
///   depth); `fused_limit` caps the fused output. Both must be `> 0` and
///   `per_branch_limit >= fused_limit`; `limit == 0` is rejected.
/// - Strategy params: `Rrf{k}` requires `1 <= k <= 1000` (default 60);
///   `Weighted{alpha, normalize}` requires `0.0 <= alpha <= 1.0` (rejected,
///   not clamped, so misconfiguration surfaces instead of silently shifting).
/// - Fused rows carry `SearchHit{id, score}` plus merged `highlights`,
///   `payload`, `source`, and `reasons`: the fulltext branch is the base
///   carrier for highlights/source, and payload keys are unioned with
///   fulltext values taking precedence over vector-only additions. Requested
///   `yield_fields` must be non-empty and resolvable on both indexes. Field
///   existence is enforced at planning; this layer only enforces
///   non-emptiness so an unconstrained fusion cannot enter the chain.
#[derive(Debug, Clone, PartialEq)]
pub struct HybridFusionRequest {
    pub tag: String,
    pub field: String,
    pub strategy: FusionStrategy,
    pub per_branch_limit: usize,
    pub fused_limit: usize,
    pub yield_fields: Vec<String>,
}

impl HybridFusionRequest {
    pub fn new(
        tag: impl Into<String>,
        field: impl Into<String>,
        strategy: FusionStrategy,
        per_branch_limit: usize,
        fused_limit: usize,
        yield_fields: Vec<String>,
    ) -> Self {
        Self {
            tag: tag.into(),
            field: field.into(),
            strategy,
            per_branch_limit,
            fused_limit,
            yield_fields,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.tag.is_empty() {
            return Err("hybrid fusion requires a non-empty tag".to_string());
        }
        if self.field.is_empty() {
            return Err("hybrid fusion requires a non-empty field".to_string());
        }
        if self.per_branch_limit == 0 {
            return Err("hybrid fusion per_branch_limit must be > 0".to_string());
        }
        if self.fused_limit == 0 {
            return Err("hybrid fusion fused_limit must be > 0".to_string());
        }
        if self.per_branch_limit < self.fused_limit {
            return Err(format!(
                "hybrid fusion per_branch_limit ({}) must be >= fused_limit ({})",
                self.per_branch_limit, self.fused_limit
            ));
        }
        self.validate_strategy()?;
        if self.yield_fields.is_empty() {
            return Err("hybrid fusion requires non-empty yield_fields".to_string());
        }
        Ok(())
    }

    fn validate_strategy(&self) -> Result<(), String> {
        match self.strategy {
            FusionStrategy::Rrf { k } => {
                if !(1..=1000).contains(&k) {
                    return Err(format!("hybrid fusion Rrf k must be in 1..=1000, got {k}"));
                }
            }
            FusionStrategy::Weighted { alpha, .. } => {
                if !(0.0..=1.0).contains(&alpha) {
                    return Err(format!(
                        "hybrid fusion Weighted alpha must be in [0,1], got {alpha}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Execute the validated fusion over two retrieved hit lists.
    ///
    /// Main-chain entry: truncates each branch to `per_branch_limit`,
    /// normalizes vector IDs for `(tag, field)`, fuses under the strategy,
    /// and truncates to `fused_limit`. Vector ID normalization lives only
    /// here; retrieval operators must not duplicate it.
    pub fn execute(
        &self,
        fulltext: Vec<SearchHit>,
        vector: Vec<SearchHit>,
    ) -> Result<Vec<SearchHit>, String> {
        self.validate()?;
        let mut fulltext = fulltext;
        let mut vector = vector;
        fulltext.truncate(self.per_branch_limit);
        vector.truncate(self.per_branch_limit);
        Ok(fuse_fulltext_and_vector(
            fulltext,
            vector,
            &self.tag,
            &self.field,
            self.strategy,
            self.fused_limit,
        ))
    }

    /// Execute a validated fusion over an arbitrary number of branches.
    ///
    /// The strategy is validated through the same contract fields; at least
    /// two branches must be supplied.
    pub fn execute_multi(&self, lists: Vec<Vec<SearchHit>>) -> Result<Vec<SearchHit>, String> {
        self.validate_strategy()?;
        if self.per_branch_limit == 0 || self.fused_limit == 0 {
            return Err("hybrid fusion limits must be > 0".to_string());
        }
        if self.per_branch_limit < self.fused_limit {
            return Err(format!(
                "hybrid fusion per_branch_limit ({}) must be >= fused_limit ({})",
                self.per_branch_limit, self.fused_limit
            ));
        }
        if self.yield_fields.is_empty() {
            return Err("hybrid fusion requires non-empty yield_fields".to_string());
        }
        validate_branch_count(lists.len())?;
        let lists: Vec<Vec<SearchHit>> = lists
            .into_iter()
            .map(|mut list| {
                list.truncate(self.per_branch_limit);
                list
            })
            .collect();
        Ok(fuse_multi(&lists, self.strategy, self.fused_limit))
    }
}

/// Validate that a fusion request carries at least two branches.
pub fn validate_branch_count(count: usize) -> Result<(), String> {
    if count < 2 {
        return Err(format!("fusion requires at least 2 branches, got {count}"));
    }
    Ok(())
}

/// Fuse any number of ranked lists under `strategy`.
///
/// The contract entry (`HybridFusionRequest::execute_multi`) validates that
/// at least two branches are supplied; direct callers of this lower-level
/// helper may pass any non-empty list. Fused hits accumulate reasons from
/// every contributing branch.
pub fn fuse_multi(
    lists: &[Vec<SearchHit>],
    strategy: FusionStrategy,
    limit: usize,
) -> Vec<SearchHit> {
    match strategy {
        FusionStrategy::Rrf { k } => rrf_fuse(lists, k, limit),
        FusionStrategy::Weighted { alpha, normalize } => {
            let weights = weighted_branch_weights(lists.len(), alpha);
            weighted_fuse_multi(lists, &weights, normalize, limit)
        }
    }
}

fn weighted_branch_weights(branch_count: usize, alpha: f32) -> Vec<f32> {
    if branch_count == 0 {
        return Vec::new();
    }
    let first = alpha.clamp(0.0, 1.0);
    if branch_count == 1 {
        return vec![first];
    }
    let rest = (1.0 - first) / (branch_count - 1) as f32;
    let mut weights = vec![rest; branch_count];
    weights[0] = first;
    weights
}

fn annotate_branch(hits: Vec<SearchHit>, label: &str) -> Vec<SearchHit> {
    hits.into_iter()
        .map(|mut hit| {
            let reason = format!("{label}({:.2})", hit.score);
            if !hit.reasons.contains(&reason) {
                hit.reasons.push(reason);
            }
            hit
        })
        .collect()
}

/// Fuse one fulltext hit list with one vector hit list.
///
/// Vector point IDs are first normalized to the fulltext document key space
/// for the requested `(tag, field)` index; hits that do not belong to that
/// index are dropped. The lists then fuse under the given strategy and the
/// result is sorted by fused score descending, truncated to `limit`.
/// Each branch contribution is recorded in `SearchHit::reasons`.
pub fn fuse_fulltext_and_vector(
    fulltext: Vec<SearchHit>,
    vector: Vec<SearchHit>,
    tag: &str,
    field: &str,
    strategy: FusionStrategy,
    limit: usize,
) -> Vec<SearchHit> {
    let vector = normalize_vector_hits(&vector, tag, field);
    let fulltext = annotate_branch(fulltext, "keyword");
    let vector = annotate_branch(vector, "vector");
    match strategy {
        FusionStrategy::Rrf { k } => rrf_fuse(&[fulltext, vector], k, limit),
        FusionStrategy::Weighted { alpha, normalize } => {
            // Vector is the first list so `alpha` keeps its historical meaning
            // of vector weight for the two-branch hybrid contract.
            weighted_fuse_multi(
                &[vector, fulltext],
                &[alpha.clamp(0.0, 1.0), 1.0 - alpha.clamp(0.0, 1.0)],
                normalize,
                limit,
            )
        }
    }
}

/// Run the fulltext and vector branches and fuse them through `request`.
///
/// Both secondary-index coordinators/backends must be available; failures
/// from either branch are surfaced as strings rather than swallowed.
#[cfg(all(feature = "fulltext", feature = "vector"))]
pub async fn search_hybrid(
    fulltext_manager: &linkrs_fulltext::manager::FulltextIndexManager,
    vector_coordinator: &linkrs_sync::vector_sync::VectorSyncCoordinator,
    space_id: u64,
    request: &HybridFusionRequest,
    query_text: &str,
    query_vector: Vec<f32>,
) -> Result<Vec<SearchHit>, String> {
    request.validate()?;
    let recall_depth = request.per_branch_limit;
    let fulltext_results = fulltext_manager
        .search(
            space_id,
            &request.tag,
            &request.field,
            query_text,
            recall_depth,
        )
        .await
        .map_err(|e| format!("fulltext search failed: {e}"))?;
    let fulltext_hits = fulltext_results
        .into_iter()
        .map(|r| {
            let id = r
                .doc_id
                .string_value()
                .ok_or_else(|| "fulltext doc_id is not a string value".to_string())?;
            let mut hit = SearchHit::new(id, r.score);
            hit.highlights = r.highlights;
            Ok(hit)
        })
        .collect::<Result<Vec<_>, String>>()?;

    let vector_results = vector_coordinator
        .index_manager()
        .search_with_options(linkrs_sync::vector_sync::SearchOptions::new(
            space_id,
            &request.tag,
            &request.field,
            query_vector,
            recall_depth,
        ))
        .await
        .map_err(|e| format!("vector search failed: {e}"))?;
    let vector_hits = vector_results
        .into_iter()
        .map(|r| {
            let mut hit = SearchHit::new(r.id.to_string(), r.score);
            if let Some(payload) = r.payload {
                let map = payload
                    .into_iter()
                    .map(|(k, v)| (k, linkrs_core::Value::from_json_value(v)))
                    .collect();
                hit = hit.with_payload(map);
            }
            hit
        })
        .collect();

    request.execute(fulltext_hits, vector_hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_fusion_normalizes_vector_ids_before_fusing() {
        // The vector point encodes the same vertex the fulltext doc names;
        // `#` in the vertex display form is percent-encoded (`%23`), so the
        // two lists only recognize one hit after normalization.
        let fulltext = vec![SearchHit::new("vertex-1#Person", 3.0)];
        let vector = vec![SearchHit::new("vertex-1%23Person#Person#embedding", 0.9)];
        let fused = fuse_fulltext_and_vector(
            fulltext,
            vector,
            "Person",
            "embedding",
            FusionStrategy::Rrf { k: 60 },
            10,
        );
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "vertex-1#Person");
        assert_eq!(
            fused[0].reasons,
            vec!["keyword(3.00)".to_string(), "vector(0.90)".to_string()]
        );
    }

    #[test]
    fn foreign_vector_hits_are_dropped() {
        let fulltext = vec![SearchHit::new("vertex-1", 3.0)];
        let vector = vec![SearchHit::new("vertex-1#OtherTag#other", 0.9)];
        let fused = fuse_fulltext_and_vector(
            fulltext,
            vector,
            "Person",
            "embedding",
            FusionStrategy::default(),
            10,
        );
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "vertex-1");
    }

    #[test]
    fn weighted_fusion_blends_normalized_scores() {
        let fulltext = vec![SearchHit::new("vertex-1", 3.0)];
        let vector = vec![SearchHit::new("vertex-1#Person#embedding", 1.0)];
        let fused = fuse_fulltext_and_vector(
            fulltext,
            vector,
            "Person",
            "embedding",
            FusionStrategy::Weighted {
                alpha: 0.5,
                normalize: NormalizeStrategy::MinMax,
            },
            10,
        );
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "vertex-1");
        // Both lists are single-element (normalize to 1.0), so the blend is
        // alpha * 1.0 + (1 - alpha) * 1.0 = 1.0.
        assert!((fused[0].score - 1.0).abs() < 1e-6);
    }

    #[test]
    fn hybrid_request_validates_contract() {
        let good = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Rrf { k: 60 },
            10,
            5,
            vec!["name".to_string()],
        );
        assert!(good.validate().is_ok());

        let bad_k = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Rrf { k: 0 },
            10,
            5,
            vec!["name".to_string()],
        );
        assert!(bad_k.validate().is_err());

        let bad_alpha = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Weighted {
                alpha: 1.5,
                normalize: NormalizeStrategy::MinMax,
            },
            10,
            5,
            vec!["name".to_string()],
        );
        assert!(bad_alpha.validate().is_err());

        let bad_limits = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::default(),
            3,
            5,
            vec!["name".to_string()],
        );
        assert!(bad_limits.validate().is_err());

        let no_yield = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::default(),
            10,
            5,
            vec![],
        );
        assert!(no_yield.validate().is_err());
    }

    #[test]
    fn hybrid_request_end_to_end_fuses_both_branches() {
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Rrf { k: 60 },
            10,
            5,
            vec!["name".to_string()],
        );
        let fulltext = vec![
            SearchHit::new("vertex-1", 3.0),
            SearchHit::new("vertex-2", 2.0),
        ];
        let vector = vec![
            SearchHit::new("vertex-2#Person#embedding", 0.9),
            SearchHit::new("vertex-3#Person#embedding", 0.8),
        ];
        let fused = request.execute(fulltext, vector).expect("contract holds");
        assert!(!fused.is_empty());
        assert!(fused.len() <= 5);
        assert!(
            fused.iter().any(|hit| hit.id == "vertex-2"),
            "vertex present in both branches must survive fusion"
        );
        let v2 = fused.iter().find(|hit| hit.id == "vertex-2").expect("hit");
        assert_eq!(v2.reasons.len(), 2);
    }

    #[test]
    fn fuse_multi_contract_requires_at_least_two_branches() {
        let single = vec![vec![SearchHit::new("a", 1.0)]];
        assert!(validate_branch_count(single.len()).is_err());
        let two = vec![
            vec![SearchHit::new("a", 1.0)],
            vec![SearchHit::new("b", 2.0)],
        ];
        assert!(validate_branch_count(two.len()).is_ok());
        let fused = fuse_multi(&two, FusionStrategy::default(), 10);
        assert_eq!(fused.len(), 2);

        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::default(),
            10,
            5,
            vec!["name".to_string()],
        );
        assert!(request.execute_multi(single).is_err());
        assert!(request.execute_multi(two).is_ok());
    }

    #[test]
    fn fuse_multi_supports_three_way_weighted_normalize_variants() {
        let lists = vec![
            vec![SearchHit::new("a", 0.9), SearchHit::new("b", 0.1)],
            vec![SearchHit::new("b", 0.9), SearchHit::new("c", 0.1)],
            vec![SearchHit::new("c", 0.9)],
        ];
        for normalize in [
            NormalizeStrategy::MinMax,
            NormalizeStrategy::RankLog,
            NormalizeStrategy::ZScore,
            NormalizeStrategy::None,
        ] {
            let fused = fuse_multi(
                &lists,
                FusionStrategy::Weighted {
                    alpha: 0.4,
                    normalize,
                },
                10,
            );
            assert_eq!(fused.len(), 3);
        }
    }
}
