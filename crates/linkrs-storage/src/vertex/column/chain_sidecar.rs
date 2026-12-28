//! Segmented version-chain sidecar (v2): per-chunk chain segments behind
//! a resident index.
//!
//! Layout, everything little-endian:
//! - magic `LINKVC02` (8 bytes)
//! - segment count (u32)
//! - per segment: chunk index (u32), body offset (u64), body length (u32),
//!   body CRC32 (u32), entry count (u32), stamp count (u32), then the
//!   stamp table of `(local row u32, current-from u64)` pairs — the
//!   visibility stamp each chained row's current value starts at, so the
//!   open path installs visibility without decoding any segment body
//! - segment bodies concatenated in index order; each body is the
//!   postcard encoding of one chunk's rows as
//!   `Vec<(local u32, Vec<(start_ts u64, end_ts u64, Option<Value>)>)>`
//!
//! Opening parses only the header and index (small fixed records plus
//! the stamp tables) over a mapping; segment bodies stay untouched until
//! a time-travel read or a covering write loads that chunk's segment,
//! which verifies the body CRC before decoding. There is no legacy
//! whole-file format branch: a sidecar whose magic does not match is
//! rejected loudly.

use std::path::Path;
use std::sync::Arc;

use linkrs_core::{StorageError, StorageResult};

/// Magic prefix of segmented version-chain sidecars.
pub const CHAIN_SIDECAR_MAGIC: [u8; 8] = *b"LINKVC02";

/// One segment's index record.
#[derive(Debug, Clone)]
pub struct ChainSegmentIndex {
    pub chunk_idx: u32,
    pub offset: u64,
    pub len: u32,
    pub crc32: u32,
    pub entry_count: u32,
    /// `(local row, current value start_ts)` per chained row, in body order.
    pub stamps: Vec<(u32, u64)>,
}

/// One segment body staged for encoding: the postcard bytes plus the
/// stamp table and entry count the index records for it.
#[derive(Debug, Clone)]
pub struct ChainSegmentData {
    pub chunk_idx: u32,
    pub body: Vec<u8>,
    pub entry_count: u32,
    pub stamps: Vec<(u32, u64)>,
}

/// Mapped segmented sidecar: shared mapping plus its parsed index.
/// Clones share the mapping, so per-chunk segment references are cheap.
#[derive(Debug)]
pub struct ChainSidecarFile {
    map: Arc<memmap2::Mmap>,
    segments: Vec<ChainSegmentIndex>,
}

fn sidecar_error(message: String) -> StorageError {
    StorageError::deserialize_error(format!("version-chain sidecar corrupt: {}", message))
}

/// Encode segments into sidecar bytes (header, index, bodies). Pure:
/// callers persist atomically through the shadow-file discipline.
pub fn encode_chain_sidecar(segments: &[ChainSegmentData]) -> Vec<u8> {
    let mut index = Vec::new();
    let mut bodies = Vec::new();
    // Body offsets are absolute file offsets, so the header+index size
    // must be known first: index size depends only on stamp counts.
    let mut index_len = 8usize + 4;
    for seg in segments {
        index_len += 4 + 8 + 4 + 4 + 4 + 4 + seg.stamps.len() * (4 + 8);
    }
    let mut offset = index_len as u64;
    for seg in segments {
        index.extend_from_slice(&seg.chunk_idx.to_le_bytes());
        index.extend_from_slice(&offset.to_le_bytes());
        index.extend_from_slice(&(seg.body.len() as u32).to_le_bytes());
        index.extend_from_slice(&crc32fast::hash(&seg.body).to_le_bytes());
        index.extend_from_slice(&seg.entry_count.to_le_bytes());
        index.extend_from_slice(&(seg.stamps.len() as u32).to_le_bytes());
        for (local, current_from) in &seg.stamps {
            index.extend_from_slice(&local.to_le_bytes());
            index.extend_from_slice(&current_from.to_le_bytes());
        }
        bodies.extend_from_slice(&seg.body);
        offset += seg.body.len() as u64;
    }
    let mut out = Vec::with_capacity(index_len + bodies.len());
    out.extend_from_slice(&CHAIN_SIDECAR_MAGIC);
    out.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    out.extend_from_slice(&index);
    out.extend_from_slice(&bodies);
    out
}

impl ChainSidecarFile {
    /// Open and parse the index. Bodies are not read, CRC-checked or
    /// decoded here; structural problems in the header/index fail loudly.
    pub fn parse(path: &Path) -> StorageResult<Self> {
        let file = std::fs::File::open(path).map_err(|e| {
            StorageError::io_error(format!(
                "version-chain sidecar {} unreadable: {}",
                path.display(),
                e
            ))
        })?;
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|e| {
            StorageError::io_error(format!(
                "version-chain sidecar {} unreadable: {}",
                path.display(),
                e
            ))
        })?;
        Self::parse_map(Arc::new(map))
    }

    /// Parse header and index over an existing mapping (used when the
    /// freshly written sidecar is re-opened to refresh segment refs).
    pub fn parse_map(map: Arc<memmap2::Mmap>) -> StorageResult<Self> {
        let bytes: &[u8] = &map;
        if bytes.len() < 12 {
            return Err(sidecar_error(format!(
                "truncated header in {} bytes",
                bytes.len()
            )));
        }
        if bytes[..8] != CHAIN_SIDECAR_MAGIC {
            return Err(sidecar_error(
                "unrecognized magic: segmented version-chain sidecars start with LINKVC02; \
                 rebuild the checkpoint from a compatible source"
                    .to_string(),
            ));
        }
        let segment_count =
            u32::from_le_bytes(bytes[8..12].try_into().expect("width checked")) as usize;
        let mut cursor = 12usize;
        let take =
            |bytes: &[u8], cursor: &mut usize, len: usize, field: &str| -> StorageResult<()> {
                if len > bytes.len().saturating_sub(*cursor) {
                    return Err(sidecar_error(format!(
                        "{} length {} exceeds remaining {}",
                        field,
                        len,
                        bytes.len().saturating_sub(*cursor)
                    )));
                }
                *cursor += len;
                Ok(())
            };
        let take_u32 = |bytes: &[u8], cursor: &mut usize| -> StorageResult<u32> {
            take(bytes, cursor, 4, "index field")?;
            Ok(u32::from_le_bytes(
                bytes[*cursor - 4..*cursor]
                    .try_into()
                    .expect("width checked"),
            ))
        };
        let mut segments = Vec::with_capacity(segment_count.min(1 << 16));
        for seg_no in 0..segment_count {
            let chunk_idx = take_u32(bytes, &mut cursor)?;
            take(bytes, &mut cursor, 8, "segment offset")?;
            let offset =
                u64::from_le_bytes(bytes[cursor - 8..cursor].try_into().expect("width checked"));
            let len = take_u32(bytes, &mut cursor)?;
            let crc32 = take_u32(bytes, &mut cursor)?;
            let entry_count = take_u32(bytes, &mut cursor)?;
            let stamp_count = take_u32(bytes, &mut cursor)? as usize;
            if stamp_count > 1 << 20 {
                return Err(sidecar_error(format!(
                    "segment {} stamp count {} is implausible",
                    seg_no, stamp_count
                )));
            }
            let mut stamps = Vec::with_capacity(stamp_count);
            for _ in 0..stamp_count {
                let local = take_u32(bytes, &mut cursor)?;
                take(bytes, &mut cursor, 8, "stamp value")?;
                let current_from = u64::from_le_bytes(
                    bytes[cursor - 8..cursor].try_into().expect("width checked"),
                );
                stamps.push((local, current_from));
            }
            let _ = seg_no;
            segments.push(ChainSegmentIndex {
                chunk_idx,
                offset,
                len,
                crc32,
                entry_count,
                stamps,
            });
        }
        // Bodies must tile the remainder exactly, in index order.
        let mut expected = cursor as u64;
        for seg in &segments {
            if seg.offset != expected {
                return Err(sidecar_error(format!(
                    "segment for chunk {} starts at {} but bodies tile from {}",
                    seg.chunk_idx, seg.offset, expected
                )));
            }
            expected += seg.len as u64;
        }
        if expected != bytes.len() as u64 {
            return Err(sidecar_error(format!(
                "segment bodies end at {} but file holds {} bytes",
                expected,
                bytes.len()
            )));
        }
        Ok(Self { map, segments })
    }

    pub fn segments(&self) -> &[ChainSegmentIndex] {
        &self.segments
    }

    /// Mapping base address, for page-frame sampling registration.
    pub fn mapping_addr(&self) -> usize {
        self.map.as_ptr() as usize
    }

    pub fn mapping_len(&self) -> u64 {
        self.map.len() as u64
    }

    /// Body bytes of one segment, bounds-checked against the mapping.
    pub fn body(&self, seg_idx: usize) -> StorageResult<&[u8]> {
        let seg = self
            .segments
            .get(seg_idx)
            .ok_or_else(|| sidecar_error(format!("segment index {} out of range", seg_idx)))?;
        let start = seg.offset as usize;
        let end = start.saturating_add(seg.len as usize);
        self.map.get(start..end).ok_or_else(|| {
            sidecar_error(format!(
                "segment for chunk {} body out of range",
                seg.chunk_idx
            ))
        })
    }

    /// Verify one segment body's CRC. Runs at segment load time only, so
    /// untouched segments never fault their pages in.
    pub fn verify_body(&self, seg_idx: usize) -> StorageResult<&[u8]> {
        let body = self.body(seg_idx)?;
        let seg = &self.segments[seg_idx];
        if crc32fast::hash(body) != seg.crc32 {
            return Err(sidecar_error(format!(
                "segment for chunk {} CRC mismatch",
                seg.chunk_idx
            )));
        }
        Ok(body)
    }
}

/// Per-chunk reference to one segment inside a mapped sidecar file.
/// Lives in chunk state next to (not instead of) the resident chain map:
/// `version_chains` holds the decoded segment once loaded, and stays
/// `None` while the segment is untouched on disk.
#[derive(Debug, Clone)]
pub struct ChainSegmentRef {
    pub file: Arc<ChainSidecarFile>,
    pub seg_idx: usize,
    /// Page-frame registration for the mapped segment range.
    pub frame_guard: Option<Arc<crate::engine::page_frames::FrameGuard>>,
}

impl ChainSegmentRef {
    pub fn stamps(&self) -> &[(u32, u64)] {
        &self.file.segments[self.seg_idx].stamps
    }

    pub fn entry_count(&self) -> usize {
        self.file.segments[self.seg_idx].entry_count as usize
    }

    pub fn chunk_idx(&self) -> u32 {
        self.file.segments[self.seg_idx].chunk_idx
    }

    pub fn body_len(&self) -> usize {
        self.file.segments[self.seg_idx].len as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_data() -> Vec<ChainSegmentData> {
        vec![
            ChainSegmentData {
                chunk_idx: 0,
                body: b"body-zero".to_vec(),
                entry_count: 2,
                stamps: vec![(3, 10), (7, 12)],
            },
            ChainSegmentData {
                chunk_idx: 2,
                body: b"body-two-is-longer".to_vec(),
                entry_count: 1,
                stamps: vec![(0, 44)],
            },
        ]
    }

    #[test]
    fn encode_parse_roundtrips_index_and_bodies() {
        let bytes = encode_chain_sidecar(&sample_data());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("col.versions");
        std::fs::write(&path, &bytes).expect("write");
        let parsed = ChainSidecarFile::parse(&path).expect("parse");
        assert_eq!(parsed.segments().len(), 2);
        assert_eq!(parsed.segments()[0].chunk_idx, 0);
        assert_eq!(parsed.segments()[0].stamps, vec![(3, 10), (7, 12)]);
        assert_eq!(parsed.segments()[1].entry_count, 1);
        assert_eq!(parsed.verify_body(0).expect("crc"), b"body-zero");
        assert_eq!(parsed.verify_body(1).expect("crc"), b"body-two-is-longer");
    }

    #[test]
    fn parse_rejects_foreign_magic_and_truncation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("col.versions");
        std::fs::write(&path, b"not a segmented sidecar at all").expect("write");
        assert!(ChainSidecarFile::parse(&path).is_err());
        let bytes = encode_chain_sidecar(&sample_data());
        std::fs::write(&path, &bytes[..bytes.len() - 3]).expect("write");
        assert!(ChainSidecarFile::parse(&path).is_err());
    }

    #[test]
    fn verify_body_rejects_crc_drift() {
        let mut bytes = encode_chain_sidecar(&sample_data());
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("col.versions");
        std::fs::write(&path, &bytes).expect("write");
        let parsed = ChainSidecarFile::parse(&path).expect("index still parses");
        assert!(parsed.verify_body(1).is_err());
    }
}
