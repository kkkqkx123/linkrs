//! Cross-group physical scan iterator and its constructors.
//!
//! Chains every existing group in group order, translating local rows back
//! to global vertex ids. Missing groups are absent and never visited. The
//! scan is physical: it yields every stored entry including tombstones, and
//! visibility is decided above this layer by the version authority, never
//! from row stamps here.
//!
//! Rows fill one at a time from whichever form the group currently
//! serves — mapped snapshot, mutable shell cache, or heap variant — so a
//! scan over unmaterialized shells never holds more than one row (plus
//! the single-entry shell cache) at a time.

use linkrs_core::types::{Timestamp, VertexId};

use super::super::csr_variant::CsrRowIter;
use super::super::{MutableCsrTrait, Nbr};
use super::{group_base, CsrShardSet};

/// Iterator chaining every existing group in group order, translating local
/// rows to global vertex ids. Missing groups are absent and never visited.
///
/// Physical scan: yields every stored entry including tombstones. Callers
/// apply the version authority to decide visibility.
pub struct ShardCsrIterator<'a> {
    set: &'a CsrShardSet,
    order: Vec<usize>,
    group_pos: usize,
    base: u32,
    row: u32,
    rows_in_group: u32,
    buf_row: u32,
    row_buf: Vec<Nbr>,
    buf_pos: usize,
}

impl<'a> ShardCsrIterator<'a> {
    fn new(set: &'a CsrShardSet) -> Self {
        Self {
            set,
            order: set.shards.keys().copied().collect(),
            group_pos: 0,
            base: 0,
            row: 0,
            rows_in_group: 0,
            buf_row: 0,
            row_buf: Vec::new(),
            buf_pos: 0,
        }
    }

    fn group_rows(&self, gid: usize) -> u32 {
        if let Some(mapped) = self.set.group_mapped(gid) {
            return mapped.vertex_capacity() as u32;
        }
        self.set.group_size() as u32
    }

    /// Fill `row_buf` with the next non-empty row. Advances across groups
    /// until one lands; false means the scan is exhausted.
    fn fill_next_row(&mut self) -> bool {
        loop {
            if self.group_pos > 0 && self.row < self.rows_in_group {
                let gid = self.order[self.group_pos - 1];
                let local = self.row;
                self.row += 1;
                self.buf_row = local;
                self.row_buf.clear();
                self.buf_pos = 0;
                if let Some(mapped) = self.set.group_mapped(gid) {
                    mapped.fill_physical_into(local, &mut self.row_buf);
                } else {
                    self.set.with_effective_variant(gid, |variant| {
                        variant.fill_physical_into(local, &mut self.row_buf)
                    });
                }
                if !self.row_buf.is_empty() {
                    return true;
                }
                continue;
            }
            if self.group_pos >= self.order.len() {
                return false;
            }
            let gid = self.order[self.group_pos];
            self.group_pos += 1;
            self.base = group_base(gid, self.set.group_bits);
            self.row = 0;
            self.rows_in_group = self.group_rows(gid);
        }
    }
}

impl Iterator for ShardCsrIterator<'_> {
    type Item = (VertexId, Nbr);

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf_pos >= self.row_buf.len() && !self.fill_next_row() {
            return None;
        }
        let nbr = self.row_buf[self.buf_pos];
        self.buf_pos += 1;
        let global = self.buf_row.saturating_add(self.base);
        Some((VertexId::from_u32(global), nbr))
    }
}

/// Single-group physical iterator behind [`CsrShardSet::iter_group`]:
/// same row-at-a-time fill discipline as the whole-set scan.
pub struct GroupPhysicalIter<'a> {
    set: &'a CsrShardSet,
    gid: usize,
    base: u32,
    row: u32,
    rows_in_group: u32,
    buf_row: u32,
    row_buf: Vec<Nbr>,
    buf_pos: usize,
}

impl Iterator for GroupPhysicalIter<'_> {
    type Item = (VertexId, Nbr);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.buf_pos < self.row_buf.len() {
                let nbr = self.row_buf[self.buf_pos];
                self.buf_pos += 1;
                let global = self.buf_row.saturating_add(self.base);
                return Some((VertexId::from_u32(global), nbr));
            }
            if self.row >= self.rows_in_group {
                return None;
            }
            let local = self.row;
            self.row += 1;
            self.buf_row = local;
            self.row_buf.clear();
            self.buf_pos = 0;
            if let Some(mapped) = self.set.group_mapped(self.gid) {
                mapped.fill_physical_into(local, &mut self.row_buf);
            } else {
                let gid = self.gid;
                self.set.with_effective_variant(gid, |variant| {
                    variant.fill_physical_into(local, &mut self.row_buf)
                });
            }
        }
    }
}

impl CsrShardSet {
    /// Ordered ids of the materialized groups; empty when no groups exist.
    ///
    /// Callers split parallel walks on this partition, whose disjoint
    /// union is exactly the `iter_all` row set.
    pub fn group_ids(&self) -> Vec<usize> {
        self.shards.keys().copied().collect()
    }

    /// Iterate the physically present entries of one group, translating
    /// local rows back to global vertex ids like `iter_all` does.
    /// Missing groups yield `None` and read as empty. Visibility is
    /// decided above this layer by the version authority.
    pub fn iter_group(&self, gid: usize) -> Option<GroupPhysicalIter<'_>> {
        self.shards.get(&gid)?;
        let rows_in_group = if let Some(mapped) = self.group_mapped(gid) {
            mapped.vertex_capacity() as u32
        } else {
            self.group_size() as u32
        };
        Some(GroupPhysicalIter {
            set: self,
            gid,
            base: group_base(gid, self.group_bits),
            row: 0,
            rows_in_group,
            buf_row: 0,
            row_buf: Vec::new(),
            buf_pos: 0,
        })
    }

    /// Iterate edges of a vertex without allocating, for every strategy.
    /// Test-only row-stamp filtered iterator; production scans go through the version authority.
    /// Shell groups report `None` here: their rows belong to the mapped
    /// or cache-backed entries, which this borrowed-variant iterator
    /// cannot represent.
    pub fn iter_edges_of(&self, src_vid: u32, ts: Timestamp) -> Option<CsrRowIter<'_>> {
        let (gid, local) = self.route(src_vid)?;
        let shard = self.shards.get(&gid)?;
        if shard.shell.is_some() {
            return None;
        }
        shard.variant.iter_edges_of(local, ts)
    }

    /// Iterate every physically present entry across groups, including
    /// tombstoned ones, in group order. Visibility is decided above this
    /// layer by the version authority.
    pub fn iter_all(&self) -> ShardCsrIterator<'_> {
        ShardCsrIterator::new(self)
    }
}
