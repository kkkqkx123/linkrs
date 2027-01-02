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
use linkrs_core::types::VertexId;
use linkrs_core::vertex_edge_path::Edge;
use linkrs_core::Value;

use crate::ppr::{run_ppr, PprHit, PprParams};

/// Read-time freshness decay for volatile `(tag, field)` content.
///
/// Decay is multiplicative (`floor + (1 - floor) * 0.5^(age / half_life)`),
/// so it acts as a per-hit ranking adjustment on any fused score scale;
/// it never writes back to storage. Classification (which `(tag, field)`
/// pairs are volatile) is the caller's policy decision — this struct
/// only carries the decay curve. Hits whose date property is missing or
/// unparseable keep their score and gain no stale note, so legacy
/// vertices without verification stamps are never silently penalized.
#[derive(Debug, Clone, PartialEq)]
pub struct FreshnessParams {
    pub half_life_days: f64,
    pub floor: f64,
    pub stale_days: u64,
    pub date_property: String,
}

impl Default for FreshnessParams {
    fn default() -> Self {
        Self {
            half_life_days: 90.0,
            floor: 0.75,
            stale_days: 60,
            date_property: "verified_at".to_string(),
        }
    }
}

impl FreshnessParams {
    pub fn validate(&self) -> Result<(), String> {
        if !self.half_life_days.is_finite() || self.half_life_days <= 0.0 {
            return Err(format!(
                "freshness half_life_days must be a positive finite number, got {}",
                self.half_life_days
            ));
        }
        if !self.floor.is_finite() || !(0.0..=1.0).contains(&self.floor) {
            return Err(format!(
                "freshness floor must be in [0, 1], got {}",
                self.floor
            ));
        }
        if self.date_property.is_empty() {
            return Err("freshness date_property must be non-empty".to_string());
        }
        Ok(())
    }

    /// Multiplicative decay factor for a hit verified `age_days` ago.
    pub fn factor(&self, age_days: f64) -> f64 {
        let age = age_days.max(0.0);
        self.floor + (1.0 - self.floor) * 0.5f64.powf(age / self.half_life_days)
    }
}

/// Extract a whole-day epoch count from a date-typed property value.
///
/// Accepts `Date`, `DateTime`, and strings beginning with a
/// `YYYY-MM-DD` date. Anything else yields `None` (no decay).
pub fn value_to_days(value: &Value) -> Option<i64> {
    match value {
        Value::Date(date) => Some(date.to_days()),
        Value::DateTime(datetime) => Some(
            linkrs_core::value::DateValue {
                year: datetime.year,
                month: datetime.month,
                day: datetime.day,
            }
            .to_days(),
        ),
        Value::String(text) => parse_date_prefix(text),
        Value::FixedString(text) => parse_date_prefix(text),
        _ => None,
    }
}

fn parse_date_prefix(text: &str) -> Option<i64> {
    let date_part = text.split(['T', ' ']).next()?;
    let mut parts = date_part.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(linkrs_core::value::DateValue { year, month, day }.to_days())
}

/// Current day count on the same epoch scale as [`value_to_days`].
pub fn current_days() -> i64 {
    // `value_to_days` uses `DateValue::to_days`, which counts days from
    // the proleptic Gregorian civil epoch, not from the Unix epoch. Offset
    // the Unix day count by the civil ordinal of 1970-01-01 so ages are
    // comparable on both sides.
    let unix_epoch = linkrs_core::value::DateValue {
        year: 1970,
        month: 1,
        day: 1,
    }
    .to_days();
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => (elapsed.as_secs() / 86_400) as i64 + unix_epoch,
        Err(_) => unix_epoch,
    }
}

/// Resolve a hit id back to a vertex id under the space vid type.
///
/// Hit ids carry only the display form, which loses the vid kind:
/// an int-space id `"1"` must become the integer vid `1`, while a
/// text-space id is the raw text (indexing writes the display form,
/// which quotes text vids, so surrounding quotes are stripped when
/// present). Wrong-kind vids would silently miss every storage
/// lookup, which is why the space vid type is a required input
/// rather than inferred from the id shape. Non-parsing ids (edge
/// documents in int spaces) yield `None`.
pub fn hit_id_to_vertex_id(id: &str, vid_type: &linkrs_core::DataType) -> Option<VertexId> {
    match vid_type {
        linkrs_core::DataType::SmallInt
        | linkrs_core::DataType::Int
        | linkrs_core::DataType::BigInt => id
            .parse::<i64>()
            .ok()
            .and_then(|value| VertexId::try_from_int64(value).ok()),
        linkrs_core::DataType::String | linkrs_core::DataType::FixedString(_) => {
            let text = id
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(id);
            VertexId::try_from_string(text).ok()
        }
        _ => None,
    }
}

/// Apply freshness decay in place and re-sort by decayed score.
///
/// `verified_days` resolves a vertex to its date-property day count;
/// `now_days` is the query-time day count on the same scale. Hits
/// older than `stale_days` gain a `stale:` reason (the just-in-time
/// hint channel) in addition to the score adjustment.
pub fn apply_freshness(
    hits: &mut [SearchHit],
    params: &FreshnessParams,
    vid_type: &linkrs_core::DataType,
    now_days: i64,
    verified_days: &dyn Fn(&VertexId) -> Option<i64>,
) {
    for hit in hits.iter_mut() {
        let Some(vid) = hit_id_to_vertex_id(&hit.id, vid_type) else {
            continue;
        };
        let Some(verified) = verified_days(&vid) else {
            continue;
        };
        let age = (now_days - verified).max(0);
        hit.score *= params.factor(age as f64) as f32;
        if age > params.stale_days as i64 {
            hit.push_reason(format!(
                "stale: {} is {} days old",
                params.date_property, age
            ));
        }
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
}

/// Derive graph-diffusion seeds from the two recall branches.
///
/// Seed weight is rank-derived (`1 / (60 + rank)` per branch, summed
/// when a vertex appears in both), NOT the raw branch score: BM25
/// scores are unbounded while vector scores are bounded, so raw-score
/// transforms (such as squaring) are incomparable across branches and
/// amplify outliers. Rank weights live on the same scale as RRF.
/// Hits whose id is not a vertex id (edge documents) are skipped.
/// Result is capped at `seed_limit`, ordered by weight descending with
/// vertex-id order as the deterministic tiebreak.
pub fn derive_graph_seeds(
    fulltext: &[SearchHit],
    vector_normalized: &[SearchHit],
    vid_type: &linkrs_core::DataType,
    seed_limit: usize,
) -> Vec<(VertexId, f64)> {
    let mut weights: std::collections::HashMap<VertexId, f64> = std::collections::HashMap::new();
    for branch in [fulltext, vector_normalized] {
        for (position, hit) in branch.iter().enumerate() {
            if let Some(vid) = hit_id_to_vertex_id(&hit.id, vid_type) {
                let rank = position as f64 + 1.0;
                *weights.entry(vid).or_insert(0.0) += 1.0 / (60.0 + rank);
            }
        }
    }
    let mut seeds: Vec<(VertexId, f64)> = weights.into_iter().collect();
    seeds.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
    });
    seeds.truncate(seed_limit);
    seeds
}

/// Convert personalized PageRank output rows to fusion-ready hits.
///
/// Each hit carries one reason naming the graph contribution, its hop
/// distance, and the edge-type chain back to a seed, e.g.
/// `graph(0.42) hop=2 via=knows->likes`.
pub fn ppr_hits_to_search_hits(hits: &[PprHit]) -> Vec<SearchHit> {
    hits.iter()
        .map(|hit| {
            let mut search_hit = SearchHit::new(hit.vertex.to_string(), hit.score as f32);
            search_hit.push_reason(format!(
                "graph({:.2}) hop={} via={}",
                hit.score,
                hit.hop,
                hit.via.join("->")
            ));
            search_hit
        })
        .collect()
}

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
    /// Optional personalized-PageRank graph branch. When set, the
    /// retrieval wrappers derive seeds from the two recall branches,
    /// diffuse them over the graph, and fuse the (seed-excluded)
    /// expansion hits as a third branch. The pure [`Self::execute`]
    /// entry cannot run this branch (it has no storage access) and
    /// rejects requests that carry it; use
    /// [`fuse_hybrid_branches`] / `search_hybrid_with_graph` instead.
    pub graph: Option<PprParams>,
    /// Optional read-time freshness decay, applied after fusion over
    /// an over-fetched candidate set (see [`fuse_hybrid_branches`]).
    pub freshness: Option<FreshnessParams>,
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
            graph: None,
            freshness: None,
        }
    }

    /// Attach a graph-diffusion branch with the given parameters.
    pub fn with_graph(mut self, params: PprParams) -> Self {
        self.graph = Some(params);
        self
    }

    /// Attach read-time freshness decay for volatile content.
    pub fn with_freshness(mut self, params: FreshnessParams) -> Self {
        self.freshness = Some(params);
        self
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
        if let Some(graph) = &self.graph {
            graph
                .validate()
                .map_err(|e| format!("hybrid fusion graph branch: {e}"))?;
        }
        if let Some(freshness) = &self.freshness {
            freshness
                .validate()
                .map_err(|e| format!("hybrid fusion freshness: {e}"))?;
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
        if self.graph.is_some() {
            return Err(
                "hybrid fusion graph branch requires storage-backed execution via fuse_hybrid_branches"
                    .to_string(),
            );
        }
        if self.freshness.is_some() {
            return Err(
                "hybrid fusion freshness requires storage-backed execution via fuse_hybrid_branches"
                    .to_string(),
            );
        }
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
        if self.graph.is_some() || self.freshness.is_some() {
            return Err(
                "hybrid fusion graph/freshness branches require storage-backed execution via fuse_hybrid_branches"
                    .to_string(),
            );
        }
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

    /// Execute the validated fusion over two recall branches plus a
    /// precomputed graph-expansion branch.
    ///
    /// Contract notes:
    /// - An empty graph branch degrades to the two-branch fusion
    ///   instead of failing: no seeds or no reachable expansion is a
    ///   normal outcome, not an error.
    /// - Graph hits must already exclude seeds (see
    ///   [`ppr_hits_to_search_hits`] callers): seed evidence already
    ///   entered through the recall branches, so feeding seeds back
    ///   as a third list would count it twice.
    /// - Under `Weighted`, `alpha` keeps its two-branch meaning
    ///   (vector weight) by ordering the lists `[vector, fulltext,
    ///   graph]` with the remaining weight split evenly between
    ///   fulltext and graph. Routing three lists through `fuse_multi`
    ///   directly would silently reassign `alpha` to the fulltext
    ///   branch.
    /// - Graph hits are expected to carry their own `graph(...)`
    ///   reasons; keyword/vector reasons are annotated here.
    pub fn execute_with_graph(
        &self,
        fulltext: Vec<SearchHit>,
        vector: Vec<SearchHit>,
        graph: Vec<SearchHit>,
    ) -> Result<Vec<SearchHit>, String> {
        self.validate()?;
        if graph.is_empty() {
            let mut plain = self.clone();
            plain.graph = None;
            plain.freshness = None;
            return plain.execute(fulltext, vector);
        }
        let mut fulltext = fulltext;
        let mut vector = vector;
        let mut graph = graph;
        fulltext.truncate(self.per_branch_limit);
        vector.truncate(self.per_branch_limit);
        graph.truncate(self.per_branch_limit);
        let vector = annotate_branch(
            normalize_vector_hits(&vector, &self.tag, &self.field),
            "vector",
        );
        let fulltext = annotate_branch(fulltext, "keyword");
        match self.strategy {
            FusionStrategy::Rrf { k } => {
                Ok(rrf_fuse(&[fulltext, vector, graph], k, self.fused_limit))
            }
            FusionStrategy::Weighted { alpha, normalize } => {
                let vector_weight = alpha.clamp(0.0, 1.0);
                let rest = (1.0 - vector_weight) / 2.0;
                Ok(weighted_fuse_multi(
                    &[vector, fulltext, graph],
                    &[vector_weight, rest, rest],
                    normalize,
                    self.fused_limit,
                ))
            }
        }
    }
}

/// Fuse retrieved branches, optionally diffusing a graph branch and
/// applying freshness decay.
///
/// This is the shared post-retrieval pipeline for every hybrid entry
/// point: branch fetching differs per surface (embedded session,
/// HTTP, `CALL hybrid.search`), but seed derivation, diffusion,
/// three-way fusion, freshness over-fetch, and decay are identical.
///
/// - `fetch_edges` is required iff `request.graph` is set; it returns
///   every edge incident to a vertex (both directions).
/// - `property_of` is required iff `request.freshness` is set; it
///   resolves `(vertex, property)` to the stored value.
/// - Freshness decay needs candidates beyond `fused_limit` (a decayed
///   top hit must let an undecayed runner-up in), so when freshness
///   is set the fusion runs with `fused_limit = per_branch_limit`
///   and the result is decayed, re-sorted, and truncated back.
pub fn fuse_hybrid_branches(
    request: &HybridFusionRequest,
    vid_type: &linkrs_core::DataType,
    fulltext: Vec<SearchHit>,
    vector: Vec<SearchHit>,
    fetch_edges: Option<&(dyn Fn(&VertexId) -> Result<Vec<Edge>, String> + Send + Sync)>,
    property_of: Option<&(dyn Fn(&VertexId, &str) -> Option<Value> + Send + Sync)>,
) -> Result<Vec<SearchHit>, String> {
    request.validate()?;
    let mut executed = request.clone();
    if executed.freshness.is_some() {
        executed.fused_limit = executed.per_branch_limit;
    }
    let fused = if let Some(graph_params) = &request.graph {
        let fetch_edges =
            fetch_edges.ok_or("hybrid fusion graph branch requires a graph edge source")?;
        // Seed derivation honors the same recall depth as fusion: hits
        // beyond `per_branch_limit` must not gain seed weight.
        let fulltext_capped = &fulltext[..fulltext.len().min(request.per_branch_limit)];
        let vector_capped = &vector[..vector.len().min(request.per_branch_limit)];
        let vector_normalized = normalize_vector_hits(vector_capped, &request.tag, &request.field);
        let seeds = derive_graph_seeds(
            fulltext_capped,
            &vector_normalized,
            vid_type,
            graph_params.seed_limit,
        );
        let graph_hits = if seeds.is_empty() {
            Vec::new()
        } else {
            let mut diffusion = graph_params.clone();
            diffusion.include_seeds = false;
            let ppr_hits = run_ppr(&seeds, &diffusion, fetch_edges)?;
            ppr_hits_to_search_hits(&ppr_hits)
        };
        executed.execute_with_graph(fulltext, vector, graph_hits)?
    } else {
        let mut plain = executed.clone();
        plain.graph = None;
        plain.freshness = None;
        plain.execute(fulltext, vector)?
    };
    let Some(freshness) = &request.freshness else {
        return Ok(fused);
    };
    let property_of =
        property_of.ok_or("hybrid fusion freshness requires a vertex property source")?;
    let now_days = current_days();
    let mut fused = fused;
    apply_freshness(&mut fused, freshness, vid_type, now_days, &|vid| {
        property_of(vid, &freshness.date_property)
            .as_ref()
            .and_then(value_to_days)
    });
    fused.truncate(request.fused_limit);
    Ok(fused)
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
/// Requests carrying a graph or freshness branch are rejected here:
/// those branches need storage-backed property/edge sources, supplied
/// through [`search_hybrid_with_graph`] instead.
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
    if request.graph.is_some() || request.freshness.is_some() {
        return Err("hybrid graph/freshness branches require search_hybrid_with_graph".to_string());
    }
    let (fulltext_hits, vector_hits) = fetch_branch_hits(
        fulltext_manager,
        vector_coordinator,
        space_id,
        request,
        query_text,
        query_vector,
    )
    .await?;
    request.execute(fulltext_hits, vector_hits)
}

/// Run both recall branches, then diffuse/fuse/decay through
/// [`fuse_hybrid_branches`] with caller-supplied storage sources.
///
/// `fetch_edges` / `property_of` are only consulted when the request
/// carries the corresponding optional branch; passing `None` for an
/// unused source is fine, omitting a required one is an error.
#[cfg(all(feature = "fulltext", feature = "vector"))]
pub async fn search_hybrid_with_graph(
    fulltext_manager: &linkrs_fulltext::manager::FulltextIndexManager,
    vector_coordinator: &linkrs_sync::vector_sync::VectorSyncCoordinator,
    space_id: u64,
    vid_type: &linkrs_core::DataType,
    request: &HybridFusionRequest,
    query_text: &str,
    query_vector: Vec<f32>,
    fetch_edges: Option<&(dyn Fn(&VertexId) -> Result<Vec<Edge>, String> + Send + Sync)>,
    property_of: Option<&(dyn Fn(&VertexId, &str) -> Option<Value> + Send + Sync)>,
) -> Result<Vec<SearchHit>, String> {
    request.validate()?;
    let (fulltext_hits, vector_hits) = fetch_branch_hits(
        fulltext_manager,
        vector_coordinator,
        space_id,
        request,
        query_text,
        query_vector,
    )
    .await?;
    fuse_hybrid_branches(
        request,
        vid_type,
        fulltext_hits,
        vector_hits,
        fetch_edges,
        property_of,
    )
}

#[cfg(all(feature = "fulltext", feature = "vector"))]
async fn fetch_branch_hits(
    fulltext_manager: &linkrs_fulltext::manager::FulltextIndexManager,
    vector_coordinator: &linkrs_sync::vector_sync::VectorSyncCoordinator,
    space_id: u64,
    request: &HybridFusionRequest,
    query_text: &str,
    query_vector: Vec<f32>,
) -> Result<(Vec<SearchHit>, Vec<SearchHit>), String> {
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

    Ok((fulltext_hits, vector_hits))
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

    fn vid(id: i64) -> VertexId {
        VertexId::try_from_int64(id).expect("valid vertex id")
    }

    #[test]
    fn derive_graph_seeds_use_rank_weights_and_skip_edge_docs() {
        let fulltext = vec![
            SearchHit::new(vid(1).to_string(), 30.0),
            SearchHit::new(vid(2).to_string(), 20.0),
            SearchHit::new("1->2#knows#0", 10.0),
        ];
        let vector = vec![SearchHit::new(vid(2).to_string(), 0.9)];
        let seeds = derive_graph_seeds(&fulltext, &vector, &linkrs_core::DataType::BigInt, 20);
        assert_eq!(seeds.len(), 2);
        // Vertex 2 appears in both branches (rank 2 + rank 1) and must
        // outweigh vertex 1 (rank 1 only), regardless of raw scores.
        assert_eq!(seeds[0].0, vid(2));
        assert_eq!(seeds[1].0, vid(1));
        let capped = derive_graph_seeds(&fulltext, &vector, &linkrs_core::DataType::BigInt, 1);
        assert_eq!(capped.len(), 1);
    }

    #[test]
    fn execute_with_graph_fuses_expansion_and_falls_back_when_empty() {
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::default(),
            10,
            5,
            vec!["name".to_string()],
        )
        .with_graph(PprParams::default());
        let fulltext = vec![SearchHit::new(vid(1).to_string(), 3.0)];
        let vector = vec![SearchHit::new(format!("{}#Person#embedding", vid(1)), 0.9)];
        let mut graph_hit = SearchHit::new(vid(3).to_string(), 0.4);
        graph_hit.push_reason("graph(0.40) hop=2 via=knows->likes");
        let fused = request
            .execute_with_graph(fulltext.clone(), vector.clone(), vec![graph_hit])
            .expect("three-way fusion holds");
        let expanded = fused
            .iter()
            .find(|h| h.id == vid(3).to_string())
            .expect("expansion hit survives");
        assert!(expanded.reasons.iter().any(|r| r.contains("hop=2")));

        // Pure execute() must refuse a graph-carrying request rather
        // than silently dropping the branch.
        assert!(request.execute(fulltext.clone(), vector.clone()).is_err());

        let fallback = request
            .execute_with_graph(fulltext, vector, Vec::new())
            .expect("empty graph branch degrades to two-way");
        assert!(fallback.iter().all(|h| h.id == vid(1).to_string()));
    }

    #[test]
    fn fuse_hybrid_branches_diffuses_seeded_graph() {
        use std::collections::HashMap;
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::default(),
            10,
            5,
            vec!["name".to_string()],
        )
        .with_graph(PprParams::default());
        let edges = vec![
            Edge::new(vid(1), vid(2), "knows".to_string(), 0, HashMap::new()),
            Edge::new(vid(2), vid(3), "likes".to_string(), 0, HashMap::new()),
        ];
        let fetch = |v: &VertexId| {
            Ok(edges
                .iter()
                .filter(|e| &e.src == v || &e.dst == v)
                .cloned()
                .collect::<Vec<_>>())
        };
        let fulltext = vec![SearchHit::new(vid(1).to_string(), 3.0)];
        let fused = fuse_hybrid_branches(
            &request,
            &linkrs_core::DataType::BigInt,
            fulltext,
            Vec::new(),
            Some(&fetch),
            None,
        )
        .expect("graph fusion holds");
        // Seed 1 comes from the keyword branch; vertices 2 and 3 are
        // pure expansion hits and must carry graph reasons.
        for expanded_id in [2, 3] {
            let hit = fused
                .iter()
                .find(|h| h.id == vid(expanded_id).to_string())
                .expect("expansion hit present");
            assert!(
                hit.reasons.iter().any(|r| r.starts_with("graph(")),
                "{hit:?}"
            );
        }
    }

    #[test]
    fn freshness_decay_reorders_and_marks_stale() {
        let params = FreshnessParams::default();
        let now = 1000;
        let mut hits = vec![
            SearchHit::new(vid(1).to_string(), 10.0),
            SearchHit::new(vid(2).to_string(), 9.0),
            SearchHit::new(vid(3).to_string(), 8.0),
        ];
        let verified = |v: &VertexId| -> Option<i64> {
            match v.to_string().as_str() {
                "1" => Some(now - 90),
                "2" => Some(now),
                _ => None,
            }
        };
        apply_freshness(
            &mut hits,
            &params,
            &linkrs_core::DataType::BigInt,
            now,
            &verified,
        );
        // 90 days at half-life 90 with floor 0.75 decays vertex 1 to
        // 8.75, below undecayed vertex 2; vertex 3 has no stamp and
        // keeps its score with no stale note.
        assert_eq!(hits[0].id, vid(2).to_string());
        let stale = hits
            .iter()
            .find(|h| h.id == vid(1).to_string())
            .expect("hit 1");
        assert!((stale.score - 8.75).abs() < 1e-5);
        assert!(stale.reasons.iter().any(|r| r.starts_with("stale:")));
        let unstamped = hits
            .iter()
            .find(|h| h.id == vid(3).to_string())
            .expect("hit 3");
        assert!((unstamped.score - 8.0).abs() < 1e-6);
        assert!(unstamped.reasons.is_empty());
        assert!(params.validate().is_ok());
        assert!(FreshnessParams {
            floor: 1.5,
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn current_days_matches_value_to_days_scale() {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let parsed = value_to_days(&Value::string(today)).expect("date parses");
        let diff = (parsed - current_days()).abs();
        assert!(
            diff <= 1,
            "epoch mismatch: parsed={parsed} current={}",
            current_days()
        );
    }

    #[test]
    fn value_to_days_parses_date_shapes() {
        let date = linkrs_core::value::DateValue {
            year: 2026,
            month: 1,
            day: 15,
        };
        let expected_days = date.to_days();
        assert_eq!(value_to_days(&Value::Date(date)), Some(expected_days));
        assert_eq!(
            value_to_days(&Value::string("2026-01-15")),
            Some(expected_days)
        );
        assert_eq!(
            value_to_days(&Value::string("2026-01-15T10:00:00Z")),
            Some(expected_days)
        );
        assert_eq!(value_to_days(&Value::string("2026-13-15")), None);
        assert_eq!(value_to_days(&Value::BigInt(42)), None);
    }

    #[test]
    fn graph_seeds_respect_per_branch_limit() {
        use std::collections::HashMap;
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Weighted {
                alpha: 0.5,
                normalize: NormalizeStrategy::None,
            },
            1,
            1,
            vec!["name".to_string()],
        )
        .with_graph(PprParams {
            max_hops: 1,
            ..Default::default()
        });
        // Component 1 splits mass between 2 and 5; component 3 reaches 4
        // directly. If vertex 3 leaks into the seeds from beyond the
        // recall depth, vertex 4 outranks the component-1 expansion.
        let edges = vec![
            Edge::new(vid(1), vid(2), "knows".to_string(), 0, HashMap::new()),
            Edge::new(vid(1), vid(5), "knows".to_string(), 0, HashMap::new()),
            Edge::new(vid(3), vid(4), "knows".to_string(), 0, HashMap::new()),
        ];
        let fetch = |v: &VertexId| {
            Ok(edges
                .iter()
                .filter(|e| &e.src == v || &e.dst == v)
                .cloned()
                .collect::<Vec<_>>())
        };
        // The trailing entries sit beyond per_branch_limit=1; duplicate
        // entries make vertex 3 heavier than vertex 1 if they are used.
        let fulltext = vec![
            SearchHit::new(vid(1).to_string(), 0.1),
            SearchHit::new(vid(3).to_string(), 0.1),
            SearchHit::new(vid(3).to_string(), 0.1),
        ];
        let fused = fuse_hybrid_branches(
            &request,
            &linkrs_core::DataType::BigInt,
            fulltext,
            Vec::new(),
            Some(&fetch),
            None,
        )
        .expect("graph fusion holds");
        assert_eq!(fused.len(), 1);
        // Component-1 expansion: 2 and 5 tie on mass and vertex-id order
        // selects 2 as the single truncated graph hit.
        assert_eq!(fused[0].id, vid(2).to_string());
    }

    #[test]
    fn weighted_three_way_preserves_vector_alpha_and_splits_rest() {
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Weighted {
                alpha: 0.5,
                normalize: NormalizeStrategy::None,
            },
            10,
            5,
            vec!["name".to_string()],
        )
        .with_graph(PprParams::default());
        let fulltext = vec![SearchHit::new("fulltext-only", 2.0)];
        let vector = vec![SearchHit::new("vector-only#Person#embedding", 1.0)];
        let graph = vec![SearchHit::new("graph-only", 0.4)];
        let fused = request
            .execute_with_graph(fulltext, vector, graph)
            .expect("three-way fusion holds");
        let score_of = |id: &str| {
            fused
                .iter()
                .find(|hit| hit.id == id)
                .expect("fused hit present")
                .score
        };
        // alpha stays the vector weight; the remainder splits evenly
        // between fulltext and graph.
        assert!((score_of("vector-only") - 0.5).abs() < 1e-6);
        assert!((score_of("fulltext-only") - 0.5).abs() < 1e-6);
        assert!((score_of("graph-only") - 0.1).abs() < 1e-6);
    }

    #[test]
    fn freshness_overfetches_before_truncation() {
        let request = HybridFusionRequest::new(
            "Person",
            "embedding",
            FusionStrategy::Rrf { k: 60 },
            2,
            1,
            vec!["name".to_string()],
        )
        .with_freshness(FreshnessParams::default());
        let fulltext = vec![
            SearchHit::new(vid(1).to_string(), 10.0),
            SearchHit::new(vid(2).to_string(), 9.0),
        ];
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let property_of = |vertex: &VertexId, property: &str| -> Option<Value> {
            if property != "verified_at" {
                return None;
            }
            match vertex.to_string().as_str() {
                "1" => Some(Value::string("2000-01-01")),
                "2" => Some(Value::string(today.clone())),
                _ => None,
            }
        };
        let fused = fuse_hybrid_branches(
            &request,
            &linkrs_core::DataType::BigInt,
            fulltext,
            Vec::new(),
            None,
            Some(&property_of),
        )
        .expect("freshness fusion holds");
        // Without over-fetching, the stale top hit would be truncated in
        // before decay and the fresh runner-up could never surface.
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, vid(2).to_string());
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
