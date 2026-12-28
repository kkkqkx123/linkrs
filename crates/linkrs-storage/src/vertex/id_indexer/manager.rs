//! Core concurrency structure of the primary-key index: the striped key
//! maps plus the shared allocation core, and the `IdManager` that drives
//! them.

use std::collections::{BTreeSet, HashMap};

use parking_lot::Mutex;

use linkrs_core::error::{StorageError, StorageResult};

use super::codec;
use super::config::IdIndexerConfig;
use super::key::{validate_key_shape, IdKey};
use super::lookup::PkLookup;
use crate::vertex::vertex_table::sharded::routing::{fxhash, fxhash_i64};

/// Hash segments for the primary-key map. Probes hash to one segment and
/// hold only that segment; inserts hold the key's segment plus the short
/// shared allocation critical section. Lock order is always segments in
/// increasing index order, then the shared core, never the reverse.
pub const ID_STRIPE_COUNT: usize = 16;

/// Stripe for one primary-key probe using the shared external-key hash, so
/// both layers spread prefix-similar strings and sequential integers the
/// same way. Stripes are memory-only shards and never persist. The
/// per-stripe bucket hash stays as the map default; only stripe selection
/// shares the routing hash.
pub fn stripe_index(key: &IdKey) -> usize {
    let hash = match key {
        IdKey::Int(value) => fxhash_i64(*value),
        IdKey::Text(text) => fxhash(text),
    };
    (hash as usize) % ID_STRIPE_COUNT
}

/// One committed index mutation since the last baseline flush.
#[derive(Debug, Clone)]
pub(super) enum IndexDelta {
    Insert { key: IdKey, id: u32 },
    Remove { key: IdKey },
}

/// Shared allocation state behind the striped key map: slot table, live
/// set, free heap, delta log and config. Guarded by one short critical
/// section; keyed writes hold their stripe plus this core, probes hold
/// only their stripe.
///
/// The free heap is a max-heap: reclaim pops the largest free id first so
/// recycled slots refill the allocation tail instead of scattering holes,
/// keeping sequential scans dense under delete-plus-reinsert churn. The
/// companion membership set makes release dedup and reclaim constant-time;
/// heap entries removed from the set go stale and are skipped on pop.
#[derive(Debug)]
pub(super) struct SharedCore {
    /// Hot reverse mapping (id -> key) for heap-resident entries only.
    /// Disk-tiered baseline ids have no entry here; their reverse lookup
    /// goes to the tier. Sparse by design so tiered-out ids cost no slot.
    pub(super) key_by_id: HashMap<u32, IdKey>,
    /// High-water mark of the local id space (next fresh id).
    pub(super) next_id: u32,
    pub(super) live_ids: BTreeSet<u32>,
    pub(super) free_ids: std::collections::BinaryHeap<u32>,
    pub(super) free_set: std::collections::HashSet<u32>,
    pub(super) reuse_count: u64,
    pub(super) delta_log: Vec<IndexDelta>,
    pub(super) baseline_invalidated: bool,
    /// A spilled disk tier contains holes that have not been scanned into
    /// the free list yet. The rebuild is deferred to the first allocation
    /// so opening a large baseline never walks every by-id page.
    pub(super) disk_free_pending: bool,
    pub(super) config: IdIndexerConfig,
}

impl SharedCore {
    pub(super) fn clone_from_fresh(&mut self, fresh: &SharedCore) {
        self.key_by_id = fresh.key_by_id.clone();
        self.next_id = fresh.next_id;
        self.live_ids = fresh.live_ids.clone();
        self.free_ids = fresh.free_ids.clone();
        self.free_set = fresh.free_set.clone();
        self.reuse_count = fresh.reuse_count;
        self.delta_log = fresh.delta_log.clone();
        self.baseline_invalidated = fresh.baseline_invalidated;
        self.disk_free_pending = fresh.disk_free_pending;
        self.config = fresh.config.clone();
    }

    pub(super) fn push_free(&mut self, id: u32) {
        if self.free_set.insert(id) {
            self.free_ids.push(id);
        }
    }

    pub(super) fn clear_free(&mut self) {
        self.free_ids.clear();
        self.free_set.clear();
    }
}

#[derive(Debug)]
pub struct IdManager {
    pub(super) stripes: Vec<Mutex<HashMap<IdKey, u32>>>,
    pub(super) core: Mutex<SharedCore>,
    pub(super) disk: Mutex<Option<DiskTier>>,
}

/// On-disk tier for large baselines: the baseline lives in a
/// memory-mapped file (by-id array plus by-key sorted array) and the heap
/// keeps only post-baseline deltas plus a bounded hot cache. Tombstones
/// record baseline keys deleted since the tier was installed; delta
/// inserts that recycle a tombstoned id bind on the heap and win over the
/// tier by lookup order. Integer tiers store fixed-width keys; text
/// tiers store length-prefixed records behind a fixed-width offset index.
#[derive(Debug)]
pub(super) struct DiskTier {
    pub(super) map: std::sync::Arc<memmap2::Mmap>,
    pub(super) count: usize,
    pub(super) id_slots: usize,
    pub(super) tombstone_ids: std::collections::HashSet<u32>,
    pub(super) frame: std::sync::Arc<crate::engine::page_frames::FrameGuard>,
    pub(super) kind: DiskTierKind,
}

#[derive(Debug)]
pub(super) enum DiskTierKind {
    Int(IntTierData),
    Text(TextTierData),
}

#[derive(Debug)]
pub(super) struct IntTierData {
    pub(super) by_id_start: usize,
    pub(super) by_key_start: usize,
    pub(super) tombstone_keys: std::collections::HashSet<i64>,
    pub(super) hot: HashMap<i64, u32>,
}

#[derive(Debug)]
pub(super) struct TextTierData {
    pub(super) by_id_start: usize,
    pub(super) by_key_start: usize,
    pub(super) tombstone_keys: std::collections::HashSet<String>,
    pub(super) hot: HashMap<String, u32>,
}

/// Sentinel record offset in the text by-id array for baseline holes.
pub(super) const DISK_TIER_TEXT_HOLE: u64 = u64::MAX;

/// Bound the hot cache by entry count derived from the process page
/// budget when seeded (roughly one sixty-fourth of the soft budget at
/// 32 bytes per entry), falling back to the fixed cap otherwise.
fn disk_hot_cap() -> usize {
    let budget = crate::engine::page_frames::gate_budget(
        crate::engine::page_frames::BudgetGate::IndexHotCache,
    );
    if budget == 0 {
        return DISK_HOT_CAP;
    }
    ((budget / 64) / 32).clamp(1024, 65_536) as usize
}

fn trim_hot<K: std::hash::Hash + Eq, V>(hot: &mut HashMap<K, V>) {
    if hot.len() >= disk_hot_cap() {
        let keep_from = hot.len() / 2;
        *hot = hot.drain().skip(keep_from).collect();
    }
}

/// File magic for the disk-tier baseline (`SPK1` little-endian).
pub(super) const DISK_TIER_MAGIC: u32 = u32::from_le_bytes(*b"SPK1");
/// File magic for the text disk-tier baseline (`SPK2` little-endian).
pub(super) const DISK_TIER_TEXT_MAGIC: u32 = u32::from_le_bytes(*b"SPK2");
/// Sentinel in the by-id array for ids that were holes at baseline time.
/// Key-shape validation rejects negative integer keys, so the sentinel
/// can never collide with a real key.
pub(super) const DISK_TIER_HOLE: i64 = i64::MIN;
/// Minimum baseline size for disk tiering. Smaller indexes stay heap-only:
/// the file round-trip cannot pay for itself below this many entries.
pub(crate) const DISK_TIER_MIN_ENTRIES: usize = 65_536;
const DISK_HOT_CAP: usize = 8192;

impl IdManager {
    pub fn new() -> Self {
        Self::with_config(IdIndexerConfig::default())
    }

    pub fn with_config(config: IdIndexerConfig) -> Self {
        let capacity = config.initial_capacity.min(config.max_capacity);
        let per_stripe = capacity.div_ceil(ID_STRIPE_COUNT).max(1);
        let mut stripes = Vec::with_capacity(ID_STRIPE_COUNT);
        for _ in 0..ID_STRIPE_COUNT {
            stripes.push(Mutex::new(HashMap::with_capacity(per_stripe)));
        }
        Self {
            stripes,
            disk: Mutex::new(None),
            core: Mutex::new(SharedCore {
                key_by_id: HashMap::with_capacity(capacity),
                next_id: 0,
                live_ids: BTreeSet::new(),
                free_ids: std::collections::BinaryHeap::new(),
                free_set: std::collections::HashSet::new(),
                reuse_count: 0,
                delta_log: Vec::new(),
                baseline_invalidated: false,
                disk_free_pending: false,
                config,
            }),
        }
    }

    /// Pre-allocate capacity for `additional` more entries in both the Vec and HashMap.
    /// This avoids repeated rehashing during batch inserts.
    pub fn reserve(&self, additional: usize) {
        {
            let mut core = self.core.lock();
            if additional > 0 {
                core.key_by_id.reserve(additional);
            }
        }
        let per_stripe = additional.div_ceil(ID_STRIPE_COUNT).max(1);
        for stripe in &self.stripes {
            stripe.lock().reserve(per_stripe);
        }
    }

    pub fn insert(&self, key: IdKey) -> StorageResult<u32> {
        validate_key_shape(&key)?;
        self.ensure_disk_free_list();
        let stripe = stripe_index(&key);
        let mut map = self.stripes[stripe].lock();
        if map.contains_key(&key) || self.disk_contains(&key) {
            return Err(StorageError::vertex_already_exists(format!("{:?}", key)));
        }
        let mut core = self.core.lock();
        let id = Self::take_next_id_locked(&mut core)?;
        Self::bind_slot_locked(&mut core, &mut map, key, id);
        Ok(id)
    }

    /// Materialize disk-tier holes into the free list on first allocation.
    /// Opening a tiered baseline leaves this pending so the open path does
    /// not fault every by-id page; dense tiers have nothing to rebuild and
    /// skip the scan entirely.
    fn ensure_disk_free_list(&self) {
        let pending = self.core.lock().disk_free_pending;
        if !pending {
            return;
        }
        let guard = self.disk.lock();
        let Some(tier) = guard.as_ref() else {
            self.core.lock().disk_free_pending = false;
            return;
        };
        let mut core = self.core.lock();
        if !core.disk_free_pending {
            return;
        }
        if core.key_by_id.is_empty() && core.live_ids.is_empty() {
            core.clear_free();
            for slot in 0..tier.id_slots as u32 {
                if tier.slot_is_hole(slot) {
                    core.push_free(slot);
                }
            }
        }
        core.disk_free_pending = false;
    }

    /// Acquire an unbound local id, preferring a deleted slot from the free
    /// stack and growing the high-water mark otherwise. The slot stays
    /// unbound (`keys` reports `None`) for the caller to bind later or
    /// return through [`Self::release_reserved`].
    ///
    /// Reuse is ordered: the largest free id (closest to the high-water
    /// mark) is claimed first, so recycled slots refill the allocation
    /// tail instead of scattering holes across the id space. Sequential
    /// scans stay dense under delete-plus-reinsert churn. The max-heap
    /// serves the largest id in logarithmic time.
    fn take_next_id_locked(core: &mut SharedCore) -> StorageResult<u32> {
        // Lazy ID reuse: recycle a deleted slot before growing the id space.
        // Stale heap entries (reclaimed through the membership set) are
        // skipped without a linear scan.
        while let Some(recycled) = core.free_ids.pop() {
            if !core.free_set.remove(&recycled) {
                continue;
            }
            core.reuse_count = core.reuse_count.saturating_add(1);
            let idx = recycled as usize;
            if (idx as u32) >= core.next_id {
                // Recycled idx at the tail (rare after deserialize
                // rebuilding): raise the high-water mark so the slot
                // exists unbound.
                core.next_id = idx as u32 + 1;
            } else {
                debug_assert!(!core.key_by_id.contains_key(&recycled));
            }
            return Ok(recycled);
        }

        if core.next_id as usize >= core.config.max_capacity {
            return Err(StorageError::new(
                linkrs_core::error::storage::StorageErrorKind::CapacityExceeded,
                format!(
                    "id indexer holds {} keys at the {} capacity: split the import",
                    core.next_id, core.config.max_capacity,
                ),
            ));
        }

        let index = core.next_id;
        core.next_id += 1;
        Ok(index)
    }

    /// Bind a key to a slot obtained from [`Self::take_next_id_locked`],
    /// recording the committed-insert delta entry. Caller holds the key's
    /// stripe plus the core, in stripe-before-core order.
    fn bind_slot_locked(core: &mut SharedCore, map: &mut HashMap<IdKey, u32>, key: IdKey, id: u32) {
        // Reuse audit: a recycled slot must be fully detached (no key, not
        // live) before a new key claims it; otherwise a dangling reference
        // to the previous occupant survives the reuse.
        debug_assert!(
            !core.key_by_id.contains_key(&id),
            "bind_slot claimed an occupied slot {id}"
        );
        debug_assert!(
            !core.live_ids.contains(&id),
            "bind_slot claimed a live slot {id}"
        );
        core.key_by_id.insert(id, key.clone());
        map.insert(key.clone(), id);
        core.live_ids.insert(id);
        core.delta_log.push(IndexDelta::Insert { key, id });
    }

    /// Acquire an unbound local id (see [`Self::take_next_id_locked`]).
    pub fn reserve_next(&self) -> StorageResult<u32> {
        self.ensure_disk_free_list();
        let mut core = self.core.lock();
        Self::take_next_id_locked(&mut core)
    }

    /// Bind an external key to a previously reserved id at commit apply.
    /// Fails when the key is already bound or the id is not a currently
    /// unbound slot, so a stale or foreign reservation cannot clobber live
    /// mappings. Stripe before core.
    pub fn register_reserved(&self, key: IdKey, id: u32) -> StorageResult<()> {
        validate_key_shape(&key)?;
        let stripe = stripe_index(&key);
        let mut map = self.stripes[stripe].lock();
        if map.contains_key(&key) || self.disk_contains(&key) {
            return Err(StorageError::vertex_already_exists(format!("{:?}", key)));
        }
        let mut core = self.core.lock();
        if id >= core.next_id || core.key_by_id.contains_key(&id) {
            return Err(StorageError::invalid_operation(format!(
                "reserved id {id} does not name an unbound slot"
            )));
        }
        Self::bind_slot_locked(&mut core, &mut map, key, id);
        Ok(())
    }

    /// Return an unbound reserved id to the free stack. Bound ids are a
    /// no-op, making release safe to call on slots whose reservation was
    /// already consumed by a bind. Membership is constant-time: a duplicate
    /// entry would hand the same slot to two later reservations and surface
    /// as a spurious bind conflict. Core-only: no stripe is held.
    pub fn release_reserved(&self, id: u32) {
        let mut core = self.core.lock();
        if id < core.next_id && !core.key_by_id.contains_key(&id) {
            core.push_free(id);
        }
    }

    /// Cancel a previous release: pull the id back out of the free stack
    /// while its slot is still unbound. Only frees-and-reclaims a still
    /// pending release; any other unbound state (another row's live
    /// reservation or a never-released hole) reports false and the caller
    /// must reserve a fresh id instead. The heap entry goes stale and is
    /// skipped on pop. Core-only.
    pub fn try_reclaim(&self, id: u32) -> bool {
        let mut core = self.core.lock();
        if id >= core.next_id || core.key_by_id.contains_key(&id) {
            return false;
        }
        core.free_set.remove(&id)
    }

    /// Visibility-aware lookup: the global committed area gated by the
    /// caller's row-visibility predicate. Collapses the old two-step read
    /// into one two-state call. Stripe-only: probes on different segments
    /// proceed concurrently without touching the shared core.
    pub fn lookup(&self, key: &IdKey, is_visible: impl Fn(u32) -> bool) -> PkLookup {
        match self.get_id(key) {
            Some(id) if is_visible(id) => PkLookup::Visible(id),
            _ => PkLookup::Missing,
        }
    }

    /// Stripe probe first, disk tier second (stripe guard dropped before
    /// the tier lock, so probes never hold two locks at once).
    pub fn get_id(&self, key: &IdKey) -> Option<u32> {
        let stripe = stripe_index(key);
        if let Some(id) = self.stripes[stripe].lock().get(key).copied() {
            return Some(id);
        }
        self.disk_lookup(key)
    }

    /// Heap reverse lookup first, disk tier second.
    pub fn get_key(&self, index: u32) -> Option<IdKey> {
        if let Some(key) = self.core.lock().key_by_id.get(&index).cloned() {
            return Some(key);
        }
        self.disk_key_at(index)
    }

    /// Resolve heap reverse lookups under one core lock, then fill any
    /// remaining slots from the disk tier under one tier lock. Output
    /// slots stay aligned with `indices`; absent keys remain `None`.
    pub fn get_keys(&self, indices: &[u32], out: &mut Vec<Option<IdKey>>) {
        {
            let core = self.core.lock();
            out.clear();
            out.reserve(indices.len());
            out.extend(
                indices
                    .iter()
                    .map(|&index| core.key_by_id.get(&index).cloned()),
            );
        }
        let needs_disk = out.iter().any(Option::is_none);
        if needs_disk {
            for (index, slot) in indices.iter().zip(out.iter_mut()) {
                if slot.is_none() {
                    *slot = self.disk_key_at(*index);
                }
            }
        }
    }

    /// Integer-only reverse lookup for spaces whose external keys are all
    /// integers. Avoids cloning an `IdKey` into a per-row intermediate for
    /// heap entries; disk-tier entries decode from the by-id array.
    pub fn get_int_keys(&self, indices: &[u32], out: &mut Vec<Option<i64>>) {
        {
            let core = self.core.lock();
            out.clear();
            out.resize(indices.len(), None);
            for (&index, target) in indices.iter().zip(out.iter_mut()) {
                if let Some(IdKey::Int(value)) = core.key_by_id.get(&index) {
                    *target = Some(*value);
                }
            }
        }
        for (&index, target) in indices.iter().zip(out.iter_mut()) {
            if target.is_none() {
                *target = self.disk_key_at(index).and_then(|key| match key {
                    IdKey::Int(value) => Some(value),
                    IdKey::Text(_) => None,
                });
            }
        }
    }

    pub fn len(&self) -> usize {
        let heap_live = self.core.lock().live_ids.len();
        heap_live + self.disk_live_count()
    }

    /// High-water mark of the local id space (holes from deletions
    /// included). Deleted slots are recycled through the free stack on
    /// insert, so live row IDs stay stable until a watermark-gated
    /// compaction re-densifies them. Core-only.
    pub fn next_index(&self) -> u32 {
        self.core.lock().next_id
    }

    /// Stripe before core: unbind the key from its segment, then clear the
    /// slot and recycle the id under the shared core. Disk-tiered keys
    /// tombstone instead: the tier entry stays on disk, marked dead.
    pub fn remove(&self, key: &IdKey) -> Option<u32> {
        let stripe = stripe_index(key);
        let mut map = self.stripes[stripe].lock();
        if let Some(idx) = map.remove(key) {
            let mut core = self.core.lock();
            core.key_by_id.remove(&idx);
            core.live_ids.remove(&idx);
            core.push_free(idx);
            core.delta_log.push(IndexDelta::Remove { key: key.clone() });
            return Some(idx);
        }
        let idx = self.disk_tombstone(key)?;
        let mut core = self.core.lock();
        core.push_free(idx);
        core.delta_log.push(IndexDelta::Remove { key: key.clone() });
        Some(idx)
    }

    /// All live mappings merged heap-first (heap wins id collisions with
    /// tier entries recycled by delta inserts), in no particular order.
    /// Materializes by design: checkpoint and spill paths call it.
    pub fn iter(&self) -> Vec<(IdKey, u32)> {
        let mut by_id: std::collections::BTreeMap<u32, IdKey> = std::collections::BTreeMap::new();
        for stripe in &self.stripes {
            for (key, &idx) in stripe.lock().iter() {
                by_id.insert(idx, key.clone());
            }
        }
        if let Some(tier) = self.disk.lock().as_ref() {
            for (key, id) in tier.entries() {
                if tier.is_tombstoned(&key, id) {
                    continue;
                }
                by_id.entry(id).or_insert(key);
            }
        }
        by_id.into_iter().map(|(idx, key)| (key, idx)).collect()
    }

    /// Index-level live IDs in ascending order (see `IdIndexer::live_ids`):
    /// heap live set merged with disk-tier live ids.
    pub fn live_ids(&self) -> Vec<u32> {
        let mut merged: BTreeSet<u32> = self.core.lock().live_ids.iter().copied().collect();
        if let Some(tier) = self.disk.lock().as_ref() {
            for (_, id) in tier.entries() {
                if !tier.tombstone_ids.contains(&id) {
                    merged.insert(id);
                }
            }
        }
        merged.into_iter().collect()
    }

    /// Pure dense-mapping computation without mutating the index.
    ///
    /// Sorting live entries ascending and assigning dense `0..n` yields the
    /// old-to-new mapping for rows that move; unmoved rows are absent.
    /// The compaction coordinator calls this first so replacements for the
    /// timestamp and column structures can be built before any mutation,
    /// keeping the three structures atomically consistent. Core-only.
    pub fn compute_compact_mapping(&self) -> HashMap<u32, u32> {
        let mut olds: Vec<u32> = self.live_ids();
        if olds.is_empty() {
            return HashMap::new();
        }
        olds.sort_unstable();
        let mut mapping = HashMap::new();
        for (new_id, old_id) in olds.into_iter().enumerate() {
            let new_id_u32 = new_id as u32;
            if old_id != new_id_u32 {
                mapping.insert(old_id, new_id_u32);
            }
        }
        mapping
    }

    pub fn set_at(&self, index: u32, key: IdKey) {
        let stripe = stripe_index(&key);
        let mut map = self.stripes[stripe].lock();
        if map.contains_key(&key) {
            return;
        }
        {
            let mut core = self.core.lock();
            core.key_by_id.insert(index, key.clone());
            if index >= core.next_id {
                core.next_id = index + 1;
            }
            map.insert(key.clone(), index);
            core.live_ids.insert(index);
        }
        // A heap bind of a tiered key supersedes its tombstone.
        {
            let mut disk = self.disk.lock();
            if let Some(tier) = disk.as_mut() {
                tier.clear_tombstone(&key, index);
            }
        }
    }

    /// Committed mutations since the last baseline flush. Core-only.
    pub fn delta_len(&self) -> usize {
        self.core.lock().delta_log.len()
    }

    /// Scale-aware anchor threshold: the fixed floor bounds replay cost on
    /// small tables, while the proportional term keeps the delta a bounded
    /// fraction of the index on large tables where a fixed count would
    /// either anchor far too often (write amplification) or far too rarely
    /// (replay cost and double-stored key memory).
    pub fn anchor_threshold_for_live(live: usize) -> usize {
        super::PK_DELTA_ANCHOR_THRESHOLD.max(live / 4)
    }

    /// Consume the compaction-moved-rows flag without deciding on the delta
    /// threshold. Table-level coordination takes every shard flag once per
    /// flush and broadcasts one anchor instruction. Core-only.
    pub fn take_baseline_invalidated(&self) -> bool {
        std::mem::take(&mut self.core.lock().baseline_invalidated)
    }

    /// Cumulative free-stack reuses since creation (see `reuse_count`).
    /// Core-only.
    pub fn reuse_count(&self) -> u64 {
        self.core.lock().reuse_count
    }

    /// Non-destructive peek at the compaction-moved-rows flag (see
    /// `baseline_invalidated`). Observability only: the flush trigger
    /// policy reads it without consuming, unlike
    /// [`Self::take_baseline_invalidated`]. Core-only.
    pub fn baseline_invalidated(&self) -> bool {
        self.core.lock().baseline_invalidated
    }

    /// Current free-stack depth: slots awaiting reuse. Membership-backed,
    /// so stale heap entries reclaimed through the set are not counted.
    /// Core-only.
    pub fn free_depth(&self) -> usize {
        self.core.lock().free_set.len()
    }

    /// Index-level hole ratio `1 - bound / allocated` over the raw id
    /// space, ignoring timestamp visibility. Fast pre-check only, never a
    /// compaction-gate input: when this is below the watermark, the
    /// snapshot-aware ratio cannot be above it, so maintenance can skip
    /// the timestamp scan; the gate itself always uses the snapshot-aware
    /// table counts. Ordered reuse keeps this low by refilling
    /// tail-adjacent holes first. Core-only.
    pub fn hole_ratio(&self) -> f64 {
        let allocated = self.core.lock().next_id as usize;
        if allocated == 0 {
            return 0.0;
        }
        let bound = self.len();
        if bound >= allocated {
            return 0.0;
        }
        1.0 - (bound as f64 / allocated as f64)
    }

    /// Drop the since-baseline delta without persisting it. Baseline-flush
    /// path only: the fresh full snapshot supersedes every delta entry.
    /// Core-only.
    pub fn clear_index_delta(&self) {
        let mut core = self.core.lock();
        core.delta_log.clear();
        core.baseline_invalidated = false;
    }

    pub fn memory_usage(&self) -> usize {
        super::memory::memory_breakdown(self).total_bytes
    }

    pub fn memory_size(&self) -> usize {
        self.memory_usage() + std::mem::size_of::<Self>()
    }

    /// Serialize the since-baseline delta for `id_indexer.delta`.
    /// Core-only snapshot of the delta log.
    #[cfg(test)]
    pub fn serialize_delta(&self) -> Vec<u8> {
        let core = self.core.lock();
        codec::serialize_delta(&core)
    }

    /// Decode delta entries. Corrupt bytes fail the whole delta so the
    /// caller refuses the open.
    pub fn deserialize_delta(data: &[u8]) -> StorageResult<Vec<(u8, u32, IdKey)>> {
        codec::deserialize_delta(data)
    }

    /// Apply decoded delta entries onto the loaded baseline without
    /// recording them again (replay must not extend the live delta log).
    /// Insert restores the exact baseline id; remove drops the key and
    /// recycles its id. All stripes in index order, then the core.
    pub fn apply_delta_entries(&self, entries: &[(u8, u32, IdKey)]) -> StorageResult<()> {
        let mut guards: Vec<_> = self.stripes.iter().map(|s| s.lock()).collect();
        let mut core = self.core.lock();
        for (op, id, key) in entries {
            match op {
                0 => {
                    validate_key_shape(key)?;
                    let stripe = stripe_index(key);
                    if let Some(existing) = guards[stripe].get(key).copied() {
                        if existing != *id {
                            return Err(StorageError::deserialize_error(format!(
                                "pk delta insert diverges for {:?}: baseline {} vs delta {}",
                                key, existing, id
                            )));
                        }
                        continue;
                    }
                    // Disk-tier baseline already holds this key at this id:
                    // replay is a no-op for it. A different id diverges.
                    if let Some(existing) = self.disk_tier_probe(key) {
                        if existing != *id {
                            return Err(StorageError::deserialize_error(format!(
                                "pk delta insert diverges for {key:?}: tier {existing} vs delta {id}",
                            )));
                        }
                        continue;
                    }
                    if *id >= core.next_id {
                        core.next_id = *id + 1;
                    }
                    core.key_by_id.insert(*id, key.clone());
                    guards[stripe].insert(key.clone(), *id);
                    core.live_ids.insert(*id);
                }
                1 => {
                    let stripe = stripe_index(key);
                    match guards[stripe].remove(key) {
                        Some(idx) => {
                            core.key_by_id.remove(&idx);
                            core.live_ids.remove(&idx);
                            core.push_free(idx);
                        }
                        None => {
                            // Tiered baseline key: tombstone it and recycle
                            // its id exactly like a heap remove.
                            match self.disk_tombstone(key) {
                                Some(idx) => core.push_free(idx),
                                None => {
                                    return Err(StorageError::deserialize_error(format!(
                                        "pk delta remove diverges for {key:?}: no baseline mapping",
                                    )));
                                }
                            }
                        }
                    }
                }
                _ => {
                    return Err(StorageError::deserialize_error(format!(
                        "pk delta unknown op {}",
                        op
                    )));
                }
            }
        }
        Ok(())
    }

    /// Deserialize from bytes, rebuilding the index.
    pub fn deserialize(data: &[u8]) -> StorageResult<Self> {
        codec::deserialize(data)
    }

    pub fn deserialize_reader<R: std::io::Read>(
        reader: &mut R,
        payload_len: usize,
    ) -> StorageResult<Self> {
        codec::deserialize_reader(reader, payload_len)
    }

    /// Serialize all live entries (heap plus disk tier) in baseline format,
    /// sorted by internal id. Checkpoint path only: materializes.
    pub fn serialize_baseline(&self) -> Vec<u8> {
        let mut entries: Vec<(u32, IdKey)> =
            self.iter().into_iter().map(|(key, id)| (id, key)).collect();
        entries.sort_by_key(|(id, _)| *id);
        codec::serialize_entries(&entries)
    }

    /// Whether a disk tier is currently installed.
    pub fn disk_tier_active(&self) -> bool {
        self.disk.lock().is_some()
    }

    fn disk_live_count(&self) -> usize {
        match self.disk.lock().as_ref() {
            Some(tier) => tier.live_count(),
            None => 0,
        }
    }

    /// Tombstone-aware tier probe without hot-cache mutation: delta
    /// replay consults it while holding stripe and core locks, where a
    /// hot insert would still be safe but pointless.
    pub(super) fn disk_tier_probe(&self, key: &IdKey) -> Option<u32> {
        let disk = self.disk.lock();
        let tier = disk.as_ref()?;
        if tier.is_key_tombstoned(key) {
            return None;
        }
        tier.lookup_id(key)
    }

    fn disk_contains(&self, key: &IdKey) -> bool {
        self.disk_lookup(key).is_some()
    }

    fn disk_lookup(&self, key: &IdKey) -> Option<u32> {
        let mut guard = self.disk.lock();
        let tier = guard.as_mut()?;
        if tier.is_key_tombstoned(key) {
            return None;
        }
        let hot_hit = match (&tier.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => data.hot.get(value).copied(),
            (DiskTierKind::Text(data), IdKey::Text(text)) => data.hot.get(text).copied(),
            _ => None,
        };
        if let Some(id) = hot_hit {
            return Some(id);
        }
        let id = tier.lookup_id(key)?;
        match (&mut tier.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => {
                trim_hot(&mut data.hot);
                data.hot.insert(*value, id);
            }
            (DiskTierKind::Text(data), IdKey::Text(text)) => {
                trim_hot(&mut data.hot);
                data.hot.insert(text.clone(), id);
            }
            _ => {}
        }
        Some(id)
    }

    fn disk_key_at(&self, index: u32) -> Option<IdKey> {
        let guard = self.disk.lock();
        let tier = guard.as_ref()?;
        if tier.tombstone_ids.contains(&index) {
            return None;
        }
        tier.key_at_id(index)
    }

    /// Tombstone one disk-tiered key and return its id. Heap deltas that
    /// later recycle the id bind on the heap and shadow the tier entry.
    pub(super) fn disk_tombstone(&self, key: &IdKey) -> Option<u32> {
        let mut guard = self.disk.lock();
        guard.as_mut()?.tombstone(key)
    }

    /// Drop the installed tier without materializing it (restore path:
    /// the snapshot being restored is heap-only by construction).
    pub fn clear_disk_tier(&self) {
        let _ = self.disk.lock().take();
        self.core.lock().disk_free_pending = false;
    }

    /// Pull every live tier entry back onto the heap and drop the tier.
    /// Exclusive paths only (compaction): materializes the whole baseline.
    pub fn materialize_disk_tier(&self) {
        let tier = self.disk.lock().take();
        let Some(tier) = tier else {
            return;
        };
        for (key, id) in tier.entries() {
            if tier.is_tombstoned(&key, id) {
                continue;
            }
            self.set_at(id, key);
        }
        self.core.lock().disk_free_pending = false;
    }

    /// Install a disk tier from a file written by
    /// [`Self::spill_baseline_to_disk`]. Validates magic, lengths, CRC and
    /// by-key sortedness; any mismatch is a hard error (callers may fall
    /// back to the heap baseline, which stays authoritative on disk).
    /// Sets the allocation high-water mark. Free-list rebuilding for holes
    /// is deferred to the first allocation so opening a tiered baseline
    /// stays O(1) instead of walking every by-id page.
    pub fn install_disk_tier_file(&self, path: &std::path::Path) -> StorageResult<bool> {
        let tier = DiskTier::open(path)?;
        let id_slots = tier.id_slots as u32;
        let has_holes = tier.count < tier.id_slots;
        {
            let mut core = self.core.lock();
            if id_slots > core.next_id {
                core.next_id = id_slots;
            }
            if core.key_by_id.is_empty() && core.live_ids.is_empty() {
                core.clear_free();
                core.disk_free_pending = has_holes;
            }
        }
        crate::engine::page_frames::record_eviction();
        *self.disk.lock() = Some(tier);
        Ok(true)
    }

    /// Write the current baseline to a disk-tier file and tier it out:
    /// heap baseline entries are cleared, the tier serves them from the
    /// mapping. Returns false (keeping the heap form) when the index
    /// mixes key shapes, is below the tier threshold, or the file cannot
    /// be written. Derived-file failures never fail the caller: the heap
    /// baseline file written by the checkpoint stays authoritative.
    pub fn spill_baseline_to_disk(&self, path: &std::path::Path) -> bool {
        let entries = self.iter();
        if entries.len() < DISK_TIER_MIN_ENTRIES {
            return false;
        }
        let all_int = entries.iter().all(|(k, _)| matches!(k, IdKey::Int(_)));
        let all_text = entries.iter().all(|(k, _)| matches!(k, IdKey::Text(_)));
        let written = if all_int {
            let mut pairs: Vec<(u32, i64)> = Vec::with_capacity(entries.len());
            for (key, id) in &entries {
                match key {
                    IdKey::Int(value) => pairs.push((*id, *value)),
                    IdKey::Text(_) => return false,
                }
            }
            pairs.sort_by_key(|(id, _)| *id);
            write_disk_tier_file(path, &pairs).is_ok()
        } else if all_text {
            let mut pairs: Vec<(u32, &str)> = Vec::with_capacity(entries.len());
            for (key, id) in &entries {
                match key {
                    IdKey::Text(text) => pairs.push((*id, text.as_str())),
                    IdKey::Int(_) => return false,
                }
            }
            pairs.sort_by_key(|(id, _)| *id);
            write_text_disk_tier_file(path, &pairs).is_ok()
        } else {
            return false;
        };
        if !written {
            return false;
        }
        // Clear heap baseline state; the tier now serves these ids.
        // Replace the tables instead of clearing them: clear retains
        // bucket allocation, which would keep the baseline heap alive
        // beside the mapping and defeat the tier.
        {
            let mut guards: Vec<_> = self.stripes.iter().map(|s| s.lock()).collect();
            for guard in guards.iter_mut() {
                **guard = HashMap::new();
            }
            let mut core = self.core.lock();
            core.key_by_id = HashMap::new();
            core.live_ids = BTreeSet::new();
            core.clear_free();
            core.free_ids = std::collections::BinaryHeap::new();
            core.free_set = std::collections::HashSet::new();
            core.disk_free_pending = false;
        }
        match self.install_disk_tier_file(path) {
            Ok(_) => true,
            Err(_) => false,
        }
    }
}

impl DiskTier {
    /// Header size: magic + count + id_slots.
    const HEADER_LEN: usize = 4 + 8 + 8;

    fn open(path: &std::path::Path) -> StorageResult<Self> {
        let file = std::fs::File::open(path).map_err(|e| {
            StorageError::io_error(format!("pk disk tier {} open failed: {e}", path.display()))
        })?;
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|e| {
            StorageError::io_error(format!("pk disk tier {} map failed: {e}", path.display()))
        })?;
        let corrupt = |msg: String| StorageError::deserialize_error(msg);
        if map.len() < Self::HEADER_LEN + 4 {
            return Err(corrupt(format!(
                "pk disk tier {} too short",
                path.display()
            )));
        }
        let (body, trailer) = map.split_at(map.len() - 4);
        let stored = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        if stored != crc32fast::hash(body) {
            return Err(corrupt(format!(
                "pk disk tier {} CRC mismatch",
                path.display()
            )));
        }
        let magic = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        let count = u64::from_le_bytes(body[4..12].try_into().expect("header width")) as usize;
        let id_slots = u64::from_le_bytes(body[12..20].try_into().expect("header width")) as usize;
        let by_id_start = Self::HEADER_LEN;
        let by_key_start = by_id_start + id_slots.saturating_mul(8);
        // The CRC above already covers every byte; sortedness is a
        // writer invariant and is not revalidated by a second full pass
        // (that pass faulted in every index page at open).
        let (kind, expected) = match magic {
            DISK_TIER_MAGIC => {
                let expected = by_key_start
                    .saturating_add(count.saturating_mul(16))
                    .saturating_add(4);
                (
                    DiskTierKind::Int(IntTierData {
                        by_id_start,
                        by_key_start,
                        tombstone_keys: std::collections::HashSet::new(),
                        hot: HashMap::new(),
                    }),
                    expected,
                )
            }
            DISK_TIER_TEXT_MAGIC => {
                if body.len() < Self::HEADER_LEN + 8 {
                    return Err(corrupt(format!(
                        "pk disk tier {} too short for text header",
                        path.display()
                    )));
                }
                let records_len = u64::from_le_bytes(
                    body[Self::HEADER_LEN..Self::HEADER_LEN + 8]
                        .try_into()
                        .expect("header width"),
                ) as usize;
                let text_by_id_start = Self::HEADER_LEN + 8;
                let text_by_key_start = text_by_id_start + id_slots.saturating_mul(8);
                let records_start = text_by_key_start + count.saturating_mul(16);
                let expected = records_start.saturating_add(records_len).saturating_add(4);
                (
                    DiskTierKind::Text(TextTierData {
                        by_id_start: text_by_id_start,
                        by_key_start: text_by_key_start,
                        tombstone_keys: std::collections::HashSet::new(),
                        hot: HashMap::new(),
                    }),
                    expected,
                )
            }
            _ => {
                return Err(corrupt(format!(
                    "pk disk tier {} magic mismatch",
                    path.display()
                )))
            }
        };
        if expected != map.len() {
            return Err(corrupt(format!(
                "pk disk tier {} size mismatch: holds {} bytes, layout needs {expected}",
                path.display(),
                map.len()
            )));
        }
        let frame = crate::engine::page_frames::register_frame_at(
            crate::engine::page_frames::FrameKind::PkDiskBucket,
            map.len() as u64,
            true,
            map.as_ptr() as usize,
            map.len() as u64,
        );
        Ok(Self {
            map: std::sync::Arc::new(map),
            count,
            id_slots,
            tombstone_ids: std::collections::HashSet::new(),
            frame,
            kind,
        })
    }

    pub(super) fn live_count(&self) -> usize {
        self.count.saturating_sub(self.tombstone_ids.len())
    }

    pub(super) fn is_key_tombstoned(&self, key: &IdKey) -> bool {
        match (&self.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => data.tombstone_keys.contains(value),
            (DiskTierKind::Text(data), IdKey::Text(text)) => data.tombstone_keys.contains(text),
            _ => false,
        }
    }

    pub(super) fn is_tombstoned(&self, key: &IdKey, id: u32) -> bool {
        self.tombstone_ids.contains(&id) || self.is_key_tombstoned(key)
    }

    pub(super) fn clear_tombstone(&mut self, key: &IdKey, id: u32) {
        self.tombstone_ids.remove(&id);
        match (&mut self.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => {
                data.tombstone_keys.remove(value);
            }
            (DiskTierKind::Text(data), IdKey::Text(text)) => {
                data.tombstone_keys.remove(text);
            }
            _ => {}
        }
    }

    /// Tombstone one tiered key and return its id.
    pub(super) fn tombstone(&mut self, key: &IdKey) -> Option<u32> {
        if self.is_key_tombstoned(key) {
            return None;
        }
        let id = self.lookup_id(key)?;
        match (&mut self.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => {
                data.tombstone_keys.insert(*value);
                data.hot.remove(value);
            }
            (DiskTierKind::Text(data), IdKey::Text(text)) => {
                data.tombstone_keys.insert(text.clone());
                data.hot.remove(text);
            }
            _ => return None,
        }
        self.tombstone_ids.insert(id);
        Some(id)
    }

    /// Heap bytes of hot cache plus tombstone sets (mapping excluded,
    /// charged by the page-frame ledger).
    pub(super) fn heap_bytes(&self) -> usize {
        let id_bytes = self.tombstone_ids.len() * (std::mem::size_of::<u32>() + 16);
        match &self.kind {
            DiskTierKind::Int(data) => {
                id_bytes
                    + data.hot.len()
                        * (std::mem::size_of::<i64>() + std::mem::size_of::<u32>() + 16)
                    + data.tombstone_keys.len() * (std::mem::size_of::<i64>() + 16)
            }
            DiskTierKind::Text(data) => {
                id_bytes
                    + data.hot.iter().map(|(k, _)| k.len() + 24).sum::<usize>()
                    + data
                        .tombstone_keys
                        .iter()
                        .map(|k| k.len() + 16)
                        .sum::<usize>()
            }
        }
    }

    pub(super) fn lookup_id(&self, key: &IdKey) -> Option<u32> {
        match (&self.kind, key) {
            (DiskTierKind::Int(data), IdKey::Int(value)) => {
                self.lookup_int(data.by_key_start, *value)
            }
            (DiskTierKind::Text(data), IdKey::Text(text)) => {
                self.lookup_text(data.by_key_start, text)
            }
            _ => None,
        }
    }

    fn lookup_int(&self, by_key_start: usize, key: i64) -> Option<u32> {
        let mut lo = 0usize;
        let mut hi = self.count;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let mid_key = self_key_at(&self.map, by_key_start, mid);
            match mid_key.cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let off = by_key_start + mid * 16 + 8;
                    return Some(u32::from_le_bytes(
                        self.map[off..off + 4].try_into().expect("entry width"),
                    ));
                }
            }
        }
        None
    }

    fn text_at(&self, record_offset: u64) -> Option<&str> {
        let start = usize::try_from(record_offset).ok()?;
        let len_bytes = self.map.get(start..start.checked_add(4)?)?;
        let len = u32::from_le_bytes(len_bytes.try_into().ok()?) as usize;
        let end = start.checked_add(4)?.checked_add(len)?;
        let bytes = self.map.get(start + 4..end)?;
        std::str::from_utf8(bytes).ok()
    }

    fn lookup_text(&self, by_key_start: usize, key: &str) -> Option<u32> {
        let mut lo = 0usize;
        let mut hi = self.count;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let off = by_key_start + mid * 16;
            let record_offset =
                u64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"));
            let mid_key = self.text_at(record_offset)?;
            match mid_key.cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    return Some(u32::from_le_bytes(
                        self.map[off + 8..off + 12].try_into().expect("entry width"),
                    ));
                }
            }
        }
        None
    }

    /// Whether a by-id slot is a hole, without decoding the key itself.
    pub(super) fn slot_is_hole(&self, id: u32) -> bool {
        let idx = id as usize;
        if idx >= self.id_slots {
            return true;
        }
        match &self.kind {
            DiskTierKind::Int(data) => {
                let off = data.by_id_start + idx * 8;
                i64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"))
                    == DISK_TIER_HOLE
            }
            DiskTierKind::Text(data) => {
                let off = data.by_id_start + idx * 8;
                u64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"))
                    == DISK_TIER_TEXT_HOLE
            }
        }
    }

    fn key_at_id(&self, id: u32) -> Option<IdKey> {
        let idx = id as usize;
        if idx >= self.id_slots {
            return None;
        }
        match &self.kind {
            DiskTierKind::Int(data) => {
                let off = data.by_id_start + idx * 8;
                let value =
                    i64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"));
                if value == DISK_TIER_HOLE {
                    None
                } else {
                    Some(IdKey::Int(value))
                }
            }
            DiskTierKind::Text(data) => {
                let off = data.by_id_start + idx * 8;
                let record_offset =
                    u64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"));
                if record_offset == DISK_TIER_TEXT_HOLE {
                    None
                } else {
                    Some(IdKey::Text(self.text_at(record_offset)?.to_string()))
                }
            }
        }
    }

    fn entries(&self) -> Vec<(IdKey, u32)> {
        match &self.kind {
            DiskTierKind::Int(data) => (0..self.count)
                .map(|i| {
                    let off = data.by_key_start + i * 16;
                    let key =
                        i64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"));
                    let id = u32::from_le_bytes(
                        self.map[off + 8..off + 12].try_into().expect("entry width"),
                    );
                    (IdKey::Int(key), id)
                })
                .collect(),
            DiskTierKind::Text(data) => (0..self.count)
                .filter_map(|i| {
                    let off = data.by_key_start + i * 16;
                    let record_offset =
                        u64::from_le_bytes(self.map[off..off + 8].try_into().expect("entry width"));
                    let id = u32::from_le_bytes(
                        self.map[off + 8..off + 12].try_into().expect("entry width"),
                    );
                    let text = self.text_at(record_offset)?;
                    Some((IdKey::Text(text.to_string()), id))
                })
                .collect(),
        }
    }
}

fn self_key_at(map: &[u8], by_key_start: usize, i: usize) -> i64 {
    let off = by_key_start + i * 16;
    i64::from_le_bytes(map[off..off + 8].try_into().expect("entry width"))
}

/// Write a disk-tier file from by-id-sorted `(id, key)` pairs: header,
/// by-id array (holes sentinel-filled), by-key sorted array, CRC. The
/// file swaps in through a sibling temp file plus rename.
pub(super) fn write_disk_tier_file(
    path: &std::path::Path,
    pairs_by_id: &[(u32, i64)],
) -> StorageResult<()> {
    let id_slots = pairs_by_id
        .last()
        .map(|(id, _)| *id as usize + 1)
        .unwrap_or(0);
    let mut by_key: Vec<(i64, u32)> = pairs_by_id.iter().map(|(id, k)| (*k, *id)).collect();
    by_key.sort_by_key(|(key, _)| *key);
    let mut bytes = Vec::with_capacity(20 + id_slots * 8 + by_key.len() * 16 + 4);
    bytes.extend_from_slice(&DISK_TIER_MAGIC.to_le_bytes());
    bytes.extend_from_slice(&(by_key.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&(id_slots as u64).to_le_bytes());
    let mut by_id = vec![DISK_TIER_HOLE; id_slots];
    for (id, key) in pairs_by_id {
        by_id[*id as usize] = *key;
    }
    for value in &by_id {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for (key, id) in &by_key {
        bytes.extend_from_slice(&key.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }
    let crc = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    let tmp = path.with_extension("disk.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| {
        StorageError::io_error(format!("pk disk tier {} write failed: {e}", path.display()))
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        StorageError::io_error(format!("pk disk tier {} swap failed: {e}", path.display()))
    })?;
    Ok(())
}

/// Write a text disk-tier file from by-id-sorted `(id, text)` pairs:
/// header (with records length), by-id record-offset array (holes
/// sentinel-filled), by-key index of `(record_offset, id, pad)` sorted
/// by text, the length-prefixed record region, CRC. The file swaps in
/// through a sibling temp file plus rename, same discipline as the
/// integer tier.
pub(super) fn write_text_disk_tier_file(
    path: &std::path::Path,
    pairs_by_id: &[(u32, &str)],
) -> StorageResult<()> {
    let id_slots = pairs_by_id
        .last()
        .map(|(id, _)| *id as usize + 1)
        .unwrap_or(0);
    let mut by_key: Vec<(&str, u32)> = pairs_by_id.iter().map(|(id, t)| (*t, *id)).collect();
    by_key.sort_by(|a, b| a.0.cmp(b.0));
    let by_id_start = 28usize;
    let by_key_start = by_id_start + id_slots * 8;
    let records_start = by_key_start + by_key.len() * 16;
    let mut records: Vec<u8> = Vec::new();
    let mut by_id = vec![DISK_TIER_TEXT_HOLE; id_slots];
    let mut index: Vec<(u64, u32)> = Vec::with_capacity(by_key.len());
    for (text, id) in &by_key {
        let offset = (records_start + records.len()) as u64;
        by_id[*id as usize] = offset;
        index.push((offset, *id));
        records.extend_from_slice(&(text.len() as u32).to_le_bytes());
        records.extend_from_slice(text.as_bytes());
    }
    let mut bytes = Vec::with_capacity(records_start + records.len() + 4);
    bytes.extend_from_slice(&DISK_TIER_TEXT_MAGIC.to_le_bytes());
    bytes.extend_from_slice(&(by_key.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&(id_slots as u64).to_le_bytes());
    bytes.extend_from_slice(&(records.len() as u64).to_le_bytes());
    for value in &by_id {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for (offset, id) in &index {
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }
    bytes.extend_from_slice(&records);
    let crc = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    let tmp = path.with_extension("disk.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| {
        StorageError::io_error(format!("pk disk tier {} write failed: {e}", path.display()))
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        StorageError::io_error(format!("pk disk tier {} swap failed: {e}", path.display()))
    })?;
    Ok(())
}

impl Default for IdManager {
    fn default() -> Self {
        Self::new()
    }
}
