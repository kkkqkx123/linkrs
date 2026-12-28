//! Small-graph partition overhead: serial vs partitioned on tiny graphs.
//!
//! Builds a 1k-vertex x 3-edge graph and runs count/scan shapes under two
//! economic configs (C0 gate-off, C1 2048/256/50) with a row gate sized to
//! engage partitioning (min_rows=100, threshold 200). Cells where the
//! threshold-only config allows partitioning but measures slower than
//! serial are bypass candidates: they quantify the fragment-startup plus
//! exchange floor a dedicated small-graph bypass must beat.
//!
//! Plain-main bench (harness = false). Run with:
//!   cargo bench -p linkrs-query --bench small_graph_bench

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_metrics::StatsManager;
use linkrs_query::optimizer::{OptimizerEngine, PartitioningConfig};
use linkrs_query::pipeline::QueryPipelineManager;
use linkrs_storage::{GraphStorage, StorageReader, StorageSchemaOps, StorageWriter};
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Instant;

const SPACE: &str = "sg";
const TAG: &str = "Node";
const EDGE: &str = "Link";
const VERTEX_COUNT: u64 = 1_000;
const MIN_ROWS: u64 = 100;
const WORKERS: [usize; 3] = [1, 2, 4];

#[path = "bench_group.rs"]
mod bench_group;

fn iterations() -> usize {
    if bench_group::quick_mode() {
        3
    } else {
        5
    }
}

const S1: &str = "MATCH (n:Node) RETURN count(*)";
const S2: &str = "MATCH (a:Node)-[:Link]->(b:Node) WHERE a.value < 100 RETURN count(b)";
const S3: &str = "MATCH (n:Node) WHERE n.value < 100 RETURN count(n)";

struct EconConfig {
    name: &'static str,
    fixed: u64,
    per_part: u64,
    per_mille: u32,
    scan_fixed: u64,
}

const CONFIGS: [EconConfig; 3] = [
    EconConfig {
        name: "C0_zero",
        fixed: 0,
        per_part: 0,
        per_mille: 0,
        scan_fixed: 0,
    },
    EconConfig {
        name: "C0s_scan16k",
        fixed: 0,
        per_part: 0,
        per_mille: 0,
        scan_fixed: 16_000,
    },
    EconConfig {
        name: "C1_2048_256_50",
        fixed: 2048,
        per_part: 256,
        per_mille: 50,
        scan_fixed: 2048,
    },
];

fn setup_data() -> Arc<RwLock<GraphStorage>> {
    let mut storage = GraphStorage::new().expect("storage init");
    let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
    storage.create_space(&mut space).expect("create space");
    storage
        .create_tag(
            SPACE,
            &TagInfo::new(TAG.to_string()).with_properties(vec![
                PropertyDef::new("value".into(), DataType::BigInt),
                PropertyDef::new("group_id".into(), DataType::BigInt),
            ]),
        )
        .expect("create tag");
    storage
        .create_edge_type(
            SPACE,
            &EdgeTypeInfo::new(EDGE.to_string())
                .with_src_tag(TAG.to_string())
                .with_dst_tag(TAG.to_string()),
        )
        .expect("create edge type");

    let vertices: Vec<Vertex> = (0..VERTEX_COUNT as i64)
        .map(|i| {
            Vertex::new(
                VertexId::try_from_int64(i).expect("valid vertex id"),
                Tag::new(
                    TAG.to_string(),
                    vec![
                        ("value".into(), Value::BigInt(i)),
                        ("group_id".into(), Value::BigInt(i % 20)),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )
        })
        .collect();
    storage
        .batch_insert_vertices(SPACE, vertices)
        .expect("batch insert vertices");

    let mut edges = Vec::with_capacity((VERTEX_COUNT * 3) as usize);
    for src in 0..VERTEX_COUNT as i64 {
        for k in 1..=3i64 {
            edges.push(Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64((src + k) % VERTEX_COUNT as i64)
                    .expect("valid vertex id"),
                edge_type: EDGE.to_string(),
                ranking: 0,
                props: Default::default(),
            });
        }
    }
    storage
        .batch_insert_edges(SPACE, edges)
        .expect("batch insert edges");
    Arc::new(RwLock::new(storage))
}

fn build_pipeline(
    storage: &Arc<RwLock<GraphStorage>>,
    workers: usize,
    cfg: &EconConfig,
) -> QueryPipelineManager<GraphStorage> {
    let mut engine = OptimizerEngine::default();
    if workers > 1 {
        engine.set_partitioning_config(PartitioningConfig {
            enabled: true,
            min_rows_per_partition: MIN_ROWS,
            max_partitions: workers,
            vertex_id_range: Some(0i64..VERTEX_COUNT as i64),
            max_workers: workers,
            max_buffered_chunks: 10,
            fixed_overhead_rows: cfg.fixed,
            scan_fixed_overhead_rows: cfg.scan_fixed,
            per_partition_rows: cfg.per_part,
            exchange_row_per_mille: cfg.per_mille,
            allow_pure_count_chain: false,
            allow_global_aggregate: false,
            allow_ordered_parallel_expand: false,
            allow_parallel_count_frontier: false,
        });
    } else {
        engine.set_partitioning_config(PartitioningConfig {
            max_workers: 1,
            ..PartitioningConfig::default()
        });
    }
    let stats = Arc::new(StatsManager::new());
    let pipeline = QueryPipelineManager::with_optimizer(storage.clone(), stats, Arc::new(engine));
    pipeline
        .collect_statistics(SPACE, true)
        .expect("collect statistics");
    pipeline
}

fn space_info(storage: &Arc<RwLock<GraphStorage>>) -> SpaceInfo {
    let id = storage
        .read()
        .get_space_id(SPACE)
        .expect("resolve space id");
    let mut info = SpaceInfo::new(SPACE.to_string());
    info.space_id = id;
    info
}

fn run_query(
    pipeline: &mut QueryPipelineManager<GraphStorage>,
    query: &str,
    space: &SpaceInfo,
) -> Result<(), String> {
    pipeline
        .execute_query_with_space(query, Some(space.clone()))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn median_us(samples: &[u64]) -> u64 {
    let mut v = samples.to_vec();
    v.sort_unstable();
    v[v.len() / 2]
}

fn explain_decision(
    pipeline: &mut QueryPipelineManager<GraphStorage>,
    query: &str,
    space: &SpaceInfo,
) -> (usize, String, String) {
    let table = format!("EXPLAIN ANALYZE {query}");
    let Ok(linkrs_query::executor::base::ExecutionResult::DataSet { data, .. }) =
        pipeline.execute_query_with_space(&table, Some(space.clone()))
    else {
        return (0, String::new(), String::new());
    };
    let Some(row) = data.rows.first() else {
        return (0, String::new(), String::new());
    };
    let Some(Value::String(text)) = row.first() else {
        return (0, String::new(), String::new());
    };
    let mut actual = 0usize;
    let mut fallback = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.strip_prefix("Parallel Workers: requested=").is_some() {
            for token in line.split(',') {
                let token = token.trim();
                if let Some(v) = token.strip_prefix("actual=") {
                    actual = v
                        .split(|c: char| !c.is_ascii_digit())
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                }
            }
            if let Some(idx) = text.find("fallback_reason=\"") {
                let tail = &text[idx + "fallback_reason=\"".len()..];
                fallback = tail.split('"').next().unwrap_or("").to_string();
            }
        }
    }
    let mut ledger = String::new();
    if let Some(idx) = text.find("profit=[") {
        let tail = &text[idx..];
        if let Some(end) = tail.find(']') {
            ledger = tail[..=end].to_string();
        }
    }
    (actual, fallback, ledger)
}

fn main() {
    println!("== small-graph partition overhead ==");
    println!(
        "vertices={VERTEX_COUNT}, min_rows={MIN_ROWS}, iterations={}",
        iterations()
    );
    let storage = setup_data();
    let space = space_info(&storage);
    let mut bypass_candidates = 0u32;
    for (s_name, query) in [
        ("S1 pure count", S1),
        ("S2 anchored 1-hop", S2),
        ("S3 filtered count", S3),
    ] {
        for cfg in CONFIGS {
            println!("\n### {s_name} [{cfg_name}]", cfg_name = cfg.name);
            println!("workers | actual | T(1)/T(n) |  T(n) us | ledger / fallback");
            let mut serial = 0u64;
            for workers in WORKERS {
                let mut pipeline = build_pipeline(&storage, workers, &cfg);
                for _ in 0..3 {
                    run_query(&mut pipeline, query, &space).expect("warmup query");
                }
                let mut samples = Vec::with_capacity(iterations());
                for _ in 0..iterations() {
                    let start = Instant::now();
                    run_query(&mut pipeline, query, &space).expect("timed query");
                    samples.push(start.elapsed().as_micros() as u64);
                }
                let timing = median_us(&samples);
                if workers == 1 {
                    serial = timing.max(1);
                }
                let (actual, fallback, ledger) = explain_decision(&mut pipeline, query, &space);
                let speedup = serial as f64 / timing.max(1) as f64;
                let fell_back = !fallback.is_empty();
                let detail = if fell_back { fallback } else { ledger };
                let mut flag = String::new();
                if workers > 1 && !fell_back && speedup < 1.0 && cfg.fixed == 0 {
                    bypass_candidates += 1;
                    flag = " BYPASS-CANDIDATE".to_string();
                }
                println!(
                    "{workers:>7} | {actual:>6} | {speedup:>9.2} | {timing:>8} | {detail}{flag}"
                );
            }
        }
    }
    println!(
        "\n== verdict: {bypass_candidates} bypass candidates (C0 allows but measures slower) =="
    );
}
