use crate::index::traits::IndexGcOps;
use crate::index::types::{GcStats, IndexIdentity};
use crate::index::IndexDataManagerImpl;
use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};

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
    /// superseded ones. Each index compacts under its own rebuild write-gate
    /// segment so foreground delta publication for unrelated indexes is not
    /// blocked for the whole pass; retirement runs as one further segment.
    /// `max_compactions` bounds how many indexes one pass may compact, and
    /// indexes past the bound are left untouched by this pass.
    pub(crate) fn gc_index_generations(
        &self,
        safe_ts: Timestamp,
        compact: bool,
        max_compactions: usize,
    ) -> IndexGcOutcome {
        if safe_ts == 0 {
            return IndexGcOutcome::default();
        }
        self.refresh_legacy_checkpoint_pins();
        let before = self.cached_tombstone_count() as usize;
        let mut compacted = 0;
        if compact {
            let identities: Vec<IndexIdentity> = self.runtimes.read().keys().copied().collect();
            for identity in identities {
                if compacted >= max_compactions {
                    break;
                }
                let gate = self.rebuild_gate();
                let _guard = gate.write();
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
        let retired = {
            let gate = self.rebuild_gate();
            let _guard = gate.write();
            self.retire_generations(safe_ts)
        };
        // Physical counts only change when generations were merged or
        // removed; an idle pass keeps the incrementally maintained cache
        // and pays no full scan.
        if compacted > 0 || retired > 0 {
            self.resync_counts();
        }
        IndexGcOutcome {
            compacted,
            retired,
            tombstones_removed: before.saturating_sub(self.cached_tombstone_count() as usize),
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
    use crate::index::types::IndexIdentity;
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
    fn generation_gc_neither_resurrects_changed_values_nor_loses_live_entries() {
        let manager = IndexDataManagerImpl::new();
        manager.set_delta_publish_threshold(1);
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
            .expect("insert Alice");
        manager
            .update_vertex_indexes_mvcc(
                1,
                &Value::Int(2),
                "idx",
                &[("name".into(), Value::string("Bob"))],
                11,
            )
            .expect("insert Bob");
        manager
            .delete_vertex_indexes_mvcc(1, &Value::Int(1), &["idx".to_string()], 20)
            .expect("delete Alice");
        // Bob's live entry sits in an older generation than the newest;
        // renaming him must still tombstone the old value.
        manager
            .update_vertex_indexes_mvcc(
                1,
                &Value::Int(2),
                "idx",
                &[("name".into(), Value::string("Bobby"))],
                21,
            )
            .expect("rename Bob");

        let outcome = manager.gc_index_generations(25, true, usize::MAX);
        assert!(outcome.compacted > 0, "compaction must run over the chain");

        let alice = manager
            .lookup_tag_index_mvcc(1, &index, &Value::string("Alice"), 25)
            .expect("lookup Alice");
        assert!(
            alice.is_empty(),
            "deleted entry must not resurrect: {alice:?}"
        );
        let bob = manager
            .lookup_tag_index_mvcc(1, &index, &Value::string("Bob"), 25)
            .expect("lookup Bob");
        assert!(bob.is_empty(), "replaced value must not survive: {bob:?}");
        let bobby = manager
            .lookup_tag_index_mvcc(1, &index, &Value::string("Bobby"), 25)
            .expect("lookup Bobby");
        assert_eq!(bobby, vec![Value::Int(2)], "live entry must survive GC");

        // A later retire-only pass must not drop the merged live entry.
        manager.retire_generations(30);
        let bobby = manager
            .lookup_tag_index_mvcc(1, &index, &Value::string("Bobby"), 30)
            .expect("lookup Bobby after retire");
        assert_eq!(bobby, vec![Value::Int(2)]);
    }

    #[test]
    fn forced_compaction_stamps_logical_max_ts_not_merge_bound() {
        let manager = IndexDataManagerImpl::new();
        manager.set_delta_publish_threshold(1);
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
            .expect("insert Alice");
        manager
            .update_vertex_indexes_mvcc(
                1,
                &Value::Int(2),
                "idx",
                &[("name".into(), Value::string("Bob"))],
                11,
            )
            .expect("insert Bob");

        // Checkpoint-style forced merge uses the maximum bound for
        // tombstone judgement; the merged generation must still carry
        // the newest actual record timestamp (11), not the bound.
        let compacted = manager
            .compact_native_index_impl(
                IndexIdentity {
                    space_id: 1,
                    index_id: 1,
                },
                u64::MAX,
                true,
            )
            .expect("forced compaction");
        assert!(compacted);
        let catalog = manager
            .manifest_catalog(1, 1)
            .expect("catalog after compaction");
        let active = catalog.acquire().manifest().generation;
        let runtime = manager.runtime(1, 1).expect("runtime");
        let generation = runtime.generation(active).expect("active generation");
        assert_eq!(
            generation.max_ts, 11,
            "merged generation must stamp its logical max timestamp"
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
