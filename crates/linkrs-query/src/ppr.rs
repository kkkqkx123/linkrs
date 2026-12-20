//! Personalized PageRank over a bounded subgraph.
//!
//! The caller supplies seed weights and an edge source; this module
//! materializes the subgraph reachable within `max_hops` of the seeds
//! exactly once (breadth-first, so every materialized vertex also knows
//! its minimum hop distance and one shortest predecessor chain), then
//! runs power iteration on the cached adjacency. Materializing once
//! keeps the storage reads proportional to the reachable subgraph
//! instead of re-reading edges on every iteration; the hop and vertex
//! budgets bound the worst case deterministically instead of relying
//! on wall-clock cutoffs.
//!
//! Score semantics: `r = restart * v + (1 - restart) * P^T r`, where
//! `v` is the normalized seed distribution and `P` is the row-normalized
//! transition matrix over the materialized adjacency. Dangling vertices
//! (no outgoing materialized edge) redistribute their mass through `v`,
//! exactly like the restart term, so total mass stays at 1. `hop` is the
//! breadth-first distance from the nearest seed and `path`/`via` are one
//! shortest predecessor chain — reporting fields only; they do not feed
//! back into the score (the restart probability already decays walk
//! contributions geometrically by length).

use linkrs_core::types::VertexId;
use linkrs_core::vertex_edge_path::Edge;
use linkrs_core::Value;
use std::collections::{HashMap, HashSet, VecDeque};

/// Tunables for one personalized PageRank run.
#[derive(Debug, Clone, PartialEq)]
pub struct PprParams {
    /// Restart probability in `(0, 1)`: mass that flows back to the seed
    /// distribution each iteration. Higher values localize results
    /// around the seeds.
    pub restart: f64,
    /// Maximum power iterations.
    pub max_iterations: usize,
    /// Stop when the L1 change between iterations drops below this.
    pub tolerance: f64,
    /// Breadth-first expansion bound: vertices further than this many
    /// hops from every seed are never materialized.
    pub max_hops: usize,
    /// Weight factor applied when traversing an edge against its
    /// direction, in `[0, 1]`. `0` excludes reverse traversal, `1`
    /// treats the graph as undirected.
    pub reverse_factor: f64,
    /// When set, only edges of these types participate.
    pub edge_types: Option<Vec<String>>,
    /// Per-edge-type weight multipliers; unlisted types use `1.0`. A
    /// type excluded by `edge_types` stays excluded regardless of its
    /// weight entry.
    pub edge_type_weights: HashMap<String, f64>,
    /// Optional edge property read as the base edge weight. A missing
    /// property counts as `1.0`; a present non-positive or non-finite
    /// value removes the edge (same rule as `pagerank`).
    pub weight_attribute: Option<String>,
    /// Hits scoring below this are dropped.
    pub min_score: f64,
    /// Maximum number of hits returned.
    pub limit: usize,
    /// Seed count cap used by fusion seed derivation; the builtin
    /// function passes explicit seeds and ignores this field.
    pub seed_limit: usize,
    /// Expansion budget: materialization stops registering new vertices
    /// once this many vertices are known.
    pub max_vertices: usize,
    /// Whether seeds appear in the output. Fusion sets this to `false`
    /// so the graph branch only contributes expansion results and seed
    /// evidence is not counted twice.
    pub include_seeds: bool,
}

impl Default for PprParams {
    fn default() -> Self {
        Self {
            restart: 0.15,
            max_iterations: 50,
            tolerance: 1e-6,
            max_hops: 3,
            reverse_factor: 1.0,
            edge_types: None,
            edge_type_weights: HashMap::new(),
            weight_attribute: None,
            min_score: 0.0,
            limit: 100,
            seed_limit: 20,
            max_vertices: 100_000,
            include_seeds: true,
        }
    }
}

impl PprParams {
    pub fn validate(&self) -> Result<(), String> {
        if !self.restart.is_finite() || self.restart <= 0.0 || self.restart >= 1.0 {
            return Err(format!(
                "ppr restart must be in (0, 1), got {}",
                self.restart
            ));
        }
        if !self.tolerance.is_finite() || self.tolerance <= 0.0 {
            return Err(format!(
                "ppr tolerance must be a positive finite number, got {}",
                self.tolerance
            ));
        }
        if !(1..=10_000).contains(&self.max_iterations) {
            return Err(format!(
                "ppr max_iterations must be in 1..=10000, got {}",
                self.max_iterations
            ));
        }
        if !(1..=32).contains(&self.max_hops) {
            return Err(format!(
                "ppr max_hops must be in 1..=32, got {}",
                self.max_hops
            ));
        }
        if !self.reverse_factor.is_finite() || !(0.0..=1.0).contains(&self.reverse_factor) {
            return Err(format!(
                "ppr reverse_factor must be in [0, 1], got {}",
                self.reverse_factor
            ));
        }
        if !self.min_score.is_finite() || self.min_score < 0.0 {
            return Err(format!(
                "ppr min_score must be a non-negative finite number, got {}",
                self.min_score
            ));
        }
        if self.limit == 0 {
            return Err("ppr limit must be > 0".to_string());
        }
        if self.seed_limit == 0 {
            return Err("ppr seed_limit must be > 0".to_string());
        }
        if self.max_vertices == 0 {
            return Err("ppr max_vertices must be > 0".to_string());
        }
        if let Some(types) = &self.edge_types {
            if types.iter().any(|t| t.is_empty()) {
                return Err("ppr edge_types entries must be non-empty".to_string());
            }
        }
        for (edge_type, weight) in &self.edge_type_weights {
            if edge_type.is_empty() {
                return Err("ppr edge_type_weights keys must be non-empty".to_string());
            }
            if !weight.is_finite() || *weight <= 0.0 {
                return Err(format!(
                    "ppr edge_type_weights['{edge_type}'] must be a positive finite number, got {weight}"
                ));
            }
        }
        if let Some(attribute) = &self.weight_attribute {
            if attribute.is_empty() {
                return Err("ppr weight_attribute must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

/// One personalized PageRank result row.
#[derive(Debug, Clone, PartialEq)]
pub struct PprHit {
    pub vertex: VertexId,
    pub score: f64,
    /// Breadth-first distance from the nearest seed (`0` for seeds).
    pub hop: usize,
    /// Vertex chain from the seed to this vertex along first-discovery
    /// predecessors; `path.len() == hop + 1`.
    pub path: Vec<VertexId>,
    /// Edge types along `path`; `via.len() == hop`.
    pub via: Vec<String>,
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::SmallInt(v) => Some(*v as f64),
        Value::Int(v) => Some(*v as f64),
        Value::BigInt(v) => Some(*v as f64),
        Value::Float(v) => Some(*v as f64),
        Value::Double(v) => Some(*v),
        _ => None,
    }
}

fn attribute_weight(edge: &Edge, attribute: Option<&str>) -> f64 {
    let Some(attribute) = attribute else {
        return 1.0;
    };
    match edge.get_property(attribute).and_then(numeric_value) {
        Some(weight) if weight.is_finite() && weight > 0.0 => weight,
        Some(_) => 0.0,
        None => 1.0,
    }
}

/// Run personalized PageRank from weighted seeds.
///
/// `incident_edges` returns every edge touching the given vertex (both
/// directions); direction is resolved here so callers share one storage
/// read shape. Duplicate seeds merge by summing weights, then the seed
/// distribution is normalized to sum 1. Expansion and iteration are
/// deterministic: neighbors are processed in vertex-id order.
pub fn run_ppr<F>(
    seeds: &[(VertexId, f64)],
    params: &PprParams,
    incident_edges: &F,
) -> Result<Vec<PprHit>, String>
where
    F: Fn(&VertexId) -> Result<Vec<Edge>, String> + ?Sized,
{
    params.validate()?;
    if seeds.is_empty() {
        return Err("ppr requires at least one seed vertex".to_string());
    }

    let mut seed_weight: HashMap<VertexId, f64> = HashMap::new();
    for (vid, weight) in seeds {
        if !weight.is_finite() || *weight <= 0.0 {
            return Err(format!(
                "ppr seed weight for {vid} must be a positive finite number, got {weight}"
            ));
        }
        *seed_weight.entry(vid.clone()).or_insert(0.0) += *weight;
    }
    if seed_weight.len() > params.max_vertices {
        return Err(format!(
            "ppr seed count {} exceeds max_vertices {}",
            seed_weight.len(),
            params.max_vertices
        ));
    }
    let total: f64 = seed_weight.values().sum();

    // Materialize the bounded subgraph breadth-first. Seeds are queued
    // in id order so discovery order (and therefore parent choice on
    // ties) is deterministic.
    let mut seed_ids: Vec<VertexId> = seed_weight.keys().cloned().collect();
    seed_ids.sort_by_key(|vid| vid.to_string());

    let mut nodes: Vec<VertexId> = Vec::new();
    let mut index_of: HashMap<VertexId, usize> = HashMap::new();
    let mut hop_of: Vec<usize> = Vec::new();
    let mut parent_of: Vec<Option<(usize, String)>> = Vec::new();
    let mut adjacency: Vec<Vec<(usize, f64)>> = Vec::new();
    let mut seed_vector: Vec<f64> = Vec::new();

    let mut queue: VecDeque<usize> = VecDeque::new();
    for vid in &seed_ids {
        let index = nodes.len();
        index_of.insert(vid.clone(), index);
        nodes.push(vid.clone());
        hop_of.push(0);
        parent_of.push(None);
        adjacency.push(Vec::new());
        seed_vector.push(seed_weight[vid] / total);
        queue.push_back(index);
    }

    let type_filter: Option<HashSet<String>> = params
        .edge_types
        .as_ref()
        .map(|types| types.iter().cloned().collect());

    while let Some(current) = queue.pop_front() {
        if hop_of[current] >= params.max_hops {
            continue;
        }
        let current_vid = nodes[current].clone();
        let mut transitions: Vec<(VertexId, f64, String)> = Vec::new();
        for edge in incident_edges(&current_vid)? {
            let (to, factor) = if edge.src == current_vid {
                (edge.dst.clone(), 1.0)
            } else if edge.dst == current_vid {
                (edge.src.clone(), params.reverse_factor)
            } else {
                continue;
            };
            if let Some(filter) = &type_filter {
                if !filter.contains(&edge.edge_type) {
                    continue;
                }
            }
            let type_weight = params
                .edge_type_weights
                .get(&edge.edge_type)
                .copied()
                .unwrap_or(1.0);
            let weight =
                type_weight * attribute_weight(&edge, params.weight_attribute.as_deref()) * factor;
            if weight <= 0.0 || !weight.is_finite() {
                continue;
            }
            transitions.push((to, weight, edge.edge_type));
        }
        transitions.sort_by(|a, b| {
            a.0.to_string()
                .cmp(&b.0.to_string())
                .then_with(|| a.2.cmp(&b.2))
        });

        for (to, weight, edge_type) in transitions {
            let to_index = match index_of.get(&to) {
                Some(&index) => index,
                None => {
                    if nodes.len() >= params.max_vertices {
                        continue;
                    }
                    let index = nodes.len();
                    index_of.insert(to.clone(), index);
                    nodes.push(to);
                    hop_of.push(hop_of[current] + 1);
                    parent_of.push(Some((current, edge_type.clone())));
                    adjacency.push(Vec::new());
                    seed_vector.push(0.0);
                    queue.push_back(index);
                    index
                }
            };
            adjacency[current].push((to_index, weight));
        }
    }

    let out_sum: Vec<f64> = adjacency
        .iter()
        .map(|edges| edges.iter().map(|&(_, weight)| weight).sum())
        .collect();

    let mut scores = seed_vector.clone();
    let follow = 1.0 - params.restart;
    for _ in 0..params.max_iterations {
        let dangling: f64 = (0..nodes.len())
            .filter(|&i| out_sum[i] <= 0.0)
            .map(|i| scores[i])
            .sum();
        let seed_share = params.restart + follow * dangling;
        let mut next: Vec<f64> = seed_vector.iter().map(|v| seed_share * v).collect();
        for i in 0..nodes.len() {
            if out_sum[i] <= 0.0 {
                continue;
            }
            let mass = follow * scores[i] / out_sum[i];
            for &(j, weight) in &adjacency[i] {
                next[j] += mass * weight;
            }
        }
        let diff: f64 = next.iter().zip(&scores).map(|(a, b)| (a - b).abs()).sum();
        scores = next;
        if diff < params.tolerance {
            break;
        }
    }

    let mut hits: Vec<PprHit> = Vec::new();
    for (index, vid) in nodes.iter().enumerate() {
        if !params.include_seeds && hop_of[index] == 0 {
            continue;
        }
        if scores[index] < params.min_score {
            continue;
        }
        let mut path: Vec<VertexId> = Vec::new();
        let mut via: Vec<String> = Vec::new();
        let mut cursor = index;
        loop {
            path.push(nodes[cursor].clone());
            match &parent_of[cursor] {
                Some((parent, edge_type)) => {
                    via.push(edge_type.clone());
                    cursor = *parent;
                }
                None => break,
            }
        }
        path.reverse();
        via.reverse();
        hits.push(PprHit {
            vertex: vid.clone(),
            score: scores[index],
            hop: hop_of[index],
            path,
            via,
        });
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.vertex.to_string().cmp(&b.vertex.to_string()))
    });
    hits.truncate(params.limit);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdHashMap;

    fn vid(id: i64) -> VertexId {
        VertexId::try_from_int64(id).expect("valid vertex id")
    }

    fn edge(src: i64, dst: i64, edge_type: &str) -> Edge {
        Edge::new(vid(src), vid(dst), edge_type.to_string(), 0, HashMap::new())
    }

    fn weighted_edge(src: i64, dst: i64, edge_type: &str, weight: f64) -> Edge {
        let mut props = HashMap::new();
        props.insert("weight".into(), Value::Double(weight));
        Edge::new(vid(src), vid(dst), edge_type.to_string(), 0, props)
    }

    fn source<'a>(edges: &'a [Edge]) -> impl Fn(&VertexId) -> Result<Vec<Edge>, String> + 'a {
        move |v: &VertexId| {
            Ok(edges
                .iter()
                .filter(|e| &e.src == v || &e.dst == v)
                .cloned()
                .collect())
        }
    }

    fn chain() -> Vec<Edge> {
        vec![edge(1, 2, "knows"), edge(2, 3, "likes")]
    }

    #[test]
    fn ppr_ranks_neighbors_by_walk_probability_with_path() {
        let edges = chain();
        let hits =
            run_ppr(&[(vid(1), 1.0)], &PprParams::default(), &source(&edges)).expect("ppr runs");
        let by_id: StdHashMap<i64, &PprHit> = hits
            .iter()
            .map(|h| (h.vertex.to_string().parse::<i64>().expect("numeric vid"), h))
            .collect();
        assert!(by_id[&2].score > by_id[&3].score);
        assert_eq!(by_id[&3].hop, 2);
        assert_eq!(by_id[&3].path, vec![vid(1), vid(2), vid(3)]);
        assert_eq!(
            by_id[&3].via,
            vec!["knows".to_string(), "likes".to_string()]
        );
        let total: f64 = hits.iter().map(|h| h.score).sum();
        assert!((total - 1.0).abs() < 1e-9, "mass conserved, got {total}");
    }

    #[test]
    fn ppr_excludes_seeds_when_disabled_for_fusion() {
        let edges = chain();
        let params = PprParams {
            include_seeds: false,
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert!(hits.iter().all(|h| h.vertex != vid(1)));
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn ppr_reverse_factor_zero_keeps_sink_mass_on_seed() {
        let edges = chain();
        let params = PprParams {
            reverse_factor: 0.0,
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(3), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].vertex, vid(3));
        assert!((hits[0].score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn ppr_edge_type_filter_limits_expansion() {
        let edges = chain();
        let params = PprParams {
            edge_types: Some(vec!["likes".to_string()]),
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].vertex, vid(1));
    }

    #[test]
    fn ppr_edge_type_weights_shift_neighbor_scores() {
        let edges = vec![edge(1, 2, "knows"), edge(1, 3, "likes")];
        let plain =
            run_ppr(&[(vid(1), 1.0)], &PprParams::default(), &source(&edges)).expect("ppr runs");
        let mut weights = HashMap::new();
        weights.insert("likes".to_string(), 9.0);
        let params = PprParams {
            edge_type_weights: weights,
            ..Default::default()
        };
        let boosted = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        let plain3 = plain.iter().find(|h| h.vertex == vid(3)).expect("hit 3");
        let boosted3 = boosted.iter().find(|h| h.vertex == vid(3)).expect("hit 3");
        assert!(boosted3.score > plain3.score);
    }

    #[test]
    fn ppr_weight_attribute_and_non_positive_removal() {
        let edges = vec![
            weighted_edge(1, 2, "knows", 3.0),
            weighted_edge(1, 3, "knows", 0.0),
            edge(1, 4, "knows"),
        ];
        let params = PprParams {
            weight_attribute: Some("weight".to_string()),
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert!(hits.iter().all(|h| h.vertex != vid(3)));
        let h2 = hits.iter().find(|h| h.vertex == vid(2)).expect("hit 2");
        let h4 = hits.iter().find(|h| h.vertex == vid(4)).expect("hit 4");
        assert!(h2.score > h4.score);
    }

    #[test]
    fn ppr_max_hops_bounds_materialization() {
        let edges = chain();
        let params = PprParams {
            max_hops: 1,
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert!(hits.iter().all(|h| h.hop <= 1));
        assert!(hits.iter().all(|h| h.vertex != vid(3)));
    }

    #[test]
    fn ppr_duplicate_seeds_merge_and_normalize() {
        let edges = chain();
        let hits = run_ppr(
            &[(vid(1), 2.0), (vid(1), 1.0), (vid(3), 1.0)],
            &PprParams::default(),
            &source(&edges),
        )
        .expect("ppr runs");
        let total: f64 = hits.iter().map(|h| h.score).sum();
        assert!((total - 1.0).abs() < 1e-9, "mass conserved, got {total}");
    }

    #[test]
    fn ppr_rejects_invalid_params_and_seeds() {
        let edges = chain();
        let bad_restart = PprParams {
            restart: 1.0,
            ..Default::default()
        };
        assert!(run_ppr(&[(vid(1), 1.0)], &bad_restart, &source(&edges)).is_err());
        assert!(run_ppr(&[], &PprParams::default(), &source(&edges)).is_err());
        assert!(run_ppr(&[(vid(1), 0.0)], &PprParams::default(), &source(&edges)).is_err());
    }

    #[test]
    fn ppr_max_vertices_bounds_output_and_run_is_deterministic() {
        let edges = vec![
            edge(1, 2, "knows"),
            edge(2, 3, "knows"),
            edge(3, 4, "knows"),
        ];
        let params = PprParams {
            max_vertices: 2,
            max_hops: 3,
            ..Default::default()
        };
        let first = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        let second = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);
        assert!(first
            .iter()
            .all(|h| h.vertex == vid(1) || h.vertex == vid(2)));
        let total: f64 = first.iter().map(|h| h.score).sum();
        assert!((total - 1.0).abs() < 1e-9, "mass conserved, got {total}");
    }

    #[test]
    fn ppr_min_score_and_limit_trim_output() {
        let edges = chain();
        let params = PprParams {
            min_score: 0.99,
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert!(hits.iter().all(|h| h.score >= 0.99));

        let params = PprParams {
            limit: 1,
            ..Default::default()
        };
        let hits = run_ppr(&[(vid(1), 1.0)], &params, &source(&edges)).expect("ppr runs");
        assert_eq!(hits.len(), 1);
    }
}
