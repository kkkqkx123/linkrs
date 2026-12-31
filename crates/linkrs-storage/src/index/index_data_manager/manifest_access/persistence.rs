use super::registration::{
    cleanup_adoption_residue, generation_dir_of, manifest_bundle_complete,
    relative_generation_path, relative_shard_path,
};
use crate::engine::persistence_coordinator::fs_util::clone_tree;
use crate::index::helpers::{edge_entity_ref, vertex_entity_ref};
use crate::index::key_codec::key_types::SecondaryIndexKey;
use crate::index::key_codec::{KeyBuilder, KeyParser};
use crate::index::manifest::IndexManifest;
use crate::index::shard_runtime::IndexMaps;
use crate::index::types::{EdgeIdentity, IndexIdentity, IndexRecord};
use linkrs_core::types::{IndexType, Timestamp};
use linkrs_core::value::ordered_codec::OrderedCodec;
use linkrs_core::{StorageError, StorageResult, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::super::IndexDataManagerImpl;

impl IndexDataManagerImpl {
    pub fn flush<P: AsRef<Path>>(&self, path: P) -> StorageResult<()> {
        self.flush_with_carryover(path, None)
    }

    /// Export a self-contained snapshot of every native index under
    /// `path`: publish pending deltas, materialize sparse chains, seal
    /// the active generation, clone its bundle into the destination
    /// tree, and store a manifest whose shard paths are relative to
    /// `path`. When `previous_indexes_root` points at the previous
    /// published checkpoint's indexes tree and the active generation
    /// there is unchanged, the bundle is carried over from that
    /// immutable tree instead of the live root.
    pub fn flush_with_carryover<P: AsRef<Path>>(
        &self,
        path: P,
        previous_indexes_root: Option<&Path>,
    ) -> StorageResult<()> {
        if self.index_root.is_none() && !self.manifest_catalogs.read().is_empty() {
            return Err(StorageError::invalid_operation(
                "Flushing native indexes requires a persistent index root",
            ));
        }
        self.refresh_legacy_checkpoint_pins();
        let phases_on = std::env::var_os("LINKRS_INDEX_PHASES").is_some();
        let path = path.as_ref();
        let manifest_dir = path.join("native_index_manifests");
        std::fs::create_dir_all(&manifest_dir)?;
        let identities: Vec<IndexIdentity> =
            self.manifest_catalogs.read().keys().copied().collect();
        for identity in identities {
            // A checkpoint must land a self-contained generation: publish
            // pending deltas, then merge the chain when the active
            // generation is a sparse delta overlay. Stored manifests only
            // reference the active generation, so ancestor-only and
            // pending entries would otherwise vanish on reopen. The
            // rebuild gate stays held through seal, bundle export and
            // manifest capture so no concurrent publish can swap the
            // generation mid-export.
            let gate = self.rebuild_gate();
            let _guard = gate.write();
            let phase_start = std::time::Instant::now();
            self.publish_pending_delta(identity)?;
            let publish_ms = phase_start.elapsed().as_millis();
            let needs_materialize =
                match self.manifest_catalog(identity.space_id, identity.index_id) {
                    Some(catalog) => {
                        let active = catalog.acquire().manifest().generation;
                        self.runtime(identity.space_id, identity.index_id)
                            .ok()
                            .and_then(|runtime| runtime.generation(active))
                            .is_some_and(|gen| !gen.self_contained)
                    }
                    None => false,
                };
            if needs_materialize {
                self.compact_native_index_impl(identity, Timestamp::MAX, true)?;
            }
            let materialize_ms = phase_start.elapsed().as_millis();
            let catalog = self
                .manifest_catalog(identity.space_id, identity.index_id)
                .ok_or_else(|| {
                    StorageError::not_found(format!("Index {} has no manifest", identity.index_id))
                })?;
            let manifest = catalog.acquire().manifest().clone();
            let runtime_present = self.index_types.read().get(&identity).is_some();
            if runtime_present {
                let runtime = self.runtime(identity.space_id, identity.index_id)?;
                runtime.seal_generation(&manifest)?;
            }
            let live_root = self.index_root.as_deref();
            let relative_generation = relative_generation_path(&manifest, live_root, live_root);
            let source_generation_dir = generation_dir_of(&manifest.shards[0].checkpoint_file);
            let seal_ms = phase_start.elapsed().as_millis();
            self.export_generation_bundle(
                &manifest,
                &relative_generation,
                &source_generation_dir,
                path,
                previous_indexes_root,
                runtime_present,
            )?;
            let export_ms = phase_start.elapsed().as_millis();
            // The stored manifest references the exported bundle under
            // the destination root, relativized against it.
            let mut local_manifest = manifest.clone();
            for shard in &mut local_manifest.shards {
                let relative = relative_shard_path(
                    &shard.checkpoint_file.clone(),
                    &source_generation_dir,
                    &relative_generation,
                );
                shard.checkpoint_file = path.join(relative);
                shard.checksum = None;
            }
            local_manifest.store_with_root(
                &manifest_dir.join(format!("{}-{}.bin", identity.space_id, identity.index_id)),
                path,
            )?;
            if phases_on {
                eprintln!(
                    "INDEX-PHASE space={} index={} publish={}ms materialize_cum={}ms seal_cum={}ms export_cum={}ms total_cum={}ms materialized={}",
                    identity.space_id,
                    identity.index_id,
                    publish_ms,
                    materialize_ms,
                    seal_ms,
                    export_ms,
                    phase_start.elapsed().as_millis(),
                    needs_materialize,
                );
            }
        }
        self.resync_counts();
        Ok(())
    }

    /// Clone the active generation bundle into the destination tree at
    /// the same relative layout, preferring carryover from the previous
    /// checkpoint tree for unchanged generations. Identity exports
    /// (destination == live root) skip the clone; registered indexes
    /// must export a complete bundle or the flush fails.
    fn export_generation_bundle(
        &self,
        manifest: &IndexManifest,
        relative_generation: &Path,
        source_generation_dir: &Path,
        dest_root: &Path,
        previous_indexes_root: Option<&Path>,
        runtime_present: bool,
    ) -> StorageResult<()> {
        let dest_generation_dir = dest_root.join(relative_generation);
        if let Some(previous_root) = previous_indexes_root {
            if let Some(carried) =
                self.carryover_generation_dir(manifest, previous_root, relative_generation)
            {
                if carried != dest_generation_dir {
                    clone_tree(&carried, &dest_generation_dir, true)?;
                    log::info!(
                        "Index checkpoint bundle carryover space={} index={} generation={}",
                        manifest.space_id,
                        manifest.index_id,
                        manifest.generation.get()
                    );
                }
                return Ok(());
            }
        }
        if dest_generation_dir == source_generation_dir {
            if runtime_present && !manifest_bundle_complete(manifest) {
                return Err(StorageError::db_error(format!(
                    "Index {} bundle is incomplete after seal (space {})",
                    manifest.index_id, manifest.space_id
                )));
            }
            return Ok(());
        }
        if runtime_present && !manifest_bundle_complete(manifest) {
            return Err(StorageError::db_error(format!(
                "Index {} bundle is incomplete after seal (space {}); refusing to export a partial checkpoint bundle",
                manifest.index_id, manifest.space_id
            )));
        }
        if !source_generation_dir.is_dir() {
            if runtime_present {
                return Err(StorageError::db_error(format!(
                    "Index {} generation directory {} is missing",
                    manifest.index_id,
                    source_generation_dir.display()
                )));
            }
            return Ok(());
        }
        // Generation bundles are immutable once sealed, so the export
        // hardlinks instead of copying: same-filesystem checkpoints pay
        // no data copy, cross-device exports fall back per file.
        clone_tree(source_generation_dir, &dest_generation_dir, true)
    }

    /// Previous checkpoint's generation directory for `manifest` when
    /// that checkpoint already published the same generation with a
    /// complete bundle.
    fn carryover_generation_dir(
        &self,
        manifest: &IndexManifest,
        previous_root: &Path,
        relative_generation: &Path,
    ) -> Option<std::path::PathBuf> {
        let previous_manifest_path = previous_root
            .join("native_index_manifests")
            .join(format!("{}-{}.bin", manifest.space_id, manifest.index_id));
        let previous =
            IndexManifest::load_with_root(&previous_manifest_path, previous_root).ok()?;
        if previous.generation != manifest.generation || !manifest_bundle_complete(&previous) {
            return None;
        }
        Some(previous_root.join(relative_generation))
    }

    /// Load catalogs from the live index root: native manifests plus
    /// per-index `manifest.bin` fallbacks, with split crash recovery.
    /// Stored relative shard paths resolve against `path`.
    pub fn load<P: AsRef<Path>>(&mut self, path: P) -> StorageResult<()> {
        let path = path.as_ref();
        cleanup_adoption_residue(path);
        let manifest_dir = path.join("native_index_manifests");
        if manifest_dir.is_dir() {
            for entry in std::fs::read_dir(manifest_dir)? {
                let manifest_path = entry?.path();
                if manifest_path.extension().and_then(|value| value.to_str()) != Some("bin") {
                    continue;
                }
                let manifest = IndexManifest::load_with_root(&manifest_path, path)?;
                self.insert_loaded_catalog(manifest, None)?;
            }
        }
        for space_entry in std::fs::read_dir(path)? {
            let space_path = space_entry?.path();
            if !space_path.is_dir() {
                continue;
            }
            for index_entry in std::fs::read_dir(space_path)? {
                let index_path = index_entry?.path();
                self.resolve_split_crash_recovery(&index_path)?;
                let candidate = index_path.join("manifest.bin");
                if !candidate.is_file() {
                    continue;
                }
                let manifest = IndexManifest::load_with_root(&candidate, path)?;
                self.insert_loaded_catalog(manifest, None)?;
            }
        }
        Ok(())
    }

    /// Load catalogs from a checkpoint tree's indexes root without
    /// building runtimes: manifests resolve against the checkpoint
    /// tree, every bundle must be complete, and the source root is
    /// remembered for later adoption into the live root. Returns the
    /// number of catalogs loaded. A tree without a
    /// `native_index_manifests` directory loads zero catalogs.
    pub fn load_checkpoint<P: AsRef<Path>>(&mut self, path: P) -> StorageResult<usize> {
        let path = path.as_ref();
        let manifest_dir = path.join("native_index_manifests");
        if !manifest_dir.is_dir() {
            return Ok(0);
        }
        let mut loaded = 0;
        for entry in std::fs::read_dir(manifest_dir)? {
            let manifest_path = entry?.path();
            if manifest_path.extension().and_then(|value| value.to_str()) != Some("bin") {
                continue;
            }
            let manifest = IndexManifest::load_with_root(&manifest_path, path)?;
            if !manifest_bundle_complete(&manifest) {
                return Err(StorageError::db_error(format!(
                    "Checkpoint index bundle for {} (space {}) is incomplete",
                    manifest.index_id, manifest.space_id
                )));
            }
            self.insert_loaded_catalog(manifest, Some(path.to_path_buf()))?;
            loaded += 1;
        }
        Ok(loaded)
    }

    pub(crate) fn clear_vertex_entity(
        &self,
        space_id: u64,
        vertex_id: &Value,
        index_name: &str,
        write_ts: Timestamp,
    ) -> StorageResult<()> {
        let Some(index_id) = self.index_alias(space_id, index_name) else {
            return Ok(());
        };
        let identity = IndexIdentity { space_id, index_id };
        // fold pending writes into the chain so their entries can be
        // tombstoned; otherwise a delete would miss accumulated entries.
        self.publish_pending_delta(identity)?;
        let runtime = self.runtime(space_id, index_id)?;

        let delta = {
            self.wait_for_active_barrier(&runtime);
            let catalog = self.manifest_catalog(space_id, index_id).ok_or_else(|| {
                StorageError::not_found(format!("Index {index_id} has no manifest"))
            })?;
            let handle = catalog.acquire();
            let chain = runtime.generation_chain_until(handle.manifest().generation)?;
            let _chain_pins = self.pin_chain_manifests(&catalog, &chain);

            let reverse_prefix =
                KeyBuilder::build_vertex_reverse_key_v2(space_id, vertex_id, index_name)?;
            let reverse_end = KeyBuilder::build_range_end(&reverse_prefix);

            let mut reverse_meta: Vec<(SecondaryIndexKey, Vec<u8>)> = Vec::new();
            for gen in &chain {
                for shard in gen.shards() {
                    if !shard.reverse_may_have_range(&reverse_prefix.0, &reverse_end.0) {
                        continue;
                    }
                    for (key, record) in shard.reverse_range(&reverse_prefix.0, &reverse_end.0) {
                        if !record.is_visible_at(write_ts) {
                            continue;
                        }
                        if let Ok(encoded) = KeyParser::extract_value_from_reverse_key(&key) {
                            reverse_meta.push((key, encoded));
                        }
                    }
                }
            }

            if reverse_meta.is_empty() {
                return Ok(());
            }

            let route = |key: &[u8]| -> StorageResult<u32> {
                handle
                    .manifest()
                    .route_key(key)
                    .map(|s| s.shard_id)
                    .ok_or_else(|| {
                        StorageError::invalid_operation(
                            "Index manifest does not cover the ordered key",
                        )
                    })
            };

            let mut per_shard: HashMap<u32, IndexMaps> = HashMap::new();
            let entity_ref = vertex_entity_ref(vertex_id);

            let encoded_values: Vec<Vec<u8>> =
                reverse_meta.iter().map(|(_, e)| e.clone()).collect();
            for (rev_key, _) in reverse_meta {
                let shard_id = route(&rev_key)?;
                let (_, ref mut rev_map) = per_shard.entry(shard_id).or_default();
                let mut entry = IndexRecord::new(write_ts);
                entry.mark_deleted(write_ts);
                if let Some(ref e) = entity_ref {
                    entry = entry.with_entity_ref(e.clone());
                }
                rev_map.insert(rev_key, entry);
            }

            let mut seen_fwd: HashSet<Vec<u8>> = HashSet::new();
            for encoded in &encoded_values {
                let Ok(value) = OrderedCodec::new().decode(encoded) else {
                    continue;
                };
                let Ok(forward) =
                    KeyBuilder::build_vertex_index_key(space_id, index_name, &value, vertex_id)
                else {
                    continue;
                };
                if !seen_fwd.insert(forward.0.clone()) {
                    continue;
                }
                let fwd_end = KeyBuilder::build_range_end(&forward);

                let mut fwd_keys: Vec<SecondaryIndexKey> = Vec::new();
                for gen in &chain {
                    for shard in gen.shards() {
                        for (key, record) in shard.forward_range(&forward.0, &fwd_end.0) {
                            if record.is_visible_at(write_ts) {
                                fwd_keys.push(key);
                            }
                        }
                    }
                }

                for fwd_key in &fwd_keys {
                    let shard_id = route(fwd_key)?;
                    let (ref mut fwd_map, _) = per_shard.entry(shard_id).or_default();
                    let mut entry = IndexRecord::new(write_ts);
                    entry.mark_deleted(write_ts);
                    if let Some(ref e) = entity_ref {
                        entry = entry.with_entity_ref(e.clone());
                    }
                    fwd_map.insert(fwd_key.clone(), entry);
                }
            }

            per_shard
        };

        if !delta.is_empty() {
            self.accumulate_delta(identity, delta, write_ts)?;
        }
        Ok(())
    }

    pub(crate) fn clear_edge_entity(
        &self,
        edge: &EdgeIdentity<'_>,
        index_name: &str,
        write_ts: Timestamp,
    ) -> StorageResult<()> {
        let space_id = edge.space_id;
        let src = edge.src;
        let dst = edge.dst;
        let edge_type = edge.edge_type;
        let ranking = edge.ranking;
        let Some(index_id) = self.index_alias(space_id, index_name) else {
            return Ok(());
        };
        let identity = IndexIdentity { space_id, index_id };
        // fold pending writes into the chain so their entries can be
        // tombstoned; otherwise a delete would miss accumulated entries.
        self.publish_pending_delta(identity)?;
        let runtime = self.runtime(space_id, index_id)?;

        let delta = {
            self.wait_for_active_barrier(&runtime);
            let catalog = self.manifest_catalog(space_id, index_id).ok_or_else(|| {
                StorageError::not_found(format!("Index {index_id} has no manifest"))
            })?;
            let handle = catalog.acquire();
            let chain = runtime.generation_chain_until(handle.manifest().generation)?;
            let _chain_pins = self.pin_chain_manifests(&catalog, &chain);

            let reverse_prefix = KeyBuilder::build_edge_reverse_key(
                space_id, src, dst, edge_type, ranking, index_name,
            )?;
            let reverse_end = KeyBuilder::build_range_end(&reverse_prefix);

            let mut reverse_meta: Vec<(SecondaryIndexKey, Vec<u8>)> = Vec::new();
            for gen in &chain {
                for shard in gen.shards() {
                    if !shard.reverse_may_have_range(&reverse_prefix.0, &reverse_end.0) {
                        continue;
                    }
                    for (key, record) in shard.reverse_range(&reverse_prefix.0, &reverse_end.0) {
                        if !record.is_visible_at(write_ts) {
                            continue;
                        }
                        if let Ok(encoded) = KeyParser::extract_value_from_edge_reverse_key(&key) {
                            reverse_meta.push((key, encoded));
                        }
                    }
                }
            }

            if reverse_meta.is_empty() {
                return Ok(());
            }

            let route = |key: &[u8]| -> StorageResult<u32> {
                handle
                    .manifest()
                    .route_key(key)
                    .map(|s| s.shard_id)
                    .ok_or_else(|| {
                        StorageError::invalid_operation(
                            "Index manifest does not cover the ordered key",
                        )
                    })
            };

            let mut per_shard: HashMap<u32, IndexMaps> = HashMap::new();
            let entity_ref = edge_entity_ref(src, dst, edge_type, ranking);

            let encoded_values: Vec<Vec<u8>> =
                reverse_meta.iter().map(|(_, e)| e.clone()).collect();
            for (rev_key, _) in reverse_meta {
                let shard_id = route(&rev_key)?;
                let (_, ref mut rev_map) = per_shard.entry(shard_id).or_default();
                let mut entry = IndexRecord::new(write_ts);
                entry.mark_deleted(write_ts);
                if let Some(ref e) = entity_ref {
                    entry = entry.with_entity_ref(e.clone());
                }
                rev_map.insert(rev_key, entry);
            }

            let mut seen_fwd: HashSet<Vec<u8>> = HashSet::new();
            for encoded in &encoded_values {
                let Ok(value) = OrderedCodec::new().decode(encoded) else {
                    continue;
                };
                let Ok(forward) = KeyBuilder::build_edge_index_key(
                    space_id, index_name, &value, src, dst, edge_type, ranking,
                ) else {
                    continue;
                };
                if !seen_fwd.insert(forward.0.clone()) {
                    continue;
                }
                let fwd_end = KeyBuilder::build_range_end(&forward);

                let mut fwd_keys: Vec<SecondaryIndexKey> = Vec::new();
                for gen in &chain {
                    for shard in gen.shards() {
                        for (key, record) in shard.forward_range(&forward.0, &fwd_end.0) {
                            if record.is_visible_at(write_ts) {
                                fwd_keys.push(key);
                            }
                        }
                    }
                }

                for fwd_key in &fwd_keys {
                    let shard_id = route(fwd_key)?;
                    let (ref mut fwd_map, _) = per_shard.entry(shard_id).or_default();
                    let mut entry = IndexRecord::new(write_ts);
                    entry.mark_deleted(write_ts);
                    if let Some(ref e) = entity_ref {
                        entry = entry.with_entity_ref(e.clone());
                    }
                    fwd_map.insert(fwd_key.clone(), entry);
                }
            }

            per_shard
        };

        if !delta.is_empty() {
            self.accumulate_delta(identity, delta, write_ts)?;
        }
        Ok(())
    }

    /// Tombstone all visible entries of one index without removing files.
    ///
    /// This is MVCC-safe logical clear: every visible forward and reverse key
    /// gets a deletion tombstone at `write_ts`, so readers at newer timestamps
    /// observe an empty index while older snapshots still converge. Physical
    /// checkpoint files are retained for those readers and reclaimed later by
    /// `retire_generations` once `safe_ts` passes. Dropping an index is
    /// different: `unregister_native_index` plus `remove_checkpoint_dirs_by_id`
    /// removes runtime state and checkpoint directories because no reader can
    /// pin a dropped index anymore.
    ///
    /// Clearing never backfills from primary storage. It is intended for the
    /// drop path only and is not exposed as a standalone user operation; to
    /// truncate an index, drop it and create it again.
    pub(crate) fn clear_index(
        &self,
        index_id: u64,
        space_id: u64,
        index_name: &str,
        index_type: IndexType,
        write_ts: Timestamp,
    ) -> StorageResult<()> {
        let identity = IndexIdentity { space_id, index_id };
        // fold pending writes into the chain before clearing the index.
        self.publish_pending_delta(identity)?;
        let runtime = self.runtime(space_id, index_id)?;

        let delta = {
            self.wait_for_active_barrier(&runtime);
            let catalog = self.manifest_catalog(space_id, index_id).ok_or_else(|| {
                StorageError::not_found(format!("Index {index_id} has no manifest"))
            })?;
            let handle = catalog.acquire();
            let chain = runtime.generation_chain_until(handle.manifest().generation)?;
            let _chain_pins = self.pin_chain_manifests(&catalog, &chain);

            let (prefix, end) = match index_type {
                IndexType::TagIndex => {
                    let p = KeyBuilder::build_vertex_index_prefix(space_id, index_name);
                    let e = KeyBuilder::build_range_end(&p);
                    (p, e)
                }
                IndexType::EdgeIndex => {
                    let p = KeyBuilder::build_edge_index_prefix(space_id, index_name);
                    let e = KeyBuilder::build_range_end(&p);
                    (p, e)
                }
            };

            let route = |key: &[u8]| -> StorageResult<u32> {
                handle
                    .manifest()
                    .route_key(key)
                    .map(|s| s.shard_id)
                    .ok_or_else(|| {
                        StorageError::invalid_operation(
                            "Index manifest does not cover the ordered key",
                        )
                    })
            };

            let mut per_shard: HashMap<u32, IndexMaps> = HashMap::new();

            for shard_def in &handle.manifest().shards {
                let mut fwd_keys: Vec<SecondaryIndexKey> = Vec::new();
                for gen in &chain {
                    if let Some(shard) = gen.shard(shard_def.shard_id) {
                        for (key, record) in shard.forward_range(&prefix.0, &end.0) {
                            if record.is_visible_at(write_ts) {
                                fwd_keys.push(key);
                            }
                        }
                    }
                }

                for fwd_key in fwd_keys {
                    let shard_id = route(&fwd_key)?;
                    let (ref mut fwd_map, _) = per_shard.entry(shard_id).or_default();
                    let mut entry = IndexRecord::new(write_ts);
                    entry.mark_deleted(write_ts);
                    fwd_map.insert(fwd_key, entry);
                }

                let rev_match: fn(&[u8], &str) -> bool = match index_type {
                    IndexType::TagIndex => |key, name| {
                        KeyParser::parse_vertex_reverse_key_v2(key).is_ok_and(|(_, n)| n == name)
                    },
                    IndexType::EdgeIndex => |key, name| {
                        KeyParser::parse_edge_reverse_key(key)
                            .is_ok_and(|(_, _, _, _, n)| n == name)
                    },
                };

                let mut rev_keys: Vec<SecondaryIndexKey> = Vec::new();
                for gen in &chain {
                    if let Some(shard) = gen.shard(shard_def.shard_id) {
                        for (key, record) in shard.iter_reverse() {
                            if record.is_visible_at(write_ts) && rev_match(&key, index_name) {
                                rev_keys.push(key);
                            }
                        }
                    }
                }

                for rev_key in rev_keys {
                    let shard_id = route(&rev_key)?;
                    let (_, ref mut rev_map) = per_shard.entry(shard_id).or_default();
                    let mut entry = IndexRecord::new(write_ts);
                    entry.mark_deleted(write_ts);
                    rev_map.insert(rev_key, entry);
                }
            }

            per_shard
        };

        if !delta.is_empty() {
            self.accumulate_delta(identity, delta, write_ts)?;
        }
        Ok(())
    }
}
