use crate::index::traits::IndexGcOps;
use crate::index::types::{GcStats, IndexIdentity};
use crate::index::IndexDataManagerImpl;
use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};
use std::sync::atomic::Ordering;

/// Outcome of one generation-based index GC pass.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndexGcOutcome {
    pub compacted: usize,
    pub retired: usize,
    pub tombstones_removed: usize,
}

impl IndexDataManagerImpl {
    pub(crate) fn gc_runtime(
        &self,
        _safe_ts: Timestamp,
        _batch_size: usize,
    ) -> StorageResult<GcStats> {
        // Tombstone cleanup is handled by generation retirement + compaction.
        // Per-entry tombstone removal is no longer needed because clear paths
        // now publish delta generations (tombstones live in sub-generations).
        Ok(GcStats::default())
    }

    /// Reclaim index tombstones by compacting active generations and retiring
    /// old ones under the rebuild write gate, which serializes this pass with
    /// foreground delta publication and index splits. `max_compactions` bounds
    /// how many indexes one pass may compact.
    pub(crate) fn gc_index_generations(
        &self,
        safe_ts: Timestamp,
        compact: bool,
        max_compactions: usize,
    ) -> IndexGcOutcome {
        if safe_ts == 0 {
            return IndexGcOutcome::default();
        }
        let gate = self.rebuild_gate();
        let _guard = gate.write();
        let before = self.full_counts().0;
        let mut compacted = 0;
        if compact {
            let identities: Vec<IndexIdentity> = self.runtimes.read().keys().copied().collect();
            for identity in identities {
                if compacted >= max_compactions {
                    break;
                }
                match self.compact_native_index(identity, safe_ts) {
                    Ok(true) => compacted += 1,
                    Ok(false) => {}
                    Err(error) => {
                        log::warn!(
                            "Index generation compaction failed for {}: {}",
                            identity.index_id,
                            error
                        );
                    }
                }
            }
        }
        let retired = self.retire_generations(safe_ts);
        let (after_tombstones, after_active) = self.full_counts();
        self.cached_tombstone_count
            .store(after_tombstones as u64, Ordering::Relaxed);
        self.cached_active_entry_count
            .store(after_active as u64, Ordering::Relaxed);
        IndexGcOutcome {
            compacted,
            retired,
            tombstones_removed: before.saturating_sub(after_tombstones),
        }
    }
}

impl IndexGcOps for IndexDataManagerImpl {
    fn gc_tombstones(&self, safe_ts: Timestamp) -> Result<GcStats, StorageError> {
        self.gc_runtime(safe_ts, usize::MAX)
    }

    fn gc_tombstones_incremental(
        &self,
        safe_ts: Timestamp,
        batch_size: usize,
    ) -> Result<GcStats, StorageError> {
        self.gc_runtime(safe_ts, batch_size)
    }

    fn tombstone_count(&self) -> usize {
        self.cached_tombstone_count() as usize
    }
}

#[cfg(test)]
mod tests {
    use crate::index::traits::{IndexGcOps, VertexIndexOps};
    use crate::index::IndexDataManagerImpl;
    use linkrs_core::types::{Index, IndexConfig, IndexField, IndexType};
    use linkrs_core::Value;

    #[test]
    fn tombstone_count_zero_for_empty_manager() {
        let manager = IndexDataManagerImpl::new();
        assert_eq!(manager.tombstone_count(), 0);
    }

    fn index_with_tombstones() -> IndexDataManagerImpl {
        let manager = IndexDataManagerImpl::new();
        let index = Index::new(IndexConfig {
            id: 1,
            name: "idx".to_string(),
            space_id: 1,
            schema_name: "person".to_string(),
            fields: vec![IndexField::new(
                "name".to_string(),
                Value::string(""),
                false,
            )],
            properties: vec![],
            index_type: IndexType::TagIndex,
            is_unique: false,
            covering: false,
            partial_condition: None,
        });
        manager.register_native_index(1, &index).expect("register");
        manager
            .update_vertex_indexes_mvcc(
                1,
                &Value::Int(1),
                "idx",
                &[("name".into(), Value::string("Alice"))],
                10,
            )
            .expect("write");
        manager
            .delete_vertex_indexes_mvcc(1, &Value::Int(1), &["idx".to_string()], 20)
            .expect("delete");
        manager
    }

    #[test]
    fn tombstones_are_published_as_delta_generations() {
        let manager = index_with_tombstones();
        assert!(
            manager.tombstone_count() > 0,
            "expected tombstones after delete"
        );

        // With delta generation approach, per-entry tombstone removal is
        // replaced by generation retirement + compaction.
        // gc_runtime returns 0 — tombstones live in sub-generations until
        // compaction or the entire generation is retired.
        let stats = manager
            .gc_tombstones_incremental(25, 100)
            .expect("gc should succeed");
        assert_eq!(stats.total_removed(), 0, "per-entry GC is a no-op");
        assert!(
            manager.tombstone_count() > 0,
            "tombstones remain until compaction retires the delta generation"
        );
    }

    #[test]
    fn generation_gc_reclaims_tombstones_and_updates_cache() {
        let manager = index_with_tombstones();
        let before = manager.tombstone_count();
        assert!(before > 0);

        let outcome = manager.gc_index_generations(25, true, usize::MAX);
        assert!(outcome.compacted + outcome.retired > 0);
        assert_eq!(outcome.tombstones_removed, before);
        assert_eq!(manager.cached_tombstone_count(), 0);
        assert_eq!(manager.tombstone_count(), 0);
    }
}
