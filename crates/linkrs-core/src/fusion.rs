//! Application-layer fusion for ranked search result lists.
//!
//! Search paths emit [`SearchHit`] rows independently. This module merges
//! those rows without touching planners or operators. Rank fusion needs no
//! score calibration; weighted fusion normalizes each input list before
//! combining, with the normalization strategy selectable per request.

use crate::types::search::SearchHit;
use std::collections::HashMap;

/// Score normalization applied to each branch before weighted fusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NormalizeStrategy {
    /// Min-max normalization into `0..=1`.
    #[default]
    MinMax,
    /// Reciprocal-rank log score `ln(1 + 1 / rank)`.
    RankLog,
    /// Per-list z-score: `(score - mean) / std_dev`.
    ZScore,
    /// Use raw scores unchanged.
    None,
}

/// Fuse ranked lists with reciprocal rank fusion.
///
/// Each hit contributes `1 / (k + rank)` per list it appears in, with
/// 1-based ranks. Output is sorted by fused score descending and truncated
/// to `limit` entries.
pub fn rrf_fuse(lists: &[Vec<SearchHit>], k: u32, limit: usize) -> Vec<SearchHit> {
    let shift = k as f32;
    // Track every contributing hit per id so highlight/payload/source can be
    // merged instead of silently dropping the non-base branch's data.
    let mut totals: HashMap<String, (f32, Vec<&SearchHit>)> = HashMap::new();
    for list in lists {
        for (position, hit) in list.iter().enumerate() {
            let rank = position as f32 + 1.0;
            let entry = totals
                .entry(hit.id.clone())
                .or_insert_with(|| (0.0, Vec::new()));
            entry.0 += 1.0 / (shift + rank);
            entry.1.push(hit);
        }
    }
    let mut fused: Vec<SearchHit> = totals
        .into_iter()
        .map(|(id, (score, hits))| merge_hits(&id, score, &hits))
        .collect();
    fused.sort_by(|a, b| b.score.total_cmp(&a.score));
    fused.truncate(limit);
    fused
}

/// Fuse one vector list with one fulltext list by weighted sum.
///
/// Each list is min-max normalized into `0..=1` before combining as
/// `alpha * vector + (1 - alpha) * fulltext`. Degenerate lists where all
/// scores are equal normalize to `1.0` so presence still counts.
pub fn weighted_fuse(
    vector: &[SearchHit],
    fulltext: &[SearchHit],
    alpha: f32,
    limit: usize,
) -> Vec<SearchHit> {
    weighted_fuse_with_normalize(vector, fulltext, alpha, NormalizeStrategy::MinMax, limit)
}

/// Weighted fusion with an explicit normalization strategy.
pub fn weighted_fuse_with_normalize(
    vector: &[SearchHit],
    fulltext: &[SearchHit],
    alpha: f32,
    normalize: NormalizeStrategy,
    limit: usize,
) -> Vec<SearchHit> {
    let weight = alpha.clamp(0.0, 1.0);
    // Vector is the first list so `weight` applies to it, matching the
    // historical `alpha * vector + (1 - alpha) * fulltext` contract.
    weighted_fuse_multi(
        &[vector.to_vec(), fulltext.to_vec()],
        &[weight, 1.0 - weight],
        normalize,
        limit,
    )
}

/// Fuse an arbitrary number of ranked lists by weighted sum.
///
/// Each list is normalized independently under `normalize`, then each hit
/// contributes `weights[list_index] * normalized_score`. Missing weights are
/// treated as zero. Duplicate ids accumulate scores across lists and merge
/// highlight, payload, source, and reason metadata.
pub fn weighted_fuse_multi(
    lists: &[Vec<SearchHit>],
    weights: &[f32],
    normalize: NormalizeStrategy,
    limit: usize,
) -> Vec<SearchHit> {
    if lists.is_empty() || limit == 0 {
        return Vec::new();
    }

    let normalized: Vec<HashMap<String, f32>> = lists
        .iter()
        .map(|list| normalize_list(list, normalize))
        .collect();

    let mut totals: HashMap<String, (f32, Vec<&SearchHit>)> = HashMap::new();
    for (list_index, list) in lists.iter().enumerate() {
        let weight = weights.get(list_index).copied().unwrap_or(0.0);
        for hit in list {
            let normalized_score = normalized[list_index].get(&hit.id).copied().unwrap_or(0.0);
            let entry = totals
                .entry(hit.id.clone())
                .or_insert_with(|| (0.0, Vec::new()));
            entry.0 += weight * normalized_score;
            entry.1.push(hit);
        }
    }

    let mut fused: Vec<SearchHit> = totals
        .into_iter()
        .map(|(id, (score, hits))| merge_hits(&id, score, &hits))
        .collect();
    fused.sort_by(|a, b| b.score.total_cmp(&a.score));
    fused.truncate(limit);
    fused
}

/// Merge highlight/payload/source/reason data from multiple contributing hits
/// into one fused row.
///
/// The first hit in `hits` is the base carrier (fulltext first in the hybrid
/// chain). Highlights, source, and any payload keys already present on the
/// base are preserved; payload keys present only on later hits (e.g.
/// vector-only fields) are added without overwriting existing values.
/// Reasons from every contributor are concatenated in order with duplicates
/// removed.
fn merge_hits(id: &str, score: f32, hits: &[&SearchHit]) -> SearchHit {
    let mut highlights = None;
    let mut payload: Option<HashMap<String, crate::Value>> = None;
    let mut source = None;
    let mut reasons: Vec<String> = Vec::new();
    for hit in hits {
        if highlights.is_none() {
            highlights = hit.highlights.clone();
        }
        if source.is_none() {
            source = hit.source.clone();
        }
        if let Some(hp) = &hit.payload {
            match payload.as_mut() {
                Some(p) => {
                    for (k, v) in hp {
                        p.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                None => {
                    payload = Some(hp.clone());
                }
            }
        }
        for reason in &hit.reasons {
            if !reasons.contains(reason) {
                reasons.push(reason.clone());
            }
        }
    }
    SearchHit {
        id: id.to_string(),
        score,
        highlights,
        payload,
        source,
        reasons,
    }
}

fn normalize(hits: &[SearchHit]) -> Vec<(String, f32)> {
    if hits.is_empty() {
        return Vec::new();
    }
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for hit in hits {
        if hit.score < min {
            min = hit.score;
        }
        if hit.score > max {
            max = hit.score;
        }
    }
    let span = max - min;
    hits.iter()
        .map(|hit| {
            let normalized = if span <= f32::EPSILON {
                1.0
            } else {
                (hit.score - min) / span
            };
            (hit.id.clone(), normalized)
        })
        .collect()
}

fn normalize_list(hits: &[SearchHit], strategy: NormalizeStrategy) -> HashMap<String, f32> {
    match strategy {
        NormalizeStrategy::MinMax => normalize(hits).into_iter().collect(),
        NormalizeStrategy::RankLog => {
            let mut map = HashMap::new();
            for (position, hit) in hits.iter().enumerate() {
                let rank = position as f32 + 1.0;
                let score = (1.0 + 1.0 / rank).ln();
                map.entry(hit.id.clone())
                    .and_modify(|existing: &mut f32| {
                        if score > *existing {
                            *existing = score;
                        }
                    })
                    .or_insert(score);
            }
            map
        }
        NormalizeStrategy::ZScore => {
            if hits.is_empty() {
                return HashMap::new();
            }
            let count = hits.len() as f32;
            let mean = hits.iter().map(|h| h.score).sum::<f32>() / count;
            let variance = hits
                .iter()
                .map(|h| {
                    let delta = h.score - mean;
                    delta * delta
                })
                .sum::<f32>()
                / count;
            let std_dev = variance.sqrt();
            hits.iter()
                .map(|hit| {
                    let normalized = if std_dev <= f32::EPSILON {
                        0.0
                    } else {
                        (hit.score - mean) / std_dev
                    };
                    (hit.id.clone(), normalized)
                })
                .collect()
        }
        NormalizeStrategy::None => hits.iter().map(|hit| (hit.id.clone(), hit.score)).collect(),
    }
}

/// Normalize a vector point ID to its vertex document key for fusion.
///
/// Vector points use `{vertex}#tag#field` with `%` escaped as `%25` and `#`
/// as `%23`. Fulltext vertex docs use the raw vertex display form, so callers
/// must map both lists through this helper before `rrf_fuse` or
/// `weighted_fuse`. Edge fulltext docs (`src->dst#ranking`) never match
/// vector points; they pass through unchanged for caller-side filtering.
pub fn normalize_vector_point_id(point_id: &str, tag: &str, field: &str) -> String {
    let suffix = format!("#{}#{}", tag, field);
    let encoded = point_id.strip_suffix(&suffix).unwrap_or(point_id);
    encoded.replace("%23", "#").replace("%25", "%")
}

/// Map one vector hit list to fusion keys, dropping hits that do not belong
/// to the requested index.
pub fn normalize_vector_hits(hits: &[SearchHit], tag: &str, field: &str) -> Vec<SearchHit> {
    let suffix = format!("#{}#{}", tag, field);
    hits.iter()
        .filter(|hit| hit.id.ends_with(&suffix))
        .map(|hit| {
            let normalized_id = normalize_vector_point_id(&hit.id, tag, field);
            SearchHit {
                id: normalized_id,
                ..hit.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str, score: f32) -> SearchHit {
        SearchHit::new(id, score)
    }

    #[test]
    fn rrf_prefers_hits_present_in_both_lists() {
        let vector = vec![hit("a", 0.9), hit("b", 0.5)];
        let fulltext = vec![hit("b", 2.0), hit("c", 1.0)];
        let fused = rrf_fuse(&[vector, fulltext], 60, 10);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].id, "b");
    }

    #[test]
    fn rrf_respects_limit() {
        let first = vec![hit("a", 1.0), hit("b", 0.5)];
        let fused = rrf_fuse(&[first], 60, 1);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "a");
    }

    #[test]
    fn weighted_fuse_blends_both_sources() {
        let vector = vec![hit("a", 1.0), hit("b", 0.0)];
        let fulltext = vec![hit("b", 5.0), hit("c", 1.0)];
        let fused = weighted_fuse(&vector, &fulltext, 0.3, 10);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].id, "b");
    }

    #[test]
    fn weighted_fuse_handles_degenerate_lists() {
        let vector = vec![hit("a", 2.0)];
        let fulltext = vec![hit("a", 7.0)];
        let fused = weighted_fuse(&vector, &fulltext, 0.5, 10);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "a");
        assert!((fused[0].score - 1.0).abs() < 1e-6);
    }

    #[test]
    fn weighted_fuse_rank_log_prefers_top_rank() {
        let vector = vec![hit("a", 0.9), hit("b", 0.8)];
        let fulltext = vec![hit("b", 3.0)];
        let fused =
            weighted_fuse_with_normalize(&vector, &fulltext, 1.0, NormalizeStrategy::RankLog, 10);
        assert_eq!(fused[0].id, "a");
        let a_score = fused.iter().find(|h| h.id == "a").expect("a").score;
        let b_score = fused.iter().find(|h| h.id == "b").expect("b").score;
        assert!(a_score > b_score);
    }

    #[test]
    fn weighted_fuse_zscore_handles_degenerate_list() {
        let vector = vec![hit("a", 1.0), hit("b", 1.0)];
        let fulltext = vec![hit("a", 1.0), hit("b", 2.0)];
        let fused =
            weighted_fuse_with_normalize(&vector, &fulltext, 0.5, NormalizeStrategy::ZScore, 10);
        assert_eq!(fused[0].id, "b");
    }

    #[test]
    fn weighted_fuse_none_preserves_raw_scores() {
        let vector = vec![hit("a", 10.0)];
        let fulltext = vec![hit("a", 2.0)];
        let fused =
            weighted_fuse_with_normalize(&vector, &fulltext, 0.5, NormalizeStrategy::None, 10);
        assert!((fused[0].score - 6.0).abs() < 1e-6);
    }

    #[test]
    fn fusion_merges_reasons_deduplicated() {
        let mut first = hit("a", 1.0);
        first.push_reason("keyword(0.90)");
        let mut second = hit("a", 0.8);
        second.push_reason("vector(0.80)");
        let mut duplicate = hit("b", 0.5);
        duplicate.push_reason("keyword(0.20)");
        let fused = rrf_fuse(&[vec![first, duplicate], vec![second]], 60, 10);
        let top = fused.iter().find(|h| h.id == "a").expect("hit present");
        assert_eq!(
            top.reasons,
            vec!["keyword(0.90)".to_string(), "vector(0.80)".to_string()]
        );
    }

    #[test]
    fn multi_list_weighted_fusion_mixes_three_branches() {
        let first = vec![hit("a", 0.9), hit("b", 0.1)];
        let second = vec![hit("b", 0.9), hit("c", 0.1)];
        let third = vec![hit("c", 0.9)];
        let fused = weighted_fuse_multi(
            &[first, second, third],
            &[0.4, 0.4, 0.2],
            NormalizeStrategy::MinMax,
            10,
        );
        assert_eq!(fused.len(), 3);
        assert!(fused.iter().any(|h| h.id == "c"));
    }

    #[test]
    fn vector_point_id_normalization_strips_suffix() {
        let normalized = normalize_vector_point_id("v1#Tag#bio", "Tag", "bio");
        assert_eq!(normalized, "v1");
        let escaped = normalize_vector_point_id("a%23b#Tag#bio", "Tag", "bio");
        assert_eq!(escaped, "a#b");
    }
    #[test]
    fn rrf_merges_payload_from_vector_into_fulltext_base() {
        use std::collections::HashMap;
        let mut vpayload = HashMap::new();
        vpayload.insert("embedding".to_string(), crate::Value::Float(0.9));
        let fulltext = vec![crate::types::search::SearchHit::new("doc-1", 3.0)
            .with_highlights(vec!["snippet".to_string()])];
        let vector =
            vec![crate::types::search::SearchHit::new("doc-1", 0.9).with_payload(vpayload)];
        // normalize outside? fusion normalizes internally via query crate; core rrf uses ids as-is
        let fused = rrf_fuse(&[fulltext, vector], 60, 10);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].id, "doc-1");
        assert_eq!(
            fused[0].highlights.as_ref().unwrap(),
            &vec!["snippet".to_string()]
        );
        assert!(fused[0].payload.as_ref().unwrap().contains_key("embedding"));
    }
}
