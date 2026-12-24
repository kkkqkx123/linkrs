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
/// Estimated WAL tail entries above the checkpoint frontier for the
/// current replay window, set at arm time by recovery orchestration
/// from the same probe that answered `needs_recovery`.
static RECOVERY_TAIL_ENTRIES: AtomicU64 = AtomicU64::new(0);
/// Adaptive spill was disarmed mid-window after rematerialization
/// thrash proved spilling costs more time than the residency it
/// saves; the rest of the window runs resident like the no-spill
/// baseline instead of oscillating.
static SPILL_ADAPTIVE_DISABLED: AtomicBool = AtomicBool::new(false);
/// Spilled groups rematerialized by a later touch in this window.
static SPILL_REMAT: AtomicU64 = AtomicU64::new(0);

/// Rematerializations past which adaptive (default-seeded) spilling
/// disarms for the rest of the window. One rematerialization is one
/// group decode plus spawn of its heap form; a locality tail remaps
/// near zero, a random tail remaps per spill cycle, so the bound
/// separates the two shapes long before the wasted decodes dominate
/// the replay.
const SPILL_REMATTERIALIZE_LIMIT: u64 = 256;

pub(crate) fn set_recovery_spill_global(active: bool, tail_entries: u64) {
    RECOVERY_SPILL_GLOBAL.store(active, Ordering::Relaxed);
    if active {
        RECOVERY_TAIL_ENTRIES.store(tail_entries, Ordering::Relaxed);
        SPILL_ADAPTIVE_DISABLED.store(false, Ordering::Relaxed);
        SPILL_REMAT.store(0, Ordering::Relaxed);
    } else {
        RECOVERY_TAIL_ENTRIES.store(0, Ordering::Relaxed);
        SPILL_ADAPTIVE_DISABLED.store(false, Ordering::Relaxed);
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

/// Heap allowance per replayed tail entry, calibrated from measured
/// group residency: a fully touched mutable group holds about 7 MiB
/// of capacity-driven heap for roughly 14k capacity rows across its
/// two legs, i.e. about 512 bytes of resident heap per tail entry
/// amortized over both directions. The allowance is deliberately
/// flat: at this scale the touched-group count saturates long before
/// the entry count does, so a linear entry term is an upper-bound
/// shape for the resident heap a tail can demand.
pub(crate) const TAIL_ENTRY_HEAP_ALLOWANCE: u64 = 512;

/// Effective spill threshold for one table in the current window.
///
/// An explicit configured threshold always wins. The default seed is
/// zero, which leaves the decision to tail-size adaptation: spill
/// only when the estimated no-spill dirty heap (tail entries times
/// [`TAIL_ENTRY_HEAP_ALLOWANCE`]) exceeds a ceiling of eight budgets,
/// floored at 128 MiB. Small and medium tails never spill and replay
/// at baseline speed; only a tail whose resident form would dwarf
/// the budget pays rematerialization, and the rematerialization
/// guard disarms adaptation if that proves unbounded anyway.
pub(crate) fn effective_spill_threshold(
    explicit: usize,
    budget_hint_bytes: usize,
    tail_entries: u64,
    adaptive_disabled: bool,
) -> usize {
    if explicit > 0 {
        return explicit;
    }
    if adaptive_disabled {
        return 0;
    }
    let ceiling = budget_hint_bytes
        .saturating_mul(8)
        .max(128 * 1024 * 1024);
    let estimated_heap = tail_entries
        .saturating_mul(TAIL_ENTRY_HEAP_ALLOWANCE) as usize;
    if estimated_heap <= ceiling {
        0
    } else {
        ceiling
    }
}

pub(crate) fn recovery_spill_globally_active() -> bool {
    RECOVERY_SPILL_GLOBAL.load(Ordering::Relaxed)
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
        match set.group_variant(gid) {
            Some(variant) if !matches!(variant, CsrVariant::Frozen(_)) => variant
                .used_memory_size()
                .max((variant.edge_count() as usize).saturating_mul(48)),
            _ => 0,
        }
    }

    /// Whether spilling currently applies to this table: armed
    /// instance-locally by the recovery orchestration or covered by
    /// the process-wide replay window.
    pub(crate) fn spill_applies(&self) -> bool {
        self.recovery_spill_active || recovery_spill_globally_active()
    }

    /// Resident heap bytes held by dirty, non-shell, non-frozen groups
    /// across both directions: the quantity the spill threshold bounds.
    pub(crate) fn dirty_heap_bytes(&self) -> usize {
        fn set_bytes(set: &crate::edge::CsrShardSet) -> usize {
            let mut bytes = 0usize;
            for gid in set.existing_group_ids() {
                if !set.needs_checkpoint(gid) || set.group_is_shell(gid) {
                    continue;
                }
                bytes = bytes.saturating_add(EdgeStore::group_dirty_estimate(set, gid));
            }
            bytes
        }
        set_bytes(&self.out_csr) + set_bytes(&self.in_csr)
    }

    fn spillable(&self, outgoing: bool, gid: usize) -> bool {
        let set = if outgoing { &self.out_csr } else { &self.in_csr };
        set.needs_checkpoint(gid)
            && !set.group_is_shell(gid)
            && matches!(set.group_variant(gid), Some(variant) if !matches!(variant, CsrVariant::Frozen(_)))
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
                if !set.needs_checkpoint(gid) || set.group_is_shell(gid) {
                    continue;
                }
                if let Some(variant) = set.group_variant(gid) {
                    if !matches!(variant, CsrVariant::Frozen(_)) {
                        edges = edges.saturating_add(variant.edge_count() as usize);
                        groups += 1;
                    }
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
        let threshold = effective_spill_threshold(
            explicit,
            self.config.property_clean_cache_bytes,
            RECOVERY_TAIL_ENTRIES.load(Ordering::Relaxed),
            SPILL_ADAPTIVE_DISABLED.load(Ordering::Relaxed),
        );
        if threshold == 0 {
            return Ok(());
        }
        // Adaptive thrash guard: a random tail rematerializes spilled
        // groups faster than spilling frees them, so past the bound
        // the window finishes resident instead of oscillating between
        // spill and rematerialize for the remaining tail.
        if explicit == 0 && SPILL_REMAT.load(Ordering::Relaxed) > SPILL_REMATTERIALIZE_LIMIT {
            if !SPILL_ADAPTIVE_DISABLED.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "recovery spill rematerializations exceeded {SPILL_REMATTERIALIZE_LIMIT}; adaptive spilling disarmed for the rest of the window"
                );
            }
            return Ok(());
        }
        self.spill_check_counter = self.spill_check_counter.wrapping_add(1);
        if self.spill_check_counter % 8 != 0 {
            return Ok(());
        }
        let (dirty_edges, dirty_groups) = self.dirty_edge_estimate();
        if dirty_edges.saturating_mul(160) <= threshold && dirty_groups < 16 {
            return Ok(());
        }
        let mut dirty = self.dirty_heap_bytes();
        if dirty <= threshold {
            return Ok(());
        }

        // Coldest first: groups with the fewest committed writes this
        // session are the least likely to be touched again, so spilling
        // them minimizes rematerialization thrash on random tails.
        let mut candidates: Vec<(u64, bool, usize)> = Vec::new();
        for gid in self.out_csr.existing_group_ids() {
            if exclude_out.contains(&gid) || !self.spillable(true, gid) {
                continue;
            }
            let writes = self.group_write_counts.get(&(gid as u32)).copied().unwrap_or(0);
            candidates.push((writes, true, gid));
        }
        for gid in self.in_csr.existing_group_ids() {
            if exclude_in.contains(&gid) || !self.spillable(false, gid) {
                continue;
            }
            let writes = self.group_write_counts.get(&(gid as u32)).copied().unwrap_or(0);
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
        Ok(())
    }

    /// Serialize one dirty heap group to its spill file and demote it
    /// to a shell over that file. Returns the heap bytes freed (zero
    /// when the group is not spillable: clean, already shelled,
    /// frozen, or homeless without a wal directory).
    fn spill_one_group(&mut self, outgoing: bool, gid: usize) -> StorageResult<usize> {
        let Some(wal_dir) = self.wal_dir.clone().or_else(|| self.spill_dir.clone()) else {
            return Ok(0);
        };
        let set = if outgoing { &self.out_csr } else { &self.in_csr };
        if !set.needs_checkpoint(gid) || set.group_is_shell(gid) {
            return Ok(0);
        }
        let Some(variant) = set.group_variant(gid) else {
            return Ok(0);
        };
        if matches!(variant, CsrVariant::Frozen(_)) {
            return Ok(0);
        }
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
            3,
            edge_count as u32,
        )?;
        let manifest = TableShardManifest {
            group_bits: self.config.node_group_bits,
            out_groups: self.out_csr.existing_group_ids().into_iter().map(|g| g as u32).collect(),
            in_groups: self.in_csr.existing_group_ids().into_iter().map(|g| g as u32).collect(),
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
        assert_eq!(effective_spill_threshold(1024, 64 * 1024 * 1024, 0, false), 1024);
        assert_eq!(
            effective_spill_threshold(1024, 64 * 1024 * 1024, 1 << 40, true),
            1024
        );
    }

    #[test]
    fn small_tail_stays_resident() {
        // 64 MiB budget, 10k-entry tail: estimated heap (10k entries
        // at the calibrated allowance) sits far below the
        // eight-budget ceiling, so adaptive spilling stays off.
        assert_eq!(
            effective_spill_threshold(0, 64 * 1024 * 1024, 10_000, false),
            0
        );
    }

    #[test]
    fn huge_tail_arms_at_ceiling() {
        let budget = 64 * 1024 * 1024usize;
        assert_eq!(
            effective_spill_threshold(0, budget, 1 << 30, false),
            budget.saturating_mul(8).max(128 * 1024 * 1024)
        );
    }

    #[test]
    fn tail_near_ceiling_flips_at_calibrated_allowance() {
        // 64 MiB budget: ceiling is 512 MiB. At 512 B/entry the flip
        // sits at 1M entries: 500k (the measured resident-fast tail)
        // stays resident, 2M arms spilling at the ceiling.
        let budget = 64 * 1024 * 1024usize;
        let ceiling = budget.saturating_mul(8).max(128 * 1024 * 1024);
        assert_eq!(effective_spill_threshold(0, budget, 500_000, false), 0);
        assert_eq!(effective_spill_threshold(0, budget, 2_000_000, false), ceiling);
        assert_eq!(
            effective_spill_threshold(0, budget, (ceiling as u64) / 512 + 1, false),
            ceiling
        );
    }

    #[test]
    fn thrash_disabled_window_never_spills() {
        assert_eq!(effective_spill_threshold(0, 1024, 1 << 40, true), 0);
    }
}

