//! Combined Checkpoint Manifest
//!
//! This module provides the atomic checkpoint manifest that ties together:
//! - Storage snapshot
//! - Outbox snapshot
//! - Native-index manifests
//!
//! The manifest is published atomically and serves as the authoritative source
//! for WAL cleanup decisions via the common safe LSN.

use std::path::{Path, PathBuf};

use linkrs_core::fs::sync_dir;
use std::time::SystemTime;

use linkrs_core::types::{CommitLsn, IndexGeneration};
use serde::{Deserialize, Serialize};

use crate::sqlite_outbox::OutboxSnapshot;

/// Combined checkpoint manifest that atomically references all snapshot components.
///
/// This is the core data structure. It ensures that:
/// 1. Storage snapshot, outbox snapshot, and index manifests are published together
/// 2. WAL cleanup uses the common safe LSN from this manifest
/// 3. Recovery can rebuild from any valid manifest
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointManifest {
    /// Manifest format version for backward compatibility
    pub format_version: u32,
    /// Unique checkpoint identifier (monotonically increasing)
    pub checkpoint_id: u64,
    /// Wall-clock timestamp when checkpoint was created
    pub timestamp: u64,
    /// Storage snapshot LSN - the LSN of the last committed transaction included in storage
    pub storage_lsn: CommitLsn,
    /// Outbox snapshot LSN - the materialized LSN of the outbox snapshot
    pub outbox_lsn: CommitLsn,
    /// Whether the database has a durable SQLite outbox projection.
    ///
    /// This is distinct from `outbox_snapshot`: a checkpoint may be created
    /// while the outbox is temporarily unavailable. In that case WAL cannot
    /// be reclaimed past zero because the missing projection must be rebuilt
    /// from the retained WAL.
    pub outbox_enabled: bool,
    /// Common safe LSN - the minimum of storage_lsn and outbox_lsn
    /// This is the LSN up to which WAL can be safely truncated
    pub safe_lsn: CommitLsn,
    /// Reference to the storage snapshot
    pub storage_snapshot: StorageSnapshotRef,
    /// Reference to the outbox snapshot (if enabled)
    pub outbox_snapshot: Option<OutboxSnapshotRef>,
    /// References to native index manifests
    pub index_manifests: Vec<IndexManifestRef>,
    /// Highest commit timestamp that is fully incorporated in this checkpoint.
    /// Used by recovery to continue timestamp allocation after the checkpoint
    /// without reusing or skipping timestamps.
    #[serde(default)]
    pub max_commit_timestamp: u64,
    /// MVCC snapshot timestamp whose committed data this checkpoint flushed.
    /// New alongside the `max_commit_timestamp` fix (which used to carry the
    /// storage LSN at a different scale): readers must use this field for
    /// watermark purposes and never interpret the LSN-smelling value in old
    /// files as a timestamp. `None` for manifests written before the field
    /// existed (read-tolerated, never backfilled with old logic).
    #[serde(default)]
    pub snapshot_timestamp: Option<u64>,
    /// Schema catalog version at checkpoint time.
    #[serde(default)]
    pub schema_catalog_version: u64,
    /// Monotonic sequence (e.g. allocator) version at checkpoint time.
    #[serde(default)]
    pub sequence_version: u64,
    /// Checksum of the entire manifest for integrity verification
    pub manifest_checksum: u32,
}

/// Reference to a storage snapshot
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageSnapshotRef {
    /// Path to the storage snapshot directory
    pub path: PathBuf,
    /// Size in bytes
    pub size_bytes: u64,
    /// CRC32 checksum
    pub checksum: u32,
    /// Checksummed files contained by the snapshot directory.
    pub files: Vec<StorageFileRef>,
    /// Checkpoint sequence number
    pub checkpoint_seq: u64,
    /// Number of vertices
    pub vertex_count: u64,
    /// Number of edges
    pub edge_count: u64,
}

/// Immutable file reference belonging to a storage snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageFileRef {
    /// Path relative to the storage snapshot directory.
    pub path: PathBuf,
    /// Size in bytes.
    pub size_bytes: u64,
    /// CRC32 checksum.
    pub checksum: u32,
}

/// Reference to an outbox snapshot
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxSnapshotRef {
    /// Path to the outbox snapshot file
    pub path: PathBuf,
    /// Size in bytes
    pub size_bytes: u64,
    /// CRC32 checksum
    pub checksum: u32,
    /// Materialized LSN
    pub materialized_lsn: CommitLsn,
}

/// Reference to a native index manifest
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexManifestRef {
    /// Logical namespace of the index.
    pub space_id: u64,
    /// Index identifier
    pub index_id: u64,
    /// Index generation
    pub generation: IndexGeneration,
    /// Path to the manifest file
    pub path: PathBuf,
    /// Size in bytes
    pub size_bytes: u64,
    /// CRC32 checksum
    pub checksum: u32,
}

impl CheckpointManifest {
    /// Current manifest format version
    pub const CURRENT_FORMAT_VERSION: u32 = 5;

    /// Build a storage reference from a fully materialized checkpoint
    /// directory. The file list is part of the combined manifest so recovery
    /// can reject a directory that was only partially written or corrupted.
    pub fn storage_snapshot_from_directory(
        path: impl AsRef<Path>,
        checkpoint_seq: u64,
        vertex_count: u64,
        edge_count: u64,
    ) -> Result<StorageSnapshotRef, String> {
        let path = path.as_ref();
        let files = collect_storage_files(path)?;
        let size_bytes = files.iter().map(|file| file.size_bytes).sum();
        let checksum = storage_files_checksum(&files)?;
        Ok(StorageSnapshotRef {
            path: path.to_path_buf(),
            size_bytes,
            checksum,
            files,
            checkpoint_seq,
            vertex_count,
            edge_count,
        })
    }

    /// Create a new checkpoint manifest from component snapshots.
    ///
    /// This computes the common safe LSN as the minimum of storage and outbox LSNs.
    /// When the outbox is enabled but no snapshot is available, safe_lsn is
    /// zero so the retained WAL can rebuild the missing projection.
    pub fn new(
        checkpoint_id: u64,
        storage_lsn: CommitLsn,
        storage_snapshot: StorageSnapshotRef,
        outbox_snapshot: Option<OutboxSnapshotRef>,
        index_manifests: Vec<IndexManifestRef>,
    ) -> Result<Self, String> {
        Self::new_with_outbox_state(
            checkpoint_id,
            storage_lsn,
            storage_snapshot,
            outbox_snapshot,
            index_manifests,
            false,
        )
    }

    /// Create a manifest for a database whose SQLite outbox is part of the
    /// durability boundary.
    pub fn new_with_outbox(
        checkpoint_id: u64,
        storage_lsn: CommitLsn,
        storage_snapshot: StorageSnapshotRef,
        outbox_snapshot: Option<OutboxSnapshotRef>,
        index_manifests: Vec<IndexManifestRef>,
    ) -> Result<Self, String> {
        Self::new_with_outbox_state(
            checkpoint_id,
            storage_lsn,
            storage_snapshot,
            outbox_snapshot,
            index_manifests,
            true,
        )
    }

    fn new_with_outbox_state(
        checkpoint_id: u64,
        storage_lsn: CommitLsn,
        storage_snapshot: StorageSnapshotRef,
        outbox_snapshot: Option<OutboxSnapshotRef>,
        index_manifests: Vec<IndexManifestRef>,
        outbox_enabled: bool,
    ) -> Result<Self, String> {
        let outbox_lsn = outbox_snapshot
            .as_ref()
            .map(|s| s.materialized_lsn)
            .unwrap_or(CommitLsn::ZERO);

        // A missing outbox snapshot is safe only when no outbox projection is
        // configured. If the projection is enabled, retaining WAL from zero
        // is the only boundary that permits a complete rebuild after restart.
        let safe_lsn = if outbox_enabled && outbox_snapshot.is_none() {
            CommitLsn::ZERO
        } else if outbox_snapshot.is_some() && outbox_lsn < storage_lsn {
            outbox_lsn
        } else {
            storage_lsn
        };

        let mut manifest = Self {
            format_version: Self::CURRENT_FORMAT_VERSION,
            checkpoint_id,
            timestamp: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            storage_lsn,
            outbox_lsn,
            outbox_enabled,
            safe_lsn,
            storage_snapshot,
            outbox_snapshot,
            index_manifests,
            max_commit_timestamp: storage_lsn.get(),
            snapshot_timestamp: None,
            schema_catalog_version: 0,
            sequence_version: 0,
            manifest_checksum: 0,
        };

        manifest.manifest_checksum = manifest.compute_checksum()?;
        Ok(manifest)
    }

    /// Record the MVCC snapshot timestamp this checkpoint flushed.
    ///
    /// Fixes the `max_commit_timestamp` scale misplacement (it used to carry
    /// the storage LSN) and carries the true input snapshot in the new
    /// `snapshot_timestamp` field. Recomputes the checksum so the manifest
    /// stays verifiable. Call at the storage checkpoint path with the input
    /// snapshot timestamp right before publishing.
    pub fn with_snapshot_timestamp(mut self, snapshot_ts: u64) -> Result<Self, String> {
        self.max_commit_timestamp = snapshot_ts;
        self.snapshot_timestamp = Some(snapshot_ts);
        self.manifest_checksum = self.compute_checksum()?;
        Ok(self)
    }

    /// Compute checksum of the manifest (excluding the checksum field itself)
    fn compute_checksum(&self) -> Result<u32, String> {
        let mut clone = self.clone();
        clone.manifest_checksum = 0;
        let bytes = postcard::to_allocvec(&clone)
            .map_err(|error| format!("Failed to serialize checkpoint manifest: {error}"))?;
        Ok(crc32fast::hash(&bytes))
    }

    /// Verify the manifest checksum
    pub fn verify_checksum(&self) -> Result<bool, String> {
        let expected = self.manifest_checksum;
        let mut clone = self.clone();
        clone.manifest_checksum = 0;
        let bytes = postcard::to_allocvec(&clone)
            .map_err(|error| format!("Failed to serialize checkpoint manifest: {error}"))?;
        let computed = crc32fast::hash(&bytes);
        Ok(computed == expected)
    }

    /// Rewrite every stored path relative to the checkpoint root
    /// (the parent of the manifests directory) and recompute the
    /// checksum over the relative form. Published manifests then
    /// survive a whole-database copy to a new location: the loader
    /// re-anchors the same relative paths under the new root
    /// instead of reading files at the generating machine's
    /// absolute paths.
    pub fn relativize_paths(&mut self, checkpoint_root: &Path) -> Result<(), String> {
        if !checkpoint_root.is_absolute() {
            return Ok(());
        }
        self.storage_snapshot.path =
            relative_path_from(checkpoint_root, &self.storage_snapshot.path);
        if let Some(outbox) = &mut self.outbox_snapshot {
            outbox.path = relative_path_from(checkpoint_root, &outbox.path);
        }
        for reference in &mut self.index_manifests {
            reference.path = relative_path_from(checkpoint_root, &reference.path);
        }
        self.manifest_checksum = self.compute_checksum()?;
        Ok(())
    }

    /// Re-anchor every stored path under the current checkpoint
    /// root. Relative paths (the published form) join directly.
    /// Absolute paths from manifests published before relativization
    /// are re-anchored when the matching suffix exists under the
    /// current root (whole-database copy), and kept as-is otherwise
    /// so an unmoved database still validates at its original
    /// location. Call only after checksum verification: the
    /// resolution changes in-memory paths, never the stored bytes.
    pub fn resolve_paths(&mut self, checkpoint_root: &Path) {
        self.storage_snapshot.path =
            resolve_stored_path(checkpoint_root, &self.storage_snapshot.path);
        if let Some(outbox) = &mut self.outbox_snapshot {
            outbox.path = resolve_stored_path(checkpoint_root, &outbox.path);
        }
        for reference in &mut self.index_manifests {
            reference.path = resolve_stored_path(checkpoint_root, &reference.path);
        }
    }

    /// Validate the manifest structure and references
    pub fn validate(&self) -> Result<(), String> {
        self.validate_inner(true)
    }

    fn validate_inner(&self, check_checksum: bool) -> Result<(), String> {
        if self.format_version != Self::CURRENT_FORMAT_VERSION
            && self.format_version != Self::CURRENT_FORMAT_VERSION - 1
        {
            return Err(format!(
                "Unsupported manifest format version: {}",
                self.format_version
            ));
        }

        if check_checksum && !self.verify_checksum()? {
            return Err("Manifest checksum verification failed".to_string());
        }

        // Validate that safe_lsn is correctly computed
        let outbox_lsn = self
            .outbox_snapshot
            .as_ref()
            .map(|s| s.materialized_lsn)
            .unwrap_or(CommitLsn::ZERO);

        let expected_safe = if self.outbox_enabled && self.outbox_snapshot.is_none() {
            CommitLsn::ZERO
        } else if self.outbox_snapshot.is_some() && outbox_lsn < self.storage_lsn {
            outbox_lsn
        } else {
            self.storage_lsn
        };

        if self.safe_lsn != expected_safe {
            return Err(format!(
                "Invalid safe_lsn: expected {}, got {}",
                expected_safe, self.safe_lsn
            ));
        }

        if self.storage_snapshot.checkpoint_seq != self.checkpoint_id {
            return Err(format!(
                "Storage snapshot checkpoint sequence {} does not match manifest {}",
                self.storage_snapshot.checkpoint_seq, self.checkpoint_id
            ));
        }

        if self.outbox_snapshot.is_some() && self.outbox_lsn > self.storage_lsn {
            return Err(format!(
                "Outbox snapshot LSN {} is ahead of storage LSN {}",
                self.outbox_lsn, self.storage_lsn
            ));
        }

        // Validate that outbox LSN is consistent with outbox snapshot presence
        if self.outbox_snapshot.is_none() && self.outbox_lsn != CommitLsn::ZERO {
            return Err(
                "Outbox LSN is non-zero but outbox snapshot reference is missing".to_string(),
            );
        }

        verify_storage_reference(&self.storage_snapshot)?;
        if let Some(snapshot) = &self.outbox_snapshot {
            verify_file_reference(
                &snapshot.path,
                snapshot.size_bytes,
                snapshot.checksum,
                "outbox snapshot",
            )?;
        }
        for manifest in &self.index_manifests {
            verify_file_reference(
                &manifest.path,
                manifest.size_bytes,
                manifest.checksum,
                "index manifest",
            )?;
        }

        Ok(())
    }

    /// Load a manifest from a file
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let bytes = std::fs::read(path.as_ref()).map_err(|error| error.to_string())?;
        let manifest: Self = postcard::from_bytes(&bytes).map_err(|error| error.to_string())?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Save the manifest to a temporary file, sync, then atomically rename
    pub fn save_atomic(&self, destination: impl AsRef<Path>) -> Result<(), String> {
        let destination = destination.as_ref();

        // Ensure parent directory exists
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }

        // Write to temporary file first
        let temporary = destination.with_extension("tmp");
        let bytes = postcard::to_allocvec(self).map_err(|error| error.to_string())?;
        std::fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;

        // Sync the file
        linkrs_core::fs::sync_file(&temporary).map_err(|error| error.to_string())?;

        // Atomic rename
        if destination.exists() {
            std::fs::remove_file(destination).map_err(|error| error.to_string())?;
        }
        std::fs::rename(&temporary, destination).map_err(|error| error.to_string())?;

        // Sync parent directory
        if let Some(parent) = destination.parent() {
            sync_dir(parent).map_err(|error| error.to_string())?;
        }

        Ok(())
    }

    /// Convert from OutboxSnapshot to OutboxSnapshotRef
    pub fn outbox_snapshot_from(outbox: &OutboxSnapshot) -> OutboxSnapshotRef {
        OutboxSnapshotRef {
            path: outbox.path.clone(),
            size_bytes: outbox.size_bytes,
            checksum: outbox.checksum,
            materialized_lsn: outbox.materialized_lsn,
        }
    }
}

/// Manager for checkpoint manifests
pub struct CheckpointManifestManager {
    manifest_dir: PathBuf,
}

impl CheckpointManifestManager {
    /// Create a new manifest manager
    pub fn new(manifest_dir: impl AsRef<Path>) -> Self {
        Self {
            manifest_dir: manifest_dir.as_ref().to_path_buf(),
        }
    }

    /// Initialize the manifest directory
    pub fn init(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.manifest_dir).map_err(|error| error.to_string())?;

        // Sync directory
        sync_dir(&self.manifest_dir).map_err(|error| error.to_string())?;

        Ok(())
    }

    /// Get the path for a manifest file
    pub fn manifest_path(&self, checkpoint_id: u64) -> PathBuf {
        self.manifest_dir
            .join(format!("manifest_{:020}.postcard", checkpoint_id))
    }

    /// Checkpoint root anchoring every stored manifest path: the
    /// parent of the manifests directory.
    fn checkpoint_root(&self) -> PathBuf {
        self.manifest_dir
            .parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| self.manifest_dir.clone())
    }

    /// Decode one manifest file, verify its checksum over the
    /// stored path form, re-anchor paths under the current
    /// checkpoint root, then validate structure and references
    /// against the resolved locations.
    fn load_manifest_file(&self, path: &Path) -> Result<CheckpointManifest, String> {
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let mut manifest: CheckpointManifest =
            postcard::from_bytes(&bytes).map_err(|error| error.to_string())?;
        if !manifest.verify_checksum()? {
            return Err("Manifest checksum verification failed".to_string());
        }
        manifest.resolve_paths(&self.checkpoint_root());
        manifest.validate_inner(false)?;
        Ok(manifest)
    }

    /// Publish a manifest atomically. Paths are relativized
    /// against the checkpoint root first, so the stored manifest
    /// stays valid after the whole database directory moves.
    pub fn publish(&self, manifest: &CheckpointManifest) -> Result<(), String> {
        let path = self.manifest_path(manifest.checkpoint_id);
        let mut stored = manifest.clone();
        stored.relativize_paths(&self.checkpoint_root())?;
        stored.save_atomic(&path)?;
        Ok(())
    }

    /// Load the latest published manifest
    pub fn load_latest(&self) -> Result<Option<CheckpointManifest>, String> {
        if !self.manifest_dir.exists() {
            return Ok(None);
        }

        let mut manifests: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.manifest_dir)
            .map_err(|error| error.to_string())?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let name = path.file_name()?.to_str()?;
                let id = name
                    .strip_prefix("manifest_")?
                    .strip_suffix(".postcard")?
                    .parse::<u64>()
                    .ok()?;
                Some((id, path))
            })
            .collect();

        manifests.sort_by_key(|(id, _)| std::cmp::Reverse(*id));

        // Dangling manifests (retention removed the tree, or a crash
        // inside retention) are swept inline here so every
        // `load_latest` caller — recovery, outbox restore, GC
        // watermark healing — stops re-validating dead references
        // on each open. A manifest whose tree exists but fails
        // validation is left in place for the fallback path.
        let mut swept: Vec<PathBuf> = Vec::new();
        for (_, path) in manifests {
            let decoded = std::fs::read(&path)
                .ok()
                .and_then(|bytes| postcard::from_bytes::<CheckpointManifest>(&bytes).ok());
            if let Some(mut manifest) = decoded {
                manifest.resolve_paths(&self.checkpoint_root());
                if !manifest.storage_snapshot.path.exists() {
                    log::warn!(
                        "Sweeping dangling checkpoint manifest {}: storage snapshot {} missing",
                        path.display(),
                        manifest.storage_snapshot.path.display()
                    );
                    if std::fs::remove_file(&path).is_ok() {
                        swept.push(path);
                    }
                    continue;
                }
            }
            match self.load_manifest_file(&path) {
                Ok(manifest) => {
                    if !swept.is_empty() {
                        let _ = sync_dir(&self.manifest_dir);
                    }
                    return Ok(Some(manifest));
                }
                Err(error) => {
                    log::warn!(
                        "Skipping invalid checkpoint manifest {}: {}",
                        path.display(),
                        error
                    );
                }
            }
        }
        if !swept.is_empty() {
            let _ = sync_dir(&self.manifest_dir);
        }
        Ok(None)
    }

    /// Load a specific manifest by checkpoint ID
    pub fn load(&self, checkpoint_id: u64) -> Result<Option<CheckpointManifest>, String> {
        let path = self.manifest_path(checkpoint_id);
        if !path.exists() {
            return Ok(None);
        }
        self.load_manifest_file(&path).map(Some)
    }

    /// List all published manifests
    pub fn list_manifests(&self) -> Result<Vec<u64>, String> {
        if !self.manifest_dir.exists() {
            return Ok(Vec::new());
        }

        let mut ids: Vec<u64> = std::fs::read_dir(&self.manifest_dir)
            .map_err(|error| error.to_string())?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                let name = path.file_name()?.to_str()?;
                name.strip_prefix("manifest_")?
                    .strip_suffix(".postcard")?
                    .parse::<u64>()
                    .ok()
            })
            .collect();

        ids.sort();
        Ok(ids)
    }

    /// Remove manifests whose storage snapshot directory is gone.
    ///
    /// Retention deletes checkpoint directories after the successor
    /// manifest is published; a crash inside that window, or any
    /// later loss of the directory, leaves the manifest dangling.
    /// `load_latest` already skips such manifests (validation fails
    /// on the missing directory and the next older valid manifest
    /// wins), so sweeping is hygiene, not recovery: it stops every
    /// open from re-validating dead references and keeps the
    /// manifests directory a faithful index of surviving trees.
    /// Manifests that fail to decode are left in place; the load
    /// fallback owns them. Returns the number swept.
    pub fn sweep_dangling(&self) -> Result<usize, String> {
        if !self.manifest_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0usize;
        for id in self.list_manifests()? {
            let path = self.manifest_path(id);
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            // Decode without validation: the point is whether the
            // referenced directory exists at the current root, not
            // whether the snapshot still checksums (a
            // present-but-torn tree stays the loader fallback's
            // problem, never swept here).
            let Ok(mut manifest) = postcard::from_bytes::<CheckpointManifest>(&bytes) else {
                continue;
            };
            manifest.resolve_paths(&self.checkpoint_root());
            if manifest.storage_snapshot.path.exists() {
                continue;
            }
            std::fs::remove_file(&path).map_err(|error| error.to_string())?;
            removed += 1;
        }
        if removed > 0 {
            sync_dir(&self.manifest_dir).map_err(|error| error.to_string())?;
        }
        Ok(removed)
    }

    /// Get the safe LSN from the latest manifest
    pub fn latest_safe_lsn(&self) -> Result<CommitLsn, String> {
        self.load_latest()?
            .map(|m| m.safe_lsn)
            .ok_or_else(|| "No published manifest found".to_string())
    }

    /// Remove manifests older than the given checkpoint ID
    pub fn cleanup_old(&self, keep_newer_than: u64) -> Result<usize, String> {
        let mut removed = 0;
        for id in self.list_manifests()? {
            if id < keep_newer_than {
                let path = self.manifest_path(id);
                std::fs::remove_file(path).map_err(|error| error.to_string())?;
                removed += 1;
            }
        }

        // Sync directory
        if removed > 0 {
            sync_dir(&self.manifest_dir).map_err(|error| error.to_string())?;
        }

        Ok(removed)
    }
}

/// Path of `target` relative to `root` (both absolute), using `..`
/// components for the non-common root remainder. Relative targets
/// pass through unchanged.
fn relative_path_from(root: &Path, target: &Path) -> PathBuf {
    if !target.is_absolute() || !root.is_absolute() {
        return target.to_path_buf();
    }
    let root_parts: Vec<_> = root.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let mut common = 0usize;
    while common < root_parts.len()
        && common < target_parts.len()
        && root_parts[common] == target_parts[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for _ in common..root_parts.len() {
        out.push("..");
    }
    for part in &target_parts[common..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Re-anchor one stored path: relative paths join under the current
/// root; absolute paths keep their location unless the longest
/// existing suffix under the current root resolves the same tree
/// (the whole-database-copy case).
fn resolve_stored_path(checkpoint_root: &Path, stored: &Path) -> PathBuf {
    if stored.is_relative() {
        return checkpoint_root.join(stored);
    }
    let parts: Vec<_> = stored.components().collect();
    for skip in 1..parts.len() {
        let mut suffix = PathBuf::new();
        for part in &parts[skip..] {
            suffix.push(part.as_os_str());
        }
        let candidate = checkpoint_root.join(&suffix);
        if candidate.exists() {
            return candidate;
        }
    }
    stored.to_path_buf()
}

fn verify_file_reference(
    path: &Path,
    expected_size: u64,
    expected_checksum: u32,
    kind: &str,
) -> Result<(), String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Failed to read {kind} {}: {error}", path.display()))?;
    if bytes.len() as u64 != expected_size {
        return Err(format!("{kind} size mismatch: {}", path.display()));
    }
    if crc32fast::hash(&bytes) != expected_checksum {
        return Err(format!("{kind} checksum mismatch: {}", path.display()));
    }
    Ok(())
}

fn collect_storage_files(root: &Path) -> Result<Vec<StorageFileRef>, String> {
    fn visit(root: &Path, directory: &Path, files: &mut Vec<StorageFileRef>) -> Result<(), String> {
        for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.is_dir() {
                visit(root, &path, files)?;
                continue;
            }
            if !path.is_file() {
                continue;
            }
            // Derived files live next to the snapshot but are not part
            // of it (see is_derived_sidecar): inventorying them would
            // invalidate every manifest on the first open or write
            // after publish. Each carries its own integrity gate at
            // load (rebuild or discard on mismatch), so exclusion
            // loses no damage detection for authoritative data.
            if is_derived_sidecar(&path) {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
            let relative = path
                .strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_path_buf();
            files.push(StorageFileRef {
                path: relative,
                size_bytes: bytes.len() as u64,
                checksum: crc32fast::hash(&bytes),
            });
        }
        Ok(())
    }

    if !root.is_dir() {
        return Err(format!(
            "Storage snapshot directory does not exist: {}",
            root.display()
        ));
    }
    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn storage_files_checksum(files: &[StorageFileRef]) -> Result<u32, String> {
    let bytes = postcard::to_allocvec(files).map_err(|error| error.to_string())?;
    Ok(crc32fast::hash(&bytes))
}

/// Files inside a published checkpoint tree that are derived caches
/// or post-publish append logs, never authoritative snapshot content:
///
/// - `edge_wal.bin` table redo logs: commits append here after
///   publish and recovery replays them over the base.
/// - `timestamps.dense` (+ builder temp files): the dense timestamp
///   sidecar is rebuilt into the tree on the first open that finds
///   it missing; a corrupt copy is discarded and rebuilt from the
///   timestamp shards, which are inventoried.
/// - `id_indexer.disk` (+ temp files): the disk-tier id index is
///   spilled into the tree on heap-fallback loads; a mismatched tier
///   falls back to the inventoried baseline decode.
/// - `spill_*.spill`: recovery dirty-group spill images, rewritten
///   during WAL replay and absorbed by the next checkpoint flush;
///   a crash leaves them behind for the load-time sweep.
/// - `*.snapshot`: vertex column eviction snapshots, written at
///   checkpoint flush and rewritten as cache state evolves; the
///   loader validates each against the inventoried column pages and
///   discards mismatches.
///
/// Excluding them from both the recorded inventory and the live
/// comparison keeps a manifest valid across opens that rebuild or
/// rewrite caches inside its tree, while every authoritative file
/// stays size- and checksum-verified.
pub fn is_derived_sidecar(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name == "edge_wal.bin"
        || (name.starts_with("spill_") && name.ends_with(".spill"))
        || name == "timestamps.dense"
        || name.starts_with("timestamps.dense.")
        || name == "owners.dense"
        || name.starts_with("owners.dense.")
        || name.starts_with("owners.owners.tmp.")
        || name.starts_with("timestamps.densepatch.")
        || name.starts_with("owners.ownerspatch.")
        || name == "id_indexer.disk"
        || name.starts_with("id_indexer.disk.")
        || name.ends_with(".snapshot")
}

fn verify_storage_reference(reference: &StorageSnapshotRef) -> Result<(), String> {
    let actual = collect_storage_files(&reference.path)?;
    // Manifests published before derived files were excluded recorded
    // them in the inventory; filter the recorded side the same way so
    // those manifests stay verifiable against their authoritative
    // files.
    let recorded: Vec<StorageFileRef> = reference
        .files
        .iter()
        .filter(|file| !is_derived_sidecar(&file.path))
        .cloned()
        .collect();
    if actual != recorded {
        return Err(format!(
            "Storage snapshot file list mismatch: {}",
            reference.path.display()
        ));
    }
    let size_bytes: u64 = actual.iter().map(|file| file.size_bytes).sum();
    let recorded_size: u64 = recorded.iter().map(|file| file.size_bytes).sum();
    if size_bytes != recorded_size {
        return Err(format!(
            "Storage snapshot size mismatch: {}",
            reference.path.display()
        ));
    }
    let checksum = storage_files_checksum(&actual)?;
    let recorded_checksum = storage_files_checksum(&recorded)?;
    if checksum != recorded_checksum {
        return Err(format!(
            "Storage snapshot checksum mismatch: {}",
            reference.path.display()
        ));
    }

    for file in &actual {
        if file.path.is_absolute()
            || file
                .path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Err(format!(
                "Invalid storage snapshot file path: {}",
                file.path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_storage_snapshot_ref(temp_dir: &Path) -> StorageSnapshotRef {
        let snapshot_path = temp_dir.join("storage_snapshot");
        std::fs::create_dir_all(&snapshot_path).unwrap();
        std::fs::write(snapshot_path.join("checkpoint.meta"), b"checkpoint").unwrap();
        CheckpointManifest::storage_snapshot_from_directory(&snapshot_path, 1, 100, 50).unwrap()
    }

    fn create_test_outbox_snapshot_ref(temp_dir: &Path) -> OutboxSnapshotRef {
        let snapshot_path = temp_dir.join("outbox_snapshot.sqlite");
        std::fs::write(&snapshot_path, b"test").unwrap();
        OutboxSnapshotRef {
            path: snapshot_path,
            size_bytes: 4,
            checksum: crc32fast::hash(b"test"),
            materialized_lsn: CommitLsn::new(100),
        }
    }

    #[test]
    fn test_manifest_creation_and_validation() {
        let temp_dir = TempDir::new().unwrap();
        let storage_ref = create_test_storage_snapshot_ref(temp_dir.path());
        let outbox_ref = create_test_outbox_snapshot_ref(temp_dir.path());

        let manifest = CheckpointManifest::new(
            1,
            CommitLsn::new(100),
            storage_ref,
            Some(outbox_ref),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");

        assert!(manifest.validate().is_ok());
        assert_eq!(manifest.safe_lsn, CommitLsn::new(100));
        assert_eq!(manifest.storage_lsn, CommitLsn::new(100));
        assert_eq!(manifest.outbox_lsn, CommitLsn::new(100));
    }

    #[test]
    fn derived_sidecars_do_not_invalidate_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let snapshot_path = temp_dir.path().join("storage_snapshot");
        std::fs::create_dir_all(snapshot_path.join("edges")).unwrap();
        std::fs::write(snapshot_path.join("checkpoint.meta"), b"checkpoint").unwrap();
        // Record derived files as a pre-exclusion manifest would have,
        // then rebuild/rewrite them as a later open would.
        let dense = snapshot_path.join("edges").join("timestamps.dense");
        std::fs::write(&dense, b"dense-v1").unwrap();
        let mut storage_ref =
            CheckpointManifest::storage_snapshot_from_directory(&snapshot_path, 1, 100, 50)
                .unwrap();
        // Simulate a manifest published before derived files were
        // excluded: its recorded inventory contains the dense file.
        storage_ref.files.push(StorageFileRef {
            path: PathBuf::from("edges").join("timestamps.dense"),
            size_bytes: 8,
            checksum: crc32fast::hash(b"dense-v1"),
        });
        storage_ref.files.sort_by(|a, b| a.path.cmp(&b.path));
        storage_ref.size_bytes += 8;
        let manifest =
            CheckpointManifest::new(1, CommitLsn::new(100), storage_ref, None, Vec::new())
                .expect("checkpoint manifest should be created");
        assert!(manifest.validate().is_ok());
        std::fs::write(&dense, b"dense-v2-rebuilt").unwrap();
        std::fs::write(
            snapshot_path.join("edges").join("timestamps.dense.tmp.42"),
            b"tmp",
        )
        .unwrap();
        std::fs::write(snapshot_path.join("edges").join("id_indexer.disk"), b"tier").unwrap();
        std::fs::write(snapshot_path.join("edges").join("name.snapshot"), b"cache").unwrap();
        std::fs::write(snapshot_path.join("edges").join("edge_wal.bin"), b"redo").unwrap();
        assert!(
            manifest.validate().is_ok(),
            "derived sidecars rebuilt after publish must not invalidate the manifest"
        );
        // Authoritative content stays verified.
        std::fs::write(snapshot_path.join("checkpoint.meta"), b"tampered").unwrap();
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn test_safe_lsn_is_minimum() {
        let temp_dir = TempDir::new().unwrap();
        let storage_ref = create_test_storage_snapshot_ref(temp_dir.path());

        // Storage LSN is lower. The outbox snapshot must not be ahead of the
        // storage boundary in a combined manifest.
        let manifest1 = CheckpointManifest::new(
            1,
            CommitLsn::new(50),
            storage_ref.clone(),
            Some(OutboxSnapshotRef {
                path: temp_dir.path().join("outbox.sqlite"),
                size_bytes: 4,
                checksum: 0,
                materialized_lsn: CommitLsn::new(50),
            }),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");
        assert_eq!(manifest1.safe_lsn, CommitLsn::new(50));

        // Outbox LSN is lower
        let manifest2 = CheckpointManifest::new(
            2,
            CommitLsn::new(100),
            storage_ref,
            Some(OutboxSnapshotRef {
                path: temp_dir.path().join("outbox2.sqlite"),
                size_bytes: 4,
                checksum: 0,
                materialized_lsn: CommitLsn::new(20),
            }),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");
        assert_eq!(manifest2.safe_lsn, CommitLsn::new(20));
    }

    #[test]
    fn enabled_outbox_without_snapshot_keeps_wal_reclaim_boundary_at_zero() {
        let temp_dir = TempDir::new().unwrap();
        let manifest = CheckpointManifest::new_with_outbox(
            1,
            CommitLsn::new(100),
            create_test_storage_snapshot_ref(temp_dir.path()),
            None,
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");

        assert_eq!(manifest.safe_lsn, CommitLsn::ZERO);
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn test_manifest_save_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let storage_ref = create_test_storage_snapshot_ref(temp_dir.path());
        let outbox_ref = create_test_outbox_snapshot_ref(temp_dir.path());

        let manifest = CheckpointManifest::new(
            1,
            CommitLsn::new(100),
            storage_ref,
            Some(outbox_ref),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");

        let manifest_path = temp_dir.path().join("test_manifest.postcard");
        manifest.save_atomic(&manifest_path).unwrap();

        let loaded = CheckpointManifest::load(&manifest_path).unwrap();
        assert_eq!(loaded.checkpoint_id, manifest.checkpoint_id);
        assert_eq!(loaded.safe_lsn, manifest.safe_lsn);
    }

    fn create_storage_snapshot_ref(temp_dir: &Path, checkpoint_seq: u64) -> StorageSnapshotRef {
        let snapshot_path = temp_dir.join(format!("storage_snapshot_{}", checkpoint_seq));
        std::fs::create_dir_all(&snapshot_path).unwrap();
        std::fs::write(snapshot_path.join("checkpoint.meta"), b"checkpoint").unwrap();
        CheckpointManifest::storage_snapshot_from_directory(&snapshot_path, checkpoint_seq, 100, 50)
            .unwrap()
    }

    #[test]
    fn test_manifest_manager() {
        let temp_dir = TempDir::new().unwrap();
        let manager = CheckpointManifestManager::new(temp_dir.path());
        manager.init().unwrap();

        let storage_ref1 = create_storage_snapshot_ref(temp_dir.path(), 1);
        let storage_ref2 = create_storage_snapshot_ref(temp_dir.path(), 2);
        let outbox_ref = create_test_outbox_snapshot_ref(temp_dir.path());

        let manifest1 = CheckpointManifest::new(
            1,
            CommitLsn::new(100),
            storage_ref1,
            Some(outbox_ref.clone()),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");
        let manifest2 = CheckpointManifest::new(
            2,
            CommitLsn::new(100),
            storage_ref2,
            Some(outbox_ref),
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");

        manager.publish(&manifest1).unwrap();
        manager.publish(&manifest2).unwrap();

        let latest = manager.load_latest().unwrap().unwrap();
        assert_eq!(latest.checkpoint_id, 2);
        assert_eq!(latest.safe_lsn, CommitLsn::new(100));

        let safe_lsn = manager.latest_safe_lsn().unwrap();
        assert_eq!(safe_lsn, CommitLsn::new(100));

        let manifests = manager.list_manifests().unwrap();
        assert_eq!(manifests, vec![1, 2]);
    }

    #[test]
    fn dangling_manifest_falls_back_then_sweeps() {
        let temp_dir = TempDir::new().unwrap();
        let manager = CheckpointManifestManager::new(temp_dir.path().join("manifests"));
        manager.init().unwrap();

        let storage_ref1 = create_storage_snapshot_ref(temp_dir.path(), 1);
        let snapshot2_path = temp_dir.path().join("storage_snapshot_2");
        let storage_ref2 = create_storage_snapshot_ref(temp_dir.path(), 2);

        let manifest1 =
            CheckpointManifest::new(1, CommitLsn::new(100), storage_ref1, None, Vec::new())
                .expect("checkpoint manifest should be created");
        let manifest2 =
            CheckpointManifest::new(2, CommitLsn::new(100), storage_ref2, None, Vec::new())
                .expect("checkpoint manifest should be created");
        manager.publish(&manifest1).unwrap();
        manager.publish(&manifest2).unwrap();

        // Retention removed the newest tree but crashed before its
        // manifest: load_latest must fall back to the older valid
        // manifest and sweep the dangling file inline, so every
        // loader stops re-validating the dead reference. The
        // explicit sweep afterwards finds nothing left.
        std::fs::remove_dir_all(&snapshot2_path).unwrap();
        let latest = manager.load_latest().unwrap().unwrap();
        assert_eq!(latest.checkpoint_id, 1);

        assert_eq!(manager.sweep_dangling().unwrap(), 0);
        assert_eq!(manager.list_manifests().unwrap(), vec![1]);
        assert_eq!(manager.load_latest().unwrap().unwrap().checkpoint_id, 1);
        assert_eq!(manager.sweep_dangling().unwrap(), 0);
    }

    #[test]
    fn published_manifest_survives_whole_database_relocation() {
        let origin = TempDir::new().unwrap();
        let relocated = TempDir::new().unwrap();
        let origin_root = origin.path().join("checkpoint");
        let manager_a = CheckpointManifestManager::new(origin_root.join("manifests"));
        manager_a.init().unwrap();
        let storage_ref = create_storage_snapshot_ref(&origin_root, 1);
        let manifest =
            CheckpointManifest::new(1, CommitLsn::new(100), storage_ref, None, Vec::new())
                .expect("checkpoint manifest should be created");
        manager_a.publish(&manifest).unwrap();

        // Move the whole checkpoint tree (manifests plus snapshots)
        // to a new root, as a whole-database copy would.
        let relocated_root = relocated.path().join("checkpoint");
        std::fs::create_dir_all(&relocated_root).unwrap();
        for entry in std::fs::read_dir(&origin_root).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = relocated_root.join(entry.file_name());
            if from.is_dir() {
                std::fs::create_dir_all(&to).unwrap();
                for inner in std::fs::read_dir(&from).unwrap() {
                    let inner = inner.unwrap();
                    std::fs::copy(inner.path(), to.join(inner.file_name())).unwrap();
                }
            } else {
                std::fs::copy(&from, &to).unwrap();
            }
        }

        let manager_b = CheckpointManifestManager::new(relocated_root.join("manifests"));
        let loaded = manager_b
            .load_latest()
            .unwrap()
            .expect("relocated manifest must load");
        assert_eq!(
            loaded.storage_snapshot.path,
            relocated_root.join("storage_snapshot_1")
        );
        // The surviving manifest must not be swept as dangling.
        assert_eq!(manager_b.sweep_dangling().unwrap(), 0);
        assert_eq!(manager_b.list_manifests().unwrap(), vec![1]);
    }

    #[test]
    fn test_checksum_verification() {
        let temp_dir = TempDir::new().unwrap();
        let storage_ref = create_test_storage_snapshot_ref(temp_dir.path());

        let mut manifest =
            CheckpointManifest::new(1, CommitLsn::new(100), storage_ref, None, Vec::new())
                .expect("checkpoint manifest should be created");

        assert!(manifest.verify_checksum().expect("checksum should compute"));

        // Corrupt the manifest
        manifest.checkpoint_id = 999;
        assert!(!manifest.verify_checksum().expect("checksum should compute"));
    }

    #[test]
    fn test_snapshot_timestamp_fix_and_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let storage_ref = create_test_storage_snapshot_ref(temp_dir.path());

        // Plain construction keeps the legacy shape (no snapshot field).
        let legacy = CheckpointManifest::new(
            1,
            CommitLsn::new(100),
            storage_ref.clone(),
            None,
            Vec::new(),
        )
        .expect("checkpoint manifest should be created");
        assert_eq!(legacy.snapshot_timestamp, None);

        // The checkpoint path stamps the true input snapshot, fixing the
        // LSN-scale misplacement, and the stamped manifest round-trips with
        // a valid checksum.
        let stamped =
            CheckpointManifest::new(1, CommitLsn::new(100), storage_ref, None, Vec::new())
                .expect("checkpoint manifest should be created")
                .with_snapshot_timestamp(40)
                .expect("snapshot stamp should apply");
        assert_eq!(stamped.max_commit_timestamp, 40);
        assert_eq!(stamped.snapshot_timestamp, Some(40));
        assert!(stamped.validate().is_ok());

        let path = temp_dir.path().join("stamped.postcard");
        stamped.save_atomic(&path).unwrap();
        let loaded = CheckpointManifest::load(&path).unwrap();
        assert_eq!(loaded.snapshot_timestamp, Some(40));
        assert_eq!(loaded.max_commit_timestamp, 40);
    }
}
