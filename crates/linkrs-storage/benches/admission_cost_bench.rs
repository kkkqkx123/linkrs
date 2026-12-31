//! Write-admission check cost decomposition (in-memory store).
//!
//! The interval A/B in write_path_ab_bench attributes ~1.9ms per fresh
//! admission check on a small in-memory store, without saying which
//! part of the check costs it. This bench measures, on the same
//! in-memory setup:
//!
//! - `resource_snapshot` wall time (the public fresh snapshot: table
//!   walks plus version-chain walk plus index counters), and whether
//!   the snapshot sits over its soft/hard limits (which would engage
//!   the relief paths inside the check).
//! - Single-edge insert totals at admission intervals 1 / 8 / huge.
//!   The interval-1 minus interval-huge delta per statement is the
//!   true per-check cost on the write path; comparing it with the
//!   snapshot walk attributes the remainder to relief machinery or
//!   other fixed check work.
//!
//! In-memory on purpose: the persistent store's per-statement sync
//! (~30ms on /data) swamps the admission delta. Same setup shape as
//! write_path_ab_bench so the numbers are comparable with its matrix.
//!
//! Plain-main bench (harness = false). QUICK=1 runs the small size only.

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{GraphStorage, PropertyGraphConfig, StorageSchemaOps, StorageWriter};
use std::hint::black_box;
use std::time::Instant;

#[path = "bench_group.rs"]
mod bench_group;

const SPACE: &str = "bench";
const TAG: &str = "Node";
const EDGE: &str = "Link";
const INSERT_ROUNDS: usize = 200;

fn config_with_interval(interval: u64) -> PropertyGraphConfig {
    let mut cfg = PropertyGraphConfig::default();
    cfg.resources.write_admission_check_interval = interval;
    cfg.resources.memory_window_cache_statements = 0;
    cfg
}

fn setup_storage(cfg: PropertyGraphConfig, vertex_count: usize) -> GraphStorage {
    let mut storage = GraphStorage::new_with_config(cfg).expect("storage init");
    let mut space = SpaceInfo::new(SPACE.into()).with_vid_type(DataType::BigInt);
    storage
        .create_space(&mut space)
        .expect("space should be created");
    storage
        .create_tag(
            SPACE,
            &TagInfo::new(TAG.to_string()).with_properties(vec![PropertyDef::new(
                "value".to_string(),
                DataType::BigInt,
            )]),
        )
        .expect("tag should be created");
    storage
        .create_edge_type(
            SPACE,
            &EdgeTypeInfo::new(EDGE.to_string())
                .with_src_tag(TAG.to_string())
                .with_dst_tag(TAG.to_string()),
        )
        .expect("edge type should be created");
    for chunk in (0..vertex_count as i64).collect::<Vec<_>>().chunks(25_000) {
        let vertices: Vec<Vertex> = chunk
            .iter()
            .map(|&i| {
                Vertex::new(
                    VertexId::try_from_int64(i).expect("valid vertex id"),
                    Tag::new(
                        TAG.to_string(),
                        [("value".into(), Value::BigInt(i))].into_iter().collect(),
                    ),
                )
            })
            .collect();
        storage
            .batch_insert_vertices(SPACE, vertices)
            .expect("setup vertices");
    }
    // Resident edges so snapshot walks cover edge tables at scale.
    let edges: Vec<Edge> = (0..vertex_count as i64)
        .flat_map(|src| {
            [1_i64, 2].iter().map(move |k| Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64((src + k) % vertex_count as i64)
                    .expect("valid vertex id"),
                edge_type: EDGE.to_string(),
                ranking: 0,
                props: Default::default(),
            })
        })
        .collect();
    storage.batch_insert_edges(SPACE, edges).expect("setup edges");
    storage
}

fn median_us(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    if values.is_empty() {
        0
    } else {
        values[values.len() / 2]
    }
}

fn timed_inserts(storage: &mut GraphStorage, lo: i64, hi: i64) -> u64 {
    let span = hi - lo;
    let started = Instant::now();
    for i in 0..INSERT_ROUNDS as i64 {
        let src = lo + i % span;
        let mut dst = lo + (i * 7 + 1) % span;
        if dst == src {
            dst = lo + (i + 1) % span;
        }
        let edge = Edge {
            src: VertexId::try_from_int64(src).expect("valid vertex id"),
            dst: VertexId::try_from_int64(dst).expect("valid vertex id"),
            edge_type: EDGE.to_string(),
            ranking: 1_000_000 + i,
            props: Default::default(),
        };
        storage.insert_edge(SPACE, edge).expect("timed insert");
    }
    started.elapsed().as_micros() as u64
}

fn run_size(n: usize) {
    // Snapshot decomposition on a default-config store.
    let mut storage = setup_storage(PropertyGraphConfig::default(), n);
    let snapshot = storage.resource_snapshot();
    println!(
        "n={n} snapshot_total_bytes={} soft_limit={} hard_limit={} soft_exceeded={} hard_exceeded={}",
        snapshot.total_current_bytes,
        snapshot.budget.soft_limit_bytes,
        snapshot.budget.hard_limit_bytes,
        snapshot.soft_limit_exceeded(),
        snapshot.hard_limit_exceeded(),
    );
    let mut samples = Vec::new();
    for _ in 0..30 {
        let started = Instant::now();
        let snap = storage.resource_snapshot();
        black_box(snap.total_current_bytes);
        samples.push(started.elapsed().as_micros() as u64);
    }
    println!("n={n} snapshot_walk_us={}", median_us(samples));

    let every = timed_inserts(&mut storage, n as i64 - 1000, n as i64 - 500);
    println!("n={n} insert200_default_interval_us={every}");
    drop(storage);

    for (label, interval) in [("interval1", 1_u64), ("interval8", 8), ("intervalHuge", 1_000_000)] {
        let mut storage = setup_storage(config_with_interval(interval), n);
        let lo = if label == "interval1" {
            n as i64 - 1000
        } else {
            n as i64 - 500
        };
        let total = timed_inserts(&mut storage, lo, lo + 500);
        println!("n={n} insert200_{label}_us={total}");
        if label == "interval1" {
            black_box(total);
        }
    }
}

fn main() {
    let sizes: Vec<usize> = if bench_group::quick_mode() {
        vec![20_000]
    } else {
        vec![20_000, 200_000]
    };
    for n in sizes {
        run_size(n);
    }
}
