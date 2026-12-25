use std::sync::Arc;

use linkrs_core::types::{EdgeTypeInfo, Index, LabelId, SpaceInfo, TagInfo, VertexId};
use linkrs_core::{Edge, EdgeDirection, StorageError, Value, Vertex};

use crate::cursor::{EdgeCursor, IndexCursor, IndexRow, IndexScanPlan, ScanOptions, VertexCursor};
use crate::{HandleCountBinding, StorageReader};

use super::GraphStorage;
use super::{cursor_impl, index_manager, reader};

impl StorageReader for GraphStorage {
    fn get_vertex(
        &self,
        space: &str,
        tag: &str,
        id: &VertexId,
    ) -> Result<Option<Vertex>, StorageError> {
        reader::get_vertex(&self.ctx, space, tag, id)
    }

    fn layout_version(&self) -> u64 {
        self.ctx.layout_version()
    }

    fn vertex_id_domain(&self, space: &str) -> Option<std::ops::Range<i64>> {
        self.ctx.vertex_id_domain(space)
    }

    fn get_vertex_projected(
        &self,
        space: &str,
        tag: &str,
        id: &VertexId,
        projection: &[std::sync::Arc<str>],
    ) -> Result<Option<Vertex>, StorageError> {
        reader::get_vertex_projected(&self.ctx, space, tag, id, projection)
    }

    fn open_ordered_index_cursor(
        &self,
        plan: &IndexScanPlan,
        start_after: Option<Vec<u8>>,
        max_entries: usize,
    ) -> Result<Box<dyn IndexCursor<Row = IndexRow>>, StorageError> {
        let index = self
            .list_tag_indexes(&plan.space)?
            .into_iter()
            .find(|index| index.id == plan.index_id)
            .ok_or_else(|| {
                StorageError::not_found(format!(
                    "Index {} not found in space {}",
                    plan.index_id, plan.space
                ))
            })?;
        let space_id = self.ctx.schema_manager().get_space_id(&plan.space)?;
        let space_name = plan.space.clone();
        let tag_name = index.schema_name.clone();
        let ctx = self.ctx.clone();
        let stale_checker: Option<crate::index::types::StaleChecker> =
            Some(Arc::new(move |entity_ref| match entity_ref {
                linkrs_core::wal::EntityRef::Vertex(vid) => {
                    reader::get_vertex(&ctx, &space_name, &tag_name, vid)
                        .ok()
                        .flatten()
                        .is_some()
                }
                linkrs_core::wal::EntityRef::Edge { .. } => true,
            }));
        let cursor = self
            .ctx
            .index_data_manager()
            .read()
            .open_tag_index_cursor_paged(
                space_id,
                &index,
                plan,
                stale_checker,
                None,
                start_after,
                Some(max_entries),
            )?;
        Ok(Box::new(cursor))
    }

    fn ordered_index_proof(
        &self,
        space: &str,
        tag: &str,
        property: &str,
    ) -> Result<Option<crate::OrderedIndexProof>, StorageError> {
        reader::ordered_index_proof(&self.ctx, space, tag, property)
    }

    fn incoming_edge_exists_batch(
        &self,
        space: &str,
        dst_ids: &[VertexId],
        src_tag: &str,
        dst_tag: &str,
        edge_type: &str,
    ) -> Result<Vec<bool>, StorageError> {
        if self.edge_types_ttl_active(space, &[edge_type.to_string()])? {
            return crate::client::traits_reader::portable_incoming_edge_exists_batch(
                self, space, dst_ids, src_tag, dst_tag, edge_type,
            );
        }
        reader::incoming_edge_exists_batch(&self.ctx, space, dst_ids, src_tag, dst_tag, edge_type)
    }

    fn scan_vertices(&self, space: &str) -> Result<Vec<Vertex>, StorageError> {
        reader::scan_vertices(&self.ctx, space)
    }

    fn scan_vertices_by_tag(&self, space: &str, tag: &str) -> Result<Vec<Vertex>, StorageError> {
        reader::scan_vertices_by_tag(&self.ctx, space, tag)
    }

    fn scan_vertices_by_tag_paginated(
        &self,
        space: &str,
        tag: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vertex>, StorageError> {
        let options = crate::cursor::ScanOptions::new()
            .with_tag(tag.to_string())
            .with_offset(offset)
            .with_limit(limit);
        match self.create_vertex_cursor(space, &options) {
            Ok(mut cursor) => cursor.next_batch(limit),
            Err(e) if e.kind() == linkrs_core::error::storage::StorageErrorKind::NotSupported => {
                let all = reader::scan_vertices_by_tag(&self.ctx, space, tag)?;
                Ok(all.into_iter().skip(offset).take(limit).collect())
            }
            Err(e) => Err(e),
        }
    }

    fn scan_vertices_by_prop(
        &self,
        space: &str,
        tag: &str,
        prop: &str,
        value: &Value,
    ) -> Result<Vec<Vertex>, StorageError> {
        reader::scan_vertices_by_prop(&self.ctx, space, tag, prop, value)
    }

    fn get_edge(
        &self,
        space: &str,
        src: &VertexId,
        dst: &VertexId,
        edge_type: &str,
        rank: i64,
    ) -> Result<Option<Edge>, StorageError> {
        reader::get_edge(&self.ctx, space, src, dst, edge_type, rank)
    }

    fn get_edge_projected(
        &self,
        space: &str,
        src: &VertexId,
        dst: &VertexId,
        edge_type: &str,
        rank: i64,
        projection: &[Arc<str>],
    ) -> Result<Option<Edge>, StorageError> {
        reader::get_edge_projected(&self.ctx, space, src, dst, edge_type, rank, projection)
    }

    fn get_edges_batch(
        &self,
        space: &str,
        keys: &[crate::EdgePointKey],
        projection: Option<&[Arc<str>]>,
    ) -> Result<Vec<Option<Edge>>, StorageError> {
        reader::get_edges_batch(&self.ctx, space, keys, projection)
    }

    fn get_node_edges(
        &self,
        space: &str,
        node_id: &VertexId,
        direction: EdgeDirection,
        edge_types: &[String],
    ) -> Result<Vec<Edge>, StorageError> {
        reader::get_node_edges(&self.ctx, space, node_id, direction, edge_types)
    }

    fn get_node_edges_projected(
        &self,
        space: &str,
        node_id: &VertexId,
        direction: EdgeDirection,
        edge_types: &[String],
        projection: Option<&[Arc<str>]>,
        limit: Option<usize>,
    ) -> Result<Vec<Edge>, StorageError> {
        reader::get_node_edges_projected(
            &self.ctx, space, node_id, direction, edge_types, projection, limit,
        )
    }

    fn get_node_edges_projected_batch(
        &self,
        space: &str,
        node_ids: &[VertexId],
        direction: linkrs_core::EdgeDirection,
        edge_types: &[String],
        projection: Option<&[Arc<str>]>,
    ) -> Result<Vec<Vec<Edge>>, StorageError> {
        reader::get_node_edges_projected_batch(
            &self.ctx, space, node_ids, direction, edge_types, projection, None,
        )
    }

    fn get_node_edges_projected_batch_with_dst_groups(
        &self,
        space: &str,
        node_ids: &[VertexId],
        direction: linkrs_core::EdgeDirection,
        edge_types: &[String],
        projection: Option<&[Arc<str>]>,
        dst_groups: Option<&std::collections::HashSet<usize>>,
    ) -> Result<Vec<Vec<Edge>>, StorageError> {
        reader::get_node_edges_projected_batch(
            &self.ctx,
            space,
            node_ids,
            direction,
            edge_types,
            projection,
            dst_groups,
        )
    }

    fn get_node_edge_headers_batch(
        &self,
        space: &str,
        node_ids: &[VertexId],
        handles: Option<&[Option<(u32, u32)>]>,
        direction: linkrs_core::EdgeDirection,
        edge_types: &[String],
    ) -> Result<Vec<Vec<crate::EdgeTopology>>, StorageError> {
        reader::get_node_edge_headers_batch(
            &self.ctx, space, node_ids, handles, direction, edge_types,
        )
    }

    fn get_packed_node_edge_headers_batch(
        &self,
        space: &str,
        node_ids: &[VertexId],
        handles: Option<&[Option<(u32, u32)>]>,
        direction: linkrs_core::EdgeDirection,
        edge_types: &[String],
        schema: &crate::TopologySchema,
    ) -> Result<crate::PackedEdgeTopology, StorageError> {
        reader::packed_node_edge_headers_batch(
            &self.ctx, space, node_ids, handles, direction, edge_types, schema,
        )
    }

    fn prepare_handle_count_binding(
        &self,
        space: &str,
        direction: EdgeDirection,
        edge_types: &[String],
        schema: &crate::TopologySchema,
    ) -> Result<Option<HandleCountBinding>, StorageError> {
        reader::prepare_handle_count_binding(&self.ctx, space, direction, edge_types, schema)
    }

    fn get_packed_handle_counts_batch(
        &self,
        space: &str,
        parents: &[VertexId],
        handles: Option<&[Option<(u32, LabelId)>]>,
        direction: linkrs_core::EdgeDirection,
        edge_types: &[String],
        schema: &crate::TopologySchema,
        binding: Option<&HandleCountBinding>,
    ) -> Result<Option<crate::PackedHandleCounts>, StorageError> {
        reader::packed_handle_counts_batch(
            &self.ctx, space, parents, handles, direction, edge_types, schema, binding,
        )
    }

    fn vertex_ids_by_handles_batch(
        &self,
        _space: &str,
        _tag: &str,
        handles: &[Option<(u32, LabelId)>],
    ) -> Result<Option<Vec<Option<VertexId>>>, StorageError> {
        reader::vertex_ids_by_handles_batch(&self.ctx, handles, self.ctx.get_read_timestamp())
    }

    fn external_i64_ids_by_handles_batch(
        &self,
        _space: &str,
        _tag: &str,
        handles: &[Option<(u32, LabelId)>],
    ) -> Result<Option<Vec<Option<i64>>>, StorageError> {
        Ok(self
            .ctx
            .external_i64_ids_by_internal_handles(handles, self.ctx.get_read_timestamp()))
    }

    fn get_vertices_batch(
        &self,
        space: &str,
        tag: &str,
        ids: &[VertexId],
    ) -> Result<Vec<Option<Vertex>>, StorageError> {
        reader::get_vertices_batch(&self.ctx, space, tag, ids)
    }

    fn get_vertices_projected_batch(
        &self,
        space: &str,
        tag: &str,
        ids: &[VertexId],
        projection: &[Arc<str>],
    ) -> Result<Vec<Option<Vertex>>, StorageError> {
        reader::get_vertices_projected_batch(&self.ctx, space, tag, ids, projection)
    }

    fn get_vertex_property_columns_batch(
        &self,
        space: &str,
        tag: &str,
        ids: &[VertexId],
        properties: &[std::sync::Arc<str>],
    ) -> Result<Vec<Option<Vec<Value>>>, StorageError> {
        reader::get_vertex_property_columns_batch(&self.ctx, space, tag, ids, properties)
    }

    fn get_vertex_property_columns_with_handles_batch(
        &self,
        space: &str,
        tag: &str,
        ids: &[VertexId],
        properties: &[std::sync::Arc<str>],
        handles: &[Option<(u32, LabelId)>],
    ) -> Result<Vec<Option<Vec<Value>>>, StorageError> {
        reader::get_vertex_property_columns_with_handles_batch(
            &self.ctx, space, tag, ids, properties, handles,
        )
    }

    fn neighbor_dst_ids_batch(
        &self,
        space: &str,
        src_ids: &[VertexId],
        direction: EdgeDirection,
        edge_types: &[String],
    ) -> Result<Vec<Vec<VertexId>>, StorageError> {
        reader::neighbor_dst_ids_batch(&self.ctx, space, src_ids, direction, edge_types)
    }

    fn out_degree_batch(
        &self,
        space: &str,
        src_ids: &[VertexId],
        direction: EdgeDirection,
        edge_types: &[String],
    ) -> Result<Vec<usize>, StorageError> {
        reader::out_degree_batch(&self.ctx, space, src_ids, direction, edge_types)
    }

    fn neighbor_degree_batch(
        &self,
        space: &str,
        src_ids: &[VertexId],
        direction: EdgeDirection,
        edge_types: &[String],
    ) -> Result<Vec<usize>, StorageError> {
        reader::neighbor_degree_batch(&self.ctx, space, src_ids, direction, edge_types)
    }

    fn frontier_degree_batch(
        &self,
        space: &str,
        src_ids: &[VertexId],
        direction: EdgeDirection,
        edge_types: &[String],
    ) -> Result<crate::FrontierDegrees, StorageError> {
        reader::frontier_degree_batch(&self.ctx, space, src_ids, direction, edge_types)
    }

    fn edge_type_dangling_free(&self, space: &str, edge_type: &str) -> bool {
        self.ctx.is_edge_type_dangling_free(space, edge_type)
    }

    fn allows_dangling_skip(&self) -> bool {
        self.ctx.allows_dangling_skip()
    }

    fn scan_edges_by_type(&self, space: &str, edge_type: &str) -> Result<Vec<Edge>, StorageError> {
        reader::scan_edges_by_type(&self.ctx, space, edge_type)
    }

    fn scan_edges_by_type_parallel(
        &self,
        space: &str,
        edge_type: &str,
        shards: usize,
    ) -> Result<Vec<Edge>, StorageError> {
        reader::scan_edges_by_type_parallel(&self.ctx, space, edge_type, shards)
    }

    fn scan_all_edges(&self, space: &str) -> Result<Vec<Edge>, StorageError> {
        reader::scan_all_edges(&self.ctx, space)
    }

    fn scan_edges_by_type_paginated(
        &self,
        space: &str,
        edge_type: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Edge>, StorageError> {
        reader::scan_edges_by_type_paginated(&self.ctx, space, edge_type, offset, limit)
    }

    fn count_vertices_by_tag(&self, space: &str, tag: &str) -> Result<u64, StorageError> {
        reader::count_vertices_by_tag(&self.ctx, space, tag)
    }

    fn count_edges_by_type(&self, space: &str, edge_type: &str) -> Result<u64, StorageError> {
        reader::count_edges_by_type(&self.ctx, space, edge_type)
    }

    fn approximate_edge_count(&self, space: &str, edge_type: &str) -> Result<u64, StorageError> {
        reader::approximate_edge_count(&self.ctx, space, edge_type)
    }

    fn count_visible_vertices(&self, space: &str, tag: Option<&str>) -> Result<u64, StorageError> {
        reader::count_visible_vertices(&self.ctx, space, tag)
    }

    fn count_visible_edges(
        &self,
        space: &str,
        edge_type: &str,
        direction: EdgeDirection,
    ) -> Result<u64, StorageError> {
        reader::count_visible_edges(&self.ctx, space, edge_type, direction)
    }

    fn lookup_index(
        &self,
        space: &str,
        index_name: &str,
        value: &Value,
    ) -> Result<Vec<Value>, StorageError> {
        index_manager::lookup_index(&self.ctx, space, index_name, value)
    }

    fn enable_edge_property_index(
        &self,
        space: &str,
        edge_type: &str,
        pool_capacity: u64,
    ) -> Result<bool, StorageError> {
        reader::enable_edge_property_index(&self.ctx, space, edge_type, pool_capacity)
    }

    fn has_edge_property_index(&self, space: &str, edge_type: &str) -> Result<bool, StorageError> {
        reader::has_edge_property_index(&self.ctx, space, edge_type)
    }

    fn disable_edge_property_index(
        &self,
        space: &str,
        edge_type: &str,
    ) -> Result<(), StorageError> {
        reader::disable_edge_property_index(&self.ctx, space, edge_type)
    }

    fn lookup_edges_by_property_range(
        &self,
        space: &str,
        edge_type: &str,
        prop_name: &str,
        lower: Option<&Value>,
        upper: Option<&Value>,
        include_lower: bool,
        include_upper: bool,
    ) -> Result<Vec<Edge>, StorageError> {
        reader::lookup_edges_by_property_range(
            &self.ctx,
            space,
            edge_type,
            prop_name,
            lower,
            upper,
            include_lower,
            include_upper,
        )
    }

    fn get_vertex_with_schema(
        &self,
        space: &str,
        tag: &str,
        id: &Value,
    ) -> Result<Option<(TagInfo, Vec<u8>)>, StorageError> {
        reader::get_vertex_with_schema(&self.ctx, space, tag, id)
    }

    fn get_edge_with_schema(
        &self,
        space: &str,
        edge_type: &str,
        src: &Value,
        dst: &Value,
    ) -> Result<Option<(EdgeTypeInfo, Vec<u8>)>, StorageError> {
        reader::get_edge_with_schema(&self.ctx, space, edge_type, src, dst)
    }

    fn scan_vertices_with_schema(
        &self,
        space: &str,
        tag: &str,
    ) -> Result<Vec<(TagInfo, Vec<u8>)>, StorageError> {
        reader::scan_vertices_with_schema(&self.ctx, space, tag)
    }

    fn scan_edges_with_schema(
        &self,
        space: &str,
        edge_type: &str,
    ) -> Result<Vec<(EdgeTypeInfo, Vec<u8>)>, StorageError> {
        reader::scan_edges_with_schema(&self.ctx, space, edge_type)
    }

    fn get_space(&self, space: &str) -> Result<Option<SpaceInfo>, StorageError> {
        self.ctx.schema_manager().get_space(space)
    }

    fn get_space_by_id(&self, space_id: u64) -> Result<Option<SpaceInfo>, StorageError> {
        self.ctx.schema_manager().get_space_by_id(space_id)
    }

    fn list_spaces(&self) -> Result<Vec<SpaceInfo>, StorageError> {
        self.ctx.schema_manager().list_spaces()
    }

    fn get_space_id(&self, space: &str) -> Result<u64, StorageError> {
        self.ctx.schema_manager().get_space_id(space)
    }

    fn space_exists(&self, space: &str) -> bool {
        self.ctx
            .schema_manager()
            .get_space(space)
            .ok()
            .flatten()
            .is_some()
    }

    fn get_tag(&self, space: &str, tag: &str) -> Result<Option<TagInfo>, StorageError> {
        self.ctx.schema_manager().get_tag(space, tag)
    }

    fn list_tags(&self, space: &str) -> Result<Vec<TagInfo>, StorageError> {
        self.ctx.schema_manager().list_tags(space)
    }

    fn get_edge_type(
        &self,
        space: &str,
        edge_type: &str,
    ) -> Result<Option<EdgeTypeInfo>, StorageError> {
        self.ctx.schema_manager().get_edge_type(space, edge_type)
    }

    fn list_edge_types(&self, space: &str) -> Result<Vec<EdgeTypeInfo>, StorageError> {
        self.ctx.schema_manager().list_edge_types(space)
    }

    fn get_tag_index(&self, space: &str, index_name: &str) -> Result<Option<Index>, StorageError> {
        index_manager::get_tag_index(&self.ctx, space, index_name)
    }

    fn list_tag_indexes(&self, space: &str) -> Result<Vec<Index>, StorageError> {
        index_manager::list_tag_indexes(&self.ctx, space)
    }

    fn get_edge_index(&self, space: &str, index_name: &str) -> Result<Option<Index>, StorageError> {
        index_manager::get_edge_index(&self.ctx, space, index_name)
    }

    fn list_edge_indexes(&self, space: &str) -> Result<Vec<Index>, StorageError> {
        index_manager::list_edge_indexes(&self.ctx, space)
    }

    fn get_vertex_version_history(
        &self,
        space: &str,
        tag: &str,
    ) -> Result<Option<crate::LabelVersionHistory>, StorageError> {
        let tag_info = self.ctx.schema_manager().get_tag(space, tag)?;
        let tag_info = tag_info.ok_or_else(|| StorageError::label_not_found(tag.to_string()))?;

        let history = self.ctx.data_store().with_vertex_tables(|vertex_tables| {
            let table = vertex_tables
                .get(&tag_info.tag_id)
                .ok_or_else(|| StorageError::label_not_found(tag.to_string()))?;
            let version_history = table.version_history_ref();
            let guard = version_history
                .lock()
                .map_err(|_| StorageError::db_error("Failed to lock version_history"))?;
            Ok::<_, StorageError>(guard.clone())
        })?;
        Ok(Some(history))
    }

    fn get_edge_version_history(
        &self,
        space: &str,
        edge_type: &str,
    ) -> Result<Option<crate::LabelVersionHistory>, StorageError> {
        let edge_info = self.ctx.schema_manager().get_edge_type(space, edge_type)?;
        let edge_info =
            edge_info.ok_or_else(|| StorageError::label_not_found(edge_type.to_string()))?;

        let keys = {
            self.ctx
                .data_store()
                .catalog_read_snapshot()
                .with_edge_label_index(|edge_label_index| {
                    edge_label_index
                        .get(&edge_info.edge_type_id)
                        .cloned()
                        .ok_or_else(|| StorageError::label_not_found(edge_type.to_string()))
                })?
        };

        if keys.is_empty() {
            return Err(StorageError::label_not_found(edge_type.to_string()));
        }

        let key = &keys[0];

        let history = self.ctx.data_store().with_single_edge_table(key, |table| {
            let version_history = table.version_history_ref();
            let guard = version_history
                .lock()
                .map_err(|_| StorageError::db_error("Failed to lock version_history"))?;
            Ok::<_, StorageError>(guard.clone())
        })?;
        Ok(Some(history))
    }

    fn get_vertex_schema_changes(
        &self,
        space: &str,
        tag: &str,
        from_version: u64,
        to_version: u64,
    ) -> Result<Vec<crate::PropertyChange>, StorageError> {
        let history = self.get_vertex_version_history(space, tag)?;
        let history = history.ok_or_else(|| StorageError::label_not_found(tag.to_string()))?;

        let mut changes = Vec::new();
        for version in history.get_versions() {
            if version > from_version && version <= to_version {
                if let Some(version_changes) = history.change_log.get_version_changes(version) {
                    changes.extend(version_changes.iter().cloned());
                }
            }
        }

        Ok(changes)
    }

    fn get_edge_schema_changes(
        &self,
        space: &str,
        edge_type: &str,
        from_version: u64,
        to_version: u64,
    ) -> Result<Vec<crate::PropertyChange>, StorageError> {
        let history = self.get_edge_version_history(space, edge_type)?;
        let history =
            history.ok_or_else(|| StorageError::label_not_found(edge_type.to_string()))?;

        let mut changes = Vec::new();
        for version in history.get_versions() {
            if version > from_version && version <= to_version {
                if let Some(version_changes) = history.change_log.get_version_changes(version) {
                    changes.extend(version_changes.iter().cloned());
                }
            }
        }

        Ok(changes)
    }

    fn detect_vertex_breaking_changes(
        &self,
        space: &str,
        tag: &str,
        from_version: u64,
        to_version: u64,
    ) -> Result<Vec<crate::PropertyChange>, StorageError> {
        let changes = self.get_vertex_schema_changes(space, tag, from_version, to_version)?;
        Ok(changes.into_iter().filter(|c| c.is_breaking()).collect())
    }

    fn detect_edge_breaking_changes(
        &self,
        space: &str,
        edge_type: &str,
        from_version: u64,
        to_version: u64,
    ) -> Result<Vec<crate::PropertyChange>, StorageError> {
        let changes = self.get_edge_schema_changes(space, edge_type, from_version, to_version)?;
        Ok(changes.into_iter().filter(|c| c.is_breaking()).collect())
    }

    fn create_vertex_cursor(
        &self,
        space: &str,
        options: &ScanOptions,
    ) -> Result<Box<dyn VertexCursor>, StorageError> {
        let cursor =
            cursor_impl::GraphVertexCursor::new(self.ctx.clone(), space.to_string(), options)?;
        Ok(Box::new(cursor))
    }

    fn create_edge_cursor(
        &self,
        space: &str,
        options: &ScanOptions,
    ) -> Result<Box<dyn EdgeCursor>, StorageError> {
        cursor_impl::create_edge_cursor(self.ctx.clone(), space, options)
    }

    fn create_index_cursor(
        &self,
        plan: &IndexScanPlan,
    ) -> Result<Box<dyn IndexCursor<Row = IndexRow>>, StorageError> {
        let tag_indexes = self.list_tag_indexes(&plan.space)?;
        let edge_indexes = self.list_edge_indexes(&plan.space)?;
        let index_id = plan.index_id;
        if let Some(index) = tag_indexes.into_iter().find(|index| index.id == index_id) {
            let space_id = self.ctx.schema_manager().get_space_id(&plan.space)?;
            let space_name = plan.space.clone();
            let tag_name = index.schema_name.clone();
            let ctx = self.ctx.clone();
            let stale_checker: Option<crate::index::types::StaleChecker> =
                Some(Arc::new(move |entity_ref| match entity_ref {
                    linkrs_core::wal::EntityRef::Vertex(vid) => {
                        reader::get_vertex(&ctx, &space_name, &tag_name, vid)
                            .ok()
                            .flatten()
                            .is_some()
                    }
                    linkrs_core::wal::EntityRef::Edge { .. } => true,
                }));
            let cursor = self
                .ctx
                .index_data_manager()
                .read()
                .open_tag_index_cursor_full(space_id, &index, plan, stale_checker, None)?;
            return Ok(Box::new(cursor));
        }

        if let Some(index) = edge_indexes.into_iter().find(|index| index.id == index_id) {
            let space_id = self.ctx.schema_manager().get_space_id(&plan.space)?;
            let cursor = self
                .ctx
                .index_data_manager()
                .read()
                .open_edge_index_cursor_full(space_id, &index, plan, None, None)?;
            return Ok(Box::new(cursor));
        }

        Err(StorageError::not_found(format!(
            "Index {} not found in space {}",
            plan.index_id, plan.space
        )))
    }

    fn list_migration_history(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<Vec<crate::MigrationHistoryRecord>, StorageError> {
        Ok(self.ctx.list_migration_history(space, label, is_edge))
    }

    fn get_applied_versions(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<Vec<u64>, StorageError> {
        Ok(self.ctx.get_applied_versions(space, label, is_edge))
    }

    fn record_migration_history(
        &self,
        record: crate::MigrationHistoryRecord,
    ) -> Result<(), StorageError> {
        self.ctx.record_migration_history(record)
    }

    fn list_all_migration_history(
        &self,
    ) -> Result<Vec<crate::MigrationHistoryRecord>, StorageError> {
        Ok(self.ctx.list_all_migration_history())
    }
}
