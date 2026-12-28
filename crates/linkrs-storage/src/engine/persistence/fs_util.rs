//! Shared filesystem durability helpers: recursive tree and single
//! directory fsync. Used by the checkpoint writer and the snapshot manager.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn write_tree(root: &Path) {
        std::fs::create_dir_all(root.join("forward_chunks")).expect("mkdir");
        std::fs::write(root.join("forward_chunks/chunk_0.bin"), b"chunk-zero")
            .expect("write chunk");
        std::fs::write(root.join("forward_chunks/chunk_index.bin"), b"index").expect("write index");
        std::fs::write(root.join("chunk_9.bin.tmp"), b"transient").expect("write tmp");
    }

    #[test]
    fn clone_tree_copies_regular_files_and_skips_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src");
        let dest = dir.path().join("dst");
        write_tree(&source);
        clone_tree(&source, &dest, false).expect("clone");
        assert_eq!(
            std::fs::read(dest.join("forward_chunks/chunk_0.bin")).expect("read dest"),
            b"chunk-zero"
        );
        assert!(!dest.join("chunk_9.bin.tmp").exists());
        // Rewriting the source in place must not alias the clone.
        std::fs::write(source.join("forward_chunks/chunk_0.bin"), b"mutated!!")
            .expect("mutate source");
        assert_eq!(
            std::fs::read(dest.join("forward_chunks/chunk_0.bin")).expect("read dest again"),
            b"chunk-zero"
        );
    }

    #[test]
    fn clone_tree_hardlink_mode_shares_inode_and_skips_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src");
        let dest = dir.path().join("dst");
        write_tree(&source);
        std::fs::write(source.join("index.wal"), b"wal").expect("write wal");
        clone_tree(&source, &dest, true).expect("hardlink clone");
        assert!(!dest.join("index.wal").exists());
        let src_meta =
            std::fs::metadata(source.join("forward_chunks/chunk_0.bin")).expect("src meta");
        let dst_meta =
            std::fs::metadata(dest.join("forward_chunks/chunk_0.bin")).expect("dst meta");
        assert_eq!(src_meta.ino(), dst_meta.ino());
    }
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

/// Clone a whole directory tree into `dest` (which must not alias
/// `source`; an existing destination tree is replaced). Regular files
/// are cloned with reflink (copy-on-write block sharing) where the
/// filesystem supports it and copied otherwise, so the destination is
/// content-independent of the source afterwards. With
/// `hardlink_first`, files are hardlinked first and only fall back to
/// reflink/copy when linking fails — reserved for sources that are
/// immutable by construction (already-published checkpoint bundles,
/// sealed generation bundles), where sharing the inode cannot alias a
/// later mutation. Transient `*.tmp` files and `index.wal` (in
/// hardlink mode) are skipped. Every cloned file and directory is
/// synced before returning.
pub(crate) fn clone_tree(source: &Path, dest: &Path, hardlink_first: bool) -> StorageResult<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    clone_dir(source, dest, hardlink_first, &mut dirs)?;
    for directory in dirs.iter().rev() {
        sync_directory(directory)?;
    }
    Ok(())
}

fn clone_dir(
    source: &Path,
    dest: &Path,
    hardlink_first: bool,
    dirs: &mut Vec<std::path::PathBuf>,
) -> StorageResult<()> {
    std::fs::create_dir_all(dest)?;
    dirs.push(dest.to_path_buf());
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            clone_dir(&path, &dest.join(&name), hardlink_first, dirs)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(linkrs_core::StorageError::io_error(format!(
                "clone_tree source {} contains non-regular entry {}",
                source.display(),
                path.display()
            )));
        }
        if name.ends_with(".tmp") || (hardlink_first && name == "index.wal") {
            continue;
        }
        clone_file(&path, &dest.join(&name), hardlink_first)?;
    }
    Ok(())
}

fn clone_file(source: &Path, dest: &Path, hardlink_first: bool) -> StorageResult<()> {
    if hardlink_first && std::fs::hard_link(source, dest).is_ok() {
        linkrs_core::fs::sync_file(dest)?;
        return Ok(());
    }
    let mut src = std::fs::File::open(source)?;
    let mut dst = std::fs::File::create(dest)?;
    #[cfg(target_os = "linux")]
    {
        // FICLONE shares extents copy-on-write; any failure (filesystem
        // without reflink support, cross-device, …) falls back to a
        // plain copy below.
        let cloned = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) };
        if cloned == 0 {
            dst.sync_all()?;
            return Ok(());
        }
        src.seek(SeekFrom::Start(0))?;
        dst.seek(SeekFrom::Start(0))?;
        dst.set_len(0)?;
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = src.read(&mut buf)?;
        if read == 0 {
            break;
        }
        dst.write_all(&buf[..read])?;
    }
    dst.sync_all()?;
    Ok(())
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
