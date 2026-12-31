//! Compile fixed-cost attribution for the direct pipeline path.
//!
//! The 500-vertex stage split left 0.55-1.79ms of end-to-end time after
//! parse (5-9us) and bind (5-11us) that the profile stages did not
//! attribute. This bench reads the pipeline's own stage accounting
//! (`execute_query_with_request_scope_profiled`) so the remainder splits
//! into statistics / plan / optimize / snapshot / assemble / inner
//! execution, and repeats the split with the compiled-plan memo disabled
//! (`LINKRS_NO_COMPILED_PLAN_MEMO=1`, read per lookup) to separate
//! compile work from cache probes. It also times the streaming entry:
//! time to first chunk versus draining the rest.
//!
//! Plain-main bench (harness = false). QUICK=1 shrinks iteration counts.

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_metrics::{QueryProfile, StatsManager};
use linkrs_query::binder::Binder;
use linkrs_query::optimizer::OptimizerEngine;
use linkrs_query::parser::Parser;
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

const VERTEX_COUNT: usize = 500;
const EDGES_PER_VERTEX: usize = 4;

const QUERIES: &[(&str, &str)] = &[
    (
        "point",
        "MATCH (n:Node) WHERE n.name == 'n42' RETURN n.name, n.value",
    ),
    (
        "filter_scan",
        "MATCH (n:Node) WHERE n.value > 100.0 RETURN count(n)",
    ),
    (
        "one_hop",
        "MATCH (a:Node)-[r:Link]->(b:Node) WHERE id(a) == 42 RETURN b.name, r.weight",
    ),
    (
        "two_hop",
        "MATCH (a:Node)-[:Link]->(b:Node)-[:Link]->(c:Node) WHERE id(a) == 0 RETURN count(c)",
    ),
    ("aggregate", "MATCH (n:Node) RETURN sum(n.value)"),
];

fn setup_graph() -> GraphStorage {
    let mut storage = GraphStorage::new().expect("storage init");
    let space_name = "stage_bench".to_string();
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
                "weight".to_string(),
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
    for src in 0..VERTEX_COUNT {
        for k in 1..=EDGES_PER_VERTEX {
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

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    if values.is_empty() {
        0
    } else {
        values[values.len() / 2]
    }
}

struct StageSamples {
    wall_us: Vec<u64>,
    parse_us: Vec<u64>,
    statistics_us: Vec<u64>,
    bind_us: Vec<u64>,
    plan_us: Vec<u64>,
    optimize_us: Vec<u64>,
    snapshot_us: Vec<u64>,
    assemble_us: Vec<u64>,
    cache_probe_us: Vec<u64>,
    binding_us: Vec<u64>,
    context_us: Vec<u64>,
    plan_cache_hits: Vec<u64>,
    execute_us: Vec<u64>,
    total_us: Vec<u64>,
}

impl StageSamples {
    fn new() -> Self {
        Self {
            wall_us: Vec::new(),
            parse_us: Vec::new(),
            statistics_us: Vec::new(),
            bind_us: Vec::new(),
            plan_us: Vec::new(),
            optimize_us: Vec::new(),
            snapshot_us: Vec::new(),
            assemble_us: Vec::new(),
            cache_probe_us: Vec::new(),
            binding_us: Vec::new(),
            context_us: Vec::new(),
            plan_cache_hits: Vec::new(),
            execute_us: Vec::new(),
            total_us: Vec::new(),
        }
    }

    fn push(&mut self, wall: u64, profile: &QueryProfile) {
        let stages = &profile.stages;
        self.wall_us.push(wall);
        self.parse_us.push(stages.parse_us);
        self.statistics_us.push(stages.statistics_us);
        self.bind_us.push(stages.bind_us);
        self.plan_us.push(stages.plan_us);
        self.optimize_us.push(stages.optimize_us);
        self.snapshot_us.push(stages.snapshot_us);
        self.assemble_us.push(stages.assemble_us);
        self.cache_probe_us.push(stages.cache_probe_us);
        self.binding_us.push(stages.binding_us);
        self.context_us.push(stages.context_us);
        self.plan_cache_hits.push(u64::from(stages.plan_cache_hit));
        self.execute_us.push(stages.execute_us);
        self.total_us.push(profile.total_duration_us);
    }

    fn inner_execute_us(&self) -> u64 {
        // execute_us wraps the whole execute_prepared call; the named
        // stages run inside it. The residual is inner execution proper.
        let named = median(self.statistics_us.clone())
            + median(self.plan_us.clone())
            + median(self.optimize_us.clone())
            + median(self.snapshot_us.clone())
            + median(self.assemble_us.clone());
        median(self.execute_us.clone()).saturating_sub(named)
    }
}

fn dump_executor_stats(profile: &QueryProfile) {
    let mut total_exec = 0u64;
    let mut parts: Vec<String> = Vec::new();
    for stat in &profile.executor_stats {
        total_exec += stat.stats.exec_time_us;
        parts.push(format!(
            "{}:{}us/{}rows",
            stat.executor_type, stat.stats.exec_time_us, stat.stats.num_rows
        ));
    }
    println!("  executor_stats sum={total_exec}us [{}]", parts.join(" "));
}

fn measure_profiled(
    pipeline: &mut QueryPipelineManager<GraphStorage>,
    space: &SpaceInfo,
    query: &str,
    warmup: usize,
    samples: usize,
) -> StageSamples {
    let run = |pipeline: &mut QueryPipelineManager<GraphStorage>| {
        let start = Instant::now();
        let rctx = Arc::new(QueryRequestContext::new(query.to_string()));
        let (result, profile) = pipeline
            .execute_query_with_request_scope_profiled(query, rctx, Some(space.clone()), None)
            .expect("profiled query ok");
        black_box(&result);
        (start.elapsed().as_micros() as u64, profile)
    };
    for _ in 0..warmup {
        let _ = run(pipeline);
    }
    let mut out = StageSamples::new();
    for idx in 0..samples {
        let (wall, profile) = run(pipeline);
        if idx == 0 {
            println!(
                "  first-sample stages: cache_probe={}us binding={}us context={}us bind={}us plan_cache_hit={} compiled_memo_hit={}",
                profile.stages.cache_probe_us,
                profile.stages.binding_us,
                profile.stages.context_us,
                profile.stages.bind_us,
                profile.stages.plan_cache_hit,
                profile.stages.compiled_plan_memo_hit
            );
            dump_executor_stats(&profile);
        }
        out.push(wall, &profile);
    }
    out
}

fn measure_stream_split(
    pipeline: &mut QueryPipelineManager<GraphStorage>,
    space: &SpaceInfo,
    query: &str,
    warmup: usize,
    samples: usize,
) -> (u64, u64) {
    let run = |pipeline: &mut QueryPipelineManager<GraphStorage>| -> (u64, u64) {
        let start = Instant::now();
        let rctx = Arc::new(QueryRequestContext::new(query.to_string()));
        let mut result = pipeline
            .execute_query_stream_with_request(query, rctx, Some(space.clone()))
            .expect("stream query ok");
        let mut first_us = 0u64;
        let mut rows = 0usize;
        while let Some(chunk) = result.next_chunk().expect("chunk ok") {
            if first_us == 0 {
                first_us = start.elapsed().as_micros() as u64;
            }
            rows += chunk.len();
        }
        black_box(rows);
        result.close().ok();
        (first_us, start.elapsed().as_micros() as u64)
    };
    for _ in 0..warmup {
        let _ = run(pipeline);
    }
    let mut firsts = Vec::new();
    let mut totals = Vec::new();
    for _ in 0..samples {
        let (first, total) = run(pipeline);
        firsts.push(first);
        totals.push(total);
    }
    (median(firsts), median(totals))
}

fn main() {
    let quick = bench_group::quick_mode();
    let samples = if quick { 10 } else { 30 };
    let warmup = if quick { 5 } else { 20 };
    let storage = Arc::new(RwLock::new(setup_graph()));
    let schema_manager =
        StorageSchemaContextOps::get_schema_manager(&*storage.read()).expect("schema manager");
    let space = storage
        .read()
        .get_space("stage_bench")
        .expect("get space")
        .expect("space exists");
    let mut pipeline = QueryPipelineManager::with_optimizer(
        storage.clone(),
        Arc::new(StatsManager::new()),
        Arc::new(OptimizerEngine::default()),
    )
    .with_schema_manager(schema_manager.clone());

    println!("compile attribution (500 vertices x {EDGES_PER_VERTEX} edges, direct pipeline)");
    println!("columns: wall | parse | statistics | bind | plan | optimize | snapshot | assemble | execute(outer) | exec-inner(residual) | profile-total");
    for (label, query) in QUERIES {
        let warm = measure_profiled(&mut pipeline, &space, query, warmup, samples);
        println!(
            "{label} memo-on: wall={}us parse={} statistics={} bind={} plan={} optimize={} snapshot={} assemble={} probe={} binding={} context={} execute={} exec_inner={} total={} cache_hits={}",
            median(warm.wall_us.clone()),
            median(warm.parse_us.clone()),
            median(warm.statistics_us.clone()),
            median(warm.bind_us.clone()),
            median(warm.plan_us.clone()),
            median(warm.optimize_us.clone()),
            median(warm.snapshot_us.clone()),
            median(warm.assemble_us.clone()),
            median(warm.cache_probe_us.clone()),
            median(warm.binding_us.clone()),
            median(warm.context_us.clone()),
            median(warm.execute_us.clone()),
            warm.inner_execute_us(),
            median(warm.total_us.clone()),
            warm.plan_cache_hits.iter().sum::<u64>(),
        );

        std::env::set_var("LINKRS_NO_COMPILED_PLAN_MEMO", "1");
        let cold = measure_profiled(&mut pipeline, &space, query, 2, samples);
        std::env::remove_var("LINKRS_NO_COMPILED_PLAN_MEMO");
        println!(
            "{label} memo-off: wall={}us parse={} statistics={} bind={} plan={} optimize={} snapshot={} assemble={} probe={} binding={} context={} execute={} exec_inner={} total={} cache_hits={}",
            median(cold.wall_us.clone()),
            median(cold.parse_us.clone()),
            median(cold.statistics_us.clone()),
            median(cold.bind_us.clone()),
            median(cold.plan_us.clone()),
            median(cold.optimize_us.clone()),
            median(cold.snapshot_us.clone()),
            median(cold.assemble_us.clone()),
            median(cold.cache_probe_us.clone()),
            median(cold.binding_us.clone()),
            median(cold.context_us.clone()),
            median(cold.execute_us.clone()),
            cold.inner_execute_us(),
            median(cold.total_us.clone()),
            cold.plan_cache_hits.iter().sum::<u64>(),
        );

        let (first_chunk, stream_total) =
            measure_stream_split(&mut pipeline, &space, query, warmup, samples);
        println!("{label} stream: first_chunk={first_chunk}us total={stream_total}us");

        // Direct parse/bind medians for reference.
        let mut parses = Vec::new();
        let mut binds = Vec::new();
        for _ in 0..samples {
            let start = Instant::now();
            let parsed = Parser::new(query).parse().expect("parse ok");
            parses.push(start.elapsed().as_micros() as u64);
            let start = Instant::now();
            let binder = Binder::new()
                .with_space(Some(space.space_name.clone()), space.space_id)
                .with_schema_manager(schema_manager.clone());
            let bound = binder.bind(parsed.ast).expect("bind ok");
            black_box(bound);
            binds.push(start.elapsed().as_micros() as u64);
        }
        println!(
            "{label} direct: parse={}us bind={}us",
            median(parses),
            median(binds)
        );
    }
    println!(
        "memo counters: hits={} bind_skips={} len={}",
        pipeline.compiled_plan_memo_hits(),
        pipeline.compiled_plan_bind_skipped_count(),
        pipeline.compiled_plan_memo_len()
    );
}
