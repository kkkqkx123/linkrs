//! Persistent single-write probe (P6 retest caliber).
//!
//! Measures the fsync-dominated single-edge insert latency on a persistent
//! store. The write-path window only skips an in-memory table-bytes walk, so
//! this caliber must not move with window or admission changes; the generous
//! bound only catches gross regressions (stuck fsync, accidental sync
//! amplification), never fine timing noise.

mod common;

use linkrs_core::types::{PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{StorageSchemaOps, StorageWriter};
use std::collections::HashMap;

const SPACE: &str = "bench";
const SAMPLES: usize = 100;

fn median_us(mut samples: Vec<u128>) -> u128 {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[test]
fn persistent_single_edge_insert_caliber() {
    let workdir = common::create_test_workdir();
    let mut storage = common::create_persistent_storage(workdir.path());
    let mut space = SpaceInfo::new(SPACE.to_string()).with_vid_type(DataType::BigInt);
    storage.create_space(&mut space).expect("space");
    storage
        .create_tag(
            SPACE,
            &TagInfo::new("Node".to_string()).with_properties(vec![PropertyDef::new(
                "value".to_string(),
                DataType::BigInt,
            )]),
        )
        .expect("tag");
    storage
        .create_edge_type(
            SPACE,
            &linkrs_core::types::EdgeTypeInfo::new("Link".to_string())
                .with_src_tag("Node".to_string())
                .with_dst_tag("Node".to_string()),
        )
        .expect("edge type");
    for id in 0..100i64 {
        storage
            .insert_vertex(
                SPACE,
                Vertex::new(
                    VertexId::try_from_int64(id).expect("vertex id"),
                    Tag::new(
                        "Node".to_string(),
                        [("value".into(), Value::BigInt(id))].into_iter().collect(),
                    ),
                ),
            )
            .expect("vertex insert");
    }

    let mut samples = Vec::with_capacity(SAMPLES);
    for i in 0..SAMPLES as i64 {
        let start = std::time::Instant::now();
        storage
            .insert_edge(
                SPACE,
                Edge {
                    src: VertexId::try_from_int64(i % 100).expect("src id"),
                    dst: VertexId::try_from_int64((i + 1) % 100).expect("dst id"),
                    edge_type: "Link".to_string(),
                    ranking: i,
                    props: HashMap::new(),
                },
            )
            .expect("edge insert");
        samples.push(start.elapsed().as_micros());
    }
    let median = median_us(samples);
    eprintln!("PERSISTENT-SINGLE samples={SAMPLES} median_us={median}");
    assert!(
        median < 10_000,
        "persistent single insert must stay fsync-caliber, got {median}us median"
    );
}
