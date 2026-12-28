//! Profit-gate calibration: ledger decision vs measured speedup.
//!
//! Runs scan/union/edge shapes under three economic configs
//! (C0 gate-off, C1 2048/256/50, C2 8192/1024/50) and prints, per cell,
//! the planning ledger alongside the measured speedup. A cell where the
//! ledger says allow but the measured speedup is below 1.0 is a
//! calibration failure (CALIB-MISALLOW): the model is too optimistic for
//! that shape. C1 is already known to misallow Q1 at 4 workers; C2 has
//! only ever been evaluated as pure math until this bench.
//!
//! Plain-main bench (harness = false). Run with:
//!   cargo bench -p linkrs-query --bench profit_gate_calib_bench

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

const SPACE: &str = "pgc";
const TAG: &str = "Node";
const EDGE: &str = "Link";
const FULL_VERTEX_COUNT: u64 = 20_000;
const FULL_WORKERS: [usize; 4] = [1, 2, 4, 8];
const FULL_ITERATIONS: usize = 5;

#[path = "bench_group.rs"]
mod bench_group;

fn vertex_count() -> u64 {
    if bench_group::quick_mode() {
        10_000
    } else {
        FULL_VERTEX_COUNT
    }
}

fn iterations() -> usize {
    if bench_group::quick_mode() {
        3
    } else {
        FULL_ITERATIONS
    }
}

const Q1: &str = "MATCH (n:Node) WHERE n.value < 10000 RETURN count(n)";
const Q2: &str = "MATCH (n:Node) RETURN n.group_id, count(*)";
const E1: &str = "MATCH (a:Node) WHERE a.value < 10000 RETURN a.group_id \
                  UNION ALL \
                  MATCH (b:Node) WHERE b.value >= 10000 RETURN b.group_id";
const E2: &str = "LOOKUP ON EDGE Link YIELD Link.src";

struct EconConfig {
    name: &'static str,
    fixed: u64,
    per_part: u64,
    per_mille: u32,
    scan_fixed: u64,
}

fn configs() -> Vec<EconConfig> {
    if bench_group::quick_mode() {
        vec![
            EconConfig {
                name: "C0_zero",
                fixed: 0,
                per_part: 0,
                per_mille: 0,
                scan_fixed: 0,
            },
            EconConfig {
                name: "C1_2048_256_50",
                fixed: 2048,
                per_part: 256,
                per_mille: 50,
                scan_fixed: 2048,
            },
        ]
    } else {
        vec![
            EconConfig {
                name: "C0_zero",
                fixed: 0,
                per_part: 0,
                per_mille: 0,
                scan_fixed: 0,
            },
            EconConfig {
                name: "C1_2048_256_50",
                fixed: 2048,
                per_part: 256,
                per_mille: 50,
                scan_fixed: 2048,
            },
            EconConfig {
                name: "C2_8192_1024_50",
                fixed: 8192,
                per_part: 1024,
                per_mille: 50,
                scan_fixed: 8192,
            },
            EconConfig {
                name: "C3_scan16k",
                fixed: 2048,
                per_part: 256,
                per_mille: 50,
                scan_fixed: 16_000,
            },
        ]
    }
}

fn worker_list() -> Vec<usize> {
    if bench_group::quick_mode() {
        vec![1, 2]
    } else {
        FULL_WORKERS.to_vec()
    }
}

fn shape_list() -> Vec<(&'static str, &'static str)> {
    if bench_group::quick_mode() {
        vec![("Q1 scan+filter+agg", Q1)]
    } else {
        vec![
            ("Q1 scan+filter+agg", Q1),
            ("Q2 scan+groupby", Q2),
            ("E1 union multi-scan", E1),
            ("E2 edge scan", E2),
        ]
    }
}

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

    let mut start = 0usize;
    while start < vertex_count() as usize {
        let end = (start + 20_000).min(vertex_count() as usize);
        let vertices: Vec<Vertex> = (start..end)
            .map(|i| {
                Vertex::new(
                    VertexId::try_from_int64(i as i64).expect("valid vertex id"),
                    Tag::new(
                        TAG.to_string(),
                        vec![
                            ("value".into(), Value::BigInt(i as i64)),
                            ("group_id".into(), Value::BigInt((i % 20) as i64)),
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
        start = end;
    }

    let mut edges = Vec::with_capacity((vertex_count() * 3) as usize);
    for src in 0..vertex_count() as i64 {
        for k in 1..=3i64 {
            edges.push(Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64((src + k) % vertex_count() as i64)
                    .expect("valid vertex id"),
                edge_type: EDGE.to_string(),
                ranking: 0,
                props: Default::default(),
            });
        }
    }
    for chunk in edges.chunks(100_000) {
        storage
            .batch_insert_edges(SPACE, chunk.to_vec())
            .expect("batch insert edges");
    }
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
            min_rows_per_partition: (vertex_count() as usize / workers).max(1) as u64,
            max_partitions: workers,
            vertex_id_range: Some(0i64..vertex_count() as i64),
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

fn explain_table(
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
        if let Some(rest) = line.strip_prefix("Parallel Workers: requested=") {
            for token in rest.split(',') {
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

fn ledger_decision(ledger: &str) -> &'static str {
    if ledger.is_empty() {
        "row-gate"
    } else if ledger.contains("decision=allow") {
        "allow"
    } else if ledger.contains("decision=deny") {
        "deny"
    } else {
        "gate-off"
    }
}

fn main() {
    println!("== profit-gate calibration ==");
    println!("vertices={}, iterations={}", vertex_count(), iterations());
    let storage = setup_data();
    println!("data ready ({} vertices)", vertex_count());
    let space = space_info(&storage);
    let mut misallows = 0u32;
    let mut cells = 0u32;
    for (q_name, query) in shape_list() {
        for cfg in configs() {
            println!(
                "\n### {q_name} [{cfg_name}] fixed={} scan_fixed={} per_part={} per_mille={}",
                cfg.fixed,
                cfg.scan_fixed,
                cfg.per_part,
                cfg.per_mille,
                cfg_name = cfg.name
            );
            println!("workers | actual | T(1)/T(n) |  T(n) us | decision | ledger / fallback");
            let mut serial = 0u64;
            for workers in worker_list() {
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
                let (actual, fallback, ledger) = explain_table(&mut pipeline, query, &space);
                let decision = ledger_decision(&ledger);
                let speedup = serial as f64 / timing.max(1) as f64;
                cells += 1;
                let mut flag = String::new();
                if workers > 1 && decision == "allow" && speedup < 1.0 {
                    misallows += 1;
                    flag = " CALIB-MISALLOW".to_string();
                }
                let detail = if fallback.is_empty() {
                    ledger
                } else {
                    fallback
                };
                println!(
                    "{workers:>7} | {actual:>6} | {speedup:>9.2} | {timing:>8} | {decision:<8} | {detail}{flag}"
                );
            }
        }
    }
    println!("\n== verdict: {misallows} misallowed cells out of {cells} ==");
    if misallows > 0 {
        println!("CALIB-FAIL: ledger allows partitionings that measured slower than serial");
    } else {
        println!("CALIB-OK: no allow-but-slower cell in this matrix");
    }
}
