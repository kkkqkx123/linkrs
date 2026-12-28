//! Owner-group shard routing for timestamps and properties.

use super::EdgeStore;
use linkrs_core::types::{EdgeId, VertexId};
use std::collections::HashSet;

/// Segmented sparse owner-group index keyed by edge id.
///
/// Edge ids are table-allocated dense values; one segment covers
/// `OWNER_SEGMENT_ROWS` ids and untouched segments stay unallocated.
/// Live entries hold group ids, gaps hold `UNASSIGNED`. Slot order is
/// preserved by ascending segment iteration, matching the property
/// edge-map caliber. Trailing empty segments are truncated so churned id
/// ranges never pin memory.
#[derive(Debug, Clone, Default)]
pub(crate) struct EdgeOwnerMap {
    segments: Vec<Option<Box<[u32; 1024]>>>,
    /// Derived dense baseline serving untouched rows by direct edge-id
    /// offset. Heap segments then hold only post-attach writes.
    backing: Option<std::sync::Arc<super::super::owner_dense::OwnerDenseBacking>>,
    /// Baseline edge ids removed since attach: masks the dense mapping
    /// so a removed row cannot resurrect on lookup.
    removed: Vec<u64>,
}

impl EdgeOwnerMap {
    pub(crate) const UNASSIGNED: u32 = u32::MAX;
    const SEGMENT_ROWS: usize = 1024;
    const SEGMENT_SHIFT: u32 = 10;
    const SEGMENT_MASK: usize = 1024 - 1;

    pub(crate) fn new() -> Self {
        Self {
            segments: Vec::new(),
            backing: None,
            removed: Vec::new(),
        }
    }

    /// Install a loaded dense baseline, dropping every heap segment:
    /// the mapping carries the full baseline by construction.
    pub(crate) fn attach_backing(&mut self, backing: super::super::owner_dense::OwnerDenseBacking) {
        self.segments.clear();
        self.removed.clear();
        self.backing = Some(std::sync::Arc::new(backing));
    }

    pub(crate) fn has_backing(&self) -> bool {
        self.backing.is_some()
    }

    pub(crate) fn dense_backing_path(&self) -> Option<&std::path::Path> {
        self.backing.as_ref().map(|backing| backing.path.as_path())
    }

    /// Mapped dense file length in bytes, or zero without a backing.
    pub(crate) fn dense_file_bytes(&self) -> usize {
        self.backing
            .as_ref()
            .map_or(0, |backing| backing.file_bytes())
    }

    /// Freshly sampled resident bytes of the dense backing mapping,
    /// or zero without one. Attribution only: the same pages already
    /// feed the sampled pinned-mapped total.
    pub(crate) fn dense_sampled_bytes(&self) -> u64 {
        self.backing
            .as_ref()
            .map_or(0, |backing| backing.sampled_resident_bytes())
    }

    fn overlay_entries(&self) -> Vec<(EdgeId, u32)> {
        let mut out = Vec::new();
        for (seg, segment) in self.segments.iter().enumerate() {
            let Some(values) = segment.as_ref() else {
                continue;
            };
            let base = seg * Self::SEGMENT_ROWS;
            for (off, owner) in values.iter().enumerate() {
                if *owner != Self::UNASSIGNED {
                    out.push((EdgeId((base + off) as u64), *owner));
                }
            }
        }
        out
    }

    fn removed_entries(&self) -> Vec<EdgeId> {
        let mut out = Vec::new();
        for (word_idx, word) in self.removed.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                out.push(EdgeId((word_idx * 64 + bit) as u64));
                bits &= bits - 1;
            }
        }
        out
    }

    /// Patch overlay mutations into the target dense sidecar. The
    /// header count is recomputed from the live entry stream so the
    /// sidecar never trusts a stale counter.
    pub(crate) fn sync_dense_to(
        &self,
        target: &std::path::Path,
    ) -> linkrs_core::StorageResult<bool> {
        let Some(backing) = self.backing.as_ref() else {
            return Ok(false);
        };
        let overlay = self.overlay_entries();
        let removed = self.removed_entries();
        let header = super::super::owner_dense::OwnerDenseHeader {
            count: self.iter().count() as u64,
            max_edge_id: backing.header.max_edge_id,
        };
        super::super::owner_dense::sync_owner_dense_to(
            Some(backing.path.as_path()),
            target,
            overlay.into_iter(),
            removed.into_iter(),
            header,
        )
    }

    #[inline]
    fn is_removed(&self, edge_id: &EdgeId) -> bool {
        let slot = edge_id.0 as usize;
        self.removed
            .get(slot / 64)
            .is_some_and(|word| word & (1u64 << (slot % 64)) != 0)
    }

    fn set_removed(&mut self, edge_id: &EdgeId) {
        let slot = edge_id.0 as usize;
        let word = slot / 64;
        if word >= self.removed.len() {
            self.removed.resize(word + 1, 0);
        }
        self.removed[word] |= 1u64 << (slot % 64);
    }

    fn clear_removed(&mut self, edge_id: &EdgeId) {
        let slot = edge_id.0 as usize;
        if let Some(word) = self.removed.get_mut(slot / 64) {
            *word &= !(1u64 << (slot % 64));
        }
    }

    #[inline]
    fn overlay_get(&self, edge_id: &EdgeId) -> Option<u32> {
        let (seg, off) = Self::segment_of(edge_id);
        let owner = self.segments.get(seg)?.as_ref()?[off];
        (owner != Self::UNASSIGNED).then_some(owner)
    }

    fn overlay_insert_raw(&mut self, edge_id: EdgeId, owner: u32) {
        let (seg, off) = Self::segment_of(&edge_id);
        if seg >= self.segments.len() {
            self.segments.resize_with(seg + 1, || None);
        }
        let segment = self.segments[seg]
            .get_or_insert_with(|| Box::new([Self::UNASSIGNED; Self::SEGMENT_ROWS]));
        segment[off] = owner;
    }

    #[inline]
    fn segment_of(edge_id: &EdgeId) -> (usize, usize) {
        let slot = edge_id.0 as usize;
        (slot >> Self::SEGMENT_SHIFT, slot & Self::SEGMENT_MASK)
    }

    pub(crate) fn get(&self, edge_id: &EdgeId) -> Option<u32> {
        if self.is_removed(edge_id) {
            return None;
        }
        if let Some(owner) = self.overlay_get(edge_id) {
            return Some(owner);
        }
        self.backing.as_ref()?.get(*edge_id)
    }

    pub(crate) fn insert(&mut self, edge_id: EdgeId, owner: u32) {
        self.clear_removed(&edge_id);
        self.overlay_insert_raw(edge_id, owner);
    }

    pub(crate) fn or_insert(&mut self, edge_id: EdgeId, owner: u32) {
        if self.get(&edge_id).is_some() {
            return;
        }
        self.clear_removed(&edge_id);
        self.overlay_insert_raw(edge_id, owner);
    }

    pub(crate) fn remove(&mut self, edge_id: &EdgeId) {
        if self.get(edge_id).is_none() {
            return;
        }
        let (seg, off) = Self::segment_of(edge_id);
        if let Some(segment) = self.segments.get_mut(seg).and_then(|s| s.as_mut()) {
            segment[off] = Self::UNASSIGNED;
            if segment.iter().all(|owner| *owner == Self::UNASSIGNED) {
                self.segments[seg] = None;
            }
            self.truncate_empty_tail_segments();
        }
        if self
            .backing
            .as_ref()
            .is_some_and(|backing| backing.exists(*edge_id))
        {
            self.set_removed(edge_id);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.segments.clear();
        self.backing = None;
        self.removed.clear();
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (EdgeId, u32)> + '_ {
        let overlay = self
            .segments
            .iter()
            .enumerate()
            .filter_map(|(seg, segment)| {
                segment.as_ref().map(|values| {
                    let base = seg * Self::SEGMENT_ROWS;
                    values.iter().enumerate().filter_map(move |(off, owner)| {
                        (*owner != Self::UNASSIGNED)
                            .then_some((EdgeId((base + off) as u64), *owner))
                    })
                })
            });
        let baseline = (0..=self
            .backing
            .as_ref()
            .map_or(0, |backing| backing.header.max_edge_id))
            .filter_map(|id| {
                let edge_id = EdgeId(id);
                if self.backing.is_none()
                    || self.is_removed(&edge_id)
                    || self.overlay_get(&edge_id).is_some()
                {
                    return None;
                }
                self.backing
                    .as_ref()
                    .and_then(|backing| backing.get(edge_id))
                    .map(|owner| (edge_id, owner))
            });
        overlay.flatten().chain(baseline)
    }

    pub(crate) fn allocated_segments(&self) -> usize {
        self.segments.iter().filter(|seg| seg.is_some()).count()
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.segments.capacity() * std::mem::size_of::<Option<Box<[u32; 1024]>>>()
            + self.allocated_segments() * Self::SEGMENT_ROWS * std::mem::size_of::<u32>()
            + self.removed.capacity() * std::mem::size_of::<u64>()
    }

    fn truncate_empty_tail_segments(&mut self) {
        while self.segments.last().is_some_and(|seg| seg.is_none()) {
            self.segments.pop();
        }
    }
}

/// Owner-map rebuild outcome for observability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnerRebuildStats {
    /// Topology edges assigned to their current owner group.
    pub mapped: usize,
    /// Authority/property orphans without topology converged to the
    /// fallback group.
    pub relocated_orphans: usize,
    /// The deterministic fallback group orphans converged to.
    pub fallback_group: u32,
}

impl EdgeStore {
    /// Owner group for one edge write. Out groups own when out edges exist,
    /// otherwise in groups own. The owner decides which timestamp and
    /// property shard carries the edge with the same dirt as its topology.
    /// Owning property group for one edge, for routing point access
    /// into the sharded property store. Edges whose owner record is
    /// gone (reclaimed groups) file under the smallest existing
    /// owner, mirroring the flush fallback.
    pub(crate) fn property_owner_of(&self, edge_id: EdgeId) -> u32 {
        self.edge_owner
            .get(&edge_id)
            .unwrap_or_else(|| self.owner_group_ids().first().copied().unwrap_or(0))
    }

    pub(crate) fn owner_gid_for(&self, src: u32, dst: u32) -> u32 {
        if self.schema.has_out() {
            crate::edge::node_group::group_id_for(src, self.config.node_group_bits) as u32
        } else {
            crate::edge::node_group::group_id_for(dst, self.config.node_group_bits) as u32
        }
    }

    /// Existing owner groups in group order. Timestamp and property shards
    /// follow exactly these groups; missing groups have no shard files.
    pub(crate) fn owner_group_ids(&self) -> Vec<u32> {
        let owner = if self.schema.has_out() {
            &self.out_csr
        } else {
            &self.in_csr
        };
        owner
            .existing_group_ids()
            .into_iter()
            .map(|gid| gid as u32)
            .collect()
    }

    /// Rebuild the owner map, reporting convergence counts.
    ///
    /// Topology edges take their current owner; timestamps or property rows
    /// without topology fall back to the smallest materialized owner so they
    /// stay in an existing shard. Every fallback is counted in the returned
    /// stats: orphans converge to a deterministic group with an observable
    /// count, never silently dropped. Load and reshard paths assert on the
    /// counts and tests observe orphan convergence directly.
    /// Load the owner map for one checkpoint directory: attach the
    /// dense sidecar when it opens cleanly, otherwise rebuild the
    /// heap map from topology and stream a fresh sidecar into place.
    /// A sidecar that opens but disagrees with topology is caught by
    /// the caller's copy audit, which discards it and rebuilds.
    pub(crate) fn load_owner_map(&mut self, dir: &std::path::Path) -> OwnerRebuildStats {
        let path = dir.join("owners.dense");
        match super::super::owner_dense::OwnerDenseBacking::open(&path) {
            Ok(Some(backing)) => {
                let mapped = backing.header.count as usize;
                self.edge_owner.attach_backing(backing);
                OwnerRebuildStats {
                    mapped,
                    relocated_orphans: 0,
                    fallback_group: 0,
                }
            }
            Ok(None) => {
                let stats = self.rebuild_owner_map_with_stats();
                self.build_owner_dense(&path);
                stats
            }
            Err(e) => {
                log::warn!(
                    "discarding corrupt owner dense sidecar {}: {}",
                    path.display(),
                    e
                );
                let _ = std::fs::remove_file(&path);
                let stats = self.rebuild_owner_map_with_stats();
                self.build_owner_dense(&path);
                stats
            }
        }
    }

    /// Stream the current heap owner map into a dense sidecar and
    /// attach it, releasing every heap segment. Failures keep the
    /// heap map: the sidecar is derived state, never authoritative.
    fn build_owner_dense(&mut self, path: &std::path::Path) {
        if self.edge_owner.iter().next().is_none() {
            return;
        }
        let build = (|| -> linkrs_core::StorageResult<()> {
            let mut builder = super::super::owner_dense::OwnerDenseBuilder::create(path)?;
            for (edge_id, owner) in self.edge_owner.iter() {
                builder.insert(edge_id, owner)?;
            }
            builder.finish()?;
            let backing =
                super::super::owner_dense::OwnerDenseBacking::open(path)?.ok_or_else(|| {
                    linkrs_core::StorageError::io_error(
                        "owner dense sidecar missing after build".to_string(),
                    )
                })?;
            self.edge_owner.attach_backing(backing);
            Ok(())
        })();
        if let Err(e) = build {
            log::warn!("owner dense sidecar build failed, keeping heap map: {e}");
        }
    }

    /// Flush-time owner sidecar maintenance: patch the attached
    /// baseline with overlay mutations, or stream a first sidecar
    /// from the heap map and attach it so checkpointed tables stop
    /// carrying the baseline in heap segments.
    pub(crate) fn flush_owner_dense(
        &mut self,
        dir: &std::path::Path,
    ) -> linkrs_core::StorageResult<u64> {
        let target = dir.join("owners.dense");
        if self.edge_owner.has_backing() {
            self.edge_owner.sync_dense_to(&target)?;
            return Ok(std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0));
        }
        if self.edge_owner.iter().next().is_none() {
            if target.exists() {
                let _ = std::fs::remove_file(&target);
            }
            return Ok(0);
        }
        let mut builder = super::super::owner_dense::OwnerDenseBuilder::create(&target)?;
        for (edge_id, owner) in self.edge_owner.iter() {
            builder.insert(edge_id, owner)?;
        }
        builder.finish()?;
        if let Some(backing) = super::super::owner_dense::OwnerDenseBacking::open(&target)? {
            self.edge_owner.attach_backing(backing);
        }
        Ok(std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0))
    }

    pub(crate) fn rebuild_owner_map_with_stats(&mut self) -> OwnerRebuildStats {
        self.edge_owner.clear();
        let use_out = self.schema.has_out();
        let owner = if use_out { &self.out_csr } else { &self.in_csr };
        let existing = owner.existing_group_ids();
        let mut mapped = 0usize;
        let mut topology_ids = HashSet::new();
        for gid in &existing {
            if let Some(entries) = owner.iter_group(*gid) {
                for (_, nbr) in entries {
                    self.edge_owner.insert(nbr.edge_id, *gid as u32);
                    topology_ids.insert(nbr.edge_id);
                    mapped += 1;
                }
            }
        }
        let fallback = existing.first().copied().unwrap_or(0) as u32;
        let mut relocated_orphans = 0usize;
        let authority = &self.mvcc.edge_timestamps;
        let edge_owner = &mut self.edge_owner;
        authority.for_each_entry(|edge_id, _| {
            if !topology_ids.contains(&edge_id) {
                relocated_orphans += 1;
            }
            edge_owner.or_insert(edge_id, fallback);
        });
        let mut property_ids = Vec::new();
        if let Err(e) = self
            .properties
            .for_each_edge_id(&mut |edge_id| property_ids.push(edge_id))
        {
            log::warn!("owner rebuild could not walk property rows: {e}");
        }
        for edge_id in property_ids {
            self.edge_owner.or_insert(edge_id, fallback);
        }
        OwnerRebuildStats {
            mapped,
            relocated_orphans,
            fallback_group: fallback,
        }
    }

    pub(crate) fn edge_endpoint_key(endpoint: u32, rank: i64) -> VertexId {
        VertexId::edge_endpoint_key(endpoint, rank)
    }

    pub(crate) fn resolve_owner_gid(
        edge_id: &EdgeId,
        edge_owner: &EdgeOwnerMap,
        live: &HashSet<u32>,
        fallback: Option<u32>,
    ) -> (u32, bool) {
        let owner = edge_owner.get(edge_id).unwrap_or(0);
        if live.contains(&owner) {
            (owner, false)
        } else {
            (fallback.unwrap_or(0), true)
        }
    }

    pub(crate) fn try_decode_edge_endpoint(key: VertexId) -> Option<(VertexId, i64)> {
        let decoded = key.try_decode_edge_endpoint();
        if decoded.is_none() {
            log::warn!(
                "try_decode_edge_endpoint: unexpected key kind {:?} length {}, expected a 16-byte edge endpoint key",
                key.kind(),
                key.len(),
            );
        }
        decoded
    }
}
