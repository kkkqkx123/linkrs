use crate::storage::QueryStorage;
use linkrs_core::types::VertexId;
use linkrs_core::{Edge, Vertex};
use parking_lot::RwLock;
use std::sync::Arc;

/// Storage handle threaded into expression evaluation so global graph
/// functions (pagerank, connected components, bfs, ...) can read the
/// graph. Holds the query-level storage trait: every reader method the
/// builtins need resolves through its supertraits.
#[derive(Clone)]
pub struct GraphStorageRef {
    pub storage: Arc<RwLock<dyn QueryStorage>>,
    pub space: String,
}

impl std::fmt::Debug for GraphStorageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStorageRef")
            .field("space", &self.space)
            .finish_non_exhaustive()
    }
}

impl GraphStorageRef {
    pub fn new(storage: Arc<RwLock<dyn QueryStorage>>, space: String) -> Self {
        Self { storage, space }
    }

    pub fn get_neighbors(&self, node_id: &VertexId) -> Result<Vec<(VertexId, Edge)>, String> {
        use linkrs_core::types::EdgeDirection;
        let reader = self.storage.read();
        let edges = reader
            .get_node_edges(&self.space, node_id, EdgeDirection::Both, &[])
            .map_err(|e| format!("Storage error: {}", e))?;
        let neighbors: Vec<(VertexId, Edge)> = edges
            .into_iter()
            .map(|e| {
                let neighbor_id = if e.src == *node_id { e.dst } else { e.src };
                (neighbor_id, e)
            })
            .collect();
        Ok(neighbors)
    }

    pub fn get_vertex(&self, tag: &str, id: &VertexId) -> Result<Option<Vertex>, String> {
        let reader = self.storage.read();
        reader
            .get_vertex(&self.space, tag, id)
            .map_err(|e| format!("Storage error: {}", e))
    }
}
