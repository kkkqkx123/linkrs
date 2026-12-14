//! Walk-count correctness across three hops.
//!
//! A three-hop count is planned as a fused two-step count expansion behind a
//! single-step hop. The fused operator carries the template of its last hop,
//! whose source variable is absent from the input layout, so the seed must
//! come from the input's destination column. Seeding from column zero instead
//! counts walks from the first hop's source and silently reports a different
//! number, and a count that stops at the first non-empty input chunk reports
//! only that chunk's walks. Both defects stay invisible on single-chunk,
//! single-hop shapes, so this test pins all three hop counts against a
//! brute-force enumeration of the same adjacency.

mod common;

use common::TestStorage;

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_metrics::StatsManager;
use linkrs_query::executor::base::ExecutionResult;
use linkrs_query::optimizer::OptimizerEngine;
use linkrs_query::pipeline::QueryPipelineManager;
use linkrs_query::storage::{GraphStorage, StorageSchemaOps, StorageWriter};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const SPACE: &str = "hop_count";
const TAG: &str = "Node";
const EDGE_TYPE: &str = "Link";
const VERTEX_COUNT: i64 = 300;

/// Deterministic three out-edges per vertex, never a self-loop.
fn out_neighbors(i: i64) -> [i64; 3] {
    let n = VERTEX_COUNT;
    let mut neighbors = [(i * 7 + 1) % n, (i * 13 + 3) % n, (i * 29 + 11) % n];
    for slot in neighbors.iter_mut() {
        if *slot == i {
            *slot = (*slot + 1) % n;
        }
    }
    neighbors
}

fn setup() -> (Arc<RwLock<GraphStorage>>, HashMap<i64, Vec<i64>>) {
    let storage = TestStorage::new().expect("storage init").storage();
    {
        let mut guard = storage.write();
        let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
        guard.create_space(&mut space).expect("create space");
        guard
            .create_tag(
                SPACE,
                &TagInfo::new(TAG.to_string()).with_properties(vec![PropertyDef::new(
                    "value".to_string(),
                    DataType::BigInt,
                )]),
            )
            .expect("create tag");
        guard
            .create_edge_type(
                SPACE,
                &EdgeTypeInfo::new(EDGE_TYPE.to_string())
                    .with_src_tag(TAG.to_string())
                    .with_dst_tag(TAG.to_string()),
            )
            .expect("create edge type");
    }
    let vertices: Vec<Vertex> = (0..VERTEX_COUNT)
        .map(|i| {
            Vertex::new(
                VertexId::try_from_int64(i).expect("vertex id"),
                Tag::new(
                    TAG.to_string(),
                    [("value".into(), Value::BigInt(i))].into_iter().collect(),
                ),
            )
        })
        .collect();
    storage
        .write()
        .batch_insert_vertices(SPACE, vertices)
        .expect("insert vertices");

    let mut adjacency: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    let mut edges: Vec<Edge> = Vec::new();
    for i in 0..VERTEX_COUNT {
        for dst in out_neighbors(i) {
            if seen.insert((i, dst)) {
                adjacency.entry(i).or_default().push(dst);
                edges.push(Edge {
                    src: VertexId::try_from_int64(i).expect("edge src"),
                    dst: VertexId::try_from_int64(dst).expect("edge dst"),
                    edge_type: EDGE_TYPE.to_string(),
                    ranking: 0,
                    props: HashMap::new(),
                });
            }
        }
    }
    storage
        .write()
        .batch_insert_edges(SPACE, edges)
        .expect("insert edges");
    (storage, adjacency)
}

fn pipeline(storage: &Arc<RwLock<GraphStorage>>) -> QueryPipelineManager<GraphStorage> {
    let mut pipeline = QueryPipelineManager::with_optimizer(
        storage.clone(),
        Arc::new(StatsManager::new()),
        Arc::new(OptimizerEngine::default()),
    );
    pipeline
        .collect_statistics(SPACE, true)
        .expect("collect statistics");
    pipeline
}

fn count(pipeline: &mut QueryPipelineManager<GraphStorage>, query: &str) -> i64 {
    let info = SpaceInfo::new(SPACE.to_string());
    match pipeline
        .execute_query_with_space(query, Some(info))
        .expect("query should succeed")
    {
        ExecutionResult::DataSet { data, .. } => match data.rows.as_slice() {
            [row] => match row.as_slice() {
                [Value::BigInt(n)] => *n,
                other => panic!("single count cell expected, got {other:?}"),
            },
            other => panic!("single row expected, got {other:?}"),
        },
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn walk_counts_match_brute_force_across_three_hops() {
    let (storage, adjacency) = setup();
    let degree = |vertex: i64| adjacency.get(&vertex).map(|n| n.len()).unwrap_or(0);

    // Brute force: one hop is the edge count, two hops sum the out-degree of
    // every reached neighbor, three hops repeat that over every two-hop walk.
    let (mut one, mut two, mut three) = (0i64, 0i64, 0i64);
    for edges in adjacency.values() {
        for &middle in edges {
            one += 1;
            for &last in adjacency.get(&middle).map(|v| v.as_slice()).unwrap_or(&[]) {
                two += 1;
                three += degree(last) as i64;
            }
        }
    }

    let mut pipeline = pipeline(&storage);
    let one_hop = count(
        &mut pipeline,
        "MATCH (a:Node)-[:Link]->(b:Node) RETURN count(b)",
    );
    let two_hop = count(
        &mut pipeline,
        "MATCH (a:Node)-[:Link]->(b:Node)-[:Link]->(c:Node) RETURN count(c)",
    );
    let three_hop = count(
        &mut pipeline,
        "MATCH (a:Node)-[:Link]->(b:Node)-[:Link]->(c:Node)-[:Link]->(d:Node) RETURN count(d)",
    );
    assert_eq!(one_hop, one, "1-hop walk count mismatch");
    assert_eq!(two_hop, two, "2-hop walk count mismatch");
    assert_eq!(three_hop, three, "3-hop walk count mismatch");
}
