//! Filtered multi-hop and OPTIONAL partial-coverage probe.
//!
//! The frontier columnar path declines any expand carrying a filter,
//! and the columnar single-step path declines a whole chunk when
//! OPTIONAL leaves any seed uncovered. Both declines were gated on a
//! cost-share measurement that did not exist: this bench times the
//! filtered/unfiltered shape pairs on one fixed graph so the decline
//! cost is a measured ratio, not an assumption.
//!
//! Graph: 5000 vertices; outgoing edges only from the first 2500
//! (4 edges each, weight 1/k), so OPTIONAL shapes run at 50% seed
//! coverage and a never-matching OPTIONAL runs at 0% coverage.
//!
//! Plain-main bench (harness = false). QUICK=1 shrinks samples.

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_metrics::StatsManager;
use linkrs_query::optimizer::OptimizerEngine;
use linkrs_query::pipeline::QueryPipelineManager;
use linkrs_query::QueryRequestContext;
use linkrs_storage::{
    GraphStorage, StorageReader, StorageSchemaContextOps, StorageSchemaOps, StorageWriter,
};
use parking_lot::RwLock;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

#[path = "bench_group.rs"]
mod bench_group;

const VERTEX_COUNT: usize = 5000;
const COVERED: usize = 2500;
const EDGES_PER_SEED: usize = 4;

fn setup_graph() -> GraphStorage {
    let mut storage = GraphStorage::new().expect("storage init");
    let space_name = "probe".to_string();
    let mut space = SpaceInfo::new(space_name.clone()).with_vid_type(DataType::String);
    storage.create_space(&mut space).expect("create space");
    storage
        .create_tag(
            &space_name,
            &TagInfo::new("Node".to_string()).with_properties(vec![
                PropertyDef::new("name".into(), DataType::String),
                PropertyDef::new("value".into(), DataType::Double),
            ]),
        )
        .expect("create tag");
    storage
        .create_edge_type(
            &space_name,
            &EdgeTypeInfo::new("Link".to_string()).with_properties(vec![PropertyDef::new(
                "weight".into(),
                DataType::Double,
            )]),
        )
        .expect("create edge type");
    for i in 0..VERTEX_COUNT {
        let vertex = Vertex::new(
            VertexId::try_from_string(format!("n{}", i)).expect("valid vertex id"),
            Tag::new(
                "Node".to_string(),
                [
                    ("name".into(), Value::string(format!("n{}", i))),
                    ("value".into(), Value::Double(i as f64 * 0.1)),
                ]
                .into_iter()
                .collect(),
            ),
        );
        storage
            .insert_vertex(&space_name, vertex)
            .expect("insert vertex");
    }
    for src in 0..COVERED {
        for k in 1..=EDGES_PER_SEED {
            let dst = (src + k) % VERTEX_COUNT;
            let edge = Edge {
                src: VertexId::try_from_string(format!("n{}", src)).expect("valid vertex id"),
                dst: VertexId::try_from_string(format!("n{}", dst)).expect("valid vertex id"),
                edge_type: "Link".to_string(),
                ranking: 0,
                props: [("weight".into(), Value::Double(1.0 / k as f64))]
                    .into_iter()
                    .collect(),
            };
            storage.insert_edge(&space_name, edge).expect("insert edge");
        }
    }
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

fn time_query(
    pipeline: &mut QueryPipelineManager<GraphStorage>,
    space: &SpaceInfo,
    query: &str,
    warmup: usize,
    samples: usize,
) -> (u64, usize) {
    let run = |pipeline: &mut QueryPipelineManager<GraphStorage>| -> (u64, usize) {
        let start = Instant::now();
        let rctx = Arc::new(QueryRequestContext::new(query.to_string()));
        let mut result = pipeline
            .execute_query_stream_with_request(query, rctx, Some(space.clone()))
            .expect("stream query ok");
        let mut rows = 0usize;
        while let Some(chunk) = result.next_chunk().expect("chunk ok") {
            rows += chunk.len();
        }
        result.close().ok();
        (start.elapsed().as_micros() as u64, rows)
    };
    let mut rows = 0usize;
    for _ in 0..warmup {
        let (_, r) = run(pipeline);
        rows = r;
    }
    let mut walls = Vec::new();
    for _ in 0..samples {
        let (wall, r) = run(pipeline);
        walls.push(wall);
        rows = r;
    }
    (median_us(walls), rows)
}

fn main() {
    let quick = bench_group::quick_mode();
    let (warmup, samples) = if quick { (3, 7) } else { (10, 25) };
    let storage = Arc::new(RwLock::new(setup_graph()));
    let schema_manager =
        StorageSchemaContextOps::get_schema_manager(&*storage.read()).expect("schema manager");
    let space = storage
        .read()
        .get_space("probe")
        .expect("get space")
        .expect("space exists");
    let mut pipeline = QueryPipelineManager::with_optimizer(
        storage.clone(),
        Arc::new(StatsManager::new()),
        Arc::new(OptimizerEngine::default()),
    )
    .with_schema_manager(schema_manager);

    // Brute-force expectations for the covered-half graph.
    // two-hop unanchored: each covered seed has 4 out-edges; each of
    // those neighbors' out-degree depends on whether the neighbor
    // index is < COVERED. From n0: neighbors n1..n4 (all covered,
    // 4 each) -> 16 rows. Unanchored count computed by the run itself;
    // correctness is anchored on the n0 shape and OPTIONAL row counts.
    let cases: &[(&str, &str, Option<usize>)] = &[
        (
            "two_hop_anchored_narrow",
            "MATCH (a:Node)-[:Link]->(b:Node)-[:Link]->(c:Node) WHERE id(a) == 'n0' RETURN count(c)",
            Some(1),
        ),
        (
            "two_hop_anchored_wide",
            "MATCH (a:Node)-[r1:Link]->(b:Node)-[r2:Link]->(c:Node) WHERE id(a) == 'n0' RETURN c.name, r2.weight",
            Some(16),
        ),
        (
            "two_hop_anchored_tailfilter",
            "MATCH (a:Node)-[r1:Link]->(b:Node)-[r2:Link]->(c:Node) WHERE id(a) == 'n0' AND r2.weight > 0.3 RETURN c.name, r2.weight",
            Some(12),
        ),
        (
            "two_hop_unanchored_count",
            "MATCH (a:Node)-[:Link]->(b:Node)-[:Link]->(c:Node) RETURN count(c)",
            Some(1),
        ),
        (
            "two_hop_unanchored_tailfilter",
            "MATCH (a:Node)-[r1:Link]->(b:Node)-[r2:Link]->(c:Node) WHERE r2.weight > 0.3 RETURN count(c)",
            Some(1),
        ),
        (
            "optional_partial",
            "MATCH (a:Node) OPTIONAL MATCH (a)-[r:Link]->(b:Node) RETURN id(a), b.name",
            Some(12500),
        ),
        (
            // WHERE after OPTIONAL MATCH is a statement-level
            // post-filter: null-extended rows fail the predicate, so
            // a never-matching optional predicate yields zero rows.
            "optional_nomatch",
            "MATCH (a:Node) OPTIONAL MATCH (a)-[r:Link]->(b:Node) WHERE b.value > 99999.0 RETURN id(a), b.name",
            Some(0),
        ),
        (
            "plain_partial_control",
            "MATCH (a:Node)-[r:Link]->(b:Node) RETURN id(a), b.name",
            Some(10000),
        ),
    ];

    println!("frontier/filter + OPTIONAL probe (5000 vertices, 2500 covered seeds x 4 edges)");
    let custom = std::env::var("LINKRS_PROBE_QUERY").ok();
    let cases_owned;
    let cases: &[(&str, &str, Option<usize>)] = match &custom {
        Some(q) => {
            cases_owned = vec![("custom", q.as_str(), None)];
            &cases_owned
        }
        None => cases,
    };
    let only = std::env::var("LINKRS_PROBE_ONLY").ok();
    for (label, query, expected_rows) in cases {
        if let Some(prefix) = &only {
            if !label.starts_with(prefix.as_str()) {
                continue;
            }
        }
        let (wall, rows) = time_query(&mut pipeline, &space, query, warmup, samples);
        black_box(rows);
        let verdict = match expected_rows {
            Some(expected) if *expected == rows => "rows-ok",
            Some(expected) => "ROWS-MISMATCH",
            None => "rows-unchecked",
        };
        println!("{label}: median={wall}us rows={rows} {verdict}");
        if *label == "custom" {
            // Value dump for custom shapes: row counts alone cannot
            // distinguish a wrong aggregate value from a wrong row set.
            let rctx = Arc::new(QueryRequestContext::new(query.to_string()));
            let mut result = pipeline
                .execute_query_stream_with_request(query, rctx, Some(space.clone()))
                .expect("custom dump ok");
            let mut shown = 0usize;
            while shown < 8 {
                match result.next_chunk().expect("chunk ok") {
                    Some(chunk) => {
                        for row in chunk.rows.iter().take(8 - shown) {
                            println!("  custom-row: {row:?}");
                            shown += 1;
                        }
                    }
                    None => break,
                }
            }
            result.close().ok();
        }
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
}
