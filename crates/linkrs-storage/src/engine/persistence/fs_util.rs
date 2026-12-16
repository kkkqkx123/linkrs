//! Shared filesystem durability helpers: recursive tree and single
//! directory fsync. Used by the checkpoint writer and the snapshot manager.

use std::path::Path;

use linkrs_core::fs::sync_dir;
use linkrs_core::StorageResult;

/// Recursively fsync every file under `root`, then each directory bottom-up.
pub(crate) fn sync_tree(root: &Path) -> StorageResult<()> {
    fn visit(directory: &Path) -> StorageResult<()> {
        for item in std::fs::read_dir(directory)? {
            let path = item?.path();
            if path.is_dir() {
                visit(&path)?;
            } else if path.is_file() {
                linkrs_core::fs::sync_file(path)?;
            }
        }
        sync_directory(directory)
    }

    visit(root)
}

/// Like [`sync_tree`], but skips files last modified before `threshold`.
/// Checkpoint carryover hardlinks previous-checkpoint files into the new
/// tree; those inodes were already fsynced by that checkpoint, so only
/// files written by the current flush need syncing. The threshold is
/// the current checkpoint's start (with slack for coarse timestamps):
/// files written by this flush always carry a later mtime, and any
/// borderline file is synced redundantly rather than skipped.
/// Directories still sync bottom-up so new entries stay durable.
pub(crate) fn sync_tree_modified_since(
    root: &Path,
    threshold: std::time::SystemTime,
) -> StorageResult<()> {
    fn visit(directory: &Path, threshold: std::time::SystemTime) -> StorageResult<()> {
        for item in std::fs::read_dir(directory)? {
            let path = item?.path();
            if path.is_dir() {
                visit(&path, threshold)?;
            } else if path.is_file() {
                let fresh = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|mtime| mtime >= threshold)
                    .unwrap_or(true);
                if fresh {
                    linkrs_core::fs::sync_file(path)?;
                }
            }
        }
        sync_directory(directory)
    }

    visit(root, threshold)
}

/// fsync a single directory entry so rename/create operations are durable.
pub(crate) fn sync_directory(directory: &Path) -> StorageResult<()> {
    sync_dir(directory).map_err(|error| {
        linkrs_core::StorageError::io_error(format!(
            "Failed to sync directory {}: {}",
            directory.display(),
            error
        ))
    })?;
    Ok(())
}
