//! Click single-block smoke for the wide-table statistics gate (P5).
//!
//! One wide tag (`CLICK_SMOKE_COLS` integer columns, default 106) with
//! `CLICK_SMOKE_ROWS` rows (default 100 000). A bare `count(*)` over the tag
//! must plan from counts alone: the first run skips the property phase and
//! the second run reports zero collection time. The test prints both
//! collection times; the one-second first-run bar is verified on the
//! benchmark machine in release (debug builds are not timing gates).

mod common;

use linkrs_query::storage::StorageReader as _;

use linkrs_core::types::{PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Value, Vertex};
use linkrs_metrics::StatsManager;
use linkrs_query::executor::base::ExecutionResult;
use linkrs_query::optimizer::OptimizerEngine;
use linkrs_query::pipeline::QueryPipelineManager;
use linkrs_query::storage::{GraphStorage, StorageSchemaOps, StorageWriter};
use parking_lot::RwLock;
use std::sync::Arc;

const SPACE: &str = "click_smoke";
const TAG: &str = "Click";
const QUERY: &str = "MATCH (n:Click) RETURN count(*)";

fn rows() -> u64 {
    std::env::var("CLICK_SMOKE_ROWS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(100_000)
        .max(1)
}

fn cols() -> usize {
    std::env::var("CLICK_SMOKE_COLS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(106)
        .max(1)
}

fn prop_name(i: usize) -> String {
    format!("c{i:03}")
}

fn setup_storage(nrows: u64, ncols: usize) -> Arc<RwLock<GraphStorage>> {
    use linkrs_query::storage::PropertyGraphConfig;
    // The 100k x 106 smoke block is hundreds of megabytes; the shared
    // hermetic test budget (64MB) would trip admission mid-insert. A
    // scaled test budget keeps the smoke self-contained.
    let config = PropertyGraphConfig::test().with_memory_budget(2 * 1024 * 1024 * 1024);
    let storage = Arc::new(RwLock::new(
        GraphStorage::new_with_config(config).expect("storage init"),
    ));
    {
        let mut guard = storage.write();
        let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
        guard.create_space(&mut space).expect("create space");
        let props: Vec<PropertyDef> = (0..ncols)
            .map(|i| PropertyDef::new(prop_name(i), DataType::BigInt))
            .collect();
        guard
            .create_tag(SPACE, &TagInfo::new(TAG.to_string()).with_properties(props))
            .expect("create tag");
    }
    let mut start = 0u64;
    while start < nrows {
        let end = (start + 10_000).min(nrows);
        let vertices: Vec<Vertex> = (start..end)
            .map(|i| {
                let id = i as i64;
                let props = (0..ncols)
                    .map(|j| {
                        // Column zero is the primary key and must mirror the
                        // vertex id; the rest stay distinct per row.
                        let value = if j == 0 {
                            id
                        } else {
                            id * 1_000 + j as i64
                        };
                        (Arc::from(prop_name(j).as_str()), Value::BigInt(value))
                    })
                    .collect();
                Vertex::new(
                    VertexId::try_from_int64(id).expect("test vertex id"),
                    Tag::new(TAG.to_string(), props),
                )
            })
            .collect();
        storage
            .write()
            .batch_insert_vertices(SPACE, vertices)
            .expect("insert vertices");
        start = end;
    }
    storage
}

fn space_info(storage: &Arc<RwLock<GraphStorage>>) -> SpaceInfo {
    storage
        .read()
        .get_space(SPACE)
        .expect("get space")
        .expect("space must exist")
}

fn count_of(result: ExecutionResult) -> i64 {
    match result {
        ExecutionResult::DataSet { data, .. } => {
            assert_eq!(data.rows.len(), 1, "count(*) must return one row");
            assert_eq!(data.rows[0].len(), 1, "count(*) must return one column");
            match &data.rows[0][0] {
                Value::BigInt(n) => *n,
                Value::Int(n) => *n as i64,
                other => panic!("unexpected count value: {other:?}"),
            }
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn click_single_block_count_uses_counts_only_collection() {
    let nrows = rows();
    let ncols = cols();
    let storage = setup_storage(nrows, ncols);
    let mut pipeline = QueryPipelineManager::with_optimizer(
        storage.clone(),
        Arc::new(StatsManager::new()),
        Arc::new(OptimizerEngine::default()),
    );

    let (first, _, first_profile) = pipeline
        .execute_query_with_profile(QUERY, 1, Some(space_info(&storage)))
        .expect("first count should succeed");
    assert_eq!(count_of(first), nrows as i64, "count must match inserted rows");
    let first_us = first_profile.stages.statistics_us;

    let (second, _, second_profile) = pipeline
        .execute_query_with_profile(QUERY, 2, Some(space_info(&storage)))
        .expect("second count should succeed");
    assert_eq!(
        count_of(second),
        nrows as i64,
        "second count must match the first"
    );
    let second_us = second_profile.stages.statistics_us;

    eprintln!(
        "CLICK-SMOKE rows={nrows} cols={ncols} first_statistics_us={first_us} \
         second_statistics_us={second_us} plan_cache_hit={}",
        second_profile.stages.plan_cache_hit
            || second_profile.stages.compiled_plan_memo_hit
    );
    assert_eq!(
        second_us, 0,
        "second run must report zero collection time, got {second_us}us"
    );
    assert!(
        first_us < 1_000_000,
        "first-run collection must stay under one second, got {first_us}us"
    );
}

/// Wide projection shapes must keep their correctness while planning from
/// the referenced columns only.
///
/// A count fast path never exercises projection pruning: the select list is
/// what decides which metadata columns are materialized. This case reads two
/// of the wide tag's columns, so it proves the pruned metadata still
/// resolves every referenced property and that the cached plan returns the
/// same rows on the second run.
#[test]
fn click_wide_projection_keeps_rows_and_reuses_the_plan() {
    let nrows = rows();
    let ncols = cols();
    let storage = setup_storage(nrows, ncols);
    let mut pipeline = QueryPipelineManager::with_optimizer(
        storage.clone(),
        Arc::new(StatsManager::new()),
        Arc::new(OptimizerEngine::default()),
    );

    // Column zero mirrors the vertex id, so `c000 < 10` selects ids 0..9 and
    // the projection reads two further columns of the same rows.
    let query = "MATCH (n:Click) WHERE n.c000 < 10 RETURN n.c001, n.c002";
    let (first, _, first_profile) = pipeline
        .execute_query_with_profile(query, 1, Some(space_info(&storage)))
        .expect("first wide projection should succeed");
    let rows_first = match first {
        ExecutionResult::DataSet { data, .. } => data.rows,
        other => panic!("unexpected result: {other:?}"),
    };
    assert_eq!(rows_first.len(), 10, "ten rows satisfy c000 < 10");
    for (offset, row) in rows_first.iter().enumerate() {
        let id = offset as i64;
        assert_eq!(
            row,
            &vec![Value::BigInt(id * 1_000 + 1), Value::BigInt(id * 1_000 + 2)],
            "projected columns must match the inserted values"
        );
    }

    let (second, _, second_profile) = pipeline
        .execute_query_with_profile(query, 2, Some(space_info(&storage)))
        .expect("second wide projection should succeed");
    let rows_second = match second {
        ExecutionResult::DataSet { data, .. } => data.rows,
        other => panic!("unexpected result: {other:?}"),
    };
    assert_eq!(rows_second, rows_first, "cached plan must emit the same rows");

    eprintln!(
        "CLICK-PROJECTION rows={nrows} cols={ncols} first_statistics_us={} \
         second_statistics_us={} plan_cache_hit={}",
        first_profile.stages.statistics_us,
        second_profile.stages.statistics_us,
        second_profile.stages.plan_cache_hit
            || second_profile.stages.compiled_plan_memo_hit
    );
    assert_eq!(
        second_profile.stages.statistics_us, 0,
        "second run must skip statistics collection"
    );
}
