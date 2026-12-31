//! checkpoint.meta text-format codec: save, parse, file collection and
//! checksum verification for checkpoint directories.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use linkrs_core::types::Timestamp;
use linkrs_core::{StorageError, StorageResult};
use linkrs_transaction::wal::Lsn;

use crate::engine::persistence_coordinator::PersistenceCoordinator;
use crate::persistence::dirty_page::IncrementalCheckpointMeta;

pub const CHECKPOINT_FORMAT_VERSION: u32 = 1;
pub const INCREMENTAL_CHECKPOINT_FORMAT_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckpointFileEntry {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) checksum: u32,
}

#[derive(Debug, Clone)]
pub struct CheckpointInfo {
    pub checkpoint_id: u64,
    pub lsn: Lsn,
    pub timestamp: Timestamp,
}

impl PersistenceCoordinator {
    pub(super) fn save_checkpoint_metadata(
        &self,
        dir: &Path,
        checkpoint: &linkrs_transaction::wal::Checkpoint,
        data: &crate::engine::persistence_coordinator::CheckpointData,
        files: &[CheckpointFileEntry],
    ) -> StorageResult<()> {
        self.save_checkpoint_metadata_extended(dir, checkpoint, data, files, None)
    }

    pub(super) fn save_checkpoint_metadata_extended(
        &self,
        dir: &Path,
        checkpoint: &linkrs_transaction::wal::Checkpoint,
        data: &crate::engine::persistence_coordinator::CheckpointData,
        files: &[CheckpointFileEntry],
        incremental: Option<&IncrementalCheckpointMeta>,
    ) -> StorageResult<()> {
        use std::fs::File;
        use std::io::Write;

        let metadata_path = dir.join("checkpoint.meta");
        let mut file = File::create(metadata_path)?;

        let version = if incremental.is_some() {
            INCREMENTAL_CHECKPOINT_FORMAT_VERSION
        } else {
            CHECKPOINT_FORMAT_VERSION
        };
        writeln!(file, "format_version={}", version)?;
        writeln!(file, "checkpoint_id={}", checkpoint.seq)?;
        writeln!(file, "timestamp={}", checkpoint.timestamp)?;
        writeln!(file, "wal_lsn={}", checkpoint.lsn.0)?;
        writeln!(file, "vertex_count={}", data.vertex_count)?;
        writeln!(file, "edge_count={}", data.edge_count)?;
        writeln!(file, "data_size={}", data.data_size)?;
        writeln!(file, "created_at={:?}", SystemTime::now())?;
        if let Some(meta) = incremental {
            writeln!(file, "strategy={}", meta.strategy.as_str())?;
            if let Some(base) = meta.base_checkpoint_id {
                writeln!(file, "base_checkpoint_id={}", base)?;
            }
            writeln!(file, "dirty_pages={}", meta.dirty_pages.len())?;
            for page in &meta.dirty_pages {
                writeln!(
                    file,
                    "dirty_page={}:{}",
                    page.component.as_str(),
                    page.page_id
                )?;
            }
            for (page, checksum) in &meta.page_checksums {
                writeln!(
                    file,
                    "page_checksum={}:{}:{}",
                    page.component.as_str(),
                    page.page_id,
                    checksum
                )?;
            }
            writeln!(file, "total_pages={}", meta.total_pages)?;
            writeln!(file, "dirty_ratio={}", meta.dirty_ratio)?;
        } else {
            writeln!(file, "strategy=full")?;
        }
        for entry in files {
            writeln!(
                file,
                "file={}|{}|{}",
                entry.path.display(),
                entry.size,
                entry.checksum
            )?;
        }
        file.sync_all()?;

        Ok(())
    }

    pub(crate) fn collect_checkpoint_files(root: &Path) -> StorageResult<Vec<CheckpointFileEntry>> {
        Ok(Self::collect_checkpoint_files_reusing(root, &std::collections::HashMap::new())?.0)
    }

    /// Collect file entries for a freshly flushed checkpoint tree,
    /// reusing previous-checkpoint checksums for carried edge tables.
    /// Carryover hardlinks the previous checkpoint files verbatim, so a
    /// carried file with the previous entry's size is byte-identical by
    /// construction and re-reading it to recompute the CRC would only
    /// re-read the whole database per checkpoint. Touched files and any
    /// size mismatch fall through to the read-and-hash path.
    pub(super) fn collect_checkpoint_files_for_new_checkpoint(
        &self,
        root: &Path,
    ) -> StorageResult<(Vec<CheckpointFileEntry>, u64)> {
        let reuse = self.previous_carried_file_entries(root);
        Self::collect_checkpoint_files_reusing(root, &reuse)
    }

    fn previous_carried_file_entries(
        &self,
        root: &Path,
    ) -> std::collections::HashMap<PathBuf, CheckpointFileEntry> {
        let mut reuse = std::collections::HashMap::new();
        // Carried table names come from the shard manifest the flush just
        // wrote into the new tree; anything unreadable disables edge reuse
        // (index bundle reuse below does not depend on it).
        let manifest_path = root.join("data").join("edges").join("_shard_manifest.json");
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            return reuse;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return reuse;
        };
        let Some(carried) = value.get("carried").and_then(|v| v.as_array()) else {
            return reuse;
        };
        let carried_prefixes: Vec<PathBuf> = carried
            .iter()
            .filter_map(|v| v.as_str())
            .map(|name| PathBuf::from("data").join("edges").join(name))
            .collect();
        let previous = match self.manifest_manager.load_latest() {
            Ok(Some(manifest)) => manifest.checkpoint_id,
            _ => return reuse,
        };
        let previous_dir = self
            .config
            .checkpoint_dir
            .join(format!("checkpoint_{}", previous));
        let Ok((_, files)) = self.load_checkpoint_metadata(&previous_dir) else {
            return reuse;
        };
        // Sealed index generation bundles are immutable and export by
        // hardlink, so unchanged generations are byte-identical to the
        // previous checkpoint's files and reuse their checksums the same
        // way carried edge tables do. The manifest directory is rewritten
        // per checkpoint and stays on the read-and-hash path.
        let index_root = PathBuf::from("data").join("indexes");
        let index_manifests = index_root.join("native_index_manifests");
        for entry in files {
            let carried_edge = carried_prefixes.iter().any(|p| entry.path.starts_with(p));
            let carried_index = entry.path.starts_with(&index_root)
                && !entry.path.starts_with(&index_manifests);
            if carried_edge || carried_index {
                reuse.insert(entry.path.clone(), entry);
            }
        }
        reuse
    }

    /// One-pass collection for a freshly flushed tree: inventory,
    /// checksum and fsync happen together, and the data-directory byte
    /// total is reported from the same walk so callers need no second
    /// traversal. Carried files with a matching size reuse the previous
    /// checksum and skip both the read and the sync (they were synced by
    /// the checkpoint that produced them); derived sidecars are counted
    /// in the byte total but neither inventoried nor synced, since they
    /// are discardable caches. Checksums and syncs run in parallel;
    /// directories sync after their files, children first.
    fn collect_checkpoint_files_reusing(
        root: &Path,
        reuse: &std::collections::HashMap<PathBuf, CheckpointFileEntry>,
    ) -> StorageResult<(Vec<CheckpointFileEntry>, u64)> {
        use rayon::prelude::*;
        struct Task {
            path: PathBuf,
            relative: PathBuf,
            previous: Option<CheckpointFileEntry>,
            derived: bool,
        }
        fn visit(
            root: &Path,
            directory: &Path,
            reuse: &std::collections::HashMap<PathBuf, CheckpointFileEntry>,
            tasks: &mut Vec<Task>,
            directories: &mut Vec<PathBuf>,
            data_bytes: &mut u64,
        ) -> StorageResult<()> {
            directories.push(directory.to_path_buf());
            for item in std::fs::read_dir(directory)? {
                let item = item?;
                let path = item.path();
                if path.is_dir() {
                    visit(root, &path, reuse, tasks, directories, data_bytes)?;
                } else if path.is_file() {
                    let relative: PathBuf = path
                        .strip_prefix(root)
                        .map_err(|error| {
                            StorageError::invalid_operation(format!(
                                "checkpoint file is outside its root: {}",
                                error
                            ))
                        })?
                        .to_path_buf();
                    let in_data = relative
                        .components()
                        .next()
                        .is_some_and(|c| c.as_os_str() == "data");
                    if in_data {
                        *data_bytes = data_bytes
                            .saturating_add(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
                    }
                    // Derived sidecars (eviction snapshots, dense
                    // timestamp and id-tier caches, spill images,
                    // table redo logs) are rewritten or pruned
                    // between opens by design; inventorying them
                    // would let a routine prune brick the next open
                    // when verification reads a now-missing file.
                    // Authoritative files stay fully inventoried.
                    let derived = linkrs_sync::checkpoint_manifest::is_derived_sidecar(&path);
                    let previous = if derived {
                        None
                    } else {
                        reuse.get(&relative).cloned()
                    };
                    tasks.push(Task {
                        path,
                        relative,
                        previous,
                        derived,
                    });
                }
            }
            Ok(())
        }

        let mut tasks = Vec::new();
        let mut directories = Vec::new();
        let mut data_bytes = 0u64;
        visit(
            root,
            root,
            reuse,
            &mut tasks,
            &mut directories,
            &mut data_bytes,
        )?;
        let mut entries: Vec<CheckpointFileEntry> = tasks
            .into_par_iter()
            .map(|task| -> StorageResult<Option<CheckpointFileEntry>> {
                if task.derived {
                    return Ok(None);
                }
                if let Some(previous) = &task.previous {
                    if matches!(std::fs::metadata(&task.path), Ok(m) if m.len() == previous.size) {
                        return Ok(Some(previous.clone()));
                    }
                }
                let bytes = std::fs::read(&task.path)?;
                // Hardlinked files (carried tables, exported index bundles)
                // share inodes whose contents were synced when first
                // written (seal/flush) or by the checkpoint that produced
                // them; re-syncing every link only re-pays fsync latency.
                // Directory syncs below still cover link durability.
                #[cfg(unix)]
                let already_linked = std::fs::metadata(&task.path)
                    .map(|m| {
                        use std::os::unix::fs::MetadataExt;
                        m.nlink() > 1
                    })
                    .unwrap_or(false);
                #[cfg(not(unix))]
                let already_linked = false;
                if !already_linked {
                    linkrs_core::fs::sync_file(&task.path)?;
                }
                Ok(Some(CheckpointFileEntry {
                    path: task.relative,
                    size: bytes.len() as u64,
                    checksum: crc32fast::hash(&bytes),
                }))
            })
            .collect::<StorageResult<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        for directory in directories.iter().rev() {
            super::fs_util::sync_directory(directory)?;
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok((entries, data_bytes))
    }

    pub(super) fn verify_checkpoint_files(
        checkpoint_dir: &Path,
        files: &[CheckpointFileEntry],
    ) -> StorageResult<()> {
        use std::io::Read as _;
        'files: for entry in files {
            if entry.path.is_absolute()
                || entry
                    .path
                    .components()
                    .any(|component| component == std::path::Component::ParentDir)
            {
                return Err(StorageError::deserialize_error(format!(
                    "Invalid checkpoint file path: {}",
                    entry.path.display()
                )));
            }
            let path = checkpoint_dir.join(&entry.path);
            // Derived sidecars recorded by older inventories may
            // legitimately be gone (pruned tampered caches) or
            // rewritten (eviction snapshots) since publish: they
            // are discardable caches guarded at their own load
            // sites, never a reason to refuse the open. Only
            // authoritative files fail verification.
            let derived = linkrs_sync::checkpoint_manifest::is_derived_sidecar(&entry.path);
            // Stream the file through the checksum in bounded chunks:
            // authoritative files can be the largest in the tree, and
            // reading each one whole spikes open-time memory by the
            // biggest file on every candidate the resolver tries.
            let mut reader = match std::fs::File::open(&path) {
                Ok(file) => std::io::BufReader::with_capacity(256 * 1024, file),
                Err(error) if derived && error.kind() == std::io::ErrorKind::NotFound => {
                    log::warn!(
                        "derived checkpoint sidecar {} recorded in inventory is missing; discarding cache, opening anyway",
                        path.display()
                    );
                    continue 'files;
                }
                Err(error) => return Err(error.into()),
            };
            let mut hasher = crc32fast::Hasher::new();
            let mut total_bytes: u64 = 0;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        hasher.update(&buffer[..read]);
                        total_bytes = total_bytes.saturating_add(read as u64);
                    }
                    Err(error) => {
                        if derived {
                            log::warn!(
                                "derived checkpoint sidecar {} unreadable during verification; discarding cache, opening anyway: {error}",
                                path.display()
                            );
                            continue 'files;
                        }
                        return Err(error.into());
                    }
                }
            }
            if total_bytes != entry.size || hasher.finalize() != entry.checksum {
                if derived {
                    log::warn!(
                        "derived checkpoint sidecar {} changed since publish; discarding cache, opening anyway",
                        path.display()
                    );
                    continue 'files;
                }
                return Err(StorageError::deserialize_error(format!(
                    "Checkpoint file verification failed: {}",
                    entry.path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn load_checkpoint_metadata(
        &self,
        dir: &Path,
    ) -> StorageResult<(CheckpointInfo, Vec<CheckpointFileEntry>)> {
        use std::fs::File;
        use std::io::{BufRead, BufReader};

        let metadata_path = dir.join("checkpoint.meta");
        let file = File::open(metadata_path)?;
        let reader = BufReader::new(file);

        let mut checkpoint_id: Option<u64> = None;
        let mut lsn: Option<u64> = None;
        let mut timestamp: Option<Timestamp> = None;
        let mut format_version: Option<u32> = None;
        let mut files = Vec::new();

        for line in reader.lines() {
            let line = line?;
            let parts: Vec<&str> = line.splitn(2, '=').collect();
            if parts.len() != 2 {
                return Err(StorageError::deserialize_error(format!(
                    "Invalid checkpoint metadata line: {}",
                    line
                )));
            }

            match parts[0] {
                "format_version" => {
                    format_version = Some(parts[1].parse().map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "Invalid format_version in checkpoint metadata: {}",
                            e
                        ))
                    })?);
                }
                "checkpoint_id" => {
                    checkpoint_id = Some(parts[1].parse().map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "Invalid checkpoint_id in checkpoint metadata: {}",
                            e
                        ))
                    })?);
                }
                "wal_lsn" => {
                    lsn = Some(parts[1].parse().map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "Invalid wal_lsn in checkpoint metadata: {}",
                            e
                        ))
                    })?);
                }
                "timestamp" => {
                    timestamp = Some(parts[1].parse().map_err(|e| {
                        StorageError::deserialize_error(format!(
                            "Invalid timestamp in checkpoint metadata: {}",
                            e
                        ))
                    })?);
                }
                "file" => {
                    let mut fields = parts[1].rsplitn(3, '|');
                    let checksum = fields.next().and_then(|value| value.parse::<u32>().ok());
                    let size = fields.next().and_then(|value| value.parse::<u64>().ok());
                    let path = fields.next().map(PathBuf::from);
                    match (path, size, checksum) {
                        (Some(path), Some(size), Some(checksum)) => {
                            files.push(CheckpointFileEntry {
                                path,
                                size,
                                checksum,
                            })
                        }
                        _ => {
                            return Err(StorageError::deserialize_error(
                                "Invalid file entry in checkpoint metadata".to_string(),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }

        let format_version = format_version.ok_or_else(|| {
            StorageError::deserialize_error(
                "Missing format_version in checkpoint metadata".to_string(),
            )
        })?;
        if format_version != CHECKPOINT_FORMAT_VERSION
            && format_version != INCREMENTAL_CHECKPOINT_FORMAT_VERSION
        {
            return Err(StorageError::deserialize_error(format!(
                "Unsupported checkpoint format version: {}",
                format_version
            )));
        }
        if files.is_empty() {
            return Err(StorageError::deserialize_error(
                "Checkpoint metadata contains no files".to_string(),
            ));
        }

        let checkpoint_id = checkpoint_id.ok_or_else(|| {
            StorageError::deserialize_error(
                "Missing checkpoint_id in checkpoint metadata".to_string(),
            )
        })?;
        let lsn = lsn.ok_or_else(|| {
            StorageError::deserialize_error("Missing wal_lsn in checkpoint metadata".to_string())
        })?;

        Ok((
            CheckpointInfo {
                checkpoint_id,
                lsn: Lsn::new(lsn),
                timestamp: timestamp.unwrap_or(0),
            },
            files,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A checkpoint.meta written before derived sidecars were
    /// excluded from the inventory lists `{column}.snapshot`
    /// files that a later open legitimately pruned. Verification
    /// must discard the missing cache and pass; a missing
    /// authoritative file still refuses.
    #[test]
    fn verify_tolerates_missing_derived_sidecar_but_not_authoritative() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("columns.bin"), b"authoritative").unwrap();
        let authoritative = CheckpointFileEntry {
            path: PathBuf::from("columns.bin"),
            size: 13,
            checksum: crc32fast::hash(b"authoritative"),
        };
        let missing_snapshot = CheckpointFileEntry {
            path: PathBuf::from("data/vertices/label_1/shard_0/id.snapshot"),
            size: 499_982,
            checksum: 558_161_692,
        };
        PersistenceCoordinator::verify_checkpoint_files(
            dir.path(),
            &[authoritative.clone(), missing_snapshot.clone()],
        )
        .expect("missing derived sidecar must not refuse the open");

        // Rewritten derived sidecar (checksum drift) also discards.
        let snapshot_path = dir.path().join(&missing_snapshot.path);
        std::fs::create_dir_all(snapshot_path.parent().unwrap()).unwrap();
        std::fs::write(&snapshot_path, b"rewritten cache").unwrap();
        PersistenceCoordinator::verify_checkpoint_files(
            dir.path(),
            &[authoritative.clone(), missing_snapshot.clone()],
        )
        .expect("changed derived sidecar must not refuse the open");

        // Authoritative damage still refuses.
        std::fs::remove_file(dir.path().join("columns.bin")).unwrap();
        assert!(
            PersistenceCoordinator::verify_checkpoint_files(
                dir.path(),
                &[authoritative, missing_snapshot],
            )
            .is_err(),
            "missing authoritative file must refuse verification"
        );
    }

    #[test]
    fn collect_skips_derived_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("columns.bin"), b"data").unwrap();
        std::fs::write(dir.path().join("name.snapshot"), b"cache").unwrap();
        std::fs::write(dir.path().join("timestamps.dense"), b"cache").unwrap();
        std::fs::write(dir.path().join("edge_wal.bin"), b"redo").unwrap();
        let entries =
            PersistenceCoordinator::collect_checkpoint_files(dir.path()).expect("collect");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("columns.bin"));
    }
}
