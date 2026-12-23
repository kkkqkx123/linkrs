//! Persisted group shells: groups opened from a checkpoint directory
//! without decoding their base files.
//!
//! A shell replaces the heap variant with a locator (base file, append
//! sidecar, section ids, manifest for append replay, directory record).
//! Frozen shells additionally carry the mapped snapshot as their read
//! source and an empty frozen placeholder variant. Mutable shells load
//! on first touch: writes materialize into the heap variant, reads
//! decode through the set's single-entry cache. Materialization is
//! all-or-nothing per group — a corrupt base fails the touching
//! operation instead of serving partial rows.

use std::io::Read;
use std::path::PathBuf;

use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};

use super::super::{CsrBase, CsrVariant, MutableCsrTrait, INVALID_EDGE_ID};
use super::{CsrShardSet, GroupDirEntry, TableShardManifest};
use std::sync::atomic::{AtomicU64, Ordering};

static MATERIALIZE_CALLS: AtomicU64 = AtomicU64::new(0);
static MATERIALIZE_CACHE_HITS: AtomicU64 = AtomicU64::new(0);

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
                frozen: self.group_is_shell(gid)
                    && self.group_shell_frozen(gid)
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
    pub(crate) fn with_effective_variant<R>(
        &self,
        gid: usize,
        f: impl FnOnce(&CsrVariant) -> R,
    ) -> R {
        let shell = self
            .shards
            .get(&gid)
            .and_then(|shard| shard.shell.clone())
            .filter(|shell| !shell.frozen);
        let Some(shell) = shell else {
            let shard = self.shards.get(&gid).expect("group exists on effective read");
            return f(&shard.variant);
        };
        {
            let cache = self.shell_cache.read();
            if let Some((cached_gid, variant)) = cache.as_ref() {
                if *cached_gid == gid {
                    return f(variant);
                }
            }
        }
        let loaded = self
            .load_shell_variant(&shell)
            .expect("mutable group shell load failed after open");
        *self.shell_cache.write() = Some((gid, loaded));
        let cache = self.shell_cache.read();
        f(&cache.as_ref().expect("cache just filled").1)
    }

    /// Decode a mutable shell's base plus append delta into a fresh
    /// variant. The append replay mirrors
    /// [`super::append_log::CsrShardSet::replay_group_append_log`] on a
    /// standalone variant.
    fn load_shell_variant(&self, shell: &GroupShell) -> StorageResult<CsrVariant> {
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
        let Some(shell) = self
            .shards
            .get(&gid)
            .and_then(|shard| shard.shell.clone())
        else {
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
            // A probing read may have just decoded this exact group
            // into the single-entry cache; consume that decode instead
            // of reading the base a second time for the write.
            let cached = {
                let mut cache = self.shell_cache.write();
                match cache.as_ref() {
                    Some((cached_gid, _)) if *cached_gid == gid => {
                        cache.take().map(|(_, variant)| variant)
                    }
                    _ => None,
                }
            };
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
        }
        if self
            .shell_cache
            .read()
            .as_ref()
            .is_some_and(|(cached_gid, _)| *cached_gid == gid)
        {
            *self.shell_cache.write() = None;
        }
        let shard = self.shards.get_mut(&gid).expect("shell group exists");
        let dead = shard
            .variant
            .iter_all()
            .filter(|(_, nbr)| {
                nbr.edge_id != INVALID_EDGE_ID && nbr.delete_ts != Timestamp::MAX
            })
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
    pub fn install_mutable_shell(
        &mut self,
        gid: usize,
        shell: GroupShell,
    ) -> StorageResult<()> {
        let shard = self.shards.get_mut(&gid).ok_or_else(|| {
            StorageError::deserialize_error(format!("group {} missing on shell install", gid))
        })?;
        shard.shell = Some(shell);
        Ok(())
    }

    /// Drop one group's shell and mapped cache, leaving an empty heap
    /// group. Used when checkpoint companions prove the group torn:
    /// persisted residuals are removed by the caller, and the group
    /// restarts empty and writable.
    pub fn clear_group_to_empty(&mut self, gid: usize) {
        if self
            .shell_cache
            .read()
            .as_ref()
            .is_some_and(|(cached_gid, _)| *cached_gid == gid)
        {
            *self.shell_cache.write() = None;
        }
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
        if self
            .shell_cache
            .read()
            .as_ref()
            .is_some_and(|(cached_gid, _)| *cached_gid == gid)
        {
            *self.shell_cache.write() = None;
        }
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
