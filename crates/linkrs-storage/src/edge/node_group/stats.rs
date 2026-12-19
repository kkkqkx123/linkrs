//! Observability views: per-group stats and whole-set memory and
//! fragmentation metrics summed across existing groups.

use linkrs_core::types::EdgeStrategy;

use super::super::{CsrBase, FragmentationStats, MutableCsrTrait};
use super::{group_base, CsrShardSet};

/// Observability view of one group.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeGroupStats {
    pub group: usize,
    pub base: u32,
    pub rows: usize,
    pub live_edges: u64,
    pub capacity: usize,
    pub density: f32,
    pub dirty: super::GroupDirty,
}

impl CsrShardSet {
    /// Observability view of one group.
    pub fn group_stats(&self, gid: usize) -> Option<NodeGroupStats> {
        let shard = self.shards.get(&gid)?;
        let live = self.group_edge_count(gid);
        let capacity = shard
            .variant
            .fragmentation_stats()
            .map(|stats| stats.total_capacity)
            .unwrap_or_else(|| shard.variant.vertex_capacity());
        let density = if capacity == 0 {
            1.0
        } else {
            live as f32 / capacity as f32
        };
        Some(NodeGroupStats {
            group: gid,
            base: group_base(gid, self.group_bits),
            rows: self.group_size(),
            live_edges: live,
            capacity,
            density,
            dirty: shard.dirty,
        })
    }

    /// Live edge count of one group for segment statistics.
    pub fn group_live_count(&self, gid: usize) -> u64 {
        self.group_edge_count(gid)
    }

    /// Fragmentation ratio of one group across heap and mapped forms.
    /// Mapped frozen groups and lazy shells report zero: neither holds
    /// heap capacity, so there is no reclaimable heap waste to act on
    /// (measuring a shell would materialize it just to read a ratio
    /// whose only consumer is the reclaim trigger).
    pub(crate) fn group_fragmentation_ratio(&self, gid: usize) -> f32 {
        if self.group_mapped(gid).is_some() {
            return 0.0;
        }
        let Some(shard) = self.shards.get(&gid) else {
            return 0.0;
        };
        if shard.shell.is_some() {
            return 0.0;
        }
        self.with_effective_variant(gid, |variant| variant.fragmentation_ratio())
    }

    /// Average bytes per edge based on actual memory usage.
    /// Measured value only, with no fallback: empty tables report zero, and
    /// a degenerate zero measurement on a non-empty table reports zero with
    /// a debug line. Callers handle zero explicitly.
    pub fn bytes_per_edge(&self) -> usize {
        FragmentationStats::measured_bytes_per_edge(self.used_memory_size(), self.edge_count())
    }

    /// Whole-set fragmentation statistics, summed across groups.
    /// Observation metric only; collection triggers use per-vertex counts.
    /// Sums every group reporting detailed stats; groups without reserved
    /// row capacity contribute nothing. Returns none when no group reports.
    pub fn fragmentation_stats(&self) -> Option<FragmentationStats> {
        let mut total_capacity = 0usize;
        let mut reachable_edges = 0usize;
        let mut dead_entries = 0usize;
        let mut wasted_capacity = 0usize;
        let mut reported = false;
        for shard in self.shards.values() {
            // Shell placeholders carry no heap fragmentation to report;
            // their persisted rows are accounted at materialization.
            if shard.shell.is_some() {
                continue;
            }
            if let Some(stats) = shard.variant.fragmentation_stats() {
                reported = true;
                total_capacity += stats.total_capacity;
                reachable_edges += stats.reachable_edges;
                dead_entries += stats.dead_entries;
                wasted_capacity += stats.wasted_capacity;
            }
        }
        if !reported {
            return None;
        }
        Some(FragmentationStats::with_dead_info(
            total_capacity,
            reachable_edges,
            dead_entries,
            wasted_capacity,
        ))
    }

    /// Whole-set fragmentation ratio, summed across groups.
    /// Observation metric only; collection triggers use per-vertex counts.
    /// Shares the single wasted-share caliber through the summed snapshot
    /// below instead of a second aggregation loop.
    pub fn fragmentation_ratio(&self) -> f32 {
        self.fragmentation_stats()
            .map(|stats| stats.fragmentation_ratio())
            .unwrap_or(0.0)
    }

    /// Estimate wasted bytes due to fragmentation, summed across groups.
    pub fn wasted_bytes_estimate(&self) -> usize {
        self.shards
            .values()
            .map(|shard| shard.variant.wasted_bytes_estimate())
            .sum()
    }

    /// Approximate memory usage in bytes, summed across existing groups.
    /// Missing groups consume nothing, so sparse tables stay proportional to
    /// materialized groups rather than the endpoint span. Derived serving
    /// caches count on top of their authoritative heap form.
    pub fn used_memory_size(&self) -> usize {
        if self.strategy == EdgeStrategy::None {
            return std::mem::size_of::<Self>();
        }
        self.shards
            .values()
            .map(|shard| {
                shard.variant.used_memory_size()
                    + shard.mapped.as_ref().map_or(0, |m| m.used_memory_size())
            })
            .sum::<usize>()
            + self
                .shell_cache
                .read()
                .as_ref()
                .map_or(0, |(_, variant)| variant.used_memory_size())
            + std::mem::size_of::<Self>()
    }

    /// Narrow vs wide row counts summed across groups.
    ///
    /// Thresholds stay fixed; this only reports so slow traversals can be
    /// attributed to a row width layer. Only multi-edge groups report;
    /// other forms contribute zero.
    pub fn layer_counts(&self) -> (usize, usize) {
        let mut narrow = 0usize;
        let mut wide = 0usize;
        for shard in self.shards.values() {
            if let super::super::CsrVariant::Multiple(csr) = &shard.variant {
                let (n, w) = csr.layer_counts();
                narrow += n;
                wide += w;
            }
        }
        (narrow, wide)
    }
}
