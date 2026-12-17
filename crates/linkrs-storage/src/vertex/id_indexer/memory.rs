//! Memory accounting for the primary-key index.

use std::collections::HashMap;

use parking_lot::MutexGuard;

use super::key::IdKey;
use super::manager::{IdManager, ID_STRIPE_COUNT};

/// Per-component memory accounting for one primary-key index shard.
/// Sums to the value reported by [`IdManager::memory_usage`]; exposed so
/// operators can see which structure (key heap, map, live set, delta log)
/// dominates before the shard crosses its memory budget.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdIndexMemoryBreakdown {
    pub slot_count: usize,
    pub live_count: usize,
    pub hole_count: usize,
    pub hole_bytes: usize,
    pub free_depth: usize,
    pub delta_entries: usize,
    pub delta_heap_bytes: usize,
    pub keys_heap_bytes: usize,
    pub map_bytes: usize,
    pub set_bytes: usize,
    pub free_bytes: usize,
    /// Heap bytes of disk-tier hot cache and tombstone sets (the tier
    /// mapping itself is file-backed and counted by the page-frame ledger,
    /// not here).
    pub disk_tier_heap_bytes: usize,
    pub total_bytes: usize,
}

/// Per-component memory accounting backing [`IdManager::memory_usage`].
/// Stripes in index order, then the core.
pub(super) fn memory_breakdown(manager: &IdManager) -> IdIndexMemoryBreakdown {
    let mut guards: Vec<MutexGuard<'_, HashMap<IdKey, u32>>> = Vec::with_capacity(ID_STRIPE_COUNT);
    for stripe in &manager.stripes {
        guards.push(stripe.lock());
    }
    let core = manager.core.lock();
    let mut keys_heap_bytes = 0usize;
    for key in core.key_by_id.values() {
        if let IdKey::Text(text) = key {
            keys_heap_bytes += text.len();
        }
    }
    let mut delta_heap_bytes = 0usize;
    for delta in &core.delta_log {
        match delta {
            super::manager::IndexDelta::Insert { key, .. }
            | super::manager::IndexDelta::Remove { key } => {
                if let IdKey::Text(text) = key {
                    delta_heap_bytes += text.len();
                }
            }
        }
    }
    let heap_live: usize = guards.iter().map(|m| m.len()).sum();
    let disk_guard = manager.disk.lock();
    let (disk_live, disk_tier_heap_bytes) = match disk_guard.as_ref() {
        Some(tier) => (tier.live_count(), tier.heap_bytes()),
        None => (0, 0),
    };
    let live = heap_live + disk_live;
    let slot_bytes = core.key_by_id.capacity()
        * (std::mem::size_of::<u32>() + std::mem::size_of::<IdKey>() + 16);
    let map_bytes = heap_live * (std::mem::size_of::<IdKey>() + std::mem::size_of::<u32>());
    let set_bytes = core.live_ids.len() * (std::mem::size_of::<u32>() + 32);
    let free_bytes = core.free_ids.capacity() * std::mem::size_of::<u32>()
        + core.free_set.capacity() * (std::mem::size_of::<u32>() + 8);
    let slot_count = core.next_id as usize;
    let hole_count = slot_count.saturating_sub(live);
    let hole_bytes = 0usize;
    IdIndexMemoryBreakdown {
        slot_count,
        live_count: live,
        hole_count,
        hole_bytes,
        free_depth: core.free_set.len(),
        delta_entries: core.delta_log.len(),
        delta_heap_bytes,
        keys_heap_bytes,
        map_bytes,
        set_bytes,
        free_bytes,
        disk_tier_heap_bytes,
        total_bytes: slot_bytes
            + keys_heap_bytes
            + delta_heap_bytes
            + map_bytes
            + set_bytes
            + free_bytes
            + disk_tier_heap_bytes,
    }
}
