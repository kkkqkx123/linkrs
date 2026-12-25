use std::ops::Range;
use std::sync::Arc;

use crate::executor::streaming::chunk::DataChunk;
use crate::executor::streaming::operators::state::SourceState;
use crate::executor::streaming::state::GlobalState;
use crate::storage::{
    open_index_cursor, EdgePointKey, IndexPredicate, IndexRow, IndexScanPlan, QueryStorage,
};
use linkrs_core::error::QueryError;
use linkrs_core::types::storage_ids::VertexId;
use linkrs_core::types::MAX_TIMESTAMP;
use linkrs_core::wal::EntityRef;
use linkrs_core::Value;
use parking_lot::RwLock;

use super::super::spec::{BoundIndexPredicate, IndexProjection};
use super::util::{
    attach_columnar_stats, make_flat_covering_edge_row, make_flat_covering_vertex_row,
    make_flat_edge_row, make_flat_vertex_row, reserve_memory, storage_error,
};
use super::SourceOperator;
use super::SourceOperatorKind;

/// Open the `IndexScan` source: build the physical scan plan and open the
/// cursor.
pub(crate) fn open(op: &mut SourceOperator) -> Result<(), QueryError> {
    let state = match &mut op.kind {
        SourceOperatorKind::IndexScan {
            storage,
            space_name,
            index_id,
            predicate,
            projection,
            limit,
            offset,
            partition_range,
            cursor,
            ..
        } => {
            let storage_ref = storage
                .as_ref()
                .ok_or_else(|| QueryError::execution("IndexScan requires storage".to_string()))?;
            let plan = build_index_scan_plan(
                storage_ref,
                space_name,
                *index_id,
                predicate,
                projection,
                *limit,
                *offset,
                partition_range.clone(),
            )?;
            *cursor =
                Some(open_index_cursor(storage_ref, &plan).map_err(|error| {
                    storage_error("IndexScan", "open cursor", space_name, error)
                })?);
            GlobalState::Source(SourceState::IndexScan { cursor: None })
        }
        _ => unreachable!("index_scan::open called for a non-index source"),
    };
    op.insert_state(state);
    Ok(())
}

/// Emit the next chunk from the index cursor, resolving row IDs back to
/// entities and handling covering rows.
pub(crate) fn next(op: &mut SourceOperator) -> Result<Option<DataChunk>, QueryError> {
    if !matches!(&op.kind, SourceOperatorKind::IndexScan { .. }) {
        unreachable!("index_scan::next called for a non-index source");
    }
    let vertex_projection: Vec<Arc<str>> = match &op.kind {
        SourceOperatorKind::IndexScan { projection, .. } => match projection {
            IndexProjection::Columns(cols) => {
                cols.iter().map(|name| Arc::from(name.as_str())).collect()
            }
            _ => Vec::new(),
        },
        _ => unreachable!("index_scan::next called for a non-index source"),
    };
    next_index_chunk(op, "IndexScan", &vertex_projection)
}

pub(crate) fn build_index_scan_plan(
    storage: &Arc<RwLock<dyn QueryStorage>>,
    space_name: &str,
    index_id: u64,
    predicate: &BoundIndexPredicate,
    projection: &IndexProjection,
    limit: Option<usize>,
    offset: usize,
    partition_range: Option<Range<i64>>,
) -> Result<IndexScanPlan, QueryError> {
    let physical_predicate = match predicate {
        BoundIndexPredicate::Equal { value, .. } => IndexPredicate::Equal(value.clone()),
        BoundIndexPredicate::Range {
            begin,
            end,
            include_begin,
            include_end,
            ..
        } => IndexPredicate::Range {
            lower: begin.clone(),
            upper: end.clone(),
            include_lower: *include_begin,
            include_upper: *include_end,
        },
        BoundIndexPredicate::Prefix { prefix, .. } => IndexPredicate::Prefix(prefix.clone()),
        BoundIndexPredicate::Full => IndexPredicate::All,
    };

    let projection = match projection {
        IndexProjection::RowIdOnly => None,
        IndexProjection::Columns(columns) => Some(
            columns
                .iter()
                .map(|name| Arc::from(name.as_str()))
                .collect(),
        ),
        IndexProjection::AllColumns => Some(Vec::new()),
    };
    let read_timestamp = storage
        .read()
        .operation_context()
        .map(|context| context.read_timestamp)
        // Context-less handles (tests, admin tools on quiescent stores)
        // read the latest committed baseline. Production scans always
        // carry a bound operation context with a pinned snapshot; a
        // context-less scan on a store with in-flight writers could
        // observe uncommitted versions, so new call sites must bind a
        // context instead of relying on this fallback.
        .unwrap_or(MAX_TIMESTAMP);

    let partition_id_range = partition_range;

    Ok(IndexScanPlan {
        space: space_name.to_string(),
        index_id,
        predicate: physical_predicate,
        partition: linkrs_storage::PartitionSelector::All,
        partition_id_range,
        projection,
        limit,
        offset,
        read_timestamp,
    })
}

/// Shared read context for index-scan chunk production.
pub(crate) struct IndexScanContext<'a> {
    pub(crate) storage: &'a Arc<RwLock<dyn QueryStorage>>,
    pub(crate) space_name: &'a str,
    pub(crate) edge_type_names: &'a mut std::collections::HashMap<u32, String>,
}

fn next_index_chunk(
    op: &mut SourceOperator,
    source: &str,
    vertex_projection: &[Arc<str>],
) -> Result<Option<DataChunk>, QueryError> {
    let SourceOperatorKind::IndexScan {
        storage,
        space_name,
        output_layout,
        cursor,
        edge_type_names,
        tag,
        ..
    } = &mut op.kind
    else {
        unreachable!("next_index_chunk called for a non-index source");
    };
    let storage = storage
        .as_ref()
        .ok_or_else(|| QueryError::execution("IndexScan requires storage".to_string()))?;
    let IndexScanContext {
        storage,
        space_name,
        edge_type_names,
    } = IndexScanContext {
        storage,
        space_name,
        edge_type_names,
    };
    let output_layout = &*output_layout;
    loop {
        if let Some(rt) = op.runtime.as_ref() {
            rt.ensure_not_cancelled()?;
        }
        let mut index_cursor = match cursor.take() {
            Some(cursor) => cursor,
            None => return Ok(None),
        };
        let rows = index_cursor
            .next_batch(op.config.chunk_size)
            .map_err(|error| storage_error(source, "read cursor", space_name, error))?;
        let exhausted = index_cursor.is_exhausted();
        let mut output_rows = Vec::with_capacity(rows.len());

        if !rows.is_empty() {
            let guard = storage.read();
            // Windowed backfill: covering rows materialize inline;
            // row-id rows collect into vertex and edge probe lists
            // resolved with one batched round trip each, then refill
            // their window slots in cursor order. A missing entity
            // keeps the per-row behavior (stale-row debug assertion,
            // no output row for that slot).
            let mut slots: Vec<Option<Vec<Value>>> = vec![None; rows.len()];
            let mut vertex_probes: Vec<(usize, VertexId)> = Vec::new();
            let mut edge_probes: Vec<(usize, EdgePointKey)> = Vec::new();
            for (slot_index, row) in rows.into_iter().enumerate() {
                match row {
                    IndexRow::Covering {
                        entity_ref,
                        columns,
                    } => match &entity_ref {
                        EntityRef::Vertex(_) => {
                            slots[slot_index] = make_flat_covering_vertex_row(
                                &entity_ref,
                                tag,
                                columns,
                                vertex_projection,
                            );
                        }
                        EntityRef::Edge { edge_type, .. } => {
                            let Some(name) = resolve_edge_type_name(
                                &*guard,
                                space_name,
                                *edge_type,
                                edge_type_names,
                                source,
                            )?
                            else {
                                continue;
                            };
                            slots[slot_index] = make_flat_covering_edge_row(
                                &entity_ref,
                                columns,
                                name,
                                vertex_projection,
                            );
                        }
                    },
                    IndexRow::RowId(entity_ref) => match &entity_ref {
                        EntityRef::Vertex(vid) => {
                            vertex_probes.push((slot_index, vid.clone()));
                        }
                        EntityRef::Edge {
                            src,
                            dst,
                            edge_type,
                            ranking,
                        } => {
                            let Some(name) = resolve_edge_type_name(
                                &*guard,
                                space_name,
                                *edge_type,
                                edge_type_names,
                                source,
                            )?
                            else {
                                continue;
                            };
                            edge_probes.push((
                                slot_index,
                                EdgePointKey {
                                    src: src.clone(),
                                    dst: dst.clone(),
                                    edge_type: name,
                                    rank: *ranking,
                                },
                            ));
                        }
                    },
                }
            }
            if !vertex_probes.is_empty() {
                let vids: Vec<VertexId> =
                    vertex_probes.iter().map(|(_, vid)| vid.clone()).collect();
                let fetched = if vertex_projection.is_empty() {
                    guard.get_vertices_batch(space_name, tag, &vids)
                } else {
                    guard.get_vertices_projected_batch(space_name, tag, &vids, vertex_projection)
                }
                .map_err(|error| {
                    storage_error(source, "get indexed vertices batch", space_name, error)
                })?;
                for ((slot_index, vid), vertex) in vertex_probes.iter().zip(fetched) {
                    match vertex {
                        Some(vertex) => {
                            slots[*slot_index] =
                                Some(make_flat_vertex_row(vertex, vertex_projection));
                        }
                        None => {
                            debug_assert!(
                                false,
                                "cursor yielded stale vertex {} in space {}",
                                vid, space_name
                            );
                        }
                    }
                }
            }
            if !edge_probes.is_empty() {
                let keys: Vec<EdgePointKey> =
                    edge_probes.iter().map(|(_, key)| key.clone()).collect();
                let fetched = guard
                    .get_edges_batch(space_name, &keys, None)
                    .map_err(|error| {
                        storage_error(source, "get indexed edges batch", space_name, error)
                    })?;
                for ((slot_index, key), edge) in edge_probes.iter().zip(fetched) {
                    match edge {
                        Some(edge) => {
                            slots[*slot_index] = Some(make_flat_edge_row(edge, vertex_projection));
                        }
                        None => {
                            debug_assert!(
                                false,
                                "cursor yielded stale edge {} -> {} {}@{} in space {}",
                                key.src, key.dst, key.edge_type, key.rank, space_name
                            );
                        }
                    }
                }
            }
            output_rows.extend(slots.into_iter().flatten());
        }

        *cursor = Some(index_cursor);
        if !output_rows.is_empty() {
            let reservation = reserve_memory(&op.runtime, &output_rows)?;
            let chunk = attach_columnar_stats(
                &op.runtime,
                DataChunk::new_with_layout(output_rows, output_layout.clone()),
            );
            let chunk = if let Some(reservation) = reservation {
                chunk.with_memory_reservation(reservation)
            } else {
                chunk
            };
            return Ok(Some(chunk));
        }
        if exhausted {
            return Ok(None);
        }
    }
}

/// Resolve an edge type name from its storage hash, using a per-query cache
/// so each distinct hash is resolved against the schema at most once.
pub(crate) fn resolve_edge_type_name(
    storage: &dyn QueryStorage,
    space_name: &str,
    hash: u32,
    cache: &mut std::collections::HashMap<u32, String>,
    source: &str,
) -> Result<Option<String>, QueryError> {
    if let Some(name) = cache.get(&hash) {
        return Ok(Some(name.clone()));
    }
    match storage.resolve_edge_type_name(space_name, hash) {
        Ok(Some(name)) => {
            cache.insert(hash, name.clone());
            Ok(Some(name))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(storage_error(
            source,
            "resolve edge type",
            space_name,
            error,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_core::types::storage_ids::VertexId;
    use linkrs_core::types::EdgeTypeInfo;
    use linkrs_core::Edge;

    use crate::executor::base::MemoryBudget;
    use crate::executor::streaming::operators::source_operator::{
        OperatorConfig, PhysicalOperatorId,
    };
    use crate::executor::streaming::runtime::{ExecutionRuntime, QueryIdentity};
    use crate::executor::streaming::slot::SlotLayout;
    use crate::storage::IndexCursor;
    use crate::storage::{IndexRow, MockStorage, StorageError};
    use linkrs_core::Value;

    /// FNV-1a matching the storage index write path (`stable_hash`).
    fn edge_type_hash(name: &str) -> u32 {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in name.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash as u32
    }

    fn knows_edge_entity_ref(ranking: i64) -> EntityRef {
        EntityRef::Edge {
            src: VertexId::try_from_int64(1).expect("valid vertex id"),
            dst: VertexId::try_from_int64(2).expect("valid vertex id"),
            edge_type: edge_type_hash("KNOWS"),
            ranking,
        }
    }

    #[derive(Debug)]
    struct FakeIndexCursor {
        rows: std::vec::IntoIter<IndexRow>,
        exhausted: bool,
    }

    impl FakeIndexCursor {
        fn new(rows: Vec<IndexRow>) -> Self {
            Self {
                rows: rows.into_iter(),
                exhausted: false,
            }
        }
    }

    impl IndexCursor for FakeIndexCursor {
        type Row = IndexRow;

        fn next_batch(&mut self, _batch_size: usize) -> Result<Vec<IndexRow>, StorageError> {
            if self.exhausted {
                return Ok(Vec::new());
            }
            self.exhausted = true;
            Ok(self.rows.by_ref().collect())
        }

        fn is_exhausted(&self) -> bool {
            self.exhausted
        }
    }

    fn test_runtime() -> Arc<ExecutionRuntime> {
        Arc::new(ExecutionRuntime::new(
            QueryIdentity::default(),
            MemoryBudget::new(1024 * 1024),
            None,
            crate::executor::base::SearchContext::default(),
        ))
    }

    fn test_config() -> OperatorConfig {
        OperatorConfig {
            chunk_size: 2048,
            partition_id: None,
            physical_operator_id: PhysicalOperatorId(0),
            ..OperatorConfig::default()
        }
    }

    #[test]
    fn covering_index_edge_rows_do_not_require_a_table_fetch() {
        let row = make_flat_covering_edge_row(
            &knows_edge_entity_ref(7),
            vec![("since".into(), Value::Int(2024))],
            "KNOWS".to_string(),
            &[],
        )
        .expect("edge entity should produce a covering row");
        let Value::Edge(edge) = &row[0] else {
            panic!("covering row should contain an edge");
        };
        assert_eq!(
            edge.src(),
            &VertexId::try_from_int64(1).expect("valid vertex id")
        );
        assert_eq!(
            edge.dst(),
            &VertexId::try_from_int64(2).expect("valid vertex id")
        );
        assert_eq!(edge.edge_type(), "KNOWS");
        assert_eq!(edge.ranking(), 7);
        assert_eq!(edge.get_property("since"), Some(&Value::Int(2024)));
    }

    #[test]
    fn index_scan_resolves_edge_row_ids_back_to_edges() {
        let storage = Arc::new(RwLock::new(
            MockStorage::new().expect("MockStorage should be created"),
        ));
        storage
            .write()
            .set_edge_types(vec![EdgeTypeInfo::new("KNOWS".to_string())]);
        storage.write().set_edges(vec![Edge::new(
            VertexId::try_from_int64(1).expect("valid vertex id"),
            VertexId::try_from_int64(2).expect("valid vertex id"),
            "KNOWS".to_string(),
            7,
            vec![("since".into(), Value::Int(2024))]
                .into_iter()
                .collect(),
        )]);

        let output_layout = Arc::new(SlotLayout::from_names(&["KNOWS".to_string()]));
        let mut source = SourceOperator::new(
            SourceOperatorKind::IndexScan {
                storage: Some(storage),
                space_name: "test".to_string(),
                index_name: "knows_idx".to_string(),
                index_id: 1,
                tag: String::new(),
                predicate: BoundIndexPredicate::Equal {
                    column: "since".to_string(),
                    value: Value::Int(2024),
                },
                projection: IndexProjection::RowIdOnly,
                limit: None,
                offset: 0,
                output_layout: output_layout.clone(),
                partition_range: None,
                cursor: Some(Box::new(FakeIndexCursor::new(vec![IndexRow::RowId(
                    knows_edge_entity_ref(7),
                )]))),
                edge_type_names: std::collections::HashMap::new(),
            },
            output_layout,
        );
        source.inject_context(Some(&test_runtime()), test_config());

        let chunk = source
            .next()
            .expect("pull should succeed")
            .expect("chunk should be Some");
        assert_eq!(chunk.len(), 1);
        let Value::Edge(edge) = &chunk.rows[0][0] else {
            panic!("row should contain an edge");
        };
        assert_eq!(edge.edge_type(), "KNOWS");
        assert_eq!(edge.ranking(), 7);
        assert_eq!(edge.get_property("since"), Some(&Value::Int(2024)));
    }

    #[test]
    fn index_scan_resolves_covering_edge_rows() {
        let storage = Arc::new(RwLock::new(
            MockStorage::new().expect("MockStorage should be created"),
        ));
        storage
            .write()
            .set_edge_types(vec![EdgeTypeInfo::new("KNOWS".to_string())]);

        let output_layout = Arc::new(SlotLayout::from_names(&[
            "KNOWS".to_string(),
            "KNOWS.since".to_string(),
        ]));
        let mut source = SourceOperator::new(
            SourceOperatorKind::IndexScan {
                storage: Some(storage),
                space_name: "test".to_string(),
                index_name: "knows_idx".to_string(),
                index_id: 1,
                tag: String::new(),
                predicate: BoundIndexPredicate::Equal {
                    column: "since".to_string(),
                    value: Value::Int(2024),
                },
                projection: IndexProjection::Columns(vec!["since".to_string()]),
                limit: None,
                offset: 0,
                output_layout: output_layout.clone(),
                partition_range: None,
                cursor: Some(Box::new(FakeIndexCursor::new(vec![IndexRow::Covering {
                    entity_ref: knows_edge_entity_ref(3),
                    columns: vec![("since".into(), Value::Int(2024))],
                }]))),
                edge_type_names: std::collections::HashMap::new(),
            },
            output_layout,
        );
        source.inject_context(Some(&test_runtime()), test_config());

        let chunk = source
            .next()
            .expect("pull should succeed")
            .expect("chunk should be Some");
        assert_eq!(chunk.len(), 1);
        let Value::Edge(edge) = &chunk.rows[0][0] else {
            panic!("row should contain an edge");
        };
        assert_eq!(edge.edge_type(), "KNOWS");
        assert_eq!(edge.ranking(), 3);
        assert_eq!(edge.get_property("since"), Some(&Value::Int(2024)));
    }

    #[test]
    fn index_scan_mixed_window_refills_in_cursor_order() {
        let vid1 = VertexId::try_from_int64(1).expect("valid vertex id");
        let vid2 = VertexId::try_from_int64(2).expect("valid vertex id");
        let storage = Arc::new(RwLock::new(
            MockStorage::new().expect("MockStorage should be created"),
        ));
        storage
            .write()
            .set_edge_types(vec![EdgeTypeInfo::new("KNOWS".to_string())]);
        storage.write().set_edges(vec![Edge::new(
            vid1.clone(),
            vid2.clone(),
            "KNOWS".to_string(),
            7,
            vec![("since".into(), Value::Int(2024))]
                .into_iter()
                .collect(),
        )]);
        storage.write().set_vertices(
            "test",
            vec![
                linkrs_core::Vertex::new(
                    vid1.clone(),
                    linkrs_core::Tag::new(
                        "Person".to_string(),
                        vec![(Arc::<str>::from("name"), Value::string("one"))]
                            .into_iter()
                            .collect(),
                    ),
                ),
                linkrs_core::Vertex::new(
                    vid2.clone(),
                    linkrs_core::Tag::new(
                        "Person".to_string(),
                        vec![(Arc::<str>::from("name"), Value::string("two"))]
                            .into_iter()
                            .collect(),
                    ),
                ),
            ],
        );

        let output_layout = Arc::new(SlotLayout::from_names(&["entity".to_string()]));
        let mut source = SourceOperator::new(
            SourceOperatorKind::IndexScan {
                storage: Some(storage),
                space_name: "test".to_string(),
                index_name: "mixed_idx".to_string(),
                index_id: 1,
                tag: "Person".to_string(),
                predicate: BoundIndexPredicate::Equal {
                    column: "since".to_string(),
                    value: Value::Int(2024),
                },
                projection: IndexProjection::RowIdOnly,
                limit: None,
                offset: 0,
                output_layout: output_layout.clone(),
                partition_range: None,
                cursor: Some(Box::new(FakeIndexCursor::new(vec![
                    IndexRow::RowId(EntityRef::Vertex(vid1.clone())),
                    IndexRow::RowId(knows_edge_entity_ref(7)),
                    IndexRow::Covering {
                        entity_ref: knows_edge_entity_ref(3),
                        columns: vec![("since".into(), Value::Int(2024))],
                    },
                    IndexRow::Covering {
                        entity_ref: EntityRef::Vertex(vid2.clone()),
                        columns: vec![("name".into(), Value::string("two"))],
                    },
                ]))),
                edge_type_names: std::collections::HashMap::new(),
            },
            output_layout,
        );
        source.inject_context(Some(&test_runtime()), test_config());

        let chunk = source
            .next()
            .expect("pull should succeed")
            .expect("chunk should be Some");
        assert_eq!(chunk.len(), 4);
        match &chunk.rows[0][0] {
            Value::Vertex(vertex) => assert_eq!(vertex.vid, vid1),
            other => panic!("slot 0 must be the indexed vertex, got {other:?}"),
        }
        match &chunk.rows[1][0] {
            Value::Edge(edge) => assert_eq!(edge.ranking(), 7),
            other => panic!("slot 1 must be the fetched edge, got {other:?}"),
        }
        match &chunk.rows[2][0] {
            Value::Edge(edge) => {
                assert_eq!(edge.ranking(), 3);
                assert_eq!(edge.get_property("since"), Some(&Value::Int(2024)));
            }
            other => panic!("slot 2 must be the covering edge, got {other:?}"),
        }
        match &chunk.rows[3][0] {
            Value::Vertex(vertex) => {
                assert_eq!(vertex.vid, vid2);
                assert_eq!(vertex.get_property("name"), Some(&Value::string("two")));
            }
            other => panic!("slot 3 must be the covering vertex, got {other:?}"),
        }
    }

    #[test]
    fn index_scan_resolves_edge_type_name_from_cache() {
        let storage = Arc::new(RwLock::new(
            MockStorage::new().expect("MockStorage should be created"),
        ));
        storage
            .write()
            .set_edge_types(vec![EdgeTypeInfo::new("KNOWS".to_string())]);

        let mut cache = std::collections::HashMap::new();
        let guard = storage.read();
        let name = resolve_edge_type_name(
            &*guard,
            "test",
            edge_type_hash("KNOWS"),
            &mut cache,
            "IndexScan",
        )
        .expect("resolve should succeed")
        .expect("KNOWS must resolve");
        assert_eq!(name, "KNOWS");
        assert!(cache.contains_key(&edge_type_hash("KNOWS")));

        let cached = resolve_edge_type_name(
            &*guard,
            "test",
            edge_type_hash("KNOWS"),
            &mut cache,
            "IndexScan",
        )
        .expect("cached resolve should succeed")
        .expect("cached name must resolve");
        assert_eq!(cached, "KNOWS");

        let missing = resolve_edge_type_name(&*guard, "test", 0xdead_beef, &mut cache, "IndexScan")
            .expect("missing resolve should succeed");
        assert!(missing.is_none());
    }

    #[test]
    fn covering_index_rows_do_not_require_a_table_fetch() {
        let row = make_flat_covering_vertex_row(
            &EntityRef::Vertex(VertexId::try_from_int64(7).expect("valid vertex id")),
            "",
            vec![("name".into(), Value::string("Alice"))],
            &[],
        )
        .expect("vertex entity should produce a covering row");
        let Value::Vertex(vertex) = &row[0] else {
            panic!("covering row should contain a vertex");
        };
        assert_eq!(vertex.vid.as_int64(), Some(7));
        assert_eq!(vertex.property_value("name"), Some(Value::string("Alice")));
    }

    #[test]
    fn covering_index_vertex_rows_emit_flat_property_columns() {
        let storage = Arc::new(RwLock::new(
            MockStorage::new().expect("MockStorage should be created"),
        ));
        let output_layout = Arc::new(SlotLayout::from_names(&[
            "v".to_string(),
            "v.name".to_string(),
            "v.age".to_string(),
        ]));
        let mut source = SourceOperator::new(
            SourceOperatorKind::IndexScan {
                storage: Some(storage),
                space_name: "test".to_string(),
                index_name: "person_idx".to_string(),
                index_id: 1,
                tag: "person".to_string(),
                predicate: BoundIndexPredicate::Equal {
                    column: "name".to_string(),
                    value: Value::string("Alice"),
                },
                projection: IndexProjection::Columns(vec!["name".to_string(), "age".to_string()]),
                limit: None,
                offset: 0,
                output_layout: output_layout.clone(),
                partition_range: None,
                cursor: Some(Box::new(FakeIndexCursor::new(vec![IndexRow::Covering {
                    entity_ref: EntityRef::Vertex(
                        VertexId::try_from_int64(7).expect("valid vertex id"),
                    ),
                    columns: vec![
                        ("name".into(), Value::string("Alice")),
                        ("age".into(), Value::BigInt(30)),
                    ],
                }]))),
                edge_type_names: std::collections::HashMap::new(),
            },
            output_layout,
        );
        source.inject_context(Some(&test_runtime()), test_config());

        let chunk = source
            .next()
            .expect("pull should succeed")
            .expect("chunk should be Some");
        assert_eq!(chunk.len(), 1);
        assert_eq!(chunk.rows[0].len(), 3);
        assert!(matches!(&chunk.rows[0][0], Value::Vertex(_)));
        assert_eq!(chunk.rows[0][1], Value::string("Alice"));
        assert_eq!(chunk.rows[0][2], Value::BigInt(30));
        assert_eq!(chunk.col_names(), vec!["v", "v.name", "v.age"]);
    }
}
