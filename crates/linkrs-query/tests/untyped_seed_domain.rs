//! Seed-domain resolution for untyped edge schemas.
//!
//! Regression test for the olap_e2e Q1 failure: an unanchored two-hop count
//! over an edge type created without endpoint labels. The scan emits
//! identity (bare-id) rows; the expand hop must resolve seeds through the
//! plan-provided source label instead of erroring on the untyped schema.
//! Both serial and partitioned execution must agree with a brute-force
//! count computed from the inserted adjacency.

mod common;

use common::TestStorage;

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_metrics::StatsManager;
use linkrs_query::executor::base::ExecutionResult;
use linkrs_query::optimizer::{OptimizerEngine, PartitioningConfig};
use linkrs_query::pipeline::QueryPipelineManager;
use linkrs_query::storage::{GraphStorage, StorageSchemaOps, StorageWriter};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const SPACE: &str = "untyped_seed";
const TAG: &str = "Person";
const EDGE_TYPE: &str = "Knows";
const VERTEX_COUNT: i64 = 200;
/// Anchor vertex for the single-seed query; chosen with out-edges by construction.
const ANCHOR: i64 = 7;

/// Deterministic out-neighbors: two distinct targets per vertex, never a self-loop.
fn out_neighbors(i: i64) -> [i64; 2] {
    let n = VERTEX_COUNT;
    let mut first = (i * 7 + 1) % n;
    if first == i {
        first = (first + 1) % n;
    }
    let mut second = (i * 13 + 3) % n;
    if second == i || second == first {
        second = (second + 5) % n;
    }
    [first, second]
}

fn setup_storage() -> (Arc<RwLock<GraphStorage>>, HashMap<i64, Vec<i64>>) {
    let storage = TestStorage::new().expect("storage init").storage();
    {
        let mut guard = storage.write();
        let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
        guard.create_space(&mut space).expect("create space");
        guard
            .create_tag(
                SPACE,
                &TagInfo::new(TAG.to_string()).with_properties(vec![
                    PropertyDef::new("value".to_string(), DataType::BigInt),
                    PropertyDef::new("bucket".to_string(), DataType::Int),
                ]),
            )
            .expect("create tag");
        // Intentionally untyped: no endpoint labels, exactly like the bench schema.
        guard
            .create_edge_type(SPACE, &EdgeTypeInfo::new(EDGE_TYPE.to_string()))
            .expect("create edge type");
    }
    let vertices: Vec<Vertex> = (0..VERTEX_COUNT)
        .map(|i| {
            Vertex::new(
                VertexId::try_from_int64(i).expect("test vertex id"),
                Tag::new(
                    TAG.to_string(),
                    vec![
                        ("value".to_string(), Value::BigInt(i)),
                        ("bucket".to_string(), Value::Int((i % 8) as i32)),
                    ]
                    .into_iter()
                    .map(|(name, value)| (Arc::from(name.as_str()), value))
                    .collect(),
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

fn build_pipeline(
    storage: &Arc<RwLock<GraphStorage>>,
    workers: usize,
) -> QueryPipelineManager<GraphStorage> {
    let mut engine = OptimizerEngine::default();
    if workers > 1 {
        engine.set_partitioning_config(PartitioningConfig {
            enabled: true,
            min_rows_per_partition: 10,
            max_partitions: workers * 2,
            vertex_id_range: Some(0i64..VERTEX_COUNT),
            max_workers: workers,
            max_buffered_chunks: 10,
            fixed_overhead_rows: 0,
            scan_fixed_overhead_rows: 0,
            per_partition_rows: 0,
            exchange_row_per_mille: 0,
            allow_pure_count_chain: false,
            allow_global_aggregate: false,
            allow_ordered_parallel_expand: false,
            allow_parallel_count_frontier: true,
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

fn space_info() -> SpaceInfo {
    let mut info = SpaceInfo::new(SPACE.to_string());
    info.space_id = 1;
    info
}

fn query_count(pipeline: &mut QueryPipelineManager<GraphStorage>, query: &str) -> i64 {
    let space = space_info();
    match pipeline
        .execute_query_with_space(query, Some(space))
        .expect("query should succeed")
    {
        ExecutionResult::DataSet { data, .. } => match data.rows.as_slice() {
            [row] => match row.as_slice() {
                [Value::BigInt(n)] => *n,
                other => panic!("single count cell expected, got {other:?}"),
            },
            other => panic!("single count row expected, got {other:?}"),
        },
        // A bare count always yields exactly one row; anything else is a bug.
        other => panic!("unexpected result: {other:?}"),
    }
}

fn query_rows(pipeline: &mut QueryPipelineManager<GraphStorage>, query: &str) -> Vec<Vec<Value>> {
    let space = space_info();
    match pipeline
        .execute_query_with_space(query, Some(space))
        .expect("query should succeed")
    {
        ExecutionResult::DataSet { data, .. } => data.rows,
        other => panic!("unexpected result: {other:?}"),
    }
}

fn plan_string(pipeline: &mut QueryPipelineManager<GraphStorage>, query: &str) -> String {
    let space = space_info();
    match pipeline
        .execute_query_with_space(&format!("EXPLAIN ANALYZE {query}"), Some(space))
        .expect("explain should succeed")
    {
        ExecutionResult::DataSet { data, .. } => {
            assert_eq!(
                data.rows.len(),
                1,
                "EXPLAIN ANALYZE returns one plan string"
            );
            data.rows[0][0].to_string().unwrap_or_default()
        }
        other => panic!("unexpected explain result: {other:?}"),
    }
}

fn active_workers(plan: &str) -> usize {
    plan.split("actual=")
        .nth(1)
        .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
}

const Q1_TWO_HOP_COUNT: &str =
    "MATCH (a:Person)-[:Knows]->(b:Person)-[:Knows]->(c:Person) RETURN count(c)";

/// Mixed labels sharing one untyped edge type must stay on the row path.
///
/// Person->Org edges are not closed under Person, so neither the schema nor
/// the single-tag storage proof applies. Both engines must agree with brute
/// force while the partitioned plan keeps the survey certificate and the
/// execution fallback.

#[test]
fn untyped_schema_two_hop_count_matches_brute_force() {
    let (storage, adjacency) = setup_storage();
    // Brute force: every edge (a -> b) contributes out-degree(b) two-hop paths.
    let expected: i64 = adjacency
        .values()
        .flatten()
        .map(|b| adjacency.get(b).map(Vec::len).unwrap_or(0) as i64)
        .sum();

    let mut serial = build_pipeline(&storage, 1);
    let mut parallel = build_pipeline(&storage, 2);

    let serial_count = query_count(&mut serial, Q1_TWO_HOP_COUNT);
    let parallel_count = query_count(&mut parallel, Q1_TWO_HOP_COUNT);
    assert_eq!(serial_count, expected, "serial two-hop count mismatch");
    assert_eq!(
        parallel_count, expected,
        "partitioned two-hop count mismatch"
    );

    let plan = plan_string(&mut parallel, Q1_TWO_HOP_COUNT);
    assert!(
        !plan.contains("fallback_reason"),
        "partitioned run must not fall back, got:\n{plan}"
    );
    assert!(
        plan.contains("profit=[") && plan.contains("decision=allow"),
        "allow path must carry the profitability ledger, got:\n{plan}"
    );
    assert!(
        plan.contains("closure-cert=[Knows:"),
        "count-frontier allow path must show the endpoint census, got:\n{plan}"
    );
    assert!(
        active_workers(&plan) >= 2,
        "partitioned run must engage at least 2 workers, got:\n{plan}"
    );
    assert!(
        !plan.contains("storage schema proof failed"),
        "single-tag untyped space must take the storage-proven fast path, got:\n{plan}"
    );
}

#[test]
fn untyped_schema_anchored_one_hop_count_matches_brute_force() {
    let (storage, adjacency) = setup_storage();
    let expected = adjacency.get(&ANCHOR).map(Vec::len).unwrap_or(0) as i64;
    assert!(expected > 0, "anchor must have out-edges");

    let query =
        format!("MATCH (a:Person)-[:Knows]->(b:Person) WHERE id(a) == {ANCHOR} RETURN count(b)");
    let mut serial = build_pipeline(&storage, 1);
    let mut parallel = build_pipeline(&storage, 2);

    let serial_count = query_count(&mut serial, &query);
    let parallel_count = query_count(&mut parallel, &query);
    assert_eq!(serial_count, expected, "serial anchored count mismatch");
    assert_eq!(
        parallel_count, expected,
        "partitioned anchored count mismatch"
    );
}

#[test]
fn mixed_label_untyped_stays_on_row_path_with_correct_counts() {
    let storage = setup_mixed_storage();
    let mut serial = build_pipeline(&storage, 1);
    let mut parallel = build_pipeline(&storage, 2);
    // Person->Org edges have no second hop (Org emits nothing). The engine
    // reports an empty set for this zero count on both paths; the gate pins
    // exact agreement between serial and partitioned execution.
    let serial_rows = query_rows(&mut serial, Q1_TWO_HOP_COUNT);
    let parallel_rows = query_rows(&mut parallel, Q1_TWO_HOP_COUNT);
    assert_eq!(
        serial_rows, parallel_rows,
        "mixed serial/partitioned mismatch"
    );
    let plan = plan_string(&mut parallel, Q1_TWO_HOP_COUNT);
    assert!(
        plan.contains("closure-cert=[Knows:"),
        "mixed run must show the surveyed endpoint census, got:\n{plan}"
    );
    assert!(
        plan.contains("storage schema proof failed"),
        "unclosed mixed domain must keep the execution fallback, got:\n{plan}"
    );
}

fn setup_mixed_storage() -> Arc<RwLock<GraphStorage>> {
    let storage = Arc::new(RwLock::new(GraphStorage::new().expect("storage init")));
    {
        let mut guard = storage.write();
        let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
        guard.create_space(&mut space).expect("create space");
        for tag in ["Person", "Org"] {
            guard
                .create_tag(
                    SPACE,
                    &TagInfo::new(tag.to_string()).with_properties(vec![
                        PropertyDef::new("value".to_string(), DataType::BigInt),
                        PropertyDef::new("bucket".to_string(), DataType::Int),
                    ]),
                )
                .expect("create tag");
        }
        guard
            .create_edge_type(SPACE, &EdgeTypeInfo::new(EDGE_TYPE.to_string()))
            .expect("create edge type");
    }
    let mut vertices: Vec<Vertex> = (0..VERTEX_COUNT)
        .map(|i| {
            Vertex::new(
                VertexId::try_from_int64(i).expect("test vertex id"),
                Tag::new(
                    "Person".to_string(),
                    vec![
                        ("value".to_string(), Value::BigInt(i)),
                        ("bucket".to_string(), Value::Int((i % 8) as i32)),
                    ]
                    .into_iter()
                    .map(|(name, value)| (Arc::from(name.as_str()), value))
                    .collect(),
                ),
            )
        })
        .collect();
    vertices.extend((VERTEX_COUNT..VERTEX_COUNT + 100).map(|i| {
        Vertex::new(
            VertexId::try_from_int64(i).expect("test vertex id"),
            Tag::new(
                "Org".to_string(),
                vec![
                    ("value".to_string(), Value::BigInt(i)),
                    ("bucket".to_string(), Value::Int((i % 8) as i32)),
                ]
                .into_iter()
                .map(|(name, value)| (Arc::from(name.as_str()), value))
                .collect(),
            ),
        )
    }));
    storage
        .write()
        .batch_insert_vertices(SPACE, vertices)
        .expect("insert vertices");
    let edges: Vec<Edge> = (0..VERTEX_COUNT)
        .map(|i| Edge {
            src: VertexId::try_from_int64(i).expect("edge src"),
            dst: VertexId::try_from_int64(VERTEX_COUNT + (i % 100)).expect("edge dst"),
            edge_type: EDGE_TYPE.to_string(),
            ranking: 0,
            props: HashMap::new(),
        })
        .collect();
    storage
        .write()
        .batch_insert_edges(SPACE, edges)
        .expect("insert edges");
    storage
}

/// Single-step shapes on untyped single-tag storage must also match brute
/// force: the storage proof newly admits the columnar single-step path
/// (group-by on destination properties, full-entity reads with a filter),
/// so equality against the row path alone cannot catch a wrong fast path.
#[test]
fn untyped_single_step_group_and_entity_match_brute_force() {
    let (storage, adjacency) = setup_storage();
    let mut brute: HashMap<i64, i64> = HashMap::new();
    for dsts in adjacency.values() {
        for dst in dsts {
            *brute.entry(dst % 8).or_default() += 1;
        }
    }
    let mut expected: Vec<String> = brute
        .iter()
        .map(|(group, count)| format!("[Int({group}), BigInt({count})]"))
        .collect();
    expected.sort();
    let group_query =
        "MATCH (a:Person)-[:Knows]->(b:Person) RETURN b.bucket AS grp, count(*) AS cnt";
    let mut serial = build_pipeline(&storage, 1);
    let mut parallel = build_pipeline(&storage, 2);
    let mut serial_rows = query_rows(&mut serial, group_query);
    let mut parallel_rows = query_rows(&mut parallel, group_query);
    let mut serial_flat: Vec<String> = serial_rows
        .drain(..)
        .map(|row| format!("{row:?}"))
        .collect();
    let mut parallel_flat: Vec<String> = parallel_rows
        .drain(..)
        .map(|row| format!("{row:?}"))
        .collect();
    serial_flat.sort();
    parallel_flat.sort();
    assert_eq!(
        serial_flat, expected,
        "serial group-by mismatch vs brute force"
    );
    assert_eq!(
        parallel_flat, expected,
        "partitioned group-by mismatch vs brute force"
    );
    let entity_query =
        "MATCH (a:Person)-[r:Knows]->(b:Person) WHERE a.value < 10 RETURN a.value, b.value";
    let mut serial_rows = query_rows(&mut serial, entity_query);
    let mut parallel_rows = query_rows(&mut parallel, entity_query);
    serial_rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    parallel_rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    assert_eq!(
        serial_rows, parallel_rows,
        "entity 1-hop serial/partitioned mismatch"
    );
    assert!(!serial_rows.is_empty(), "entity query must return rows");
}
