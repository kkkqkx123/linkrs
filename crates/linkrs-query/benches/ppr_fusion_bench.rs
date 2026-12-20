//! PPR kernel, three-way hybrid fusion, and freshness decay benchmarks.
//!
//! Measures the query-side building blocks of the graph-diffusion recall
//! path without touching storage or index backends:
//!   - `run_ppr` on a synthetic uniform-degree graph for 1/2/3 hops;
//!   - rank-weighted seed derivation from two recall lists;
//!   - three-way RRF and weighted fusion through the validated contract;
//!   - read-time freshness decay and re-sort over a hit list;
//!   - the full in-memory post-retrieval pipeline (seeds + PPR + fusion +
//!     freshness over-fetch).
//!
//! Plain-main bench (harness = false). Run with:
//!   cargo bench -p linkrs-query --bench ppr_fusion_bench
//!   QUICK=1 cargo bench -p linkrs-query --bench ppr_fusion_bench

use linkrs_core::types::search::SearchHit;
use linkrs_core::types::VertexId;
use linkrs_core::vertex_edge_path::Edge;
use linkrs_core::{DataType, Value};
use linkrs_query::fusion::{
    apply_freshness, current_days, derive_graph_seeds, fuse_hybrid_branches, FreshnessParams,
    FusionStrategy, HybridFusionRequest, NormalizeStrategy,
};
use linkrs_query::ppr::{run_ppr, PprParams};
use std::collections::HashMap;
use std::time::Instant;

#[path = "bench_group.rs"]
mod bench_group;

#[path = "results_report.rs"]
mod report;

const TAG: &str = "Person";
const FIELD: &str = "embedding";

fn graph_vertices() -> usize {
    if bench_group::quick_mode() {
        1_000
    } else {
        10_000
    }
}

fn iterations() -> usize {
    if bench_group::quick_mode() {
        2
    } else {
        5
    }
}

fn list_len() -> usize {
    if bench_group::quick_mode() {
        20
    } else {
        50
    }
}

fn freshness_hits() -> usize {
    if bench_group::quick_mode() {
        500
    } else {
        5_000
    }
}

fn vid(id: i64) -> VertexId {
    VertexId::try_from_int64(id).expect("valid vertex id")
}

fn measure<F: FnMut()>(iterations: usize, mut f: F) -> Vec<u64> {
    // One warm-up call keeps first-touch allocation out of the samples.
    f();
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        f();
        samples.push(start.elapsed().as_micros() as u64);
    }
    samples
}

fn median_us(samples: &[u64]) -> u64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

struct Graph {
    vertices: usize,
    incident: Vec<Vec<Edge>>,
}

impl Graph {
    fn build(vertices: usize, degree: usize) -> Self {
        let mut incident = vec![Vec::new(); vertices];
        for src in 0..vertices {
            for offset in 1..=degree {
                let dst = (src + offset) % vertices;
                let edge_type = if offset % 2 == 0 { "likes" } else { "knows" };
                let edge = Edge::new(
                    vid(src as i64),
                    vid(dst as i64),
                    edge_type.to_string(),
                    0,
                    HashMap::new(),
                );
                incident[src].push(edge.clone());
                incident[dst].push(edge);
            }
        }
        Self { vertices, incident }
    }

    fn edges_of(&self, vertex: &VertexId) -> Result<Vec<Edge>, String> {
        let index = vertex
            .as_int64()
            .ok_or_else(|| format!("non-integer vertex id {vertex}"))? as usize;
        self.incident
            .get(index)
            .cloned()
            .ok_or_else(|| format!("vertex {vertex} out of range"))
    }
}

fn build_branches(len: usize) -> (Vec<SearchHit>, Vec<SearchHit>, Vec<SearchHit>) {
    let fulltext = (0..len)
        .map(|i| SearchHit::new(vid(i as i64).to_string(), 40.0 - i as f32 * 0.5))
        .collect();
    let vector = (0..len)
        .map(|i| {
            let vertex = vid(((i * 7) % len) as i64);
            SearchHit::new(format!("{vertex}#{TAG}#{FIELD}"), 0.99 - i as f32 * 0.01)
        })
        .collect();
    let graph = (0..len)
        .map(|i| {
            let vertex = vid(((i + 3) % len) as i64);
            let mut hit = SearchHit::new(vertex.to_string(), 0.5 - i as f32 * 0.005);
            hit.push_reason(format!("graph(0.50) hop=1 via=knows"));
            hit
        })
        .collect();
    (fulltext, vector, graph)
}

fn main() {
    let mut lines: Vec<String> = Vec::new();
    let mut record = |name: &str, note: &str, samples: &[u64]| {
        let median = median_us(samples);
        let line = format!(
            "{name:30} median={median:>8} us  ({} samples) {note}",
            samples.len()
        );
        println!("{line}");
        lines.push(line);
    };

    println!("== PPR / three-way fusion / freshness benchmark ==");
    println!(
        "quick={}, iterations={}, graph_vertices={}, fusion_lists={}, freshness_hits={}",
        bench_group::quick_mode(),
        iterations(),
        graph_vertices(),
        list_len(),
        freshness_hits()
    );

    let graph = Graph::build(graph_vertices(), 4);
    let fetch = |v: &VertexId| graph.edges_of(v);
    let seeds = vec![(vid(0), 1.0), (vid(17), 1.0)];

    for hops in [1usize, 2, 3] {
        let params = PprParams {
            max_hops: hops,
            limit: list_len(),
            ..Default::default()
        };
        let hit_count = run_ppr(&seeds, &params, &fetch).expect("ppr runs").len();
        let samples = measure(iterations(), || {
            let hits = run_ppr(&seeds, &params, &fetch).expect("ppr runs");
            std::hint::black_box(hits.len());
        });
        record(
            &format!("ppr_{hops}hop"),
            &format!("hits={hit_count} restart=0.15"),
            &samples,
        );
    }

    let (fulltext, vector, graph_hits) = build_branches(list_len());
    let vector_normalized: Vec<SearchHit> = vector
        .iter()
        .map(|hit| SearchHit {
            id: hit
                .id
                .trim_end_matches(&format!("#{TAG}#{FIELD}"))
                .to_string(),
            ..hit.clone()
        })
        .collect();
    let seed_samples = measure(iterations(), || {
        let seeds =
            derive_graph_seeds(&fulltext, &vector_normalized, &DataType::BigInt, list_len());
        std::hint::black_box(seeds.len());
    });
    record(
        "seed_derivation",
        &format!("fulltext={} vector={}", fulltext.len(), vector.len()),
        &seed_samples,
    );

    for (name, strategy) in [
        ("fusion_3way_rrf", FusionStrategy::Rrf { k: 60 }),
        (
            "fusion_3way_weighted_minmax",
            FusionStrategy::Weighted {
                alpha: 0.5,
                normalize: NormalizeStrategy::MinMax,
            },
        ),
    ] {
        let request = HybridFusionRequest::new(
            TAG,
            FIELD,
            strategy,
            list_len(),
            list_len(),
            vec!["*".to_string()],
        );
        let fused_count = request
            .execute_with_graph(fulltext.clone(), vector.clone(), graph_hits.clone())
            .expect("fusion holds")
            .len();
        let samples = measure(iterations(), || {
            let fused = request
                .execute_with_graph(fulltext.clone(), vector.clone(), graph_hits.clone())
                .expect("fusion holds");
            std::hint::black_box(fused.len());
        });
        record(name, &format!("hits={fused_count}"), &samples);
    }

    let now_days = current_days();
    let base_hits: Vec<SearchHit> = (0..freshness_hits())
        .map(|i| SearchHit::new(vid(i as i64).to_string(), (freshness_hits() - i) as f32))
        .collect();
    let dated = |v: &VertexId| -> Option<i64> {
        let id = v.as_int64()?;
        if id % 5 == 0 {
            None
        } else if id % 2 == 0 {
            Some(now_days - 120)
        } else {
            Some(now_days - 5)
        }
    };
    let freshness = FreshnessParams::default();
    let freshness_samples = measure(iterations(), || {
        let mut hits = base_hits.clone();
        apply_freshness(&mut hits, &freshness, &DataType::BigInt, now_days, &dated);
        std::hint::black_box(hits.len());
    });
    record(
        "freshness_decay_sort",
        &format!("hits={}", freshness_hits()),
        &freshness_samples,
    );

    let pipeline = HybridFusionRequest::new(
        TAG,
        FIELD,
        FusionStrategy::Weighted {
            alpha: 0.5,
            normalize: NormalizeStrategy::MinMax,
        },
        list_len(),
        list_len() / 2,
        vec!["*".to_string()],
    )
    .with_graph(PprParams {
        max_hops: 2,
        limit: list_len(),
        ..Default::default()
    })
    .with_freshness(FreshnessParams::default());
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let property_of = |v: &VertexId, property: &str| -> Option<Value> {
        if property != "verified_at" {
            return None;
        }
        let id = v.as_int64()?;
        if id % 2 == 0 {
            Some(Value::string(today.clone()))
        } else {
            Some(Value::string("2000-01-01"))
        }
    };
    let pipeline_fulltext: Vec<SearchHit> = (0..list_len())
        .map(|i| {
            let vertex = vid(((i * 3) % graph.vertices) as i64);
            SearchHit::new(vertex.to_string(), 20.0 - i as f32 * 0.1)
        })
        .collect();
    let pipeline_vector: Vec<SearchHit> = (0..list_len())
        .map(|i| {
            let vertex = vid(((i * 5 + 1) % graph.vertices) as i64);
            SearchHit::new(format!("{vertex}#{TAG}#{FIELD}"), 0.99 - i as f32 * 0.01)
        })
        .collect();
    let pipeline_samples = measure(iterations(), || {
        let fused = fuse_hybrid_branches(
            &pipeline,
            &DataType::BigInt,
            pipeline_fulltext.clone(),
            pipeline_vector.clone(),
            Some(&fetch),
            Some(&property_of),
        )
        .expect("post-retrieval pipeline holds");
        std::hint::black_box(fused.len());
    });
    record(
        "post_retrieval_pipeline",
        "graph=2hop+freshness",
        &pipeline_samples,
    );

    let report_text = format!("{}\n", lines.join("\n"));
    let path = report::write_results_report("ppr_fusion_bench", "results.txt", &report_text);
    println!("results written to {}", path.display());
}
