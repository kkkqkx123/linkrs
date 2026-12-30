//! Node-group sharding for edge topology.
//!
//! Each edge direction is partitioned by bound-endpoint interval:
//! `group = vid >> group_bits`, `local = vid & (group_size - 1)`.
//! Every group owns one `CsrVariant` holding only the rows of its interval,
//! plus insert/delete/column-update dirt markers driving incremental
//! checkpoints. Neighbor keys keep global endpoint values; only row
//! addressing is local.
//!
//! Inside a group, fixed row windows form leaf regions carrying their own
//! three-kind dirt. Group dirt is the OR over its regions; reclaim passes
//! decide per region so unchanged regions are skipped, while checkpoints skip
//! clean groups at group granularity. Whole-group and whole-table ratios stay
//! observability only.
//!
//! Groups are sparse: only existing groups are materialized, the manifest
//! records existing group ids rather than a contiguous count, missing groups
//! read as empty and writes create them on demand, and no files are written
//! for missing groups. Endpoints are expected dense; sparse large endpoints
//! must be densified offline via vertex remapping before bulk load, otherwise
//! the group span stays wide while only existing groups consume memory and
//! files. The address width is locked at table creation; the only adjustment
//! outlet is the offline reshard tool, there is no online width-change branch.
//!
//! Timestamps and properties are sharded on disk by owner group and fall with
//! the same dirt as their group: small writes rewrite only dirty groups'
//! timestamp and property shards, never the whole table. The in-memory
//! visibility authority stays global by edge id; sharding changes only the
//! flush unit.
//!
//! Each group additionally holds a committed append log: the write-through
//! delta (inserts plus tombstone markers) since the last base rewrite.
//! Insert-only groups checkpoint by persisting the append log alone; groups
//! with delete dirt rewrite the base and discard the log. Append row indexes
//! are dropped after the flush that persists them.
//!
//! Concurrency: this container adds no locking of its own and follows the
//! canonical contract in [`super::mutable_csr`]. All mutation takes `&mut
//! self`; the route cache is the only shared mutable state and stays
//! correct under relaxed atomics because removals invalidate before they
//! unlink.
//!
//! Layout by responsibility (`node_group/` subdirectory):
//! - `address` holds group/region address arithmetic and density calibration.
//! - `dirt` holds the region/group dirt model and checkpoint classification.
//! - `manifest` holds the per-table existing-group layout record.
//! - `append_log` holds the per-group write-through delta and its codec.
//! - `core` holds construction, group materialization, routing and bulk insert.
//! - `freeze` holds explicit group freeze and unfreeze between mutable and
//!   packed forms.
//! - `read` holds routed physical read helpers.
//! - `iter` holds the cross-group scan iterator.
//! - `compaction` holds region observation, merge-scope selection and
//!   tombstone compaction passes.
//! - `stats` holds observability views summed across groups.
//! - `trait_impl` adapts the set to the CSR traits.

use linkrs_core::types::{EdgeStrategy, Timestamp};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;

use super::{CsrVariant, MappedFrozen, MutableCsrTrait, RecordForm};

pub(crate) mod address;
pub(crate) mod append_log;
pub(crate) mod compaction;
pub(crate) mod core;
pub(crate) mod dirt;
pub(crate) mod freeze;
pub(crate) mod iter;
pub(crate) mod manifest;
pub(crate) mod read;
pub(crate) mod shell;
pub(crate) mod stats;
pub(crate) mod trait_impl;

pub use address::{
    calibrator_max_density, calibrator_tree_height, group_base, group_id_for, group_size,
    local_vid, region_id_for_local, region_local_range, region_tail_gap, regions_per_group,
    validate_group_bits, DEFAULT_NODE_GROUP_BITS, LEAF_HIGH_CSR_DENSITY, LEAF_REGION_ROWS,
};
pub use compaction::{RegionMergeScope, GROUP_MERGE_MIN_DENSITY, REGION_MERGE_MIN_DENSITY};
pub use dirt::{EdgeCheckpointKind, GroupDirty, RegionDirty};
pub use freeze::{FreezeBlockReason, FreezeFeasibility};
pub use iter::{GroupPhysicalIter, ShardCsrIterator};
pub use manifest::{GroupDirEntry, TableShardManifest};
pub use stats::NodeGroupStats;

pub(crate) use append_log::{decode_append_ops, encode_append_ops, ShardAppendLog};
pub use shell::shell_read_stats;

#[derive(Debug, Clone)]
struct Shard {
    variant: CsrVariant,
    /// Derived serving cache for frozen groups. The heap variant stays
    /// authoritative: the mapping only accelerates reads and is dropped on
    /// every mutation of the variant (freeze, unfreeze, clear, load). It is
    /// only ever populated for frozen groups by the checkpoint load path.
    mapped: Option<MappedFrozen>,
    /// Persisted-but-unmaterialized group locator. While present, the
    /// heap variant holds no authority rows: frozen shells serve reads
    /// from `mapped`, mutable shells load through the locator on first
    /// touch. Declared after `mapped` so drop order releases the
    /// mapping handle before the locator clones.
    shell: Option<shell::GroupShell>,
    dirty: GroupDirty,
    regions: Vec<RegionDirty>,
    append: ShardAppendLog,
    /// Whether the group may hold tombstones. Set on deletes and on load,
    /// cleared after a reclaim scan visits the whole group. Lets reclaim
    /// passes skip groups that never held a deletion.
    reclaim_hint: bool,
    /// Physical tombstone entries in the group, kept as an over-estimate.
    ///
    /// Every tombstone-creating path increments it and every exact removal
    /// (compaction reporting, revert) decrements it, so zero guarantees the
    /// group holds no tombstones and reclaim walks can stop at O(1).
    /// Tombstone reuse on insert is not tracked and only over-estimates,
    /// which costs an extra scan but never skips needed work.
    dead_entries: usize,
}

/// Sharded topology container for one edge direction.
///
/// Routes every row-addressed operation to the group owning the bound
/// endpoint. Read paths never create groups; write paths create missing
/// groups on demand.
pub struct CsrShardSet {
    strategy: EdgeStrategy,
    group_bits: u32,
    overflow_chunk_edges: usize,
    /// Record form locked at construction; determines the CsrVariant kind
    /// created by `fresh_variant`. Immutable after construction.
    record_form: RecordForm,
    /// Current hot-path tombstone reuse cutoff, refreshed by the table
    /// maintenance pass and seeded into every freshly created group.
    tombstone_reuse_cutoff: Timestamp,
    shards: BTreeMap<usize, Shard>,
    /// Multi-entry decoded cache for mutable shells, bounded in bytes
    /// by [`Self::shell_cache_budget`]: read touches load a group once
    /// and keep it for reuse until the byte budget evicts the least
    /// recently used entry back to its shell locator. Dirty groups are
    /// never served from here and never evicted by it; their eviction
    /// channel is the recovery spill path plus checkpoint flush.
    shell_cache: parking_lot::RwLock<ShellCache>,
    /// Byte budget for the decoded shell cache. Seeded per edge table
    /// from the configured memory budget; zero means unbounded.
    shell_cache_budget: usize,
}

/// Byte-bounded LRU of decoded mutable shell groups.
///
/// Entries key by group id with their heap-size estimate captured at
/// insert; `order` runs least- to most-recently touched. Eviction
/// drops whole entries back to their persisted shells, never partial
/// groups, so a dropped entry re-decodes identically on next touch.
#[derive(Debug, Default)]
pub(crate) struct ShellCache {
    entries: HashMap<usize, (CsrVariant, usize)>,
    order: VecDeque<usize>,
    bytes: usize,
}

impl ShellCache {
    /// Whether an entry sits in the most-recent tail. Hits there skip
    /// the write-lock touch on the read fast path: sequential scans
    /// keep touching the MRU entry, and serializing every row read
    /// behind a writer lock would throttle concurrent readers for
    /// recency bookkeeping alone. Cold hits still touch below.
    fn is_recent(&self, gid: usize) -> bool {
        if !self.entries.contains_key(&gid) {
            return false;
        }
        match self.order.iter().position(|&cached| cached == gid) {
            Some(position) => self.order.len().saturating_sub(1 + position) < 4,
            None => false,
        }
    }

    /// Mark one entry most-recently used. Returns whether it exists.
    fn touch(&mut self, gid: usize) -> bool {
        if !self.entries.contains_key(&gid) {
            return false;
        }
        if let Some(position) = self.order.iter().position(|&cached| cached == gid) {
            self.order.remove(position);
        }
        self.order.push_back(gid);
        true
    }

    /// Insert or replace one entry as most-recently used, then evict
    /// least-recently used entries until the byte budget fits. The
    /// just-inserted entry always survives, so a single group larger
    /// than the budget still serves sequential scans. Returns evicted
    /// variants for the caller to drop outside the cache lock.
    fn put(&mut self, gid: usize, variant: CsrVariant, budget: usize) -> Vec<CsrVariant> {
        let bytes = variant.used_memory_size();
        shell::note_shell_cache_insert(bytes);
        if let Some((_, old_bytes)) = self.entries.insert(gid, (variant, bytes)) {
            self.bytes = self.bytes.saturating_sub(old_bytes);
            if let Some(position) = self.order.iter().position(|&cached| cached == gid) {
                self.order.remove(position);
            }
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.order.push_back(gid);
        let mut evicted = Vec::new();
        if budget > 0 {
            while self.bytes > budget && self.order.len() > 1 {
                let Some(lru) = self.order.pop_front() else {
                    break;
                };
                if let Some((variant, freed)) = self.entries.remove(&lru) {
                    self.bytes = self.bytes.saturating_sub(freed);
                    evicted.push(variant);
                }
            }
        }
        evicted
    }

    /// Remove one entry, returning its variant for immediate reuse
    /// when the caller is materializing the group for a write.
    fn take(&mut self, gid: usize) -> Option<CsrVariant> {
        let (variant, freed) = self.entries.remove(&gid)?;
        self.bytes = self.bytes.saturating_sub(freed);
        if let Some(position) = self.order.iter().position(|&cached| cached == gid) {
            self.order.remove(position);
        }
        Some(variant)
    }

    fn remove(&mut self, gid: usize) {
        let _ = self.take(gid);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn resident_bytes(&self) -> usize {
        self.bytes
    }

    /// Evict least-recently used entries until resident bytes fit
    /// `budget` (0 evicts everything). Returns evicted variants for
    /// the caller to drop outside the cache lock, and the estimated
    /// heap bytes they held. Unlike [`Self::put`], an explicit
    /// shrink may drop the most-recent entry too: relief actively
    /// emptying the cache must be able to reach zero.
    fn evict_to(&mut self, budget: usize) -> (Vec<CsrVariant>, usize) {
        let mut evicted = Vec::new();
        let mut freed = 0usize;
        while self.bytes > budget {
            let Some(lru) = self.order.pop_front() else {
                break;
            };
            if let Some((variant, entry_bytes)) = self.entries.remove(&lru) {
                self.bytes = self.bytes.saturating_sub(entry_bytes);
                freed = freed.saturating_add(entry_bytes);
                evicted.push(variant);
            }
        }
        (evicted, freed)
    }
}

impl Clone for CsrShardSet {
    fn clone(&self) -> Self {
        shell::register_shell_cache_consumer();
        Self {
            strategy: self.strategy,
            group_bits: self.group_bits,
            overflow_chunk_edges: self.overflow_chunk_edges,
            record_form: self.record_form,
            tombstone_reuse_cutoff: self.tombstone_reuse_cutoff,
            shards: self.shards.clone(),
            shell_cache: parking_lot::RwLock::new(ShellCache::default()),
            shell_cache_budget: self.shell_cache_budget,
        }
    }
}

impl Drop for CsrShardSet {
    fn drop(&mut self) {
        shell::unregister_shell_cache_consumer();
    }
}

impl fmt::Debug for CsrShardSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CsrShardSet")
            .field("strategy", &self.strategy)
            .field("group_bits", &self.group_bits)
            .field("overflow_chunk_edges", &self.overflow_chunk_edges)
            .field("record_form", &self.record_form)
            .field("tombstone_reuse_cutoff", &self.tombstone_reuse_cutoff)
            .field("shards", &self.shards)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
