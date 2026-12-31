//! Indexed clean-open slope probe.
//!
//! The replay-segment bench observed a nonlinear clean-open jump on
//! an edge-indexed store (100k edges ~0.4s, 200k edges ~70s) without
//! isolating where open time goes. This probe separates populate
//! from open: one persistent directory per edge count, checkpointed
//! after the edges land (with the edge index built), then timed
//! opens of that identical tree. Env knobs:
//! - `LINKRS_INDEX_OPEN_SIZES` comma list, default 50000,100000,200000
//! - `LINKRS_INDEX_OPEN_OPENS` opens per size in this process, default 2
//! - `LINKRS_INDEX_OPEN_DIR` when set, use this directory for the
//!   (single) size instead of a fresh tempdir; populate is skipped
//!   when the sibling `.populated` marker exists, so repeated
//!   invocations measure first-open-in-process cost on one tree.
//!
//! Plain-main bench (harness = false).

use linkrs_core::types::{
    EdgeTypeInfo, Index, IndexConfig, IndexField, IndexType, PropertyDef, SpaceInfo, TagInfo,
    VertexId,
};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{
    GraphStorage, StoragePersistenceOps, StorageReader, StorageSchemaOps, StorageWriter,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

const SPACE: &str = "idxopen";
const TAG: &str = "Node";
const EDGE: &str = "Link";
const VERTICES: i64 = 50_000;

/// Settle mode mirrors the replay-segment shape: checkpoint the head
/// (schema + vertices + empty index), land every edge in the
/// un-checkpointed tail, and let the first timed open replay + settle
/// (its after-replay checkpoint writes the indexed tree the second
/// open then loads clean). The clean mode checkpoints after the
/// edges instead, so comparing the two isolates whether the
/// historical 100k->200k open jump lives in the settle-produced
/// index bundle rather than in open itself.
fn settle_mode() -> bool {
    std::env::var_os("LINKRS_INDEX_OPEN_SETTLE").is_some()
}

fn populate(path: &Path, tail_edges: usize) {
    let mut storage = GraphStorage::new_with_path(path.to_path_buf()).expect("persistent storage");
    let session = storage.begin_bulk_load().expect("bulk-load session");
    let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
    storage.create_space(&mut space).expect("create space");
    storage
        .create_tag(
            SPACE,
            &TagInfo::new(TAG.to_string()).with_properties(vec![PropertyDef::new(
                "value".to_string(),
                DataType::BigInt,
            )]),
        )
        .expect("create tag");
    let edge_info = EdgeTypeInfo::new(EDGE.to_string())
        .with_src_tag(TAG.to_string())
        .with_dst_tag(TAG.to_string())
        .with_properties(vec![PropertyDef::new("weight".into(), DataType::Double)]);
    storage.create_edge_type(SPACE, &edge_info).expect("create edge type");
    let space_id = storage
        .get_space(SPACE)
        .expect("space lookup")
        .expect("space exists")
        .space_id;
    let index = Index::new(IndexConfig {
        id: 1,
        name: "link_weight_idx".to_string(),
        space_id,
        schema_name: EDGE.to_string(),
        fields: vec![IndexField::new("weight".to_string(), Value::Double(0.0), false)],
        properties: vec![],
        index_type: IndexType::EdgeIndex,
        is_unique: false,
        covering: false,
        partial_condition: None,
    });
    storage
        .create_edge_index(SPACE, &index)
        .expect("create edge index");
    for chunk in (0..VERTICES).collect::<Vec<_>>().chunks(25_000) {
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
    if settle_mode() {
        // Head checkpoint before the tail, exactly as the replay bench.
        storage.create_checkpoint().expect("head checkpoint");
    }
    let edges: Vec<Edge> = (0..tail_edges as i64)
        .map(|i| {
            let src = i % VERTICES;
            let dst = (src + 1 + (i / VERTICES) % 97) % VERTICES;
            Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64(dst).expect("valid vertex id"),
                edge_type: EDGE.to_string(),
                ranking: (i / VERTICES) % 97,
                props: [("weight".into(), Value::Double(i as f64 % 1000.0))]
                    .into_iter()
                    .collect(),
            }
        })
        .collect();
    storage.batch_insert_edges(SPACE, edges).expect("setup edges");
    if !settle_mode() {
        storage.create_checkpoint().expect("populate checkpoint");
    }
    session.abandon();
    drop(storage);
}

fn timed_open(path: &Path, edges: usize, nth: usize) {
    let started = Instant::now();
    let storage = GraphStorage::open(path.to_path_buf()).expect("indexed open");
    let wall_ms = started.elapsed().as_millis();
    assert!(
        storage.get_space(SPACE).expect("space").is_some(),
        "space must survive indexed open"
    );
    drop(storage);
    println!("edges={edges} open#{nth}_ms={wall_ms}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn main() {
    let opens: usize = std::env::var("LINKRS_INDEX_OPEN_OPENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    if let Ok(dir) = std::env::var("LINKRS_INDEX_OPEN_DIR") {
        let path = PathBuf::from(&dir);
        let marker = path.with_extension("populated");
        let edges: usize = std::env::var("LINKRS_INDEX_OPEN_EDGES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);
        if !marker.exists() {
            let started = Instant::now();
            populate(&path, edges);
            println!(
                "edges={edges} populate_ms={}",
                started.elapsed().as_millis()
            );
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&marker, b"1").expect("marker");
        }
        for nth in 0..opens {
            timed_open(&path, edges, nth);
        }
        return;
    }
    let sizes: Vec<usize> = match std::env::var("LINKRS_INDEX_OPEN_SIZES") {
        Ok(spec) => spec
            .split(',')
            .filter_map(|part| part.trim().parse().ok())
            .collect(),
        Err(_) => vec![50_000, 100_000, 200_000],
    };
    for edges in sizes {
        let dir = tempfile::TempDir::new().expect("temp directory");
        let started = Instant::now();
        populate(dir.path(), edges);
        println!(
            "edges={edges} populate_ms={}",
            started.elapsed().as_millis()
        );
        for nth in 0..opens {
            timed_open(dir.path(), edges, nth);
        }
    }
}
