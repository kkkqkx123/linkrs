//! WAL replay segmentation at scale: open time split for a store whose
//! checkpointed head carries schema + vertices and whose un-checkpointed
//! tail carries only edges.
//!
//! The timed first open replays the tail. The breakdown printed per
//! trial comes from `RecoveryStats` (parse / filter / restore / apply
//! wall segments). The finer resolve-versus-insert split inside apply
//! is env-gated in the library (`LINKRS_RECOVERY_PHASES=1` sets the
//! `[recovery-progress]` stderr lines with resolve_ms / insert_ms /
//! spill totals); this bench enables it itself so one run captures both.
//! The second open of the same directory (now checkpointed by replay
//! settle) is the clean-open baseline at identical store size.
//!
//! Plain-main bench (harness = false). QUICK=1 shrinks the tail.

use linkrs_core::types::{
    EdgeTypeInfo, Index, IndexConfig, IndexField, IndexType, PropertyDef, SpaceInfo, TagInfo,
    VertexId,
};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{
    GraphStorage, PropertyGraphConfig, StoragePersistenceOps, StorageReader, StorageSchemaOps,
    StorageWriter,
};
use std::time::Instant;
use tempfile::TempDir;

#[path = "bench_group.rs"]
mod bench_group;

const SPACE: &str = "replayseg";
const TAG: &str = "Node";
const EDGE: &str = "Link";

fn sizes() -> (usize, usize) {
    if bench_group::quick_mode() {
        (20_000, 100_000)
    } else {
        (50_000, 200_000)
    }
}

fn with_edge_index() -> bool {
    std::env::var("LINKRS_REPLAY_EDGE_INDEX").is_ok()
}

fn budget_mb() -> Option<u64> {
    std::env::var("LINKRS_REPLAY_BUDGET_MB")
        .ok()
        .and_then(|v| v.parse().ok())
}

fn open_stored(path: &std::path::Path) -> GraphStorage {
    match budget_mb() {
        Some(mb) => {
            let cfg = PropertyGraphConfig::default().with_memory_budget(mb * 1024 * 1024);
            GraphStorage::open_with_config(path.to_path_buf(), cfg).expect("budgeted open")
        }
        None => GraphStorage::open(path.to_path_buf()).expect("replay open"),
    }
}

fn populate(path: &std::path::Path, vertices: usize, tail_edges: usize) {
    let indexed = with_edge_index();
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
    let mut edge_info = EdgeTypeInfo::new(EDGE.to_string())
        .with_src_tag(TAG.to_string())
        .with_dst_tag(TAG.to_string());
    if indexed {
        edge_info = edge_info.with_properties(vec![PropertyDef::new(
            "weight".into(),
            DataType::Double,
        )]);
    }
    storage.create_edge_type(SPACE, &edge_info).expect("create edge type");
    if indexed {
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
    }
    for chunk in (0..vertices as i64).collect::<Vec<_>>().chunks(25_000) {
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
    storage.create_checkpoint().expect("head checkpoint");

    // Un-checkpointed tail: edges only, endpoints already committed.
    let edges: Vec<Edge> = (0..tail_edges as i64)
        .map(|i| {
            let src = i % vertices as i64;
            let dst = (src + 1 + (i / vertices as i64) % 97) % vertices as i64;
            Edge {
                src: VertexId::try_from_int64(src).expect("valid vertex id"),
                dst: VertexId::try_from_int64(dst).expect("valid vertex id"),
                edge_type: EDGE.to_string(),
                ranking: (i / vertices as i64) % 97,
                props: if indexed {
                    [("weight".into(), Value::Double(i as f64 % 1000.0))]
                        .into_iter()
                        .collect()
                } else {
                    Default::default()
                },
            }
        })
        .collect();
    storage.batch_insert_edges(SPACE, edges).expect("tail edges");
    session.abandon();
    drop(storage);
}

fn main() {
    std::env::set_var("LINKRS_RECOVERY_PHASES", "1");
    let (vertices, tail_edges) = sizes();
    let trials = if bench_group::quick_mode() { 2 } else { 3 };
    for trial in 0..trials {
        let dir = TempDir::new().expect("temp directory");
        let started = Instant::now();
        populate(dir.path(), vertices, tail_edges);
        eprintln!(
            "[replayseg] trial={trial} populate_ms={}",
            started.elapsed().as_millis()
        );

        let started = Instant::now();
        let storage = open_stored(dir.path());
        let replay_wall_ms = started.elapsed().as_millis();
        let stats = storage.last_recovery_stats().map(|s| {
            format!(
                "replayed={} parse={}ms filter={}ms restore={}ms apply={}ms total={}ms",
                s.wal_entries_replayed,
                s.parse_time_ms,
                s.filter_time_ms,
                s.restore_time_ms,
                s.apply_time_ms,
                s.recovery_time_ms
            )
        });
        assert!(
            storage.get_space(SPACE).expect("space").is_some(),
            "space must survive replay open"
        );
        drop(storage);
        println!(
            "trial={trial} vertices={vertices} tail_edges={tail_edges} replay_open_ms={replay_wall_ms} stats={}",
            stats.as_deref().unwrap_or("none")
        );

        let started = Instant::now();
        let storage = open_stored(dir.path());
        let clean_wall_ms = started.elapsed().as_millis();
        assert!(storage.get_space(SPACE).expect("space").is_some());
        drop(storage);
        println!("trial={trial} clean_open_ms={clean_wall_ms}");
    }
}
