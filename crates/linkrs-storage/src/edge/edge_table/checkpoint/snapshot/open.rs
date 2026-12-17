use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use linkrs_core::{StorageError, StorageResult};

use super::format::{parse_header, snapshot_error, write_snapshot_file};
use super::MappedFrozen;
use crate::edge::edge_table::config::MemoryIntent;
use crate::edge::ImmutableCsr;

impl MappedFrozen {
    /// Open and validate a snapshot file. Any structural problem is an error;
    /// callers fall back to the authoritative checkpoint.
    pub fn open(path: &Path) -> StorageResult<Self> {
        Self::open_with_intent(
            path,
            crate::edge::edge_table::config::MemoryIntent::HeapDefault,
        )
    }

    /// Open and validate a snapshot file under a declared memory intent.
    ///
    /// `ReadSnapshot` explicitly requests transparent huge pages on Linux for
    /// the read-only scan-heavy mapping; `BulkLoad` and `HeapDefault` skip
    /// the hint so ingest and default heap paths stay on base pages. Every
    /// hint is best-effort: rejection falls back to base pages without
    /// failing the open.
    pub fn open_with_intent(
        path: &Path,
        intent: crate::edge::edge_table::config::MemoryIntent,
    ) -> StorageResult<Self> {
        let file = File::open(path)
            .map_err(|e| StorageError::io_error(format!("snapshot file open failed: {e}")))?;
        let map = unsafe { memmap2::Mmap::map(&file) }
            .map_err(|e| StorageError::io_error(format!("snapshot file map failed: {e}")))?;
        // Transparent huge pages only on the declared read-snapshot path.
        // The hint is best-effort: rejection falls back to base pages
        // without failing the open.
        #[cfg(target_os = "linux")]
        if intent == MemoryIntent::ReadSnapshot {
            let _ = map.advise(memmap2::Advice::HugePage);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = intent;
        Self::from_map(Arc::new(map))
    }

    /// Open the snapshot file, rebuilding it from `frozen` when it is missing
    /// or fails validation.
    pub fn open_or_rebuild(path: &Path, frozen: &ImmutableCsr) -> StorageResult<Self> {
        match Self::open(path) {
            Ok(mapped) => Ok(mapped),
            Err(_) => {
                write_snapshot_file(frozen, path)?;
                Self::open(path)
            }
        }
    }

    fn from_map(map: Arc<memmap2::Mmap>) -> StorageResult<Self> {
        let (rows, entries, edge_count, columns) = parse_header(&map)?;
        let degree_bytes = map
            .get(columns.degrees.start..columns.degrees.end())
            .ok_or_else(|| {
                snapshot_error(format!(
                    "snapshot degree column out of range at byte {}",
                    columns.degrees.start
                ))
            })?;
        if degree_bytes.len() != rows.saturating_mul(4) {
            return Err(snapshot_error(format!(
                "snapshot degree column length mismatch: holds {} bytes, layout needs {}",
                degree_bytes.len(),
                rows.saturating_mul(4)
            )));
        }
        let offset_bytes = map
            .get(columns.offsets.start..columns.offsets.end())
            .ok_or_else(|| {
                snapshot_error(format!(
                    "snapshot offset column out of range at byte {}",
                    columns.offsets.start
                ))
            })?;
        if offset_bytes.len() != rows.saturating_mul(4) {
            return Err(snapshot_error(format!(
                "snapshot offset column length mismatch: holds {} bytes, layout needs {}",
                offset_bytes.len(),
                rows.saturating_mul(4)
            )));
        }
        // Validate the persisted offsets are exactly the degree prefix
        // sums and cover the payload once. Reads stay zero-copy after this.
        let mut base: u64 = 0;
        for (row, chunk) in degree_bytes.as_chunks::<4>().0.iter().enumerate() {
            let degree = u32::from_le_bytes(*chunk) as u64;
            if base > u32::MAX as u64 {
                return Err(snapshot_error(format!(
                    "snapshot row offset overflow at entry {base}"
                )));
            }
            let stored = u32::from_le_bytes(
                offset_bytes[row * 4..row * 4 + 4]
                    .try_into()
                    .expect("offset slice width checked above"),
            ) as u64;
            if stored != base {
                return Err(snapshot_error(format!(
                    "snapshot offset column diverges at row {row}: stored {stored}, degrees sum {base}"
                )));
            }
            base = base.saturating_add(degree);
        }
        if base as usize != entries {
            return Err(snapshot_error(format!(
                "snapshot row window mismatch: degrees cover {base} entries, payload holds {entries}"
            )));
        }
        let frame_guard = crate::engine::page_frames::register_frame_at(
            crate::engine::page_frames::FrameKind::EdgeMappedGroup,
            map.len() as u64,
            true,
            map.as_ptr() as usize,
            map.len() as u64,
        );
        Ok(Self {
            map,
            columns,
            rows,
            entries,
            edge_count,
            frame_guard,
        })
    }

    /// Row count of the mapped table.
    pub fn vertex_capacity(&self) -> usize {
        self.rows
    }

    /// Live edge count stored at write time.
    pub fn edge_count(&self) -> u64 {
        self.edge_count
    }
}
