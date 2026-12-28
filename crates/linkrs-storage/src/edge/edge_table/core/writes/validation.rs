use super::super::EdgeStore;
use crate::edge::edge_table::staging::EdgeStagingBatch;
use crate::edge::EdgeStrategy;
use linkrs_core::{StorageError, StorageResult, Value};

impl EdgeStore {
    /// Convert staged property values to column positions with cast values.
    ///
    /// Each name resolves once through the column index cache; the returned
    /// positions feed the property store directly, so the per-edge insert
    /// performs no further name lookup, string clone or string comparison.
    /// Names for the secondary property index resolve from the schema by
    /// the same positions at the call site.
    pub(crate) fn convert_property_values(
        &self,
        property_values: &[(std::sync::Arc<str>, Value)],
    ) -> StorageResult<Vec<(usize, Value)>> {
        let mut converted_values: Vec<(usize, Value)> = Vec::with_capacity(property_values.len());
        for (name, value) in property_values {
            let prop_idx = self
                .property_index_cache
                .get(name)
                .copied()
                .ok_or_else(|| StorageError::column_not_found(name.to_string()))?;
            let prop_def = &self.schema.properties[prop_idx];

            if value.data_type() != prop_def.data_type {
                let converted = value.try_cast_to(&prop_def.data_type)?;
                converted_values.push((prop_idx, converted));
            } else {
                converted_values.push((prop_idx, value.clone()));
            }
        }
        Ok(converted_values)
    }

    /// Owned counterpart of [`Self::convert_property_values`].
    ///
    /// The commit path moves staged values through the WAL op into the
    /// apply, so type-matching values transfer without cloning; only a
    /// genuine cast allocates. Borrowed callers (bulk import from caller
    /// slices, record-form migration) keep the cloning variant.
    pub(crate) fn convert_property_values_owned(
        &self,
        property_values: Vec<(std::sync::Arc<str>, Value)>,
    ) -> StorageResult<Vec<(usize, Value)>> {
        let mut converted_values: Vec<(usize, Value)> = Vec::with_capacity(property_values.len());
        for (name, value) in property_values {
            let prop_idx = self
                .property_index_cache
                .get(&name)
                .copied()
                .ok_or_else(|| StorageError::column_not_found(name.to_string()))?;
            let prop_def = &self.schema.properties[prop_idx];

            if value.data_type() != prop_def.data_type {
                let converted = value.try_cast_to(&prop_def.data_type)?;
                converted_values.push((prop_idx, converted));
            } else {
                converted_values.push((prop_idx, value));
            }
        }
        Ok(converted_values)
    }

    pub(super) fn prevalidate_staging_batch(&self, batch: &EdgeStagingBatch) -> StorageResult<()> {
        // Timestamp reservation gate first: zero and the two top sentinels
        // never come from the allocator, and zero doubles as the free-row
        // marker in the property store. Rejecting the whole batch here keeps
        // the apply free of prefix rollback for reserved stamps.
        for ins in batch.staged_inserts() {
            if !linkrs_core::types::is_allocatable_timestamp(ins.create_ts) {
                return Err(StorageError::invalid_input(format!(
                    "staged insert carries reserved creation timestamp {}",
                    ins.create_ts
                )));
            }
        }
        for del in batch.staged_deletes() {
            if !linkrs_core::types::is_allocatable_timestamp(del.delete_ts) {
                return Err(StorageError::invalid_input(format!(
                    "staged delete carries reserved deletion timestamp {}",
                    del.delete_ts
                )));
            }
        }
        // Inline-form rank gate first: pure and bundled tables carry no rank
        // column, so any nonzero rank fails here with the shared wording
        // before paying reservation, WAL append or prefix rollback. Callers
        // planning rank writes probe `can_accept_rank` up front instead.
        if self.schema.record_form != crate::edge::RecordForm::Columnar {
            let ranked = batch.staged_inserts().iter().any(|ins| ins.rank != 0);
            if ranked {
                return Err(StorageError::invalid_operation(
                    crate::edge::BUNDLED_RANK_REQUIRES_COLUMNAR_MSG.to_string(),
                ));
            }
        }
        // Insert-only batches skip the order-sensitive cancel bookkeeping:
        // without deletes no insert can cancel, so sorted duplicate scans
        // replace the per-batch hash sets.
        if batch.staged_deletes().is_empty() && !batch.staged_inserts().is_empty() {
            return self.prevalidate_inserts_sorted(batch);
        }
        use std::collections::HashSet;
        let mut seen_inserts: HashSet<(u32, u32, i64)> = HashSet::new();
        let mut seen_deletes: HashSet<(u32, u32, i64)> = HashSet::new();
        let mut seen_single_src: HashSet<u32> = HashSet::new();
        let mut seen_single_dst: HashSet<u32> = HashSet::new();
        let single_out = self.schema.oe_strategy == EdgeStrategy::Single;
        let single_in = self.schema.ie_strategy == EdgeStrategy::Single;
        for ord in batch.ordered() {
            if ord.is_insert {
                let ins = &batch.staged_inserts()[ord.slot];
                for (name, _) in &ins.properties {
                    if !self.property_index_cache.contains_key(name) {
                        return Err(StorageError::column_not_found(name.to_string()));
                    }
                }
                let key = (ins.src, ins.dst, ins.rank);
                if seen_inserts.contains(&key) {
                    return Err(StorageError::edge_already_exists(format!(
                        "{} -> {}@{}",
                        ins.src, ins.dst, ins.rank
                    )));
                }
                if single_out && seen_single_src.contains(&ins.src) {
                    return Err(StorageError::conflict(format!(
                        "Single out-edge strategy already holds a live edge for src={}",
                        ins.src
                    )));
                }
                if single_in && seen_single_dst.contains(&ins.dst) {
                    return Err(StorageError::conflict(format!(
                        "Single in-edge strategy already holds a live edge for dst={}",
                        ins.dst
                    )));
                }
                if single_out {
                    let mut uncovered = false;
                    let mut any_live = false;
                    self.out_csr.visit_physical(ins.src, |nbr| {
                        if self.is_visible(nbr.edge_id, ins.create_ts) {
                            any_live = true;
                            if !seen_deletes.contains(&(ins.src, nbr.endpoint, nbr.rank)) {
                                uncovered = true;
                                return false;
                            }
                        }
                        true
                    });
                    if any_live && uncovered {
                        return Err(StorageError::conflict(format!(
                            "Single out-edge strategy already holds a live edge for src={}",
                            ins.src
                        )));
                    }
                }
                if single_in {
                    let mut uncovered = false;
                    let mut any_live = false;
                    self.in_csr.visit_physical(ins.dst, |nbr| {
                        if self.is_visible(nbr.edge_id, ins.create_ts) {
                            any_live = true;
                            if !seen_deletes.contains(&(nbr.endpoint, ins.dst, nbr.rank)) {
                                uncovered = true;
                                return false;
                            }
                        }
                        true
                    });
                    if any_live && uncovered {
                        return Err(StorageError::conflict(format!(
                            "Single in-edge strategy already holds a live edge for dst={}",
                            ins.dst
                        )));
                    }
                }
                if !seen_deletes.contains(&key)
                    && self.has_edge(ins.src, ins.dst, ins.rank, ins.create_ts)
                {
                    return Err(StorageError::edge_already_exists(format!(
                        "{} -> {}@{}",
                        ins.src, ins.dst, ins.rank
                    )));
                }
                if seen_deletes.contains(&key) {
                    seen_deletes.remove(&key);
                }
                seen_inserts.insert(key);
                if single_out {
                    seen_single_src.insert(ins.src);
                }
                if single_in {
                    seen_single_dst.insert(ins.dst);
                }
            } else {
                let del = &batch.staged_deletes()[ord.slot];
                let key = (del.src, del.dst, del.rank);
                if seen_inserts.remove(&key) {
                    if single_out && !seen_inserts.iter().any(|(s, _, _)| *s == del.src) {
                        seen_single_src.remove(&del.src);
                    }
                    if single_in && !seen_inserts.iter().any(|(_, d, _)| *d == del.dst) {
                        seen_single_dst.remove(&del.dst);
                    }
                } else {
                    seen_deletes.insert(key);
                }
            }
        }
        Ok(())
    }

    /// Validate an insert-only staging batch without per-batch hash sets.
    ///
    /// With no deletes in the batch, inserts cannot cancel each other, so
    /// intra-batch duplicates and Single-slot conflicts reduce to sorted
    /// adjacency checks. Existence and occupancy checks against committed
    /// state are grouped by owning row and timestamp: one physical row scan
    /// serves every insert of the group instead of one scan per insert, so
    /// high-degree rows shared by a batch cost O(degree) once, not O(degree)
    /// per insert.
    pub(super) fn prevalidate_inserts_sorted(&self, batch: &EdgeStagingBatch) -> StorageResult<()> {
        let inserts = batch.staged_inserts();
        for ins in inserts {
            for (name, _) in &ins.properties {
                if !self.property_index_cache.contains_key(name) {
                    return Err(StorageError::column_not_found(name.to_string()));
                }
            }
        }
        let mut by_key: Vec<(u32, u32, i64)> = inserts
            .iter()
            .map(|ins| (ins.src, ins.dst, ins.rank))
            .collect();
        by_key.sort_unstable();
        for window in by_key.windows(2) {
            if window[0] == window[1] {
                return Err(StorageError::edge_already_exists(format!(
                    "{} -> {}@{}",
                    window[1].0, window[1].1, window[1].2
                )));
            }
        }
        let single_out = self.schema.oe_strategy == EdgeStrategy::Single;
        let single_in = self.schema.ie_strategy == EdgeStrategy::Single;
        if single_out {
            let mut by_src: Vec<u32> = inserts.iter().map(|ins| ins.src).collect();
            by_src.sort_unstable();
            for window in by_src.windows(2) {
                if window[0] == window[1] {
                    return Err(StorageError::conflict(format!(
                        "Single out-edge strategy already holds a live edge for src={}",
                        window[1]
                    )));
                }
            }
        }
        if single_in {
            let mut by_dst: Vec<u32> = inserts.iter().map(|ins| ins.dst).collect();
            by_dst.sort_unstable();
            for window in by_dst.windows(2) {
                if window[0] == window[1] {
                    return Err(StorageError::conflict(format!(
                        "Single in-edge strategy already holds a live edge for dst={}",
                        window[1]
                    )));
                }
            }
        }
        if self.schema.has_out() {
            self.prevalidate_sorted_out_leg(inserts, single_out)?;
        }
        // The in leg is probed for Single occupancy whenever it is stored;
        // it answers existence only when the out leg is absent, mirroring
        // `has_edge`. Both legs group by owning row, so each physical row is
        // scanned once per timestamp no matter how many inserts share it.
        if self.schema.has_in() && (single_in || !self.schema.has_out()) {
            self.prevalidate_sorted_in_leg(inserts, single_in, !self.schema.has_out())?;
        }
        Ok(())
    }

    fn duplicate_edge(src: u32, dst: u32, rank: i64) -> StorageError {
        StorageError::edge_already_exists(format!("{} -> {}@{}", src, dst, rank))
    }

    fn single_out_conflict(src: u32) -> StorageError {
        StorageError::conflict(format!(
            "Single out-edge strategy already holds a live edge for src={}",
            src
        ))
    }

    fn single_in_conflict(dst: u32) -> StorageError {
        StorageError::conflict(format!(
            "Single in-edge strategy already holds a live edge for dst={}",
            dst
        ))
    }

    /// Committed-state probe for the out leg, grouped by owning row.
    ///
    /// One physical scan per `(src, create_ts)` group collects every live
    /// `(dst, rank)` key once; each insert then probes the set in O(1).
    /// Predicates and error precedence match the per-insert path: Single
    /// occupancy first, then key existence.
    fn prevalidate_sorted_out_leg(
        &self,
        inserts: &[crate::edge::edge_table::staging::StagedInsert],
        single_out: bool,
    ) -> StorageResult<()> {
        use std::collections::{HashMap, HashSet};
        let mut groups: HashMap<(u32, linkrs_core::types::Timestamp), Vec<usize>> = HashMap::new();
        for (index, ins) in inserts.iter().enumerate() {
            groups
                .entry((ins.src, ins.create_ts))
                .or_default()
                .push(index);
        }
        // Visit rows in ascending endpoint order: one physical row scan
        // per group keeps each shell group decoded once per pass, and
        // the in leg below runs as the separate second pass.
        let mut ordered_keys: Vec<&(u32, linkrs_core::types::Timestamp)> = groups.keys().collect();
        ordered_keys.sort();
        for (src, ts) in &ordered_keys {
            let members = &groups[&(*src, *ts)];
            // A lone member needs no shared scan: probe the point index
            // directly and stop the occupancy walk at the first live
            // neighbor. The batched scan below only pays off when one
            // physical row serves several inserts.
            if members.len() == 1 {
                let ins = &inserts[members[0]];
                if single_out {
                    let mut occupied = false;
                    self.out_csr.visit_physical(*src, |nbr| {
                        if self.is_visible(nbr.edge_id, *ts) {
                            occupied = true;
                            return false;
                        }
                        true
                    });
                    if occupied {
                        return Err(Self::single_out_conflict(*src));
                    }
                }
                if self
                    .edge_id_of(ins.src, ins.dst, ins.rank, ins.create_ts)
                    .is_some()
                {
                    return Err(Self::duplicate_edge(ins.src, ins.dst, ins.rank));
                }
                continue;
            }
            let mut live: HashSet<(u32, i64)> = HashSet::new();
            self.out_csr.visit_physical(*src, |nbr| {
                if self.is_visible(nbr.edge_id, *ts) {
                    live.insert((nbr.endpoint, nbr.rank));
                }
                true
            });
            if single_out && !live.is_empty() {
                return Err(Self::single_out_conflict(*src));
            }
            for index in members {
                let ins = &inserts[*index];
                if live.contains(&(ins.dst, ins.rank)) {
                    return Err(Self::duplicate_edge(ins.src, ins.dst, ins.rank));
                }
            }
        }
        Ok(())
    }

    /// Committed-state probe for the in leg, mirroring the out leg.
    ///
    /// Tables without the out leg answer from the stored in leg, so groups
    /// form by `(dst, create_ts)` and keys compare `(src, rank)`. Existence
    /// is checked only when the out leg is absent; occupancy follows the
    /// configured strategy either way.
    fn prevalidate_sorted_in_leg(
        &self,
        inserts: &[crate::edge::edge_table::staging::StagedInsert],
        single_in: bool,
        check_existence: bool,
    ) -> StorageResult<()> {
        use std::collections::{HashMap, HashSet};
        let mut groups: HashMap<(u32, linkrs_core::types::Timestamp), Vec<usize>> = HashMap::new();
        for (index, ins) in inserts.iter().enumerate() {
            groups
                .entry((ins.dst, ins.create_ts))
                .or_default()
                .push(index);
        }
        let mut ordered_keys: Vec<&(u32, linkrs_core::types::Timestamp)> = groups.keys().collect();
        ordered_keys.sort();
        for (dst, ts) in &ordered_keys {
            let members = &groups[&(*dst, *ts)];
            // Lone member: point probe and early-exit occupancy walk, same
            // as the out leg. Multi-member groups keep the shared scan.
            if members.len() == 1 {
                let ins = &inserts[members[0]];
                if single_in {
                    let mut occupied = false;
                    self.in_csr.visit_physical(*dst, |nbr| {
                        if self.is_visible(nbr.edge_id, *ts) {
                            occupied = true;
                            return false;
                        }
                        true
                    });
                    if occupied {
                        return Err(Self::single_in_conflict(*dst));
                    }
                }
                if check_existence
                    && self
                        .edge_id_of(ins.src, ins.dst, ins.rank, ins.create_ts)
                        .is_some()
                {
                    return Err(Self::duplicate_edge(ins.src, ins.dst, ins.rank));
                }
                continue;
            }
            let mut live: HashSet<(u32, i64)> = HashSet::new();
            self.in_csr.visit_physical(*dst, |nbr| {
                if self.is_visible(nbr.edge_id, *ts) {
                    live.insert((nbr.endpoint, nbr.rank));
                }
                true
            });
            if single_in && !live.is_empty() {
                return Err(Self::single_in_conflict(*dst));
            }
            if !check_existence {
                continue;
            }
            for index in members {
                let ins = &inserts[*index];
                if live.contains(&(ins.src, ins.rank)) {
                    return Err(Self::duplicate_edge(ins.src, ins.dst, ins.rank));
                }
            }
        }
        Ok(())
    }
}
