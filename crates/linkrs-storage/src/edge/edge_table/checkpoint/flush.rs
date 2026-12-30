//! Incremental flush orchestration and checkpoint metrics.

use super::super::core::EdgeStore;
use super::layout::{
    file_bytes, in_group_path, manifest_path, out_group_path, props_group_path, ts_group_path,
};
use super::snapshot::snapshot_path_for;
use super::topology::GroupFlush;
use crate::edge::node_group::{EdgeCheckpointKind, TableShardManifest};
use crate::edge::CsrBase;
use linkrs_core::StorageResult;
use std::path::Path;

impl EdgeStore {
    /// Flush dirty state incrementally with one commit point.
    ///
    /// One owner group is one persistence unit: its topology base or append
    /// sidecar, timestamp shard and property shard share the same dirt and
    /// are flushed in the same batch, then cleared together. Commit order is
    /// fixed: all data files first, metadata carrying the manifest tail
    /// second, manifest last as the sole validity bit.
    ///
    /// Each group picks its own mode: groups carrying delete dirt rewrite
    /// the base and absorb (then delete) their sidecar; insert-only groups
    /// persist the cumulative append sidecar alone, so small writes never
    /// trigger a whole-group rewrite and flushed bytes stay proportional to
    /// the dirty regions. Timestamp and property shards fall with the same
    /// dirt as their owner group, so small writes rewrite only dirty owners
    /// rather than global files. In-memory append row indexes are dropped
    /// after the flush that persists them; the on-disk sidecar stays
    /// cumulative until a base merge absorbs it. Data files land through
    /// no-sync shadow renames inside one batch with a single directory sync,
    /// so one refresh pays one directory sync for all data files instead of
    /// one per file. A crash before the manifest publish leaves only
    /// discardable `.tmp` state plus the previous consistent snapshot; a
    /// crash between data files never mixes epochs because loading only
    /// trusts the manifest and rebuilds groups with missing companions as
    /// empty. Property statistics are refreshed before shards are serialized
    /// so they follow the checkpoint. The checkpoint kind is Rebalance when
    /// any group merged a base, AppendOnly otherwise. Flushed bytes, elapsed
    /// time and authority tombstone totals are reported to the shared metrics
    /// registry when one is set. Returns the checkpoint kind for engine-side
    /// logging.
    pub(crate) fn flush_incremental(
        &mut self,
        dir: &Path,
        page_size: usize,
        level: i32,
    ) -> StorageResult<EdgeCheckpointKind> {
        self.flush_incremental_with_carryover(dir, page_size, level, None)
    }

    /// Flush like [`Self::flush_incremental`], additionally carrying
    /// clean per-group files over from the previous published checkpoint
    /// directory when one is supplied.
    pub(crate) fn flush_incremental_with_carryover(
        &mut self,
        dir: &Path,
        page_size: usize,
        level: i32,
        carryover_dir: Option<&Path>,
    ) -> StorageResult<EdgeCheckpointKind> {
        crate::compression::with_table_flush_lock(dir, || {
            self.flush_incremental_unsynchronized(dir, page_size, level, carryover_dir)
        })
    }

    /// Link clean authoritative files from the previous checkpoint tree
    /// into the fresh one. Only files this flush will not rewrite are
    /// linked: clean topology groups (no dirt, no append log) together
    /// with their snapshot sidecars, timestamp shards of clean owners,
    /// and property shards of clean owners other than the fallback
    /// owner. Dirty or append-carrying groups are rewritten below
    /// exactly as without carryover, so a later in-place rewrite can
    /// never alias the previous tree; sidecar writes swap in through a
    /// temp rename, so a linked sidecar is never mutated through the
    /// alias either. Other derived cache files are never linked; the
    /// load side rebuilds them. Every failure degrades to the ordinary
    /// missing-file rewrite path.
    fn link_carryover_files(&mut self, previous: &Path, dir: &Path) {
        fn carry(source: &Path, target: &Path) {
            if !source.is_file() || target.exists() {
                return;
            }
            if let Err(error) = std::fs::hard_link(source, target) {
                if let Err(copy_error) = std::fs::copy(source, target) {
                    log::warn!(
                        "edge carryover of {} failed ({error}); copy also failed ({copy_error}); file will be rewritten",
                        target.display()
                    );
                }
            }
        }
        let carry_groups = |csr: &crate::edge::CsrShardSet, outgoing: bool| {
            for gid in csr.existing_group_ids() {
                if csr.needs_checkpoint(gid) || csr.group_has_append_log(gid) {
                    continue;
                }
                let (source, target) = if outgoing {
                    (out_group_path(previous, gid), out_group_path(dir, gid))
                } else {
                    (in_group_path(previous, gid), in_group_path(dir, gid))
                };
                carry(&source, &target);
                // The sidecar rides with its clean base: identical base
                // bytes make the carried mapping valid for this epoch.
                carry(&snapshot_path_for(&source), &snapshot_path_for(&target));
            }
        };
        carry_groups(&self.out_csr, true);
        carry_groups(&self.in_csr, false);
        let ts_dirty: std::collections::HashSet<u32> =
            self.timestamp_dirty_owners().into_iter().collect();
        for gid in self.owner_group_ids() {
            if !ts_dirty.contains(&gid) {
                carry(&ts_group_path(previous, gid), &ts_group_path(dir, gid));
            }
        }
        let mut props_dirty: std::collections::HashSet<u32> = if self.properties_dirty {
            self.property_dirty_owners().into_iter().collect()
        } else {
            std::collections::HashSet::new()
        };
        for gid in self.properties.group_ids() {
            if self.properties.is_group_dirty(gid) {
                props_dirty.insert(gid);
            }
        }
        let owners = self.owner_group_ids();
        // The fallback owner absorbs orphan groups at flush time, which
        // can turn its shard dirty after this check; never link it.
        if let Some(fallback) = owners.first() {
            props_dirty.insert(*fallback);
        }
        for gid in owners {
            if !props_dirty.contains(&gid) {
                carry(
                    &props_group_path(previous, gid),
                    &props_group_path(dir, gid),
                );
            }
        }
    }

    fn flush_incremental_unsynchronized(
        &mut self,
        dir: &Path,
        page_size: usize,
        level: i32,
        carryover_dir: Option<&Path>,
    ) -> StorageResult<EdgeCheckpointKind> {
        let started = std::time::Instant::now();
        std::fs::create_dir_all(dir)?;
        crate::compression::cleanup_shadow_files(dir)?;
        // Deferred deletes (recovery window) stamp into the groups
        // about to flush; merging here keeps shard writes on the
        // ordinary materialize path with no flush-side special case.
        // Carryover linking runs after the merge so its dirt predicates
        // see the same state the shard writers below will act on.
        self.merge_pending_delete_deltas()?;
        if let Some(previous) = carryover_dir {
            self.link_carryover_files(previous, dir);
        }

        let manifest = TableShardManifest {
            group_bits: self.config.node_group_bits,
            out_groups: self
                .out_csr
                .existing_group_ids()
                .into_iter()
                .map(|gid| gid as u32)
                .collect(),
            in_groups: self
                .in_csr
                .existing_group_ids()
                .into_iter()
                .map(|gid| gid as u32)
                .collect(),
            out_dirs: self.out_csr.group_dir_entries(),
            in_dirs: self.in_csr.group_dir_entries(),
        };
        let dirty_groups =
            self.out_csr.dirty_group_ids().len() + self.in_csr.dirty_group_ids().len();

        let mut flushed_bytes = 0u64;
        flushed_bytes += self.flush_timestamp_shards(dir, page_size, level)?;
        flushed_bytes += self.flush_owner_dense(dir)?;
        flushed_bytes += self.flush_property_shards(dir, page_size, level)?;
        self.refresh_segment_stats();
        flushed_bytes += self.flush_segment_stats(dir, page_size, level)?;
        flushed_bytes += self.flush_form_profile(dir, page_size, level)?;
        let (out_bytes, out_rebalanced) = self.flush_group_set(&GroupFlush {
            dir,
            page_size,
            level,
            outgoing: true,
            section_id: crate::persistence::section::EDGE_OUT_CSR,
            append_section_id: crate::persistence::section::EDGE_OUT_APPEND,
            manifest: &manifest,
        })?;
        flushed_bytes += out_bytes;
        let (in_bytes, in_rebalanced) = self.flush_group_set(&GroupFlush {
            dir,
            page_size,
            level,
            outgoing: false,
            section_id: crate::persistence::section::EDGE_IN_CSR,
            append_section_id: crate::persistence::section::EDGE_IN_APPEND,
            manifest: &manifest,
        })?;
        flushed_bytes += in_bytes;
        // Spilled groups were materialized from their spill images and
        // written as bases above; the images are derived state now.
        self.sweep_spilled_files();
        let kind = if out_rebalanced || in_rebalanced {
            EdgeCheckpointKind::Rebalance
        } else {
            EdgeCheckpointKind::AppendOnly
        };
        crate::compression::sync_dir(dir)?;
        flushed_bytes += self.flush_metadata_file(dir, page_size, level, &manifest)?;
        self.write_manifest(dir, &manifest)?;
        flushed_bytes += file_bytes(&manifest_path(dir));

        self.properties_dirty = false;
        self.checkpoint_fenced = false;
        self.out_csr.clear_all_column_dirty();
        self.in_csr.clear_all_column_dirty();
        // A checkpoint re-establishes the base: any pre-checkpoint switch is
        // now durable and the mandatory-checkpoint fence lifts.
        self.migration_pending_checkpoint = false;
        let orphan_files = self.remove_orphan_group_files(dir);
        let encoding_saved: usize = self
            .topology_encoding_report()
            .iter()
            .map(|(_, _, plain, encoded)| plain.saturating_sub(*encoded))
            .sum();
        log::debug!(
            "EdgeTable[{}] checkpoint kind={:?} dirty_groups={} bytes={} live_edges={} encoding_saved={} orphan_files={}",
            self.label,
            kind,
            dirty_groups,
            flushed_bytes,
            self.out_csr.edge_count() + self.in_csr.edge_count(),
            encoding_saved,
            orphan_files
        );
        if let Some(stats) = &self.stats_manager {
            stats.record_incremental_checkpoint(started.elapsed(), flushed_bytes);
            stats.record_checkpoint_strategy_by_name("incremental");
            let tombstones = self.mvcc.tombstone_stats();
            let active_snapshots: u64 = self.mvcc.active_snapshots.values().sum::<usize>() as u64;
            let saturate = |ts: Option<u64>| ts.map(|v| u32::try_from(v).unwrap_or(u32::MAX));
            stats.record_tombstone_stats(
                tombstones.count as u64,
                tombstones.memory_bytes as u64,
                saturate(tombstones.oldest_delete_ts),
                saturate(tombstones.newest_delete_ts),
                active_snapshots,
            );
            // Single-caliber fragmentation observability: the trigger gate in
            // the compaction module consumes the same ratio, so the panel and
            // the trigger can never disagree on the value.
            let mut total_capacity = 0usize;
            let mut wasted_capacity = 0usize;
            for shard in [&self.out_csr, &self.in_csr] {
                if let Some(fragment) = shard.fragmentation_stats() {
                    total_capacity += fragment.total_capacity;
                    wasted_capacity += fragment.wasted_capacity;
                }
            }
            let ratio = if total_capacity == 0 {
                0.0
            } else {
                wasted_capacity as f32 / total_capacity as f32
            };
            stats.record_fragmentation_stats(
                ratio,
                (self.out_csr.wasted_bytes_estimate() + self.in_csr.wasted_bytes_estimate()) as u64,
            );
        }
        self.wal_dir = Some(dir.to_path_buf());
        let _ = super::super::wal::truncate(dir);
        Ok(kind)
    }
}
