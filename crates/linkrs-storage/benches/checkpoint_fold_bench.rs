//! Checkpoint fold slope: cost of the pre-flush version-chain fold as a
//! function of table size, isolated from flush I/O.
//!
//! Scenario per size: insert N vertices, then apply several whole-table
//! property-update rounds so every row carries version-chain history.
//! Checkpoint #1 pays fold + full flush. Checkpoints #2 and #3 run with
//! zero intervening writes: their wall time is the repeated fold scan
//! (plus metadata) with no dirty data to flush, which isolates the
//! slope the dirty-set design must remove. Checkpoint #4 follows a 1%
//! update round.
//!
//! Plain-main bench (harness = false). QUICK=1 runs the small size only.

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Value, Vertex};
use linkrs_storage::{
    GraphStorage, PersistenceConfig, StoragePersistenceOps, StorageSchemaOps, StorageWriter,
};
use std::time::Instant;
use tempfile::TempDir;

#[path = "bench_group.rs"]
mod bench_group;

const SPACE: &str = "fold";
const TAG: &str = "Node";
const UPDATE_ROUNDS: usize = 3;

fn make_vertex(i: i64, round: i64) -> Vertex {
    Vertex::new(
        VertexId::try_from_int64(i).expect("valid vertex id"),
        Tag::new(
            TAG.to_string(),
            [
                ("id".into(), Value::BigInt(i)),
                ("value".into(), Value::Double((round * 1_000_000 + i) as f64)),
            ]
            .into_iter()
            .collect(),
        ),
    )
}

fn run_size(n: usize) {
    let dir = TempDir::new().expect("temp directory");
    // Raise the WAL hard valve and checkpoint threshold for the whole
    // scenario: at 1M rows the default 100MB valve fires a background
    // checkpoint mid-update-round and pauses writes, which would
    // contaminate the timed checkpoints.
    let mut pcfg = PersistenceConfig::for_work_dir(&dir.path().to_path_buf());
    pcfg.max_wal_size = u64::MAX / 4;
    pcfg.checkpoint_threshold = u64::MAX / 4;
    let mut storage = GraphStorage::new_with_persistence(dir.path().to_path_buf(), pcfg)
        .expect("persistent storage");
    let session = storage
        .begin_bulk_load()
        .expect("bulk-load session suppresses auto-checkpoints");
    let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
    storage.create_space(&mut space).expect("create space");
    storage
        .create_tag(
            SPACE,
            &TagInfo::new(TAG.to_string()).with_properties(vec![
                PropertyDef::new("id".into(), DataType::BigInt),
                PropertyDef::new("value".into(), DataType::Double),
            ]),
        )
        .expect("create tag");
    storage
        .create_edge_type(
            SPACE,
            &EdgeTypeInfo::new("Link".to_string())
                .with_src_tag(TAG.to_string())
                .with_dst_tag(TAG.to_string()),
        )
        .expect("create edge type");

    let started = Instant::now();
    for chunk in (0..n as i64).collect::<Vec<_>>().chunks(25_000) {
        let vertices: Vec<Vertex> = chunk.iter().map(|&i| make_vertex(i, 0)).collect();
        storage
            .batch_insert_vertices(SPACE, vertices)
            .expect("setup vertices");
    }
    println!("n={n} insert_wall={}ms", started.elapsed().as_millis());

    for round in 1..=UPDATE_ROUNDS as i64 {
        let started = Instant::now();
        for chunk in (0..n as i64).collect::<Vec<_>>().chunks(25_000) {
            let vertices: Vec<Vertex> = chunk.iter().map(|&i| make_vertex(i, round)).collect();
            storage
                .batch_update_vertices(SPACE, vertices, false)
                .expect("update round");
        }
        println!(
            "n={n} update_round{round}_wall={}ms",
            started.elapsed().as_millis()
        );
    }

    let checkpoint = |storage: &mut GraphStorage, label: &str| {
        let started = Instant::now();
        let start_epoch_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0);
        storage.create_checkpoint().expect("checkpoint");
        println!(
            "n={n} {label}_wall={}ms start_epoch_us={start_epoch_us}",
            started.elapsed().as_millis()
        );
    };

    checkpoint(&mut storage, "ckpt1_after_updates");
    checkpoint(&mut storage, "ckpt2_zero_write");
    checkpoint(&mut storage, "ckpt3_zero_write");

    // One percent of rows rewritten: fold work should scale with the
    // touched set, not the table.
    let subset: Vec<Vertex> = (0..(n / 100) as i64)
        .map(|i| make_vertex(i, UPDATE_ROUNDS as i64 + 1))
        .collect();
    storage
        .batch_update_vertices(SPACE, subset, false)
        .expect("1pct update");
    checkpoint(&mut storage, "ckpt4_after_1pct");

    session.abandon();
    drop(storage);
}

fn main() {
    let sizes: Vec<usize> = match std::env::var("LINKRS_FOLD_SIZES") {
        Ok(spec) => spec
            .split(',')
            .filter_map(|part| part.trim().parse().ok())
            .collect(),
        Err(_) if bench_group::quick_mode() => vec![20_000],
        Err(_) => vec![20_000, 200_000],
    };
    for n in sizes {
        run_size(n);
    }
}
