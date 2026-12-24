//! Derived dense owner mapping for bounded-residency edge loads.
//!
//! The owner segment table stays the in-memory overlay for write-time
//! routing; this sidecar is a derived, fixed-width `edge_id -> group`
//! index over the same id space. Entry `id` lives at
//! `HEADER_SIZE + id * 4` as one little-endian `u32` storing
//! owner+1; zero (the sparse-hole value) means absent. The file is rebuilt or
//! discarded whenever it mismatches, never trusted over topology.

use crate::edge::edge_table::core::owner::EdgeOwnerMap;
use crate::engine::page_frames::{register_frame_at, FrameGuard, FrameKind};
use linkrs_core::types::EdgeId;
use linkrs_core::{StorageError, StorageResult};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const ENTRY_SIZE: u64 = 4;
pub(crate) const HEADER_SIZE: u64 = 64;
const MAGIC: &[u8; 8] = b"LROWDS01";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OwnerDenseHeader {
    pub count: u64,
    pub max_edge_id: u64,
}

#[derive(Debug)]
pub(crate) struct OwnerDenseBacking {
    mmap: memmap2::Mmap,
    pub path: PathBuf,
    pub header: OwnerDenseHeader,
    _guard: Option<Arc<FrameGuard>>,
}

impl OwnerDenseBacking {
    pub(crate) fn open(path: &Path) -> StorageResult<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let file = File::open(path).map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let len = file
            .metadata()
            .map_err(|e| {
                StorageError::io_error(format!("Failed to stat {}: {}", path.display(), e))
            })?
            .len();
        if len < HEADER_SIZE {
            return Err(StorageError::deserialize_error(format!(
                "owner dense sidecar {} is too short: {} bytes",
                path.display(),
                len
            )));
        }
        // SAFETY: the sidecar is a read-only derived file replaced by
        // atomic rename; no writer mutates a mapped inode in place
        // other than the patch sync, which writes entries before the
        // header and keeps every patched value a legal owner slot.
        let mmap = unsafe { memmap2::Mmap::map(&file) }.map_err(|e| {
            StorageError::io_error(format!("Failed to map {}: {}", path.display(), e))
        })?;
        let header = decode_header(&mmap[..HEADER_SIZE as usize])?;
        let needed = if header.count == 0 {
            HEADER_SIZE
        } else {
            HEADER_SIZE
                .checked_add(
                    header
                        .max_edge_id
                        .saturating_add(1)
                        .saturating_mul(ENTRY_SIZE),
                )
                .unwrap_or(u64::MAX)
        };
        if len < needed || (len - HEADER_SIZE) % ENTRY_SIZE != 0 {
            return Err(StorageError::deserialize_error(format!(
                "owner dense sidecar {} length {} cannot address max edge {}",
                path.display(),
                len,
                header.max_edge_id
            )));
        }
        let addr = mmap.as_ptr() as usize;
        let guard = register_frame_at(FrameKind::EdgeMappedGroup, len, false, addr, len);
        Ok(Some(Self {
            mmap,
            path: path.to_path_buf(),
            header,
            _guard: Some(guard),
        }))
    }

    #[inline]
    pub(crate) fn get(&self, edge_id: EdgeId) -> Option<u32> {
        if self.header.count == 0 || edge_id.0 > self.header.max_edge_id {
            return None;
        }
        let offset = HEADER_SIZE.checked_add(edge_id.0.checked_mul(ENTRY_SIZE)?)? as usize;
        let bytes = self.mmap.get(offset..offset + ENTRY_SIZE as usize)?;
        // Entries store owner+1: sparse holes read back as zero,
        // which is the absent marker, while group zero stays a
        // valid stored value (encoded as one).
        let stored = u32::from_le_bytes(bytes.try_into().ok()?);
        (stored != 0).then(|| stored - 1)
    }

    #[inline]
    pub(crate) fn exists(&self, edge_id: EdgeId) -> bool {
        self.get(edge_id).is_some()
    }

    pub(crate) fn file_bytes(&self) -> usize {
        self.mmap.len()
    }

    pub(crate) fn sampled_resident_bytes(&self) -> u64 {
        crate::engine::page_frames::sample_resident_range(
            self.mmap.as_ptr() as usize,
            self.mmap.len() as u64,
        )
    }
}

fn decode_header(bytes: &[u8]) -> StorageResult<OwnerDenseHeader> {
    if bytes.len() < HEADER_SIZE as usize || &bytes[..8] != MAGIC {
        return Err(StorageError::deserialize_error(
            "bad owner dense sidecar magic",
        ));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("header width"));
    if version != VERSION {
        return Err(StorageError::deserialize_error(format!(
            "unsupported owner dense sidecar version {}",
            version
        )));
    }
    let read_u64 = |at: usize| -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().expect("header width"))
    };
    Ok(OwnerDenseHeader {
        count: read_u64(16),
        max_edge_id: read_u64(40),
    })
}

fn encode_header(header: OwnerDenseHeader) -> [u8; HEADER_SIZE as usize] {
    let mut out = [0u8; HEADER_SIZE as usize];
    out[..8].copy_from_slice(MAGIC);
    out[8..12].copy_from_slice(&VERSION.to_le_bytes());
    out[16..24].copy_from_slice(&header.count.to_le_bytes());
    out[40..48].copy_from_slice(&header.max_edge_id.to_le_bytes());
    out
}

/// Streaming builder that writes the sparse sidecar one entry at a time.
pub(crate) struct OwnerDenseBuilder {
    file: File,
    temp_path: PathBuf,
    final_path: PathBuf,
    count: u64,
    max_edge_id: u64,
}

impl OwnerDenseBuilder {
    pub(crate) fn create(path: &Path) -> StorageResult<Self> {
        let temp_path = path.with_extension(format!("owners.tmp.{}", std::process::id()));
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&temp_path)
            .map_err(|e| {
                StorageError::io_error(format!("Failed to create {}: {}", temp_path.display(), e))
            })?;
        file.write_all_at(&[0u8; HEADER_SIZE as usize], 0)
            .map_err(|e| StorageError::io_error(format!("Failed to write owner header: {}", e)))?;
        Ok(Self {
            file,
            temp_path,
            final_path: path.to_path_buf(),
            count: 0,
            max_edge_id: 0,
        })
    }

    pub(crate) fn insert(&mut self, edge_id: EdgeId, owner: u32) -> StorageResult<()> {
        if owner == EdgeOwnerMap::UNASSIGNED {
            return Err(StorageError::deserialize_error(format!(
                "owner entry for edge {:?} carries the unassigned sentinel",
                edge_id
            )));
        }
        let offset = HEADER_SIZE
            .checked_add(edge_id.0.checked_mul(ENTRY_SIZE).ok_or_else(|| {
                StorageError::deserialize_error(format!("edge id overflow: {:?}", edge_id))
            })?)
            .ok_or_else(|| {
                StorageError::deserialize_error(format!("edge id overflow: {:?}", edge_id))
            })?;
        let mut existing = [0u8; ENTRY_SIZE as usize];
        let read = self
            .file
            .read_at(&mut existing, offset)
            .map_err(|e| StorageError::io_error(format!("Failed to read owner entry: {}", e)))?;
        if read == existing.len() {
            let prev_stored = u32::from_le_bytes(existing);
            if prev_stored == owner + 1 {
                return Ok(());
            }
            if prev_stored != 0 {
                return Err(StorageError::deserialize_error(format!(
                    "duplicate owner entry for edge {:?}",
                    edge_id
                )));
            }
        }
        self.file
            .write_all_at(&(owner + 1).to_le_bytes(), offset)
            .map_err(|e| StorageError::io_error(format!("Failed to write owner entry: {}", e)))?;
        self.count += 1;
        if edge_id.0 > self.max_edge_id {
            self.max_edge_id = edge_id.0;
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> StorageResult<()> {
        let header = encode_header(OwnerDenseHeader {
            count: self.count,
            max_edge_id: self.max_edge_id,
        });
        self.file
            .write_all_at(&header, 0)
            .map_err(|e| StorageError::io_error(format!("Failed to write owner header: {}", e)))?;
        self.file
            .sync_all()
            .map_err(|e| StorageError::io_error(format!("Failed to sync owner sidecar: {}", e)))?;
        std::fs::rename(&self.temp_path, &self.final_path).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to publish {} -> {}: {}",
                self.temp_path.display(),
                self.final_path.display(),
                e
            ))
        })
    }
}

impl Drop for OwnerDenseBuilder {
    fn drop(&mut self) {
        if self.temp_path.exists() && self.temp_path != self.final_path {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Copy a source owner sidecar (if needed) and patch overlay mutations
/// into the target file, then rewrite its header. Returns `true` when
/// an owner sidecar exists at the target afterwards.
pub(crate) fn sync_owner_dense_to(
    source: Option<&Path>,
    target: &Path,
    overlay: impl Iterator<Item = (EdgeId, u32)>,
    removed: impl Iterator<Item = EdgeId>,
    header: OwnerDenseHeader,
) -> StorageResult<bool> {
    let source = source.filter(|path| path.exists());
    let Some(source) = source else {
        return Ok(false);
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            StorageError::io_error(format!("Failed to create {}: {}", parent.display(), e))
        })?;
    }
    // Checkpoint trees share inodes through carryover hardlinks, so
    // the target path may alias a published tree even when it differs
    // from the source path. Never patch through an existing directory
    // entry: unlink first when copying across, and patch a temp copy
    // for same-path syncs, publishing by rename so no published inode
    // is ever mutated in place.
    let overlay: Vec<_> = overlay.collect();
    let removed: Vec<_> = removed.collect();
    let same_path = source == target;
    let work_path: PathBuf = if same_path {
        let tmp = target.with_extension(format!("ownerspatch.tmp.{}", std::process::id()));
        if tmp.exists() {
            std::fs::remove_file(&tmp).map_err(|e| {
                StorageError::io_error(format!("Failed to clear {}: {}", tmp.display(), e))
            })?;
        }
        std::fs::copy(source, &tmp).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to copy owner sidecar {} -> {}: {}",
                source.display(),
                tmp.display(),
                e
            ))
        })?;
        tmp
    } else {
        if target.exists() {
            std::fs::remove_file(target).map_err(|e| {
                StorageError::io_error(format!("Failed to replace {}: {}", target.display(), e))
            })?;
        }
        std::fs::copy(source, target).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to copy owner sidecar {} -> {}: {}",
                source.display(),
                target.display(),
                e
            ))
        })?;
        target.to_path_buf()
    };
    let patched = patch_owner_file(
        &work_path,
        overlay.iter().copied(),
        removed.iter().copied(),
        header,
    );
    match patched {
        Ok(()) => {
            if same_path {
                std::fs::rename(&work_path, target).map_err(|e| {
                    StorageError::io_error(format!(
                        "Failed to publish {} -> {}: {}",
                        work_path.display(),
                        target.display(),
                        e
                    ))
                })?;
            }
            Ok(true)
        }
        Err(e) => {
            if same_path {
                let _ = std::fs::remove_file(&work_path);
            }
            Err(e)
        }
    }
}

fn patch_owner_file(
    target: &Path,
    overlay: impl Iterator<Item = (EdgeId, u32)>,
    removed: impl Iterator<Item = EdgeId>,
    header: OwnerDenseHeader,
) -> StorageResult<()> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", target.display(), e))
        })?;
    let mut max_edge_id = header.max_edge_id;
    let unassigned = 0u32.to_le_bytes();
    for edge_id in removed {
        let offset = HEADER_SIZE + edge_id.0 * ENTRY_SIZE;
        file.write_all_at(&unassigned, offset)
            .map_err(|e| StorageError::io_error(format!("Failed to clear owner entry: {}", e)))?;
    }
    for (edge_id, owner) in overlay {
        max_edge_id = max_edge_id.max(edge_id.0);
        let offset = HEADER_SIZE + edge_id.0 * ENTRY_SIZE;
        file.write_all_at(&(owner + 1).to_le_bytes(), offset)
            .map_err(|e| StorageError::io_error(format!("Failed to patch owner entry: {}", e)))?;
    }
    let mut encoded = header;
    encoded.max_edge_id = max_edge_id;
    file.write_all_at(&encode_header(encoded), 0)
        .map_err(|e| StorageError::io_error(format!("Failed to patch owner header: {}", e)))?;
    file.sync_all()
        .map_err(|e| StorageError::io_error(format!("Failed to sync owner sidecar: {}", e)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(path: &Path) {
        let mut builder = OwnerDenseBuilder::create(path).expect("builder");
        builder.insert(EdgeId(0), 3).expect("insert 0");
        builder.insert(EdgeId(2), 5).expect("insert 2");
        builder.insert(EdgeId(7), 5).expect("insert 7");
        builder.finish().expect("finish");
    }

    #[test]
    fn builder_roundtrip_and_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("owners.dense");
        build(&path);
        let backing = OwnerDenseBacking::open(&path)
            .expect("open")
            .expect("dense present");
        assert_eq!(backing.header.count, 3);
        assert_eq!(backing.header.max_edge_id, 7);
        assert_eq!(backing.get(EdgeId(0)), Some(3));
        assert_eq!(backing.get(EdgeId(2)), Some(5));
        assert_eq!(backing.get(EdgeId(7)), Some(5));
        assert_eq!(backing.get(EdgeId(1)), None);
        assert_eq!(backing.get(EdgeId(9)), None);
    }

    #[test]
    fn conflicting_duplicate_insert_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("owners.dense");
        let mut builder = OwnerDenseBuilder::create(&path).expect("builder");
        builder.insert(EdgeId(1), 2).expect("insert");
        assert!(builder.insert(EdgeId(1), 3).is_err());
    }

    #[test]
    fn bad_magic_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("owners.dense");
        std::fs::write(&path, [0xABu8; 128]).expect("write garbage");
        assert!(OwnerDenseBacking::open(&path).is_err());
    }

    #[test]
    fn truncated_sidecar_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("owners.dense");
        build(&path);
        let file = OpenOptions::new().write(true).open(&path).expect("open");
        file.set_len(32).expect("truncate");
        drop(file);
        assert!(OwnerDenseBacking::open(&path).is_err());
    }

    #[test]
    fn sync_patches_overlay_and_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("owners.dense");
        build(&source);
        let target = dir.path().join("next").join("owners.dense");
        let patched = sync_owner_dense_to(
            Some(&source),
            &target,
            [(EdgeId(3), 9u32), (EdgeId(2), 8u32)].into_iter(),
            [EdgeId(0)].into_iter(),
            OwnerDenseHeader {
                count: 4,
                max_edge_id: 7,
            },
        )
        .expect("sync");
        assert!(patched);
        let backing = OwnerDenseBacking::open(&target)
            .expect("open")
            .expect("dense present");
        assert_eq!(backing.get(EdgeId(0)), None);
        assert_eq!(backing.get(EdgeId(2)), Some(8));
        assert_eq!(backing.get(EdgeId(3)), Some(9));
        assert_eq!(backing.get(EdgeId(7)), Some(5));
    }
}
