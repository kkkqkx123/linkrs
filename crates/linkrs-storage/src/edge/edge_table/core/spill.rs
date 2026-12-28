//! Recovery dirty-group spill: during WAL replay a long uncheckpointed
//! tail touches nearly every group, and dirty groups stay resident
//! until the post-replay checkpoint flush — residency grows with the
//! tail, not the budget. Past the configured threshold the spill path
//! serializes the coldest dirty groups to derived spill files and
//! demotes them to shells over those files, exactly the shape a
//! checkpoint flush leaves behind. Dirt marks are retained (upgraded
//! to delete-dirt so the flush rewrites the base), so the ordinary
//! flush materializes the group from its spill image and persists it;
//! nothing about the flush changes. Spill files are derived state:
//! excluded from checkpoint manifests, swept after the absorbing
//! flush, and deleted on the next load if a crash intervened — replay
//! is idempotent, so discarding them loses nothing.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Process-wide recovery window flag. Tables materialized or created
/// at any point during replay (checkpoint load partitions restored
/// lazily by the replay applier included) spill under the same
/// window without depending on instance-arming order.
static RECOVERY_SPILL_GLOBAL: AtomicBool = AtomicBool::new(false);
/// Whether the estimated tail is large enough to justify spilling in
/// this replay window. Small tails stay resident at baseline speed.
static RECOVERY_TAIL_GATE_ARMED: AtomicBool = AtomicBool::new(false);
/// Estimated dirty heap bytes per WAL entry, used to convert the
/// eight-budget watermark into a tail-entry threshold.
const RECOVERY_TAIL_ENTRY_BYTES: u64 = 4096;

/// Tail-entry threshold above which recovery spilling arms.
pub(crate) fn tail_gate_entries(budget_bytes: u64) -> u64 {
    budget_bytes.saturating_mul(8) / RECOVERY_TAIL_ENTRY_BYTES
}
/// Recovery-window spill state: armed at level zero, disarmed at
/// the top level for the rest of the window. The level is binary:
/// rematerialization thrash past the bound disarms outright
/// instead of raising the watermark in steps, because a random
/// tail that rematerializes spilled groups per spill cycle burns
/// decode-plus-spill cycles at every watermark below its working
/// set while buying no peak reduction (it finishes resident
/// either way).
static SPILL_LEVEL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const SPILL_LEVEL_MAX: u32 = 3;
/// Spilled groups rematerialized by a later touch in this window.
static SPILL_REMAT: AtomicU64 = AtomicU64::new(0);

/// Rematerializations past which the window disarms. One
/// rematerialization is one group decode plus spawn of its heap
/// form; a locality tail remaps near zero and keeps spilling,
/// while a random tail remaps per spill cycle, so the bound
/// separates the two shapes after at most this many wasted
/// decodes (plus the spills that preceded them) and the replay
/// returns to baseline speed.
const SPILL_REMATTERIALIZE_LIMIT: u64 = 128;

pub(crate) fn set_recovery_spill_global(active: bool, tail_entries: u64) {
    RECOVERY_SPILL_GLOBAL.store(active, Ordering::Relaxed);
    SPILL_LEVEL.store(0, Ordering::Relaxed);
    let budget = crate::engine::page_frames::gate_budget(
        crate::engine::page_frames::BudgetGate::RecoverySpill,
    );
    let armed = active && budget > 0 && tail_entries >= tail_gate_entries(budget);
    RECOVERY_TAIL_GATE_ARMED.store(armed, Ordering::Relaxed);
    if active {
        SPILL_REMAT.store(0, Ordering::Relaxed);
    }
}

/// Record one rematerialization of a spilled group. Called from the
/// shell materialize path, the only route that turns a spill image
/// back into heap residency.
pub(crate) fn note_spill_rematerialization() {
    if recovery_spill_globally_active() {
        SPILL_REMAT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Effective spill threshold for one table in the current window.
///
/// An explicit configured threshold always wins. Otherwise the
/// replay window arms at a dirty-heap watermark of eight budgets,
/// and the pass measures actual dirty heap before spilling
/// anything: small tails never reach the watermark and replay at
/// baseline speed, while a tail whose resident form would dwarf
/// the budget spills coldest groups as it grows. A disarmed
/// window (thrash bound exceeded) returns zero.
pub(crate) fn effective_spill_threshold(
    explicit: usize,
    budget_hint_bytes: usize,
    level: u32,
) -> usize {
    if explicit > 0 {
        return explicit;
    }
    if level >= SPILL_LEVEL_MAX {
        return 0;
    }
    budget_hint_bytes.saturating_mul(8)
}

pub(crate) fn recovery_spill_globally_active() -> bool {
    RECOVERY_SPILL_GLOBAL.load(Ordering::Relaxed)
        && RECOVERY_TAIL_GATE_ARMED.load(Ordering::Relaxed)
}

use super::EdgeStore;
use crate::edge::node_group::shell::GroupShell;
use crate::edge::node_group::TableShardManifest;
use crate::edge::{CsrBase, CsrVariant, MutableCsrTrait};
use linkrs_core::StorageResult;

static SPILL_GROUPS: AtomicU64 = AtomicU64::new(0);
static SPILL_BYTES: AtomicU64 = AtomicU64::new(0);

/// Cumulative spill counters for recovery diagnostics: groups spilled
/// and heap bytes freed.
pub(crate) fn spill_stats() -> (u64, u64) {
    (
        SPILL_GROUPS.load(Ordering::Relaxed),
        SPILL_BYTES.load(Ordering::Relaxed),
    )
}

fn spill_file_name(outgoing: bool, gid: usize) -> String {
    format!(
        "spill_{}_g{gid}.bin.spill",
        if outgoing { "out" } else { "in" }
    )
}

fn spill_snapshot_name(outgoing: bool, gid: usize) -> String {
    format!(
        "spill_{}_g{gid}.snapshot.spill",
        if outgoing { "out" } else { "in" }
    )
}

fn spill_append_name(outgoing: bool, gid: usize) -> String {
    format!(
        "spill_{}_g{gid}.append.spill",
        if outgoing { "out" } else { "in" }
    )
}

/// Whether a file name belongs to the derived spill family. Shared by
/// the load-time sweep here and the checkpoint manifest exclusion.
pub(crate) fn is_spill_file_name(name: &str) -> bool {
    name.starts_with("spill_") && name.ends_with(".spill")
}

impl EdgeStore {
    /// Arm or disarm recovery spilling for this table. The recovery
    /// orchestration toggles it around WAL replay only.
    pub(crate) fn set_recovery_spill_active(&mut self, active: bool) {
        self.recovery_spill_active = active;
    }

    /// Per-group dirty residency estimate: the variant capacity-based
    /// size (the honest heap figure) floored by a per-edge allowance.
    /// Only sampled by the throttled spill check, never per insert.
    fn group_dirty_estimate(set: &crate::edge::CsrShardSet, gid: usize) -> usize {
        // Spill decisions run the estimate per staging commit, so
        // the multi-edge form answers from its O(1) capacity
        // estimate instead of the exact walk over every live set;
        // the per-edge floor keeps the estimate honest.
        match set.group_variant(gid) {
            Some(CsrVariant::Multiple(mutable)) => mutable
                .capacity_estimate_bytes()
                .max((mutable.edge_count() as usize).saturating_mul(48)),
            Some(variant) if !matches!(variant, CsrVariant::Frozen(_)) => variant
                .used_memory_size()
                .max((variant.edge_count() as usize).saturating_mul(48)),
            // Frozen heap retention is packed and exact: its honest
            // size is the packed storage itself, with no capacity slack
            // to estimate. Counting it here puts retained frozen groups
            // inside the same spill share as dirty mutable groups.
            Some(CsrVariant::Frozen(frozen)) => frozen.used_memory_size(),
            _ => 0,
        }
    }

    /// Whether spilling currently applies to this table: armed
    /// instance-locally by the recovery orchestration or covered by
    /// the process-wide replay window.
    pub(crate) fn spill_applies(&self) -> bool {
        self.recovery_spill_active || recovery_spill_globally_active()
    }

    /// Resident heap bytes held by dirty mutable groups plus retained
    /// frozen heap groups across both directions: the quantity the
    /// spill threshold bounds. Clean frozen heap groups count because
    /// their snapshot already exists on disk, so retention is a cache
    /// decision the share must govern. Shells never count: their heap
    /// form is empty by construction.
    pub(crate) fn dirty_heap_bytes(&self) -> usize {
        fn set_bytes(set: &crate::edge::CsrShardSet) -> usize {
            let mut bytes = 0usize;
            for gid in set.existing_group_ids() {
                if set.group_is_shell(gid) {
                    continue;
                }
                let frozen_heap = matches!(set.group_variant(gid), Some(CsrVariant::Frozen(_)));
                if !set.needs_checkpoint(gid) && !frozen_heap {
                    continue;
                }
                bytes = bytes.saturating_add(EdgeStore::group_dirty_estimate(set, gid));
            }
            bytes
        }
        set_bytes(&self.out_csr) + set_bytes(&self.in_csr)
    }

    /// Whether one group may leave heap under the spill share: dirty
    /// mutable groups spill to shelled form, and retained frozen heap
    /// groups spill to frozen shelled form regardless of dirtiness
    /// (clean frozen retention is reloadable from its snapshot).
    fn spillable(&self, outgoing: bool, gid: usize) -> bool {
        let set = if outgoing {
            &self.out_csr
        } else {
            &self.in_csr
        };
        if set.group_is_shell(gid) {
            return false;
        }
        match set.group_variant(gid) {
            Some(CsrVariant::Frozen(_)) => true,
            Some(_) => set.needs_checkpoint(gid),
            None => false,
        }
    }

    /// Cheap trigger estimate: dirty live edges times a conservative
    /// heap allowance, plus a dirty-group count floor for shapes whose
    /// per-group overhead dominates tiny edge counts. The
    /// capacity-based per-group sizes are only sampled inside a spill
    /// pass, never on the insert path.
    fn dirty_edge_estimate(&self) -> (usize, usize) {
        fn set_edges(set: &crate::edge::CsrShardSet) -> (usize, usize) {
            let mut edges = 0usize;
            let mut groups = 0usize;
            for gid in set.existing_group_ids() {
                if set.group_is_shell(gid) {
                    continue;
                }
                let frozen_heap = matches!(set.group_variant(gid), Some(CsrVariant::Frozen(_)));
                if !set.needs_checkpoint(gid) && !frozen_heap {
                    continue;
                }
                if let Some(variant) = set.group_variant(gid) {
                    edges = edges.saturating_add(variant.edge_count() as usize);
                    groups += 1;
                }
            }
            (edges, groups)
        }
        let (out_edges, out_groups) = set_edges(&self.out_csr);
        let (in_edges, in_groups) = set_edges(&self.in_csr);
        (out_edges.saturating_add(in_edges), out_groups + in_groups)
    }

    /// Spill dirty groups until resident dirty bytes fit the recovery
    /// threshold. `exclude_out`/`exclude_in` name the groups the
    /// triggering write just touched; they stay resident for the
    /// next check so back-to-back writes to one group never reload it
    /// mid-flight. The cheap edge-count estimate gates checks every
    /// 8 staging commits (materializing a handful of groups between
    /// checks must stay a bounded local overshoot, not a full-table
    /// peak); a triggered pass spills coldest-first until the
    /// measured dirty bytes fit. Called from the staging commit
    /// layer so inserts, deletes and batches all pass through the
    /// same gate, plus the direct property-update and bulk-import
    /// paths that bypass staging.
    pub(crate) fn enforce_recovery_spill_limit(
        &mut self,
        exclude_out: &[usize],
        exclude_in: &[usize],
    ) -> StorageResult<()> {
        if !self.spill_applies() {
            return Ok(());
        }
        let explicit = self.config.recovery_spill_threshold_bytes;
        // Adaptive thrash guard: a random tail rematerializes spilled
        // groups faster than spilling frees them, so past the bound
        // the window disarms outright instead of oscillating; the
        // rest of the replay finishes resident at baseline speed.
        let mut level = SPILL_LEVEL.load(Ordering::Relaxed);
        if explicit == 0
            && level < SPILL_LEVEL_MAX
            && SPILL_REMAT.load(Ordering::Relaxed) > SPILL_REMATTERIALIZE_LIMIT
        {
            level = SPILL_LEVEL_MAX;
            SPILL_LEVEL.store(level, Ordering::Relaxed);
            log::warn!(
                "recovery spill rematerializations exceeded adaptive bound; window disarmed for the rest of the replay"
            );
        }
        let threshold = effective_spill_threshold(
            explicit,
            crate::engine::page_frames::gate_budget(
                crate::engine::page_frames::BudgetGate::RecoverySpill,
            ) as usize,
            level,
        );
        if threshold == 0 {
            return Ok(());
        }
        self.enforce_spill_limit_inner(threshold, exclude_out, exclude_in, true)
    }

    /// Write-path spill gate: bounds dirty residency during ordinary
    /// staging commits (batch deletes and updates included) at the
    /// process soft budget. Recovery replay uses the recovery gate
    /// above with its own ceiling; both share the pass body so a
    /// dirty group spills the same way on either path. No cadence
    /// decimation here: the cheap dirty-edge estimate inside the
    /// pass already skips measurement while residency is trivial.
    pub(crate) fn enforce_write_spill_limit(
        &mut self,
        exclude_out: &[usize],
        exclude_in: &[usize],
    ) -> StorageResult<()> {
        let threshold = crate::engine::page_frames::gate_budget(
            crate::engine::page_frames::BudgetGate::WriteSpill,
        ) as usize;
        if threshold == 0 {
            return Ok(());
        }
        self.enforce_spill_limit_inner(threshold, exclude_out, exclude_in, false)
    }

    /// Post-maintenance residency convergence: background passes
    /// materialize groups wholesale (freeze compaction, property
    /// reclaim, version reclaim) and the write-path spill gate never
    /// re-runs for them, so a pass with no following write leaves
    /// every touched group heap-resident indefinitely. Background
    /// orchestration calls this at the end of each per-table pass
    /// with the owning context's live soft limit: no touched groups
    /// to exclude (no write is in flight), no cadence decimation
    /// (the cheap estimate inside still skips measurement while
    /// residency is trivial). Frozen
    /// heap retention converges through the same pass because the
    /// spill measure counts it. The threshold is split evenly
    /// between the topology and property dimensions inside: the
    /// pass body bounds each dirty dimension separately, and the
    /// combined retained dirty set must stay inside the one soft
    /// limit rather than twice it. A zero threshold disables the
    /// gate, mirroring the write gate's unset-budget meaning.
    pub(crate) fn converge_maintenance_residency(
        &mut self,
        threshold_bytes: usize,
    ) -> StorageResult<()> {
        if threshold_bytes == 0 {
            return Ok(());
        }
        self.enforce_spill_limit_inner(threshold_bytes / 2, &[], &[], false)
    }

    /// Spill every spillable dirty group (topology and property)
    /// with no exclusions and no residual allowance. Bucket-boundary
    /// admission calls this between write buckets: the previous
    /// bucket is committed, so its groups may leave heap entirely
    /// before the next bucket's residency is priced.
    pub(crate) fn spill_all_dirty_groups(&mut self) -> StorageResult<()> {
        self.enforce_spill_limit_inner(0, &[], &[], false)?;
        // Fold a grown authority overlay into its dense baseline so
        // random-id write sessions stop paying a segment per touched
        // id window. The 16 MiB trigger bounds fold frequency to a
        // handful of sidecar patches per large batch.
        if self.mvcc.edge_timestamps.memory_bytes() > 16 * 1024 * 1024 {
            self.mvcc.edge_timestamps.fold_overlay_into_backing()?;
        }
        Ok(())
    }

    fn enforce_spill_limit_inner(
        &mut self,
        threshold: usize,
        exclude_out: &[usize],
        exclude_in: &[usize],
        cadence: bool,
    ) -> StorageResult<()> {
        if cadence {
            self.spill_check_counter = self.spill_check_counter.wrapping_add(1);
            if self.spill_check_counter % 8 != 0 {
                return Ok(());
            }
        }
        let (dirty_edges, dirty_groups) = self.dirty_edge_estimate();
        let property_dirty = self.properties.clean_dirty_inline_bytes().1;
        if dirty_edges.saturating_mul(160) <= threshold
            && dirty_groups < 16
            && property_dirty <= threshold
        {
            return Ok(());
        }
        let mut dirty = self.dirty_heap_bytes();

        // Coldest first: groups with the fewest committed writes this
        // session are the least likely to be touched again, so spilling
        // them minimizes rematerialization thrash on random tails.
        let mut candidates: Vec<(u64, bool, usize)> = Vec::new();
        for gid in self.out_csr.existing_group_ids() {
            if exclude_out.contains(&gid) || !self.spillable(true, gid) {
                continue;
            }
            let writes = self
                .group_write_counts
                .get(&(gid as u32))
                .copied()
                .unwrap_or(0);
            candidates.push((writes, true, gid));
        }
        for gid in self.in_csr.existing_group_ids() {
            if exclude_in.contains(&gid) || !self.spillable(false, gid) {
                continue;
            }
            let writes = self
                .group_write_counts
                .get(&(gid as u32))
                .copied()
                .unwrap_or(0);
            candidates.push((writes, false, gid));
        }
        candidates.sort_unstable();
        let dirty_before = dirty;
        let mut spilled = 0usize;
        for (_, outgoing, gid) in candidates {
            if dirty <= threshold {
                break;
            }
            let freed = self.spill_one_group(outgoing, gid)?;
            if freed > 0 {
                spilled += 1;
            }
            dirty = dirty.saturating_sub(freed);
        }
        if spilled > 0 && std::env::var("LINKRS_RECOVERY_PHASES").is_ok() {
            static SPILL_PASSES: AtomicU64 = AtomicU64::new(0);
            let pass = SPILL_PASSES.fetch_add(1, Ordering::Relaxed);
            if pass % 256 == 0 {
                eprintln!(
                    "[recovery-spill] pass={pass} dirty_before={dirty_before} threshold={threshold} spilled={spilled} dirty_after={dirty}",
                );
            }
        }
        self.spill_dirty_property_groups(threshold, exclude_out, exclude_in)
    }

    /// Spill dirty materialized property groups coldest-first until
    /// resident dirty property bytes fit the same threshold the
    /// topology pass enforces. Spilled groups keep their dirty flag
    /// with the rows parked in the spill image, so the next
    /// checkpoint flush still owes (and writes) the authoritative
    /// shard; the heap bytes leave the ledger immediately.
    fn spill_dirty_property_groups(
        &mut self,
        threshold: usize,
        exclude_out: &[usize],
        exclude_in: &[usize],
    ) -> StorageResult<()> {
        if self.properties.is_inline_stub() {
            return Ok(());
        }
        let Some(dir) = self.wal_dir.clone().or_else(|| self.spill_dir.clone()) else {
            return Ok(());
        };
        let mut dirty_bytes = self.properties.clean_dirty_inline_bytes().1;
        if dirty_bytes <= threshold {
            return Ok(());
        }
        let excluded = |gid: u32| {
            exclude_out.contains(&(gid as usize)) || exclude_in.contains(&(gid as usize))
        };
        let mut candidates: Vec<(u64, u32)> = Vec::new();
        for gid in self.properties.group_ids() {
            if excluded(gid)
                || !self.properties.is_group_dirty(gid)
                || self.properties.group_resident_bytes(gid) == 0
            {
                continue;
            }
            let writes = self.group_write_counts.get(&gid).copied().unwrap_or(0);
            candidates.push((writes, gid));
        }
        candidates.sort_unstable();
        for (_, gid) in candidates {
            if dirty_bytes <= threshold {
                break;
            }
            let path = dir.join(format!("spill_props_g{gid}.spill"));
            let freed = self.properties.spill_dirty_group(
                gid,
                &path,
                crate::compression::DEFAULT_PAGE_SIZE,
                1,
            )?;
            if freed > 0 {
                dirty_bytes = dirty_bytes.saturating_sub(freed);
                if !self.spilled_files.contains(&path) {
                    self.spilled_files.push(path);
                }
                SPILL_GROUPS.fetch_add(1, Ordering::Relaxed);
                SPILL_BYTES.fetch_add(freed as u64, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Serialize one dirty heap group to its spill file and demote it
    /// to a shell over that file. Returns the heap bytes freed (zero
    /// when the group is not spillable: clean, already shelled, or
    /// homeless without a wal directory). Frozen heap groups route to
    /// the frozen spill below.
    pub(crate) fn spill_one_group(&mut self, outgoing: bool, gid: usize) -> StorageResult<usize> {
        let Some(wal_dir) = self.wal_dir.clone().or_else(|| self.spill_dir.clone()) else {
            return Ok(0);
        };
        let is_frozen_heap = {
            let set = if outgoing {
                &self.out_csr
            } else {
                &self.in_csr
            };
            if set.group_is_shell(gid) {
                return Ok(0);
            }
            match set.group_variant(gid) {
                Some(CsrVariant::Frozen(_)) => true,
                Some(_) => false,
                None => return Ok(0),
            }
        };
        // Retained frozen heap leaves regardless of dirtiness: its
        // snapshot is already on disk, so keeping it resident is a
        // cache decision the share governs. Mutable groups spill
        // only when they hold uncheckpointed writes.
        if is_frozen_heap {
            return self.spill_frozen_group(outgoing, gid);
        }
        let set = if outgoing {
            &self.out_csr
        } else {
            &self.in_csr
        };
        if !set.needs_checkpoint(gid) {
            return Ok(0);
        }
        let Some(variant) = set.group_variant(gid) else {
            return Ok(0);
        };
        let freed = Self::group_dirty_estimate(set, gid);
        let edge_count = variant.edge_count();
        let (section_id, append_section_id) = if outgoing {
            (
                crate::persistence::section::EDGE_OUT_CSR,
                crate::persistence::section::EDGE_OUT_APPEND,
            )
        } else {
            (
                crate::persistence::section::EDGE_IN_CSR,
                crate::persistence::section::EDGE_IN_APPEND,
            )
        };
        let mut payload = Vec::new();
        let mut scratch = crate::edge::mutable_csr::persistence::CsrDumpScratch::new();
        crate::edge::edge_table::persistence::serialize_csr_with_scratch(
            variant,
            section_id,
            &mut payload,
            &mut scratch,
        )?;
        let base_path = wal_dir.join(spill_file_name(outgoing, gid));
        let append_path = wal_dir.join(spill_append_name(outgoing, gid));
        crate::edge::edge_table::persistence::write_pages_to_file_without_dir_sync(
            &base_path,
            &payload,
            crate::compression::DEFAULT_PAGE_SIZE,
            1,
            edge_count as u32,
        )?;
        let manifest = TableShardManifest {
            group_bits: self.config.node_group_bits,
            out_groups: self
                .out_csr
                .existing_group_ids()
                .into_iter()
                .map(|g| g as u32)
                .collect(),
            in_groups: self
                .in_csr
                .existing_group_ids()
                .into_iter()
                .map(|g| g as u32)
                .collect(),
            out_dirs: self.out_csr.group_dir_entries(),
            in_dirs: self.in_csr.group_dir_entries(),
        };
        let set = if outgoing {
            &mut self.out_csr
        } else {
            &mut self.in_csr
        };
        // The spill base already carries every append op and the heap
        // variant: upgrade dirt to a base rewrite and drop the memory
        // append log so the flush never replays ops onto the image.
        set.mark_group_deleted(gid);
        set.clear_group_append_log(gid);
        set.demote_group_to_shell(
            gid,
            GroupShell {
                base_path: base_path.clone(),
                append_path,
                expected_section: section_id,
                append_section: append_section_id,
                manifest,
                frozen: false,
                dir_edge_count: edge_count,
            },
        )?;
        if !self.spilled_files.contains(&base_path) {
            self.spilled_files.push(base_path);
        }
        SPILL_GROUPS.fetch_add(1, Ordering::Relaxed);
        SPILL_BYTES.fetch_add(freed as u64, Ordering::Relaxed);
        Ok(freed)
    }

    /// Spill one retained frozen heap group to frozen shelled form:
    /// the packed variant is serialized to the derived spill base and
    /// its snapshot sidecar, the snapshot is mapped, and the group is
    /// installed as a frozen shell over both files. The frozen form
    /// and its write rejection survive untouched (unfreezing to spill
    /// would let background maintenance silently change an explicit
    /// freeze). Dirt upgrades to a base rewrite exactly like the
    /// mutable spill, so the next checkpoint flush materializes the
    /// group from the spill image and persists it authoritatively;
    /// both spill files are derived state swept like every other
    /// spill file. Returns heap bytes freed.
    pub(crate) fn spill_frozen_group(
        &mut self,
        outgoing: bool,
        gid: usize,
    ) -> StorageResult<usize> {
        let Some(wal_dir) = self.wal_dir.clone().or_else(|| self.spill_dir.clone()) else {
            return Ok(0);
        };
        let set = if outgoing {
            &self.out_csr
        } else {
            &self.in_csr
        };
        if set.group_is_shell(gid) {
            return Ok(0);
        }
        let is_frozen_heap = matches!(set.group_variant(gid), Some(CsrVariant::Frozen(_)));
        if !is_frozen_heap {
            return Ok(0);
        }
        let freed = Self::group_dirty_estimate(set, gid);
        let edge_count = set
            .group_variant(gid)
            .map(|variant| variant.edge_count())
            .unwrap_or(0);
        let (section_id, append_section_id) = if outgoing {
            (
                crate::persistence::section::EDGE_OUT_CSR,
                crate::persistence::section::EDGE_OUT_APPEND,
            )
        } else {
            (
                crate::persistence::section::EDGE_IN_CSR,
                crate::persistence::section::EDGE_IN_APPEND,
            )
        };
        let mut payload = Vec::new();
        let mut scratch = crate::edge::mutable_csr::persistence::CsrDumpScratch::new();
        {
            let set = if outgoing {
                &self.out_csr
            } else {
                &self.in_csr
            };
            match set.group_variant(gid) {
                Some(variant) => {
                    crate::edge::edge_table::persistence::serialize_csr_with_scratch(
                        variant,
                        section_id,
                        &mut payload,
                        &mut scratch,
                    )?;
                }
                None => return Ok(0),
            }
        }
        let base_path = wal_dir.join(spill_file_name(outgoing, gid));
        let append_path = wal_dir.join(spill_append_name(outgoing, gid));
        crate::edge::edge_table::persistence::write_pages_to_file_without_dir_sync(
            &base_path,
            &payload,
            crate::compression::DEFAULT_PAGE_SIZE,
            1,
            edge_count as u32,
        )?;
        let snapshot_path = wal_dir.join(spill_snapshot_name(outgoing, gid));
        {
            let set = if outgoing {
                &self.out_csr
            } else {
                &self.in_csr
            };
            match set.group_variant(gid) {
                Some(CsrVariant::Frozen(frozen)) => {
                    crate::edge::edge_table::checkpoint::snapshot::write_snapshot_file(
                        frozen,
                        &snapshot_path,
                    )?;
                }
                _ => return Ok(0),
            }
        }
        let mapped = crate::edge::MappedFrozen::open(&snapshot_path)?;
        let manifest = TableShardManifest {
            group_bits: self.config.node_group_bits,
            out_groups: self
                .out_csr
                .existing_group_ids()
                .into_iter()
                .map(|g| g as u32)
                .collect(),
            in_groups: self
                .in_csr
                .existing_group_ids()
                .into_iter()
                .map(|g| g as u32)
                .collect(),
            out_dirs: self.out_csr.group_dir_entries(),
            in_dirs: self.in_csr.group_dir_entries(),
        };
        let set = if outgoing {
            &mut self.out_csr
        } else {
            &mut self.in_csr
        };
        set.mark_group_deleted(gid);
        set.clear_group_append_log(gid);
        set.install_frozen_shell(
            gid,
            mapped,
            GroupShell {
                base_path: base_path.clone(),
                append_path,
                expected_section: section_id,
                append_section: append_section_id,
                manifest,
                frozen: true,
                dir_edge_count: edge_count,
            },
        )?;
        if !self.spilled_files.contains(&base_path) {
            self.spilled_files.push(base_path);
        }
        if !self.spilled_files.contains(&snapshot_path) {
            self.spilled_files.push(snapshot_path);
        }
        SPILL_GROUPS.fetch_add(1, Ordering::Relaxed);
        SPILL_BYTES.fetch_add(freed as u64, Ordering::Relaxed);
        Ok(freed)
    }

    /// Delete every spill file this recovery window wrote. Called by
    /// the checkpoint flush after the groups were absorbed into the
    /// published bases; a failure to remove is logged, not fatal —
    /// the load-time sweep owns leftovers.
    pub(crate) fn sweep_spilled_files(&mut self) {
        for path in self.spilled_files.drain(..) {
            if let Err(error) = std::fs::remove_file(&path) {
                log::debug!("spill sweep could not remove {}: {error}", path.display());
            }
        }
    }

    /// Delete leftover spill files in a table directory. Runs at load:
    /// a crash mid-recovery leaves derived images behind, and replay
    /// from the checkpoint plus WAL rebuilds the same state.
    pub(crate) fn cleanup_spill_files_in_dir(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if is_spill_file_name(name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::effective_spill_threshold;

    #[test]
    fn explicit_threshold_always_wins() {
        assert_eq!(effective_spill_threshold(1024, 64 * 1024 * 1024, 0), 1024);
        assert_eq!(effective_spill_threshold(1024, 64 * 1024 * 1024, 3), 1024);
    }

    #[test]
    fn replay_window_arms_at_eight_budget_watermark() {
        // The watermark arms for every tail size; the spill pass
        // measures real dirty heap and stays idle below it, so
        // small tails pay only the cheap estimate gate. No floor:
        // the watermark scales with the configured budget.
        let budget = 64 * 1024 * 1024usize;
        assert_eq!(effective_spill_threshold(0, budget, 0), budget * 8);
        assert_eq!(effective_spill_threshold(0, 1024, 0), 1024 * 8);
    }

    #[test]
    fn tail_gate_separates_small_and_long_tails() {
        let budget = 64 * 1024 * 1024u64;
        let gate = super::tail_gate_entries(budget);
        // A 20k delete tail stays resident; a 500k insert tail arms.
        assert!(gate > 20_000);
        assert!(gate < 500_000);
        assert_eq!(super::tail_gate_entries(0), 0);
    }

    fn watermark_disarms_instead_of_escalating() {
        let budget = 64 * 1024 * 1024usize;
        // Armed levels share one watermark; thrash disarms outright
        // (top level) rather than raising it in steps.
        assert_eq!(effective_spill_threshold(0, budget, 0), budget * 8);
        assert_eq!(effective_spill_threshold(0, budget, 1), budget * 8);
        assert_eq!(
            effective_spill_threshold(0, budget, super::SPILL_LEVEL_MAX),
            0
        );
        // Explicit configuration always wins, disarm included.
        assert_eq!(
            effective_spill_threshold(1234, budget, super::SPILL_LEVEL_MAX),
            1234
        );
    }
}
