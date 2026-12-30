//! Persisted group shells: groups opened from a checkpoint directory
//! without decoding their base files.
//!
//! A shell replaces the heap variant with a locator (base file, append
//! sidecar, section ids, manifest for append replay, directory record).
//! Frozen shells carry the mapped snapshot as their read source plus an
//! empty frozen placeholder variant. Mutable shells without a pending
//! append delta may carry the same mapped snapshot when it validates
//! against the directory record; reads then serve from the mapping with
//! zero decode. Other mutable shells load on first touch: writes
//! materialize into the heap variant, reads decode through the set's
//! decoded cache. Materialization is all-or-nothing per group — a
//! corrupt base fails the touching operation instead of serving
//! partial rows.

use std::io::Read;
use std::path::PathBuf;

use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};

use super::super::{CsrBase, CsrVariant, MutableCsrTrait, INVALID_EDGE_ID};
use super::{CsrShardSet, GroupDirEntry, TableShardManifest};
use std::sync::atomic::{AtomicU64, Ordering};

static MATERIALIZE_CALLS: AtomicU64 = AtomicU64::new(0);
static MATERIALIZE_CACHE_HITS: AtomicU64 = AtomicU64::new(0);

/// Default decoded-shell cache budget per direction when a table
/// carries no engine seeding. Engine-built tables overwrite it from
/// the configured memory budget at construction.
pub(crate) const DEFAULT_SHELL_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Process-wide decoded-shell cache budget. Seeded once from the
/// configured memory budget when the engine opens; every live
/// shard set then shares it (see [`CsrShardSet::effective_shell_cache_budget`]),
/// so a multi-edge-type database cannot multiply the budget per
/// table and direction. Zero means unseeded: per-set local budgets
/// apply exactly as configured (direct-construction callers).
static SHELL_CACHE_TOTAL_BUDGET: AtomicU64 = AtomicU64::new(0);
/// Live shard-set count sharing the total budget. Registered at
/// construction and clone, unregistered at drop.
static SHELL_CACHE_CONSUMERS: AtomicU64 = AtomicU64::new(0);
/// Decoded-shell load failures isolated on infallible read paths:
/// a corrupt group base used to panic the reading process; it now
/// serves the group as empty and increments this counter so the
/// isolation stays observable.
static SHELL_LOAD_FAILURES: AtomicU64 = AtomicU64::new(0);
/// Sparse read-path counters for mutable shell decodes: decode calls
/// and cumulative decode microseconds, decoded-cache read hits and
/// misses, evictions, and cumulative insert-byte estimates. These
/// attribute read time to repeated group decodes without per-row
/// instrumentation; the hot hit path pays one relaxed increment.
static SHELL_DECODE_CALLS: AtomicU64 = AtomicU64::new(0);
static SHELL_DECODE_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static SHELL_CACHE_READ_HITS: AtomicU64 = AtomicU64::new(0);
static SHELL_CACHE_READ_MISSES: AtomicU64 = AtomicU64::new(0);
static SHELL_CACHE_EVICTIONS: AtomicU64 = AtomicU64::new(0);
static SHELL_CACHE_INSERT_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn note_shell_cache_insert(bytes: usize) {
    SHELL_CACHE_INSERT_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

fn note_shell_cache_evictions(count: usize) {
    if count > 0 {
        SHELL_CACHE_EVICTIONS.fetch_add(count as u64, Ordering::Relaxed);
    }
}

/// Cumulative mutable-shell read counters since process start:
/// decode calls, decode microseconds, cache read hits, cache read
/// misses, cache evictions, cumulative cache insert bytes, the
/// process-wide shell budget total, and the live consumer count.
pub fn shell_read_stats() -> (u64, u64, u64, u64, u64, u64, u64, u64) {
    (
        SHELL_DECODE_CALLS.load(Ordering::Relaxed),
        SHELL_DECODE_TOTAL_US.load(Ordering::Relaxed),
        SHELL_CACHE_READ_HITS.load(Ordering::Relaxed),
        SHELL_CACHE_READ_MISSES.load(Ordering::Relaxed),
        SHELL_CACHE_EVICTIONS.load(Ordering::Relaxed),
        SHELL_CACHE_INSERT_BYTES.load(Ordering::Relaxed),
        shell_cache_total_budget() as u64,
        shell_cache_consumer_count(),
    )
}

pub(crate) fn set_shell_cache_total_budget(bytes: usize) {
    SHELL_CACHE_TOTAL_BUDGET.store(bytes as u64, Ordering::Relaxed);
}

pub(crate) fn shell_cache_total_budget() -> usize {
    SHELL_CACHE_TOTAL_BUDGET.load(Ordering::Relaxed) as usize
}

pub(crate) fn register_shell_cache_consumer() {
    SHELL_CACHE_CONSUMERS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn unregister_shell_cache_consumer() {
    SHELL_CACHE_CONSUMERS.fetch_sub(1, Ordering::Relaxed);
}

pub(crate) fn shell_cache_consumer_count() -> u64 {
    SHELL_CACHE_CONSUMERS.load(Ordering::Relaxed)
}

/// Isolated shell-load failures since process start.
pub(crate) fn shell_load_failure_count() -> u64 {
    SHELL_LOAD_FAILURES.load(Ordering::Relaxed)
}

/// Global share of the process-wide shell budget for one shard set:
/// the total divided by the live consumer count, floored at one
/// consumer. The share is recomputed on every use, so opening more
/// edge tables shrinks existing shares automatically and the next
/// relief pass (or budget lowering) actively evicts the surplus.
fn shell_cache_global_share() -> usize {
    let total = shell_cache_total_budget();
    if total == 0 {
        return 0;
    }
    let consumers = shell_cache_consumer_count().max(1) as usize;
    total / consumers
}

/// Cumulative shell materialization counters for recovery diagnostics:
/// materializations attempted and served from the single-entry read
/// cache the probing read just filled.
pub(crate) fn materialize_stats() -> (u64, u64) {
    (
        MATERIALIZE_CALLS.load(Ordering::Relaxed),
        MATERIALIZE_CACHE_HITS.load(Ordering::Relaxed),
    )
}

/// Locator of one persisted group that has not been decoded yet.
#[derive(Debug, Clone)]
pub(crate) struct GroupShell {
    pub base_path: PathBuf,
    pub append_path: PathBuf,
    pub expected_section: u32,
    pub append_section: u32,
    pub manifest: TableShardManifest,
    /// Persisted form from the directory: frozen shells read from the
    /// mapped snapshot, mutable shells decode the base on touch.
    pub frozen: bool,
    /// Live edge count recorded in the directory at open.
    pub dir_edge_count: u64,
}

impl CsrShardSet {
    /// Whether a group is currently a persisted shell.
    pub fn group_is_shell(&self, gid: usize) -> bool {
        self.shards
            .get(&gid)
            .is_some_and(|shard| shard.shell.is_some())
    }

    /// Whether a group is a frozen shell (mapped reads, placeholder heap).
    pub(crate) fn group_shell_frozen(&self, gid: usize) -> bool {
        self.shards
            .get(&gid)
            .and_then(|shard| shard.shell.as_ref())
            .is_some_and(|shell| shell.frozen)
    }

    /// Directory records for every existing group, for manifest builds.
    /// Shells report their persisted form and directory count; heap
    /// groups report live form and count.
    pub fn group_dir_entries(&self) -> Vec<GroupDirEntry> {
        self.existing_group_ids()
            .into_iter()
            .map(|gid| GroupDirEntry {
                gid: gid as u32,
                frozen: self.group_is_shell(gid) && self.group_shell_frozen(gid)
                    || (!self.group_is_shell(gid)
                        && matches!(self.group_variant(gid), Some(CsrVariant::Frozen(_)))),
                edge_count: self.group_edge_count(gid),
            })
            .collect()
    }

    /// Effective live edge count of one group across heap, mapped and
    /// shell forms. Shells answer from their directory record without
    /// decoding anything.
    pub fn group_edge_count(&self, gid: usize) -> u64 {
        let Some(shard) = self.shards.get(&gid) else {
            return 0;
        };
        if let Some(shell) = &shard.shell {
            if shell.frozen {
                if let Some(mapped) = &shard.mapped {
                    return mapped.edge_count();
                }
            }
            return shell.dir_edge_count;
        }
        if let Some(mapped) = &shard.mapped {
            // Dual representation: heap and mapped counts agree by
            // construction; either is exact, mapped avoids a heap walk.
            return mapped.edge_count();
        }
        shard.variant.edge_count()
    }

    /// Run `f` against the group's effective heap variant: the shell
    /// cache for mutable shells (loaded on first touch), the heap
    /// variant otherwise. Frozen shells must be read through their
    /// mapping by the caller; this helper serves the placeholder only
    /// when no shell is present, and mutable shells otherwise.
    /// Seed the decoded-shell cache byte budget. Zero means
    /// unbounded locally (the process-wide share still caps it once
    /// the engine has seeded a total). Lowering the budget evicts
    /// least-recently used entries immediately instead of waiting
    /// for the next insert.
    pub fn set_shell_cache_budget(&mut self, bytes: usize) {
        self.shell_cache_budget = bytes;
        let _ = self.evict_shell_cache_to(self.effective_shell_cache_budget());
    }

    pub fn shell_cache_budget(&self) -> usize {
        self.shell_cache_budget
    }

    /// Byte budget actually enforced for this set: its local seed
    /// capped by the process-wide share when a total is seeded.
    /// Without a seeded total the local budget applies unchanged
    /// (zero stays unbounded).
    pub(crate) fn effective_shell_cache_budget(&self) -> usize {
        let share = shell_cache_global_share();
        if share == 0 {
            return self.shell_cache_budget;
        }
        if self.shell_cache_budget == 0 {
            share
        } else {
            self.shell_cache_budget.min(share)
        }
    }

    /// Evict decoded cache entries until resident bytes fit
    /// `budget` (0 empties the cache). Returns estimated heap bytes
    /// freed. Entries drop after the cache lock releases.
    pub(crate) fn evict_shell_cache_to(&self, budget: usize) -> usize {
        let (evicted, freed) = self.shell_cache.write().evict_to(budget);
        note_shell_cache_evictions(evicted.len());
        drop(evicted);
        freed
    }

    /// Evict down to this set's effective budget share. Relief
    /// calls this so admission pressure shrinks every cache toward
    /// its global share without waiting for further inserts.
    pub(crate) fn shrink_shell_cache_to_share(&self) -> usize {
        self.evict_shell_cache_to(self.effective_shell_cache_budget())
    }

    /// Heap bytes currently held by decoded cache entries.
    pub(crate) fn shell_cache_resident_bytes(&self) -> usize {
        self.shell_cache.read().resident_bytes()
    }

    /// Drop one group's cache entry. The shell locator stays
    /// authoritative, so the next touch re-decodes from disk.
    pub(crate) fn shell_cache_remove(&self, gid: usize) {
        self.shell_cache.write().remove(gid);
    }

    /// Insert a decoded variant, evicting least-recently used entries
    /// past the byte budget. Evicted variants drop after the lock
    /// releases so their heap teardown never stalls cache readers.
    fn shell_cache_put(&self, gid: usize, variant: CsrVariant) {
        let budget = self.effective_shell_cache_budget();
        let evicted = self.shell_cache.write().put(gid, variant, budget);
        note_shell_cache_evictions(evicted.len());
        drop(evicted);
    }

    /// Shared core of the effective-variant entries. The closure
    /// runs exactly once, on the first successfully obtained
    /// variant; a failed shell load returns the error without
    /// invoking it, leaving the caller's closure available for the
    /// isolating fallback in [`Self::with_effective_variant`].
    fn effective_variant_inner<R>(
        &self,
        gid: usize,
        f: &mut dyn FnMut(&CsrVariant) -> R,
    ) -> StorageResult<R> {
        let shell = self
            .shards
            .get(&gid)
            .and_then(|shard| shard.shell.clone())
            .filter(|shell| !shell.frozen);
        let Some(shell) = shell else {
            let shard = self.shards.get(&gid).ok_or_else(|| {
                StorageError::deserialize_error(format!("group {gid} missing on effective read"))
            })?;
            return Ok(f(&shard.variant));
        };
        loop {
            {
                let cache = self.shell_cache.read();
                if cache.is_recent(gid) {
                    if let Some((variant, _)) = cache.entries.get(&gid) {
                        SHELL_CACHE_READ_HITS.fetch_add(1, Ordering::Relaxed);
                        return Ok(f(variant));
                    }
                }
            }
            if self.shell_cache_write_touch(gid) {
                let cache = self.shell_cache.read();
                if let Some((variant, _)) = cache.entries.get(&gid) {
                    SHELL_CACHE_READ_HITS.fetch_add(1, Ordering::Relaxed);
                    return Ok(f(variant));
                }
                // Evicted between touch and read by a concurrent
                // insert; reload below instead of serving a miss.
                continue;
            }
            SHELL_CACHE_READ_MISSES.fetch_add(1, Ordering::Relaxed);
            let loaded = match self.load_shell_variant(&shell) {
                Ok(loaded) => loaded,
                Err(error) => {
                    SHELL_LOAD_FAILURES.fetch_add(1, Ordering::Relaxed);
                    log::error!(
                        "mutable group shell load failed for group {gid} at {}: {error}",
                        shell.base_path.display()
                    );
                    return Err(error);
                }
            };
            self.shell_cache_put(gid, loaded);
        }
    }

    /// Fallible form of [`Self::with_effective_variant`]: a corrupt
    /// mutable shell base returns the load error (counted as an
    /// isolated shell-load failure) instead of panicking the reading
    /// process. Point-lookup entries propagate this error; the
    /// infallible trait read paths keep the isolating wrapper.
    pub(crate) fn try_with_effective_variant<R>(
        &self,
        gid: usize,
        f: impl FnOnce(&CsrVariant) -> R,
    ) -> StorageResult<R> {
        let mut f = Some(f);
        self.effective_variant_inner(gid, &mut |variant| {
            (f.take().expect("effective closure runs once"))(variant)
        })
    }

    pub(crate) fn with_effective_variant<R>(
        &self,
        gid: usize,
        f: impl FnOnce(&CsrVariant) -> R,
    ) -> R {
        let mut f = Some(f);
        match self.effective_variant_inner(gid, &mut |variant| {
            (f.take().expect("effective closure runs once"))(variant)
        }) {
            Ok(result) => result,
            Err(error) => {
                // Isolate the corrupt group instead of panicking:
                // the failure is counted and logged by the core, and
                // this read serves the group as empty through the
                // still-unconsumed closure. The group's persisted
                // base stays untouched for offline repair;
                // point-lookup entries use the fallible form to
                // surface the error instead.
                log::error!("isolating corrupt shell group read: {error}");
                let empty = CsrVariant::Frozen(Box::new(super::super::ImmutableCsr::new()));
                (f.take().expect("effective closure runs once"))(&empty)
            }
        }
    }

    fn shell_cache_write_touch(&self, gid: usize) -> bool {
        self.shell_cache.write().touch(gid)
    }

    /// Decode a mutable shell's base plus append delta into a fresh
    /// variant, timing the decode for the sparse shell counters.
    fn load_shell_variant(&self, shell: &GroupShell) -> StorageResult<CsrVariant> {
        SHELL_DECODE_CALLS.fetch_add(1, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let result = self.load_shell_variant_inner(shell);
        SHELL_DECODE_TOTAL_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        result
    }

    /// Decode core of [`Self::load_shell_variant`]. The append replay
    /// mirrors [`super::append_log::CsrShardSet::replay_group_append_log`]
    /// on a standalone variant.
    fn load_shell_variant_inner(&self, shell: &GroupShell) -> StorageResult<CsrVariant> {
        let mut variant = self.fresh_variant()?;
        let base_path = resolve_shell_file(&shell.base_path);
        crate::edge::edge_table::persistence::load_csr(
            &base_path,
            &mut variant,
            shell.expected_section,
        )?;
        let append_path = resolve_shell_file(&shell.append_path);
        if append_path.exists() {
            let (raw, _) =
                crate::edge::edge_table::persistence::read_pages_from_file(&append_path)?;
            let carried = unwrap_append_payload(&raw, shell.append_section)?;
            let (inserts, deletes) =
                super::append_log::decode_append_ops(&carried, &shell.manifest)?;
            if matches!(variant, CsrVariant::Frozen(_)) {
                return Err(StorageError::deserialize_error(format!(
                    "append sidecar for frozen group base {}",
                    shell.base_path.display()
                )));
            }
            for insert in inserts {
                variant
                    .insert_edge(
                        insert.local,
                        linkrs_core::types::VertexId::edge_endpoint_key(
                            insert.nbr.endpoint,
                            insert.nbr.rank,
                        ),
                        insert.nbr.edge_id,
                        Timestamp::MAX,
                    )
                    .map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "append log insert replay failed for {}: {}",
                            shell.base_path.display(),
                            e
                        ))
                    })?;
            }
            for delete in deletes {
                variant
                    .delete_edge(delete.local, delete.edge_id, delete.delete_ts)
                    .map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "append log delete replay failed for {}: {}",
                            shell.base_path.display(),
                            e
                        ))
                    })?;
            }
        }
        Ok(variant)
    }

    /// Materialize one shell into its heap variant, dropping the
    /// locator. Frozen shells rebuild the heap form from the mapped
    /// snapshot dump (identical layout to the authoritative base).
    /// Returns whether a shell was materialized.
    pub fn materialize_group(&mut self, gid: usize) -> StorageResult<bool> {
        let Some(shell) = self.shards.get(&gid).and_then(|shard| shard.shell.clone()) else {
            return Ok(false);
        };
        if shell.frozen {
            let shard = self.shards.get_mut(&gid).expect("shell group exists");
            let mapped = shard.mapped.clone().ok_or_else(|| {
                StorageError::deserialize_error(format!(
                    "frozen shell group {} has no mapped snapshot",
                    gid
                ))
            })?;
            // The mapped dump is the untagged frozen payload layout, so
            // it loads straight into an ImmutableCsr (the tagged variant
            // payload load would misread the row count as a tag).
            let payload = mapped.dump();
            let mut csr = super::super::ImmutableCsr::new();
            csr.load(&payload)?;
            shard.variant = CsrVariant::Frozen(Box::new(csr));
            shard.shell = None;
            shard.mapped = None;
        } else {
            MATERIALIZE_CALLS.fetch_add(1, Ordering::Relaxed);
            if crate::edge::edge_table::core::spill::is_spill_file_name(
                shell
                    .base_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            ) {
                crate::edge::edge_table::core::spill::note_spill_rematerialization();
            }
            // A probing read may have just decoded this exact group
            // into the shell cache; consume that decode instead of
            // reading the base a second time for the write.
            let cached = self.shell_cache.write().take(gid);
            let variant = match cached {
                Some(variant) => {
                    MATERIALIZE_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                    variant
                }
                None => self.load_shell_variant(&shell)?,
            };
            let shard = self.shards.get_mut(&gid).expect("shell group exists");
            shard.variant = variant;
            shard.shell = None;
            // The mapping described the persisted base; the heap now
            // owns the group, so reads must not keep serving it.
            shard.mapped = None;
        }
        self.shell_cache_remove(gid);
        let shard = self.shards.get_mut(&gid).expect("shell group exists");
        let dead = shard
            .variant
            .iter_all()
            .filter(|(_, nbr)| nbr.edge_id != INVALID_EDGE_ID && nbr.delete_ts != Timestamp::MAX)
            .count();
        shard.dead_entries = dead;
        shard.reclaim_hint = dead > 0;
        Ok(true)
    }

    /// Best-effort materialize for infallible write entries: true when
    /// the group is heap-ready (no shell, or materialized), false when
    /// the load failed and the caller must refuse the write untouched.
    pub(crate) fn materialize_best_effort(&mut self, gid: usize) -> bool {
        if !self.group_is_shell(gid) {
            return true;
        }
        match self.materialize_group(gid) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("group {} shell materialize failed: {}", gid, e);
                false
            }
        }
    }

    /// Materialize every shell (offline rebuild paths: remap, record
    /// migration). One group at a time through the heap variant, so the
    /// peak is the largest single group plus the rebuilt structures the
    /// caller already holds.
    pub fn materialize_all_shells(&mut self) -> StorageResult<()> {
        let gids: Vec<usize> = self
            .shards
            .iter()
            .filter_map(|(gid, shard)| shard.shell.is_some().then_some(*gid))
            .collect();
        for gid in gids {
            self.materialize_group(gid)?;
        }
        Ok(())
    }

    /// Install a frozen shell: empty frozen placeholder plus the mapped
    /// snapshot as the read source. The placeholder keeps form checks
    /// (frozen gates, read-only dispatch) truthful while the mapping
    /// carries every row.
    pub fn install_frozen_shell(
        &mut self,
        gid: usize,
        mapped: super::super::MappedFrozen,
        shell: GroupShell,
    ) -> StorageResult<()> {
        let shard = self.shards.get_mut(&gid).ok_or_else(|| {
            StorageError::deserialize_error(format!("group {} missing on shell install", gid))
        })?;
        shard.variant = CsrVariant::Frozen(Box::new(super::super::ImmutableCsr::new()));
        shard.mapped = Some(mapped);
        shard.shell = Some(shell);
        Ok(())
    }

    /// Install a mutable shell: the fresh heap variant stays as the
    /// placeholder and the locator carries the persisted form.
    pub fn install_mutable_shell(&mut self, gid: usize, shell: GroupShell) -> StorageResult<()> {
        let shard = self.shards.get_mut(&gid).ok_or_else(|| {
            StorageError::deserialize_error(format!("group {} missing on shell install", gid))
        })?;
        shard.shell = Some(shell);
        Ok(())
    }

    /// Attach a validated mapped snapshot as the read source of an
    /// installed shell. The shell locator stays installed, so writes
    /// still materialize through the base (dropping the mapping) and
    /// reads without a mapping fall back to the decoded cache. The
    /// caller guarantees the mapping describes the shell's base with
    /// no pending append delta.
    pub fn attach_shell_mapped(
        &mut self,
        gid: usize,
        mapped: super::super::MappedFrozen,
    ) -> StorageResult<()> {
        let shard = self.shards.get_mut(&gid).ok_or_else(|| {
            StorageError::deserialize_error(format!("group {} missing on mapped attach", gid))
        })?;
        if shard.shell.is_none() {
            return Err(StorageError::deserialize_error(format!(
                "group {} has no shell to attach a mapping to",
                gid
            )));
        }
        shard.mapped = Some(mapped);
        Ok(())
    }

    /// Drop one group's shell and mapped cache, leaving an empty heap
    /// group. Used when checkpoint companions prove the group torn:
    /// persisted residuals are removed by the caller, and the group
    /// restarts empty and writable.
    pub fn clear_group_to_empty(&mut self, gid: usize) {
        self.shell_cache_remove(gid);
        if let Some(shard) = self.shards.get_mut(&gid) {
            shard.shell = None;
            shard.mapped = None;
            shard.variant.clear();
            shard.dead_entries = 0;
            shard.reclaim_hint = false;
        }
    }

    /// Release one heap group's decoded variant into a mutable shell
    /// at its just-written base file. Checkpoint flush calls this after
    /// the base payload is durable and the append log cleared, so the
    /// locator alone carries the group and the next touch reloads it
    /// through the ordinary shell paths. Dead-entry accounting resets
    /// here and is recomputed on materialization.
    pub fn demote_group_to_shell(
        &mut self,
        gid: usize,
        mut shell: GroupShell,
    ) -> StorageResult<()> {
        // Flush demotes happen against the checkpoint temp directory
        // before publication rename; store the published path so the
        // locator stays valid after the rename lands.
        shell.base_path = published_form(&shell.base_path);
        shell.append_path = published_form(&shell.append_path);
        self.shell_cache_remove(gid);
        let fresh = self.fresh_variant()?;
        let shard = self.shards.get_mut(&gid).ok_or_else(|| {
            StorageError::deserialize_error(format!("group {} missing on shell demote", gid))
        })?;
        shard.variant = fresh;
        shard.mapped = None;
        shard.shell = Some(shell);
        shard.dead_entries = 0;
        shard.reclaim_hint = false;
        Ok(())
    }

    /// Re-point a clean shell at the current checkpoint directory after
    /// a flush skipped rewriting it (the file now lives under the new
    /// directory through the generation link farm).
    pub fn refresh_shell_locator(&mut self, gid: usize, base_path: PathBuf, append_path: PathBuf) {
        if let Some(shard) = self.shards.get_mut(&gid) {
            if let Some(shell) = &mut shard.shell {
                shell.base_path = base_path;
                shell.append_path = append_path;
            }
        }
    }
}

/// Published form of a checkpoint-relative path: a `checkpoint_N.tmp`
/// component loses its suffix (content lands at `checkpoint_N` when
/// the checkpoint publishes). Other components pass through.
fn published_form(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.starts_with("checkpoint_") && s.ends_with(".tmp") {
            out.push(s.trim_end_matches(".tmp").to_string());
        } else {
            out.push(comp.as_os_str());
        }
    }
    out
}

/// Temp form of a published checkpoint path (inverse of
/// [`published_form`]), for resolving locators stored before the
/// publication rename lands.
fn tmp_form(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.starts_with("checkpoint_") && !s.ends_with(".tmp") {
            out.push(format!("{s}.tmp"));
        } else {
            out.push(comp.as_os_str());
        }
    }
    out
}

/// First existing candidate among the stored path, its published form
/// and its temp form; the stored path itself when none exists (so the
/// caller surfaces the original error).
fn resolve_shell_file(path: &PathBuf) -> PathBuf {
    for cand in [path.clone(), published_form(path), tmp_form(path)] {
        if cand.exists() {
            return cand;
        }
    }
    path.clone()
}

/// Unwrap one append-sidecar page payload: section header, length prefix
/// and trailing-byte checks, returning the append-op bytes. Mirrors the
/// checkpoint-layer unwrap used on the heap load path.
fn unwrap_append_payload(raw: &[u8], expected_section: u32) -> StorageResult<Vec<u8>> {
    let mut cursor = raw;
    let mut header_buf = [0u8; crate::persistence::HEADER_SIZE];
    cursor.read_exact(&mut header_buf)?;
    {
        let mut slice = &header_buf[..];
        let sid = crate::persistence::read_header(&mut slice)?;
        if sid != expected_section {
            return Err(StorageError::deserialize_error(format!(
                "unexpected section id in append sidecar: expected {:#06x}, got {:#06x}",
                expected_section, sid
            )));
        }
    }
    let mut len_bytes = [0u8; 8];
    cursor.read_exact(&mut len_bytes)?;
    let len = u64::from_le_bytes(len_bytes) as usize;
    let mut data = vec![0u8; len];
    cursor.read_exact(&mut data)?;
    if !cursor.is_empty() {
        return Err(StorageError::deserialize_error(
            "unexpected trailing data in append sidecar".to_string(),
        ));
    }
    Ok(data)
}
