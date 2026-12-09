//! Write-path admission/window A/B in the release profile.
//!
//! Measures dense single-edge inserts under six resource-switch configs
//! (interval x window) with criterion timing. The debug-probe predecessor
//! showed admission decimation dominating (+42%) and the memory window
//! negligible (+1~3%); this bench re-tests the same matrix in release,
//! where fsync/execution shares differ. A config graduates to a default
//! change only past the 2% bar.
//!
//! Run with:
//!   cargo bench -p linkrs-storage --bench write_path_ab_bench

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{GraphStorage, PropertyGraphConfig, StorageSchemaOps, StorageWriter};
use std::collections::HashMap;

#[path = "bench_group.rs"]
mod bench_group;
use bench_group::{create_benchmark_group, quick_mode};

const SAMPLE_SIZE: usize = 30;

fn setup_storage(
    interval: u64,
    window: u64,
    vertex_count: u64,
) -> (GraphStorage, Vec<Edge>) {
    let mut cfg = PropertyGraphConfig::default();
    cfg.resources.write_admission_check_interval = interval;
    cfg.resources.memory_window_cache_statements = window;
    let mut storage = GraphStorage::new_with_config(cfg).expect("storage init");
    let mut space = SpaceInfo::new("bench".into()).with_vid_type(DataType::BigInt);
    storage
        .create_space(&mut space)
        .expect("space should be created");
    storage
        .create_tag(
            "bench",
            &TagInfo::new("Node".to_string()).with_properties(vec![PropertyDef::new(
                "value".to_string(),
                DataType::BigInt,
            )]),
        )
        .expect("tag should be created");
    storage
        .create_edge_type(
            "bench",
            &EdgeTypeInfo::new("Link".to_string())
                .with_src_tag("Node".to_string())
                .with_dst_tag("Node".to_string()),
        )
        .expect("edge type should be created");
    let vertices: Vec<Vertex> = (0..vertex_count as i64)
        .map(|id| {
            Vertex::new(
                VertexId::try_from_int64(id).expect("valid vertex id"),
                Tag::new(
                    "Node".to_string(),
                    [("value".into(), Value::BigInt(id))].into_iter().collect(),
                ),
            )
        })
        .collect();
    storage
        .batch_insert_vertices("bench", vertices)
        .expect("vertex insert");
    let edges: Vec<Edge> = (0..vertex_count as i64)
        .flat_map(|src| {
            (1..=edges_per_vertex() as i64).map(move |k| Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64((src + k) % vertex_count as i64)
                    .expect("valid vertex id"),
                edge_type: "Link".to_string(),
                ranking: 0,
                props: HashMap::new(),
            })
        })
        .collect();
    (storage, edges)
}

fn vertex_count() -> u64 {
    if quick_mode() {
        200
    } else {
        1_000
    }
}

fn edges_per_vertex() -> usize {
    if quick_mode() {
        50
    } else {
        100
    }
}

fn bench_write_path_ab(c: &mut Criterion) {
    let mut group = create_benchmark_group(c, "write_path_admission_window_ab", SAMPLE_SIZE);
    let total = vertex_count() * edges_per_vertex() as u64;
    group.throughput(Throughput::Elements(total));
    for (label, interval, window) in [
        ("i1_w0", 1u64, 0u64),
        ("i8_w0", 8, 0),
        ("i16_w0", 16, 0),
        ("i1_w8", 1, 8),
        ("i1_w16", 1, 16),
        ("i8_w8", 8, 8),
    ] {
        group.bench_function(BenchmarkId::new(label, vertex_count()), |b| {
            b.iter_batched(
                || setup_storage(interval, window, vertex_count()),
                |(mut storage, edges)| {
                    for e in edges {
                        black_box(storage.insert_edge("bench", e).expect("edge insert"));
                    }
                },
                criterion::BatchSize::NumIterations(1),
            )
        });
    }
    group.finish();
}

criterion_group!(benches, bench_write_path_ab);
criterion_main!(benches);
