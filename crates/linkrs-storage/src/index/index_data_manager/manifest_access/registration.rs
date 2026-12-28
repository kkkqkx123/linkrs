use crate::index::manifest::{IndexManifest, IndexShard, ManifestCatalog, ManifestHandle};
use crate::index::shard_runtime::{GenerationRuntime, IndexMaps, IndexRuntime};
use crate::index::types::IndexIdentity;
use linkrs_core::types::{Index, IndexGeneration};
use linkrs_core::{StorageError, StorageResult};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::super::remove_dir_if_empty;
use super::super::IndexDataManagerImpl;

impl IndexDataManagerImpl {
    pub fn register_native_index(&self, space_id: u64, index: &Index) -> StorageResult<()> {
        if index.space_id != space_id {
            return Err(StorageError::invalid_operation(format!(
                "Index {} belongs to space {}, not space {}",
                index.name, index.space_id, space_id
            )));
        }
        let index_id = index.id;
        let identity = IndexIdentity { space_id, index_id };
        self.index_aliases
            .write()
            .insert((space_id, index.name.clone()), index_id);
        self.index_types
            .write()
            .insert(identity, index.index_type.clone());
        self.index_definitions
            .write()
            .insert(identity, index.clone());
        let mut catalogs = self.manifest_catalogs.write();
        let catalog_already_loaded = catalogs.contains_key(&identity);
        if let std::collections::hash_map::Entry::Vacant(e) = catalogs.entry(identity) {
            let manifest = IndexManifest::new(
                space_id,
                index_id,
                IndexGeneration::new(1),
                vec![IndexShard {
                    shard_id: 0,
                    lower: None,
                    upper: None,
                    checkpoint_file: self.initial_checkpoint_path(space_id, index_id),
                    checksum: None,
                }],
            )?;
            e.insert(Arc::new(ManifestCatalog::new(manifest)?));
        }
        drop(catalogs);
        let catalog = self
            .manifest_catalog(space_id, index_id)
            .ok_or_else(|| StorageError::not_found(format!("Index {index_id} has no manifest")))?;
        let manifest = catalog.acquire().manifest().clone();
        // A catalog restored from a persisted manifest must reference a
        // complete shard bundle. Failing closed here prevents the
        // historical silent-empty-index open when generation files were
        // reclaimed under a checkpoint that still referenced them.
        if catalog_already_loaded && catalog.is_persisted() && !manifest_bundle_complete(&manifest)
        {
            return Err(StorageError::db_error(format!(
                "Persisted index {} bundle is incomplete (space {})",
                index_id, space_id
            )));
        }
        let runtime_absent = !self.runtimes.read().contains_key(&identity);
        let loaded_from_disk =
            catalog_already_loaded && manifest.shards.iter().any(|s| s.checkpoint_file.is_dir());
        if runtime_absent {
            // When the catalog was restored from disk, its manifest points to real
            // shard checkpoint files. Load the runtime from disk so that shard data
            // is actually available, instead of creating an empty generation that
            // satisfies the `restore_active_generation` check without any data.
            // Persisted catalogs propagate load failures; only a fresh
            // in-memory catalog may fall back to an empty runtime.
            let runtime = if loaded_from_disk {
                let pool_cap = self.pool_capacity.load(Ordering::Relaxed);
                match IndexRuntime::load_with_pool_capacity(&manifest, pool_cap) {
                    Ok(runtime) => Arc::new(runtime),
                    Err(error) if catalog.is_persisted() => return Err(error),
                    Err(_) => Arc::new(IndexRuntime::new(&manifest)),
                }
            } else {
                Arc::new(IndexRuntime::new(&manifest))
            };
            if loaded_from_disk {
                self.add_runtime_counts(&runtime);
            }
            self.runtimes.write().insert(identity, runtime);
        }
        self.restore_active_generation(identity)?;
        self.sync_memory_usage();
        Ok(())
    }

    pub(crate) fn restore_active_generation(&self, identity: IndexIdentity) -> StorageResult<()> {
        let catalog = self
            .manifest_catalog(identity.space_id, identity.index_id)
            .ok_or_else(|| {
                StorageError::not_found(format!("Index {} has no manifest", identity.index_id))
            })?;
        let handle = catalog.acquire();
        if catalog.is_persisted() && !manifest_bundle_complete(handle.manifest()) {
            return Err(StorageError::db_error(format!(
                "Persisted index {} bundle is incomplete (space {})",
                identity.index_id, identity.space_id
            )));
        }
        let generation = handle.manifest().generation;
        if self.restored_generations.read().get(&identity) == Some(&generation) {
            return Ok(());
        }
        // If the existing runtime already has this generation installed
        // (e.g. via publish_native_index during rebuild), don't overwrite
        // it by loading from the manifest's checkpoint file, which may be
        // empty in in-memory mode.
        if let Some(runtime) = self.runtimes.read().get(&identity) {
            let has_gen = runtime.generation(generation).is_some();
            if has_gen {
                self.restored_generations
                    .write()
                    .insert(identity, generation);
                return Ok(());
            }
        }
        let pool_cap = self.pool_capacity.load(Ordering::Relaxed);
        let runtime = IndexRuntime::load_with_pool_capacity(handle.manifest(), pool_cap)?;
        self.runtimes.write().insert(identity, Arc::new(runtime));
        self.restored_generations
            .write()
            .insert(identity, generation);
        Ok(())
    }

    pub fn unregister_native_index(&self, space_id: u64, index_name: &str) {
        if let Some(index_id) = self
            .index_aliases
            .write()
            .remove(&(space_id, index_name.to_string()))
        {
            let identity = IndexIdentity { space_id, index_id };
            self.manifest_catalogs.write().remove(&identity);
            self.runtimes.write().remove(&identity);
            self.index_types.write().remove(&identity);
            self.index_definitions.write().remove(&identity);
            self.restored_generations.write().remove(&identity);
            self.barrier_registry
                .write()
                .remove(&(identity.space_id, identity.index_id));
        }
    }

    /// Physically remove checkpoint directories of a dropped index.
    ///
    /// Tombstone `clear_index` alone leaves generation files behind for MVCC
    /// readers; once the index is unregistered no reader can pin them, so the
    /// directories under `{index_root}/{space_id}/{index_id}` plus the crash
    /// recovery marker `generation_build_state/{space_id}/{name}_*` are safe
    /// to delete. Best effort: missing root or already removed paths are ignored.
    pub fn remove_index_checkpoint_dirs(&self, space_id: u64, index_name: &str) {
        let index_id = self.index_alias(space_id, index_name);
        if let Some(index_id) = index_id {
            self.remove_checkpoint_dirs_by_id(space_id, index_id);
            return;
        }
        let candidates: Vec<u64> = self
            .index_definitions
            .read()
            .keys()
            .filter(|identity| identity.space_id == space_id)
            .map(|identity| identity.index_id)
            .collect();
        for candidate in candidates {
            self.remove_checkpoint_dirs_by_id(space_id, candidate);
        }
        if let Some(root) = self.index_root.as_ref() {
            let space_dir = root.join(format!("{space_id}"));
            remove_dir_if_empty(&space_dir);
        }
        self.remove_generation_build_markers(space_id, Some(index_name));
    }

    /// Remove checkpoint directories by resolved numeric index id.
    pub fn remove_checkpoint_dirs_by_id(&self, space_id: u64, index_id: u64) {
        if let Some(root) = self.index_root.as_ref() {
            let index_dir = root.join(format!("{space_id}/{index_id}"));
            if index_dir.exists() {
                if let Err(error) = std::fs::remove_dir_all(&index_dir) {
                    log::warn!(
                        "Failed to remove checkpoint dir {} for dropped index: {error}",
                        index_dir.display()
                    );
                }
            }
            remove_dir_if_empty(&root.join(format!("{space_id}")));
        }
        self.remove_generation_build_markers(space_id, None);
    }

    fn remove_generation_build_markers(&self, space_id: u64, index_name: Option<&str>) {
        if let Some(root) = self.index_root.as_ref() {
            let state_dir = root
                .join("generation_build_state")
                .join(format!("{space_id}"));
            if !state_dir.exists() {
                return;
            }
            let entries = std::fs::read_dir(&state_dir);
            let Ok(entries) = entries else {
                return;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let matched = match index_name {
                    Some(wanted) => name.starts_with(&format!("{wanted}_generation_build")),
                    None => name.ends_with("_generation_build.json"),
                };
                if matched {
                    if let Err(error) = std::fs::remove_file(entry.path()) {
                        log::warn!(
                            "Failed to remove generation build marker {}: {error}",
                            entry.path().display()
                        );
                    }
                }
            }
            remove_dir_if_empty(&state_dir);
        }
    }

    pub fn manifest_catalog(&self, space_id: u64, index_id: u64) -> Option<Arc<ManifestCatalog>> {
        self.manifest_catalogs
            .read()
            .get(&IndexIdentity { space_id, index_id })
            .cloned()
    }

    pub fn index_alias(&self, space_id: u64, index_name: &str) -> Option<u64> {
        self.index_aliases
            .read()
            .get(&(space_id, index_name.to_string()))
            .copied()
    }

    pub(crate) fn runtime(&self, space_id: u64, index_id: u64) -> StorageResult<Arc<IndexRuntime>> {
        self.runtimes
            .read()
            .get(&IndexIdentity { space_id, index_id })
            .cloned()
            .ok_or_else(|| StorageError::not_found(format!("Index {index_id} has no runtime")))
    }

    pub(crate) fn active_generation(
        &self,
        space_id: u64,
        index_id: u64,
    ) -> StorageResult<(ManifestHandle, Arc<IndexRuntime>, Arc<GenerationRuntime>)> {
        let catalog = self
            .manifest_catalog(space_id, index_id)
            .ok_or_else(|| StorageError::not_found(format!("Index {index_id} has no manifest")))?;
        let handle = catalog.acquire();
        let runtime = self.runtime(space_id, index_id)?;
        let generation = runtime
            .generation(handle.manifest().generation)
            .ok_or_else(|| {
                StorageError::not_found(format!(
                    "Index {index_id} has no active runtime generation"
                ))
            })?;
        Ok((handle, runtime, generation))
    }

    pub(crate) fn active_index_data(
        &self,
        space_id: u64,
        index_id: u64,
    ) -> StorageResult<IndexMaps> {
        let (_handle, _runtime, generation) = self.active_generation(space_id, index_id)?;
        let mut forward = BTreeMap::new();
        let mut reverse = BTreeMap::new();
        for shard in generation.shards() {
            let (shard_forward, shard_reverse) = shard.snapshot();
            forward.extend(shard_forward);
            reverse.extend(shard_reverse);
        }
        Ok((forward, reverse))
    }
}

/// Whether every shard of `manifest` carries a complete bundle on disk.
pub(crate) fn manifest_bundle_complete(manifest: &IndexManifest) -> bool {
    !manifest.shards.is_empty()
        && manifest.shards.iter().all(|shard| {
            crate::index::shard_runtime::shard::shard_bundle_complete(&shard.checkpoint_file)
        })
}

/// Directory holding one generation: shard directories live directly
/// under it (`generation-{n}/shard-{id}`), while rebuild layouts use the
/// generation directory itself as the single shard checkpoint.
pub(crate) fn generation_dir_of(shard_path: &std::path::Path) -> std::path::PathBuf {
    let is_shard_dir = shard_path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("shard-"));
    if is_shard_dir {
        shard_path
            .parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| shard_path.to_path_buf())
    } else {
        shard_path.to_path_buf()
    }
}

fn canonical_generation_relative(manifest: &IndexManifest) -> std::path::PathBuf {
    std::path::PathBuf::from(format!(
        "{}/{}/generation-{}",
        manifest.space_id,
        manifest.index_id,
        manifest.generation.get()
    ))
}

/// Relative generation path of a manifest resolved under `source_root`
/// (falling back to the live root for legacy absolute references).
pub(crate) fn relative_generation_path(
    manifest: &IndexManifest,
    source_root: Option<&std::path::Path>,
    live_root: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let first = &manifest.shards[0].checkpoint_file;
    let generation_dir = generation_dir_of(first);
    for root in [source_root, live_root].into_iter().flatten() {
        if let Ok(relative) = generation_dir.strip_prefix(root) {
            return relative.to_path_buf();
        }
    }
    canonical_generation_relative(manifest)
}

/// Relative shard path given its generation-relative location.
pub(crate) fn relative_shard_path(
    shard_path: &std::path::Path,
    generation_dir: &std::path::Path,
    relative_generation: &std::path::Path,
) -> std::path::PathBuf {
    if shard_path == generation_dir {
        relative_generation.to_path_buf()
    } else if let Some(name) = shard_path.file_name() {
        relative_generation.join(name)
    } else {
        relative_generation.to_path_buf()
    }
}

impl IndexDataManagerImpl {
    /// Next generation number for `identity`, never reusing a number
    /// whose directory exists under the live index root. The floor is
    /// seeded once from the catalog, the on-disk generation directories,
    /// the persisted manifest and any in-flight build state, then
    /// increases monotonically.
    pub(crate) fn allocate_generation(&self, identity: IndexIdentity) -> IndexGeneration {
        let catalog_gen = self
            .manifest_catalog(identity.space_id, identity.index_id)
            .map(|catalog| catalog.acquire().manifest().generation.get())
            .unwrap_or(0);
        let mut floors = self.generation_floors.lock();
        let floor = floors
            .entry(identity)
            .or_insert_with(|| self.scan_generation_floor(identity, catalog_gen));
        let next = (*floor).max(catalog_gen.saturating_add(1));
        *floor = next.saturating_add(1);
        IndexGeneration::new(next)
    }

    fn scan_generation_floor(&self, identity: IndexIdentity, catalog_gen: u64) -> u64 {
        let mut max_seen = catalog_gen;
        if let Some(root) = self.index_root.as_ref() {
            let index_dir = root.join(format!("{}/{}", identity.space_id, identity.index_id));
            if let Ok(entries) = std::fs::read_dir(&index_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(rest) = name.strip_prefix("generation-") {
                        let digits: String =
                            rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                        if let Ok(parsed) = digits.parse::<u64>() {
                            max_seen = max_seen.max(parsed);
                        }
                    }
                }
            }
            let candidate = index_dir.join("manifest.bin");
            if candidate.is_file() {
                if let Ok(manifest) = IndexManifest::load_with_root(&candidate, root) {
                    max_seen = max_seen.max(manifest.generation.get());
                }
            }
            if let Ok(Some(state)) = self.load_build_state(&index_dir) {
                max_seen = max_seen.max(state.generation.get());
            }
        }
        max_seen.saturating_add(1)
    }

    /// Insert a catalog restored from disk, dropping any runtime or
    /// restored-generation state built from an older catalog view, and
    /// remembering the checkpoint source root when applicable.
    pub(crate) fn insert_loaded_catalog(
        &self,
        manifest: IndexManifest,
        checkpoint_root: Option<std::path::PathBuf>,
    ) -> StorageResult<()> {
        let identity = IndexIdentity {
            space_id: manifest.space_id,
            index_id: manifest.index_id,
        };
        let catalog = Arc::new(ManifestCatalog::new_persisted(manifest)?);
        self.manifest_catalogs.write().insert(identity, catalog);
        self.runtimes.write().remove(&identity);
        self.restored_generations.write().remove(&identity);
        match checkpoint_root {
            Some(root) => {
                self.checkpoint_catalogs.write().insert(identity, root);
            }
            None => {
                self.checkpoint_catalogs.write().remove(&identity);
            }
        }
        self.generation_floors.lock().remove(&identity);
        Ok(())
    }

    /// Adopt every catalog loaded from a checkpoint tree into the live
    /// index root: reuse the canonical live generation directory when
    /// its bundle is already complete, otherwise export the checkpoint
    /// bundle into a temporary sibling directory and rename it into
    /// place. Checkpoint trees are only read, never written. Returns
    /// the number of adopted indexes.
    pub(crate) fn adopt_checkpoint_generations(&self) -> StorageResult<usize> {
        let pending: Vec<(IndexIdentity, std::path::PathBuf)> = self
            .checkpoint_catalogs
            .read()
            .iter()
            .map(|(identity, root)| (*identity, root.clone()))
            .collect();
        if pending.is_empty() {
            return Ok(0);
        }
        let Some(live_root) = self.index_root.clone() else {
            return Err(StorageError::invalid_operation(
                "Adopting checkpoint index bundles requires a persistent index root",
            ));
        };
        let mut adopted = 0;
        for (identity, source_root) in pending {
            let Some(catalog) = self.manifest_catalog(identity.space_id, identity.index_id) else {
                self.checkpoint_catalogs.write().remove(&identity);
                continue;
            };
            let source_manifest = catalog.acquire().manifest().clone();
            // Incomplete source bundle: fail before touching the live
            // target so a corrupt checkpoint cannot destroy live data.
            if !manifest_bundle_complete(&source_manifest) {
                return Err(StorageError::db_error(format!(
                    "Checkpoint index bundle for {} (space {}) is incomplete",
                    identity.index_id, identity.space_id
                )));
            }
            let relative_generation =
                relative_generation_path(&source_manifest, Some(&source_root), Some(&live_root));
            let source_generation_dir =
                generation_dir_of(&source_manifest.shards[0].checkpoint_file);
            let target_generation_dir = live_root.join(&relative_generation);
            let mut live_manifest = source_manifest.clone();
            for shard in &mut live_manifest.shards {
                let relative = relative_shard_path(
                    &shard.checkpoint_file.clone(),
                    &source_generation_dir,
                    &relative_generation,
                );
                shard.checkpoint_file = live_root.join(relative);
                shard.checksum = None;
            }
            if target_generation_dir != source_generation_dir
                && !manifest_bundle_complete(&live_manifest)
            {
                let temp_dir = adoption_temp_path(&target_generation_dir);
                if temp_dir.exists() {
                    std::fs::remove_dir_all(&temp_dir)?;
                }
                if let Some(parent) = temp_dir.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::engine::persistence_coordinator::fs_util::clone_tree(
                    &source_generation_dir,
                    &temp_dir,
                    false,
                )?;
                if target_generation_dir.exists() {
                    std::fs::remove_dir_all(&target_generation_dir)?;
                }
                std::fs::rename(&temp_dir, &target_generation_dir)?;
                if let Some(parent) = target_generation_dir.parent() {
                    crate::engine::persistence_coordinator::fs_util::sync_directory(parent)?;
                }
            }
            self.manifest_catalogs.write().insert(
                identity,
                Arc::new(ManifestCatalog::new_persisted(live_manifest)?),
            );
            self.runtimes.write().remove(&identity);
            self.restored_generations.write().remove(&identity);
            self.checkpoint_catalogs.write().remove(&identity);
            adopted += 1;
        }
        Ok(adopted)
    }

    /// Run split crash recovery over every per-index directory under
    /// the live root. Checkpoint adoption writes into this root, so
    /// recovery must happen before adoption regardless of whether the
    /// startup path also loads the live root directly.
    pub(crate) fn resolve_live_split_crash_recovery(&self) -> StorageResult<()> {
        let Some(root) = self.index_root.clone() else {
            return Ok(());
        };
        if !root.is_dir() {
            return Ok(());
        }
        for space_entry in std::fs::read_dir(&root)? {
            let space_path = space_entry?.path();
            if !space_path.is_dir() {
                continue;
            }
            for index_entry in std::fs::read_dir(&space_path)? {
                let index_path = index_entry?.path();
                if index_path.is_dir() {
                    self.resolve_split_crash_recovery(&index_path)?;
                }
            }
        }
        Ok(())
    }

    /// Record the roots scanned for legacy checkpoint pins: the
    /// checkpoint root (holding `manifests/`) first, then the snapshot
    /// root.
    pub fn set_checkpoint_pin_roots(
        &self,
        checkpoint_root: std::path::PathBuf,
        snapshot_root: std::path::PathBuf,
    ) {
        *self.checkpoint_pin_roots.write() = vec![checkpoint_root, snapshot_root];
    }

    pub(crate) fn is_legacy_pinned(
        &self,
        space_id: u64,
        index_id: u64,
        generation: IndexGeneration,
    ) -> bool {
        self.legacy_checkpoint_pins
            .read()
            .contains(&(space_id, index_id, generation))
    }

    /// Refresh the legacy pin set from surviving combined manifests and
    /// snapshot trees. A generation is pinned when any surviving
    /// checkpoint references it through a native manifest whose shard
    /// paths are stored absolute (pre-bundle format); relative stored
    /// paths mean the checkpoint carries its own bundle and needs no pin.
    pub(crate) fn refresh_legacy_checkpoint_pins(&self) {
        let roots = self.checkpoint_pin_roots.read().clone();
        if roots.is_empty() {
            return;
        }
        let mut pins: std::collections::HashSet<(u64, u64, IndexGeneration)> =
            std::collections::HashSet::new();
        if let Some(checkpoint_root) = roots.first() {
            let manifests_dir = checkpoint_root.join("manifests");
            if let Ok(entries) = std::fs::read_dir(&manifests_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("postcard") {
                        continue;
                    }
                    let Ok(bytes) = std::fs::read(&path) else {
                        continue;
                    };
                    let Ok(mut manifest) = postcard::from_bytes::<
                        linkrs_sync::checkpoint_manifest::CheckpointManifest,
                    >(&bytes) else {
                        continue;
                    };
                    if manifest.verify_checksum().unwrap_or(false) {
                        manifest.resolve_paths(checkpoint_root);
                        for reference in &manifest.index_manifests {
                            classify_native_manifest_for_pin(&reference.path, &mut pins);
                        }
                    }
                }
            }
        }
        if let Some(snapshot_root) = roots.get(1) {
            if let Ok(entries) = std::fs::read_dir(snapshot_root) {
                for entry in entries.flatten() {
                    let snapshot_dir = entry.path();
                    if !snapshot_dir.is_dir() {
                        continue;
                    }
                    let native_dir = snapshot_dir.join("data/indexes/native_index_manifests");
                    if let Ok(files) = std::fs::read_dir(&native_dir) {
                        for file in files.flatten() {
                            classify_native_manifest_for_pin(&file.path(), &mut pins);
                        }
                    }
                }
            }
        }
        *self.legacy_checkpoint_pins.write() = pins;
    }
}

fn classify_native_manifest_for_pin(
    path: &std::path::Path,
    pins: &mut std::collections::HashSet<(u64, u64, IndexGeneration)>,
) {
    if path.extension().and_then(|ext| ext.to_str()) != Some("bin") {
        return;
    }
    if let Ok(manifest) = IndexManifest::load_unresolved(path) {
        if manifest
            .shards
            .iter()
            .any(|shard| shard.checkpoint_file.is_absolute())
        {
            pins.insert((manifest.space_id, manifest.index_id, manifest.generation));
        }
    }
}

fn adoption_temp_path(target_generation_dir: &std::path::Path) -> std::path::PathBuf {
    let name = target_generation_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "generation-adopting".to_string());
    target_generation_dir.with_file_name(format!("{name}.adopting"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::manifest::IndexShard;
    use linkrs_core::types::IndexGeneration;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn manifest_at(root: &std::path::Path, generation: u64) -> IndexManifest {
        IndexManifest::new(
            1,
            2,
            IndexGeneration::new(generation),
            vec![IndexShard {
                shard_id: 0,
                lower: None,
                upper: None,
                checkpoint_file: root.join(format!("1/2/generation-{generation}/shard-0")),
                checksum: None,
            }],
        )
        .expect("manifest should be valid")
    }

    #[test]
    fn allocator_never_reuses_existing_generation_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("indexes");
        std::fs::create_dir_all(root.join("1/2/generation-9/shard-0")).expect("future gen dir");
        let manager = IndexDataManagerImpl::new_with_root(root.clone());
        manager.manifest_catalogs.write().insert(
            IndexIdentity {
                space_id: 1,
                index_id: 2,
            },
            Arc::new(ManifestCatalog::new(manifest_at(&root, 5)).expect("catalog")),
        );
        let identity = IndexIdentity {
            space_id: 1,
            index_id: 2,
        };
        assert_eq!(manager.allocate_generation(identity).get(), 10);
        assert_eq!(manager.allocate_generation(identity).get(), 11);
    }

    #[test]
    fn legacy_pins_come_from_absolute_snapshot_manifests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let snapshot_root = dir.path().join("snapshots");
        let native_dir = snapshot_root.join("snapshot_1/data/indexes/native_index_manifests");
        std::fs::create_dir_all(&native_dir).expect("native dir");
        let absolute_root = dir.path().join("elsewhere");
        manifest_at(&absolute_root, 7)
            .store(&native_dir.join("1-2.bin"))
            .expect("store legacy manifest");
        // A relative-path (bundle) manifest in another snapshot must not pin.
        let bundle_native = snapshot_root.join("snapshot_2/data/indexes/native_index_manifests");
        std::fs::create_dir_all(&bundle_native).expect("bundle native dir");
        let bundle_manifest = manifest_at(&absolute_root, 3).relativize_to(&absolute_root);
        bundle_manifest
            .store(&bundle_native.join("1-2.bin"))
            .expect("store bundle manifest");

        let manager = IndexDataManagerImpl::new_with_root(dir.path().join("indexes"));
        manager.set_checkpoint_pin_roots(dir.path().join("checkpoint"), snapshot_root);
        manager.refresh_legacy_checkpoint_pins();
        assert!(manager.is_legacy_pinned(1, 2, IndexGeneration::new(7)));
        assert!(!manager.is_legacy_pinned(1, 2, IndexGeneration::new(3)));
        assert_eq!(
            manager.legacy_checkpoint_pins.read().len(),
            1,
            "only the absolute-path generation is pinned"
        );
    }

    #[test]
    fn adoption_temp_and_generation_dir_classification() {
        let shard = PathBuf::from("/root/1/2/generation-4/shard-0");
        assert_eq!(
            generation_dir_of(&shard),
            PathBuf::from("/root/1/2/generation-4")
        );
        let rebuild_shard = PathBuf::from("/root/1/2/generation-4");
        assert_eq!(generation_dir_of(&rebuild_shard), rebuild_shard);
        assert_eq!(
            adoption_temp_path(&rebuild_shard),
            PathBuf::from("/root/1/2/generation-4.adopting")
        );
    }
}

/// Remove adoption residue (`generation-{n}.adopting` directories) left
/// by a crash mid-adoption anywhere under an indexes root.
pub(crate) fn cleanup_adoption_residue(root: &std::path::Path) {
    fn sweep(dir: &std::path::Path, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".adopting") {
                if let Err(error) = std::fs::remove_dir_all(&path) {
                    log::warn!(
                        "Failed to remove adoption residue {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
            if depth > 0 {
                sweep(&path, depth - 1);
            }
        }
    }
    sweep(root, 2);
}
