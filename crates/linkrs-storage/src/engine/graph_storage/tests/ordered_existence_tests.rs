use super::*;

use crate::EdgePointKey;
use crate::StorageReader;

fn insert_vertex(storage: &mut GraphStorage, tag: &str, id: i64) {
    let vertex = Vertex::new(
        VertexId::try_from_int64(id).expect("test vertex id"),
        linkrs_core::vertex_edge_path::Tag::new(
            tag.to_string(),
            [("id".into(), Value::BigInt(id))].into_iter().collect(),
        ),
    );
    storage
        .insert_vertex("test_space", vertex)
        .expect("insert vertex");
}

#[test]
fn incoming_exists_uses_reverse_csr_and_keeps_input_order() {
    let mut storage = create_test_storage();
    setup_space(&mut storage);
    setup_person_tag(&mut storage);
    storage
        .create_tag(
            "test_space",
            &linkrs_core::types::TagInfo::new("Comment_".to_string())
                .with_properties(vec![PropertyDef::new("id".into(), DataType::BigInt)]),
        )
        .expect("create comment tag");
    storage
        .create_edge_type(
            "test_space",
            &EdgeTypeInfo::new("HASCREATOR".to_string())
                .with_src_tag("Comment_".to_string())
                .with_dst_tag("Person".to_string()),
        )
        .expect("create edge type");

    for id in [1, 2, 3, 10, 11] {
        let tag = if id < 10 { "Comment_" } else { "Person" };
        insert_vertex(&mut storage, tag, id);
    }
    storage
        .insert_edge(
            "test_space",
            Edge::new(
                VertexId::try_from_int64(1).expect("src"),
                VertexId::try_from_int64(10).expect("dst"),
                "HASCREATOR".to_string(),
                0,
                Default::default(),
            ),
        )
        .expect("insert reverse edge");
    // A second parallel edge only changes multiplicity, not existence.
    storage
        .insert_edge(
            "test_space",
            Edge::new(
                VertexId::try_from_int64(2).expect("src"),
                VertexId::try_from_int64(11).expect("dst"),
                "HASCREATOR".to_string(),
                0,
                Default::default(),
            ),
        )
        .expect("insert first edge");
    storage
        .insert_edge(
            "test_space",
            Edge::new(
                VertexId::try_from_int64(3).expect("src"),
                VertexId::try_from_int64(11).expect("dst"),
                "HASCREATOR".to_string(),
                0,
                Default::default(),
            ),
        )
        .expect("insert parallel edge");

    let flags = storage
        .incoming_edge_exists_batch(
            "test_space",
            &[
                VertexId::try_from_int64(11).expect("id"),
                VertexId::try_from_int64(10).expect("id"),
                VertexId::try_from_int64(2).expect("id"),
            ],
            "Comment_",
            "Person",
            "HASCREATOR",
        )
        .expect("existence read should succeed");
    assert_eq!(flags, vec![true, true, false]);
}

#[test]
fn edges_batch_matches_single_lookups_in_input_order() {
    let mut storage = create_test_storage();
    setup_space(&mut storage);
    setup_person_tag(&mut storage);
    setup_knows_edge(&mut storage);
    for id in [1, 2, 3, 4] {
        insert_vertex(&mut storage, "Person", id);
    }
    let mut insert = |src: i64, dst: i64, rank: i64, since: i32| {
        storage
            .insert_edge(
                "test_space",
                Edge::new(
                    VertexId::try_from_int64(src).expect("src"),
                    VertexId::try_from_int64(dst).expect("dst"),
                    "KNOWS".to_string(),
                    rank,
                    [("since".into(), Value::Int(since))]
                        .iter()
                        .cloned()
                        .collect(),
                ),
            )
            .expect("insert edge");
    };
    insert(3, 1, 0, 2020);
    insert(1, 2, 5, 2021);
    insert(2, 4, 0, 2022);
    storage
        .create_edge_type(
            "test_space",
            &EdgeTypeInfo::new("LIKES".to_string())
                .with_properties(vec![PropertyDef::new("since".into(), DataType::Int)]),
        )
        .expect("create LIKES edge type");
    storage
        .insert_edge(
            "test_space",
            Edge::new(
                VertexId::try_from_int64(4).expect("src"),
                VertexId::try_from_int64(3).expect("dst"),
                "LIKES".to_string(),
                1,
                [("since".into(), Value::Int(2023))]
                    .iter()
                    .cloned()
                    .collect(),
            ),
        )
        .expect("insert second-type edge");

    let key = |src: i64, dst: i64, rank: i64| EdgePointKey {
        src: VertexId::try_from_int64(src).expect("src"),
        dst: VertexId::try_from_int64(dst).expect("dst"),
        edge_type: "KNOWS".to_string(),
        rank,
    };
    // Deliberately unordered sources, a wrong-rank probe, a missing
    // edge, a missing endpoint vertex and a second edge type: every
    // entry must match the single-point entry at the same position.
    let keys = vec![
        key(2, 4, 0),
        key(1, 2, 0),
        key(3, 1, 0),
        key(4, 3, 0),
        key(1, 2, 5),
        key(99, 1, 0),
        EdgePointKey {
            src: VertexId::try_from_int64(4).expect("src"),
            dst: VertexId::try_from_int64(3).expect("dst"),
            edge_type: "LIKES".to_string(),
            rank: 1,
        },
    ];
    let batch = storage
        .get_edges_batch("test_space", &keys, None)
        .expect("batch lookup should succeed");
    assert_eq!(batch.len(), keys.len());
    for (key, got) in keys.iter().zip(&batch) {
        let single = storage
            .get_edge("test_space", &key.src, &key.dst, &key.edge_type, key.rank)
            .expect("single lookup should succeed");
        assert_eq!(
            single.as_ref().map(|edge| &edge.props),
            got.as_ref().map(|edge| &edge.props),
            "batch entry diverged for key {key:?}"
        );
        assert_eq!(
            single.is_some(),
            got.is_some(),
            "presence diverged for key {key:?}"
        );
    }
    assert!(batch[0].is_some() && batch[2].is_some() && batch[4].is_some());
    assert!(batch[1].is_none() && batch[3].is_none() && batch[5].is_none());
    assert_eq!(
        batch[6]
            .as_ref()
            .expect("second-type edge present")
            .edge_type,
        "LIKES"
    );
    assert_eq!(
        batch[6].as_ref().expect("second-type edge present").props["since"],
        Value::Int(2023)
    );

    // Projection follows the single-point projected semantics.
    let projected = storage
        .get_edges_batch(
            "test_space",
            &keys[..1],
            Some(&[std::sync::Arc::from("since")]),
        )
        .expect("projected batch should succeed");
    assert_eq!(
        projected[0].as_ref().expect("edge present").props["since"],
        Value::Int(2022)
    );
    let topology_only = storage
        .get_edges_batch("test_space", &keys[..1], Some(&[]))
        .expect("topology batch should succeed");
    let topology_edge = topology_only[0].as_ref().expect("edge present");
    assert!(
        topology_edge.props.is_empty(),
        "empty projection must decode topology only"
    );

    // An unknown edge type fails the whole batch, like the first
    // failing single probe would fail a sequential scan.
    let ghost = EdgePointKey {
        edge_type: "GHOST".to_string(),
        ..key(1, 2, 0)
    };
    assert!(
        storage
            .get_edges_batch("test_space", &[ghost], None)
            .is_err(),
        "unknown edge type must fail the batch"
    );
}
