//! Derived dense timestamp mapping for bounded-residency edge loads.
//!
//! Timestamp shard files stay the authoritative checkpoint format; this
//! sidecar is a derived, sparse, fixed-width index over them. Entry `id`
//! lives at `HEADER_SIZE + id * 16` as two little-endian `u64`s
//! (`create_ts`, `delete_ts`); a zero `create_ts` means absent (valid
//! creation timestamps are never zero).

use crate::edge::edge_table::mvcc::EdgeTimestamps;
use crate::engine::page_frames::{FrameGuard, FrameKind, register_frame_at};
use linkrs_core::types::{EdgeId, Timestamp};
use linkrs_core::{StorageError, StorageResult};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const ENTRY_SIZE: u64 = 16;
pub(crate) const HEADER_SIZE: u64 = 64;
const MAGIC: &[u8; 8] = b"LRTSDS01";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DenseHeader {
    pub count: u64,
    pub tombstones: u64,
    pub max_create: u64,
    pub max_edge_id: u64,
    /// Earliest deletion stamp among tombstoned rows;
    /// `Timestamp::MAX` when the sidecar holds no tombstone.
    pub min_delete: Timestamp,
    /// Latest deletion stamp among tombstoned rows; zero when none.
    /// Valid deletion stamps are never zero, so a zero pair with a
    /// nonzero tombstone count marks a sidecar written before bounds
    /// were recorded and forces a streaming recompute on open.
    pub max_delete: Timestamp,
}

#[derive(Debug)]
pub(crate) struct DenseBacking {
    mmap: memmap2::Mmap,
    pub path: PathBuf,
    pub header: DenseHeader,
    _guard: Option<Arc<FrameGuard>>,
}

impl DenseBacking {
    pub(crate) fn open(path: &Path) -> StorageResult<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let file = File::open(path).map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let len = file
            .metadata()
            .map_err(|e| StorageError::io_error(format!("Failed to stat {}: {}", path.display(), e)))?
            .len();
        if len < HEADER_SIZE {
            return Err(StorageError::deserialize_error(format!(
                "timestamp dense sidecar {} is too short: {} bytes",
                path.display(),
                len
            )));
        }
        // SAFETY: the sidecar is a read-only derived file replaced by
        // atomic rename; no writer mutates a mapped inode in place.
        let mmap = unsafe { memmap2::Mmap::map(&file) }
            .map_err(|e| StorageError::io_error(format!("Failed to map {}: {}", path.display(), e)))?;
        let header = decode_header(&mmap[..HEADER_SIZE as usize])?;
        // An empty sidecar (no entries were ever inserted) is header
        // only: its zeroed max_edge_id addresses nothing.
        let needed = if header.count == 0 {
            HEADER_SIZE
        } else {
            HEADER_SIZE
                .checked_add(header.max_edge_id.saturating_add(1).saturating_mul(ENTRY_SIZE))
                .unwrap_or(u64::MAX)
        };
        if len < needed || (len - HEADER_SIZE) % ENTRY_SIZE != 0 {
            return Err(StorageError::deserialize_error(format!(
                "timestamp dense sidecar {} length {} cannot address max edge {}",
                path.display(),
                len,
                header.max_edge_id
            )));
        }
        let addr = mmap.as_ptr() as usize;
        let guard = register_frame_at(
            FrameKind::EdgeMappedGroup,
            len,
            false,
            addr,
            len,
        );
        Ok(Some(Self {
            mmap,
            path: path.to_path_buf(),
            header,
            _guard: Some(guard),
        }))
    }

    #[inline]
    pub(crate) fn get(&self, edge_id: EdgeId) -> Option<EdgeTimestamps> {
        if header_is_empty(&self.header) || edge_id.0 > self.header.max_edge_id {
            return None;
        }
        let offset = HEADER_SIZE.checked_add(edge_id.0.checked_mul(ENTRY_SIZE)?)? as usize;
        let bytes = self.mmap.get(offset..offset + ENTRY_SIZE as usize)?;
        decode_entry(bytes)
    }

    #[inline]
    pub(crate) fn exists(&self, edge_id: EdgeId) -> bool {
        self.get(edge_id).is_some()
    }

    /// Mapped file length in bytes. The mapping payload is file-backed:
    /// untouched pages cost no resident bytes, so this is size, not
    /// residency.
    pub(crate) fn file_bytes(&self) -> usize {
        self.mmap.len()
    }

    /// Freshly sampled resident bytes of this mapping. The same pages
    /// feed the global sampled total under the edge-mapped kind, so
    /// this reading is attribution, never an addition to it.
    pub(crate) fn sampled_resident_bytes(&self) -> u64 {
        crate::engine::page_frames::sample_resident_range(self.mmap.as_ptr() as usize, self.mmap.len() as u64)
    }
}

fn decode_header(bytes: &[u8]) -> StorageResult<DenseHeader> {
    if bytes.len() < HEADER_SIZE as usize || &bytes[..8] != MAGIC {
        return Err(StorageError::deserialize_error(
            "bad timestamp dense sidecar magic",
        ));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("header width"));
    if version != VERSION {
        return Err(StorageError::deserialize_error(format!(
            "unsupported timestamp dense sidecar version {}",
            version
        )));
    }
    let read_u64 = |at: usize| -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().expect("header width"))
    };
    Ok(DenseHeader {
        count: read_u64(16),
        tombstones: read_u64(24),
        max_create: read_u64(32),
        max_edge_id: read_u64(40),
        min_delete: read_u64(48),
        max_delete: read_u64(56),
    })
}

fn encode_header(header: DenseHeader) -> [u8; HEADER_SIZE as usize] {
    let mut out = [0u8; HEADER_SIZE as usize];
    out[..8].copy_from_slice(MAGIC);
    out[8..12].copy_from_slice(&VERSION.to_le_bytes());
    out[16..24].copy_from_slice(&header.count.to_le_bytes());
    out[24..32].copy_from_slice(&header.tombstones.to_le_bytes());
    out[32..40].copy_from_slice(&header.max_create.to_le_bytes());
    out[40..48].copy_from_slice(&header.max_edge_id.to_le_bytes());
    out[48..56].copy_from_slice(&header.min_delete.to_le_bytes());
    out[56..64].copy_from_slice(&header.max_delete.to_le_bytes());
    out
}

#[inline]
fn encode_entry(ts: EdgeTimestamps) -> [u8; ENTRY_SIZE as usize] {
    let mut out = [0u8; ENTRY_SIZE as usize];
    out[..8].copy_from_slice(&ts.create_ts.to_le_bytes());
    out[8..16].copy_from_slice(&ts.delete_ts.to_le_bytes());
    out
}

fn header_is_empty(header: &DenseHeader) -> bool {
    header.count == 0
}

#[inline]
fn decode_entry(bytes: &[u8]) -> Option<EdgeTimestamps> {
    let create_ts = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    if create_ts == 0 {
        return None;
    }
    let delete_ts = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    Some(EdgeTimestamps {
        create_ts,
        delete_ts,
    })
}

/// Streaming builder that writes the sparse sidecar one entry at a time.
pub(crate) struct DenseBuilder {
    file: File,
    temp_path: PathBuf,
    final_path: PathBuf,
    count: u64,
    tombstones: u64,
    max_create: Timestamp,
    max_edge_id: u64,
    min_delete: Timestamp,
    max_delete: Timestamp,
}

impl DenseBuilder {
    pub(crate) fn create(path: &Path) -> StorageResult<Self> {
        let temp_path = path.with_extension(format!("dense.tmp.{}", std::process::id()));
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
            .map_err(|e| StorageError::io_error(format!("Failed to write dense header: {}", e)))?;
        Ok(Self {
            file,
            temp_path,
            final_path: path.to_path_buf(),
            count: 0,
            tombstones: 0,
            max_create: 0,
            max_edge_id: 0,
            min_delete: Timestamp::MAX,
            max_delete: 0,
        })
    }

    pub(crate) fn insert(&mut self, edge_id: EdgeId, ts: EdgeTimestamps) -> StorageResult<()> {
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
            .map_err(|e| StorageError::io_error(format!("Failed to read dense entry: {}", e)))?;
        if read == existing.len() {
            if let Some(prev) = decode_entry(&existing) {
                if prev.create_ts != ts.create_ts || prev.delete_ts != ts.delete_ts {
                    return Err(StorageError::deserialize_error(format!(
                        "duplicate timestamp shard entry for edge {:?}",
                        edge_id
                    )));
                }
                return Ok(());
            }
        }
        let encoded = encode_entry(ts);
        self.file
            .write_all_at(&encoded, offset)
            .map_err(|e| StorageError::io_error(format!("Failed to write dense entry: {}", e)))?;
        self.count += 1;
        if ts.delete_ts != Timestamp::MAX {
            self.tombstones += 1;
            if ts.delete_ts < self.min_delete {
                self.min_delete = ts.delete_ts;
            }
            if ts.delete_ts > self.max_delete {
                self.max_delete = ts.delete_ts;
            }
        }
        if ts.create_ts > self.max_create {
            self.max_create = ts.create_ts;
        }
        if edge_id.0 > self.max_edge_id {
            self.max_edge_id = edge_id.0;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> StorageResult<()> {
        let header = encode_header(DenseHeader {
            count: self.count,
            tombstones: self.tombstones,
            max_create: self.max_create,
            max_edge_id: self.max_edge_id,
            min_delete: self.min_delete,
            max_delete: self.max_delete,
        });
        self.file
            .write_all_at(&header, 0)
            .map_err(|e| StorageError::io_error(format!("Failed to write dense header: {}", e)))?;
        self.file
            .sync_all()
            .map_err(|e| StorageError::io_error(format!("Failed to sync dense sidecar: {}", e)))?;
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

impl Drop for DenseBuilder {
    fn drop(&mut self) {
        if self.temp_path.exists() && self.temp_path != self.final_path {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Copy a source dense sidecar (if needed) and patch overlay mutations into
/// the target file, then rewrite its header. Returns `true` when a dense
/// sidecar exists at the target afterwards.
pub(crate) fn sync_dense_to(
    source: Option<&Path>,
    target: &Path,
    overlay: impl Iterator<Item = (EdgeId, EdgeTimestamps)>,
    removed: impl Iterator<Item = EdgeId>,
    header: DenseHeader,
) -> StorageResult<bool> {
    let source = source.filter(|path| path.exists());
    let Some(source) = source else {
        return Ok(false);
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to create {}: {}",
                parent.display(),
                e
            ))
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
        let tmp = target.with_extension(format!("densepatch.tmp.{}", std::process::id()));
        if tmp.exists() {
            std::fs::remove_file(&tmp).map_err(|e| {
                StorageError::io_error(format!(
                    "Failed to clear {}: {}",
                    tmp.display(),
                    e
                ))
            })?;
        }
        std::fs::copy(source, &tmp).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to copy dense sidecar {} -> {}: {}",
                source.display(),
                tmp.display(),
                e
            ))
        })?;
        tmp
    } else {
        if target.exists() {
            std::fs::remove_file(target).map_err(|e| {
                StorageError::io_error(format!(
                    "Failed to replace {}: {}",
                    target.display(),
                    e
                ))
            })?;
        }
        std::fs::copy(source, target).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to copy dense sidecar {} -> {}: {}",
                source.display(),
                target.display(),
                e
            ))
        })?;
        target.to_path_buf()
    };
    let patched = patch_dense_file(&work_path, overlay.iter().copied(), removed.iter().copied(), header);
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

fn patch_dense_file(
    target: &Path,
    overlay: impl Iterator<Item = (EdgeId, EdgeTimestamps)>,
    removed: impl Iterator<Item = EdgeId>,
    header: DenseHeader,
) -> StorageResult<()> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", target.display(), e))
        })?;
    let mut max_edge_id = header.max_edge_id;
    for edge_id in removed {
        let offset = HEADER_SIZE + edge_id.0 * ENTRY_SIZE;
        file.write_all_at(&[0u8; ENTRY_SIZE as usize], offset)
            .map_err(|e| StorageError::io_error(format!("Failed to clear dense entry: {}", e)))?;
    }
    for (edge_id, ts) in overlay {
        max_edge_id = max_edge_id.max(edge_id.0);
        let offset = HEADER_SIZE + edge_id.0 * ENTRY_SIZE;
        file.write_all_at(&encode_entry(ts), offset)
            .map_err(|e| StorageError::io_error(format!("Failed to patch dense entry: {}", e)))?;
    }
    let mut encoded = header;
    encoded.max_edge_id = max_edge_id;
    file.write_all_at(&encode_header(encoded), 0)
        .map_err(|e| StorageError::io_error(format!("Failed to patch dense header: {}", e)))?;
    file.sync_all()
        .map_err(|e| StorageError::io_error(format!("Failed to sync dense sidecar: {}", e)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(create: Timestamp, delete: Timestamp) -> EdgeTimestamps {
        EdgeTimestamps {
            create_ts: create,
            delete_ts: delete,
        }
    }

    fn build(path: &Path) {
        let mut builder = DenseBuilder::create(path).expect("builder");
        builder.insert(EdgeId(0), ts(10, Timestamp::MAX)).expect("insert 0");
        builder.insert(EdgeId(2), ts(11, 50)).expect("insert 2");
        builder.insert(EdgeId(5), ts(12, 30)).expect("insert 5");
        builder.finish().expect("finish");
    }

    #[test]
    fn builder_roundtrip_and_header_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("timestamps.dense");
        build(&path);
        let backing = DenseBacking::open(&path)
            .expect("open")
            .expect("dense present");
        assert_eq!(backing.header.count, 3);
        assert_eq!(backing.header.tombstones, 2);
        assert_eq!(backing.header.min_delete, 30);
        assert_eq!(backing.header.max_delete, 50);
        assert_eq!(backing.header.max_create, 12);
        assert_eq!(backing.header.max_edge_id, 5);
        assert_eq!(backing.get(EdgeId(0)).expect("id0").create_ts, 10);
        assert_eq!(backing.get(EdgeId(2)).expect("id2").delete_ts, 50);
        assert_eq!(backing.get(EdgeId(5)).expect("id5").delete_ts, 30);
        assert!(backing.get(EdgeId(1)).is_none());
        assert!(backing.get(EdgeId(9)).is_none());
    }

    #[test]
    fn conflicting_duplicate_insert_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("timestamps.dense");
        let mut builder = DenseBuilder::create(&path).expect("builder");
        builder.insert(EdgeId(1), ts(10, Timestamp::MAX)).expect("insert");
        assert!(builder.insert(EdgeId(1), ts(11, Timestamp::MAX)).is_err());
    }

    #[test]
    fn bad_magic_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("timestamps.dense");
        std::fs::write(&path, [0xABu8; 128]).expect("write garbage");
        assert!(DenseBacking::open(&path).is_err());
    }

    #[test]
    fn empty_sidecar_opens_and_reads_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("timestamps.dense");
        let builder = DenseBuilder::create(&path).expect("builder");
        builder.finish().expect("finish");
        let backing = DenseBacking::open(&path)
            .expect("open")
            .expect("dense present");
        assert_eq!(backing.header.count, 0);
        assert_eq!(backing.header.tombstones, 0);
        assert_eq!(backing.header.min_delete, Timestamp::MAX);
        assert_eq!(backing.header.max_delete, 0);
        assert!(backing.get(EdgeId(0)).is_none());
    }

    #[test]
    fn truncated_sidecar_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("timestamps.dense");
        build(&path);
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for truncate");
        file.set_len(32).expect("truncate");
        drop(file);
        assert!(DenseBacking::open(&path).is_err());
    }
}
