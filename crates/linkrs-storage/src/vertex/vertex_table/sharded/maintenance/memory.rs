//! Table-level memory accounting and version-history handle.

use super::super::ShardedVertexTable;

impl ShardedVertexTable {
    pub fn version_history_ref(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<crate::schema::LabelVersionHistory>> {
        self.shards[0].read().version_history_ref()
    }

    pub fn memory_size(&self) -> usize {
        let mut total = std::mem::size_of::<Self>();
        for shard in &self.shards {
            total += shard.read().memory_size();
        }
        total
    }

    pub fn used_memory_size(&self) -> usize {
        let mut total = std::mem::size_of::<Self>();
        for shard in &self.shards {
            total += shard.read().used_memory_size();
        }
        total
    }

    /// Charged-used components of `used_memory_size`: id-indexer heap
    /// stripes, per-vertex timestamp array, and the column-form
    /// partition. Label and cache-estimate bytes stay with the
    /// caller's residual so the components close to the total.
    pub fn used_partition_parts(
        &self,
    ) -> (
        usize,
        usize,
        crate::vertex::column::ColumnUsedPartition,
        usize,
    ) {
        let (mut id_indexer_bytes, mut timestamp_bytes, mut total) =
            (0usize, 0usize, std::mem::size_of::<Self>());
        let mut partition = crate::vertex::column::ColumnUsedPartition::default();
        for shard in &self.shards {
            let shard = shard.read();
            id_indexer_bytes = id_indexer_bytes.saturating_add(shard.id_indexer.memory_size());
            timestamp_bytes = timestamp_bytes.saturating_add(
                shard.timestamps.read().size()
                    * std::mem::size_of::<linkrs_core::types::Timestamp>(),
            );
            partition.add(shard.columns.used_partition());
            total = total.saturating_add(shard.used_memory_size());
        }
        (id_indexer_bytes, timestamp_bytes, partition, total)
    }
}
