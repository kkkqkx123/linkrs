use std::io::Read;
use std::path::Path;

use crate::encoding::EncodingType;
use crate::persistence::{read_header, section, HEADER_SIZE};
use linkrs_core::{StorageError, StorageResult};

use super::super::core::VertexTable;
use super::common::take_bytes;
use super::encoding_select::COLUMNS_FORMAT_VERSION;

impl VertexTable {
    pub fn load<P: AsRef<Path>>(&mut self, path: P) -> StorageResult<()> {
        self.load_internal(path)
    }

    pub(crate) fn read_pages_from_file(path: &Path) -> StorageResult<(Vec<u8>, u32)> {
        let file = std::fs::File::open(path).map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let mut reader = std::io::BufReader::new(file);
        let header = crate::compression::ColumnFileHeader::deserialize(&mut reader)?;
        let total_rows = header.total_rows;
        let page_reader = crate::compression::PageReader::new(header.page_size);
        let data = page_reader.read_all(&mut reader, header.page_count)?;
        let mut trailing = [0u8; 1];
        if reader.read(&mut trailing)? != 0 {
            return Err(StorageError::deserialize_error(
                "trailing bytes after column file pages",
            ));
        }
        Ok((data, total_rows))
    }

    fn load_internal<P: AsRef<Path>>(&mut self, path: P) -> StorageResult<()> {
        let path = path.as_ref();
        self.columns.clear_unavailable_columns();

        let meta_path = path.join("meta.bin");
        let (meta_data, _meta_rows) = Self::read_pages_from_file(&meta_path)?;
        let mut meta_cursor = &meta_data[..];
        let mut header_buf = [0u8; HEADER_SIZE];
        meta_cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_META {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex meta: expected {:#06x}, got {:#06x}",
                    section::VERTEX_META,
                    sid
                )));
            }
        }

        let mut label_bytes = [0u8; 4];
        meta_cursor.read_exact(&mut label_bytes)?;
        self.label = u32::from_le_bytes(label_bytes);

        let mut label_name_len_bytes = [0u8; 4];
        meta_cursor.read_exact(&mut label_name_len_bytes)?;
        let label_name_bytes = take_bytes(
            &mut meta_cursor,
            u32::from_le_bytes(label_name_len_bytes),
            "vertex label name",
        )?;
        self.label_name = String::from_utf8(label_name_bytes)
            .map_err(|e| StorageError::deserialize_error(e.to_string()))?;

        let mut schema_len_bytes = [0u8; 4];
        meta_cursor.read_exact(&mut schema_len_bytes)?;
        let schema_bytes = take_bytes(
            &mut meta_cursor,
            u32::from_le_bytes(schema_len_bytes),
            "vertex schema",
        )?;
        let schema_json = String::from_utf8(schema_bytes)
            .map_err(|e| StorageError::deserialize_error(e.to_string()))?;
        let schema: crate::vertex::VertexSchema = serde_json::from_str(&schema_json)
            .map_err(|e| StorageError::deserialize_error(e.to_string()))?;
        self.set_schema(schema)?;
        if !meta_cursor.is_empty() {
            return Err(StorageError::deserialize_error(
                "trailing bytes in vertex metadata",
            ));
        }

        let id_indexer_path = path.join("id_indexer.bin");
        self.load_id_indexer(&id_indexer_path)?;

        let columns_path = path.join("columns.bin");
        let chains_restored = self.load_columns(&columns_path)?;
        // Restore persisted eviction state from mmap sidecars. Derived
        // cache only: failures keep chunks resident without failing load.
        // Corrupt and mismatched sidecars count separately; the manifest
        // pin (sharded layer) already pruned tampered sidecars.
        let snapshots = self.columns.load_evict_snapshots(path);
        if snapshots.corrupt > 0 || snapshots.mismatched > 0 {
            log::warn!(
                "vertex shard eviction snapshots partial: restored={} corrupt={} mismatched={}",
                snapshots.restored,
                snapshots.corrupt,
                snapshots.mismatched
            );
        } else if snapshots.restored > 0 {
            log::debug!(
                "vertex shard eviction snapshots restored={}",
                snapshots.restored
            );
        }

        let timestamps_path = path.join("timestamps.bin");
        self.load_timestamps(&timestamps_path)?;
        // History floor: without restored version chains, pre-checkpoint
        // before-images are gone, so strict paths fence reads below the
        // newest row stamp. When sidecars restored the chains, history
        // reaches back to each row's creation and no floor applies.
        self.history_floor = if chains_restored {
            0
        } else {
            self.timestamps.read().max_start_ts()
        };

        self.is_open
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(crate) fn load_id_indexer(&mut self, path: &Path) -> StorageResult<()> {
        // Read only the column-file header first: the tier fast path must
        // not decompress the whole baseline just to learn its row count.
        let total_rows = {
            let file = std::fs::File::open(path).map_err(|e| {
                StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
            })?;
            let mut reader = std::io::BufReader::new(file);
            crate::compression::ColumnFileHeader::deserialize(&mut reader)?.total_rows
        };

        // Disk-tier fast path: a tier file beside the baseline serves the
        // whole baseline from its mapping without heap materialization.
        // The tier is derived from this baseline file; any mismatch falls
        // back to the heap decode below.
        let tier_path = path.parent().map(|dir| dir.join("id_indexer.disk"));
        if let Some(tier_path) = &tier_path {
            if tier_path.exists() {
                if let Ok(indexer) =
                    crate::vertex::IdIndexer::deserialize_disk_tier(tier_path, total_rows as usize)
                {
                    self.id_indexer = indexer;
                    return Ok(());
                }
            }
        }

        // Heap fallback: stream the baseline through the bounded page
        // window instead of decompressing it into one contiguous vector.
        let (_header, mut cursor) = crate::compression::PageWindowCursor::open(path)?;
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_ID_INDEXER {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex id_indexer: expected {:#06x}, got {:#06x}",
                    section::VERTEX_ID_INDEXER,
                    sid
                )));
            }
        }
        let payload_len = cursor.remaining() as usize;
        let indexer = crate::vertex::IdIndexer::deserialize_reader(&mut cursor, payload_len)?;
        if cursor.remaining() != 0 {
            return Err(StorageError::deserialize_error(format!(
                "id_indexer baseline has {} trailing bytes",
                cursor.remaining()
            )));
        }
        self.id_indexer = indexer;
        // Large integer baselines tier out after load (and from then on at
        // every baseline flush) so steady-state residency stays bounded.
        if let Some(tier_path) = &tier_path {
            self.id_indexer.spill_baseline_to_disk(tier_path);
        }

        // Verify total_rows
        if total_rows != self.id_indexer.len() as u32 {
            return Err(StorageError::deserialize_error(format!(
                "id_indexer total_rows mismatch: header={}, actual={}",
                total_rows,
                self.id_indexer.len()
            )));
        }

        Ok(())
    }

    /// Overlay a since-baseline primary-key delta (`id_indexer.delta`)
    /// onto the loaded baseline. Returns the applied entry count.
    /// Corrupt entries fail the whole delta and refuse the open.
    /// Replay never extends the live delta log.
    pub(crate) fn load_id_indexer_delta(&mut self, path: &Path) -> StorageResult<usize> {
        let (data, _) = Self::read_pages_from_file(path)?;
        let mut cursor = &data[..];
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_ID_INDEXER_DELTA {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex id_indexer delta: expected {:#06x}, got {:#06x}",
                    section::VERTEX_ID_INDEXER_DELTA,
                    sid
                )));
            }
        }

        let remaining = cursor;
        let entries = crate::vertex::IdIndexer::deserialize_delta(remaining)?;
        let count = entries.len();
        self.id_indexer.apply_delta_entries(&entries)?;

        Ok(count)
    }

    /// Offline read-only verification of one shard's primary-key files.
    ///
    /// Returns issue strings, empty when the index is openable: the
    /// baseline decodes with a matching row count, the delta decodes, and
    /// the delta applies onto the baseline without divergence. A delta
    /// without a same-directory baseline only gets a format check (its
    /// anchor lives in the base checkpoint). Never writes.
    pub(crate) fn verify_pk_files(dir: &Path) -> Vec<String> {
        use crate::vertex::id_indexer::IdManager;

        let mut issues = Vec::new();
        let base_path = dir.join("id_indexer.bin");
        let delta_path = dir.join("id_indexer.delta");
        if !base_path.exists() && !delta_path.exists() {
            return issues;
        }
        let mut baseline: Option<IdManager> = None;
        if base_path.exists() {
            match Self::decode_pk_baseline(&base_path) {
                Ok(manager) => baseline = Some(manager),
                Err(e) => issues.push(format!(
                    "pk baseline corrupt at {}: {}",
                    base_path.display(),
                    e
                )),
            }
        }
        if delta_path.exists() {
            match Self::decode_pk_delta(&delta_path) {
                Ok(entries) => {
                    if let Some(manager) = baseline {
                        if base_path.exists() {
                            issues.push(format!(
                                "pk delta present alongside baseline at {}: superseded files must not linger",
                                delta_path.display(),
                            ));
                        }
                        if let Err(e) = manager.apply_delta_entries(&entries) {
                            issues.push(format!(
                                "pk delta diverges at {}: {}",
                                delta_path.display(),
                                e
                            ));
                        }
                    }
                }
                Err(e) => issues.push(format!(
                    "pk delta corrupt at {}: {}",
                    delta_path.display(),
                    e
                )),
            }
        }
        issues
    }

    fn decode_pk_baseline(path: &Path) -> StorageResult<crate::vertex::id_indexer::IdManager> {
        use crate::vertex::id_indexer::IdManager;

        let (data, total_rows) = Self::read_pages_from_file(path)?;
        let mut cursor = &data[..];
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_ID_INDEXER {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex id_indexer: expected {:#06x}, got {:#06x}",
                    section::VERTEX_ID_INDEXER,
                    sid
                )));
            }
        }
        let manager = IdManager::deserialize(cursor)?;
        if total_rows != manager.len() as u32 {
            return Err(StorageError::deserialize_error(format!(
                "id_indexer total_rows mismatch: header={}, actual={}",
                total_rows,
                manager.len()
            )));
        }
        Ok(manager)
    }

    fn decode_pk_delta(path: &Path) -> StorageResult<Vec<(u8, u32, crate::vertex::IdKey)>> {
        let (data, _) = Self::read_pages_from_file(path)?;
        let mut cursor = &data[..];
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_ID_INDEXER_DELTA {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex id_indexer delta: expected {:#06x}, got {:#06x}",
                    section::VERTEX_ID_INDEXER_DELTA,
                    sid
                )));
            }
        }
        crate::vertex::id_indexer::IdManager::deserialize_delta(cursor)
    }

    fn load_columns(&mut self, path: &Path) -> StorageResult<bool> {
        use crate::compression::PageWindowCursor;

        let (header, mut cursor) = PageWindowCursor::open(path)?;
        let total_rows = header.total_rows;
        // Directory pass first: parse record headers and skip payloads
        // through the bounded window, recording each chunk's logical
        // start, form and row window. Nothing decoded stays resident.
        let directory = Self::scan_columns_directory(&mut cursor)?;
        if cursor.position() != cursor.total_logical() {
            return Err(StorageError::deserialize_error(format!(
                "columns directory scan stopped at {} of {} logical bytes",
                cursor.position(),
                cursor.total_logical()
            )));
        }

        self.columns.clear();
        let dir = path.parent().map(|p| p.to_path_buf());
        let mut chains_restored = false;
        // Decode-time eviction runs only under a seeded page budget:
        // unlimited opens keep the resident fast path, budgeted opens
        // externalize each encoded chunk right after its decode so the
        // open peak is one chunk plus the page window.
        let evict_on_decode = crate::engine::page_frames::gate_budget(
            crate::engine::page_frames::BudgetGate::VertexDecodeEviction,
        ) > 0;

        for col_dir in &directory.columns {
            let name = &col_dir.name;
            let col = self
                .columns
                .get_column(name)
                .ok_or_else(|| StorageError::column_not_found(name.clone()))?;
            for entry in &col_dir.chunks {
                cursor.seek_to(entry.start)?;
                let chunk_idx = Self::decode_column_chunk(&col, name, &mut cursor, entry)?;
                if evict_on_decode && entry.form == 1 {
                    // Version chains install after the column decode and
                    // overflow sidecars after that, so eligibility here is
                    // decided by the chunk payload alone; eviction failures
                    // keep the chunk resident instead of failing the open.
                    if let Err(e) = col.evict_chunk(chunk_idx) {
                        log::warn!(
                            "decode-time eviction skipped for {} chunk {}: {}",
                            name,
                            chunk_idx,
                            e
                        );
                    }
                }
            }
            // Trailer: overflow flag plus statistics suffix.
            cursor.seek_to(col_dir.trailer_start)?;
            let overflow_present = {
                let mut flag = [0u8; 1];
                cursor.read_exact(&mut flag)?;
                Self::load_stats_suffix(&self.columns, name, &mut cursor)?;
                flag[0] != 0
            };
            // Records carry payloads and overlays, but the derived per-chunk
            // profiles (zone min/max, sizes) are recomputed from the restored
            // state so later selection and update checks observe fresh
            // metadata.
            col.rebuild_chunk_profiles();
            // The column guard ends here: overflow restore below takes the
            // store mutably.
            drop(col);
            // Overflow sidecars are per-column files: a missing or corrupt
            // sidecar marks only that column unavailable instead of refusing
            // the whole shard. The main column payload stays table-critical
            // and still fails the decode above.
            if overflow_present {
                if let Err(e) = Self::load_overflow_sidecar(&mut self.columns, dir.as_deref(), name)
                {
                    let reason = format!("overflow sidecar failed: {}", e);
                    log::warn!("column {} unavailable: {}", name, reason);
                    self.columns.mark_column_unavailable(name, reason);
                }
            }
            // Version-chain sidecars restore pre-checkpoint history. A
            // missing sidecar means no persisted history (older libraries
            // or never-versioned columns); a corrupt one refuses the open
            // rather than silently dropping time-travel reads.
            if let Some(dir) = dir.as_deref() {
                let sidecar = dir.join(format!("{name}.versions"));
                if Self::load_version_chain_sidecar(&self.columns, &sidecar, name)? {
                    chains_restored = true;
                }
            }
        }

        if total_rows > 0 && total_rows != self.columns.row_count() as u32 {
            return Err(StorageError::deserialize_error(format!(
                "columns total_rows mismatch: header={}, actual={}",
                total_rows,
                self.columns.row_count()
            )));
        }

        Ok(chains_restored)
    }

    /// Directory pass over `columns.bin`: walks the logical stream with
    /// the bounded window, skipping every payload body, and records one
    /// fixed-size entry per chunk plus each column trailer offset. The
    /// directory total must consume the logical stream exactly; any
    /// structural drift fails here before a single chunk is decoded.
    fn scan_columns_directory(
        cursor: &mut crate::compression::PageWindowCursor,
    ) -> StorageResult<ColumnsDirectory> {
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_COLUMNS {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex columns: expected {:#06x}, got {:#06x}",
                    section::VERTEX_COLUMNS,
                    sid
                )));
            }
        }
        let column_count = read_u32_from(cursor)? as usize;
        let mut ver = [0u8; 1];
        cursor.read_exact(&mut ver)?;
        if ver[0] != COLUMNS_FORMAT_VERSION {
            return Err(StorageError::deserialize_error(format!(
                "unsupported columns format version {} (expected {}): this data \
                 directory was written by an incompatible layout and cannot be \
                 opened; rebuild it by flushing from a compatible source",
                ver[0], COLUMNS_FORMAT_VERSION
            )));
        }

        let mut columns = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            let name_len = read_u32_from(cursor)? as usize;
            let mut name_bytes = vec![0u8; name_len];
            cursor.read_exact(&mut name_bytes)?;
            let name = String::from_utf8(name_bytes)
                .map_err(|e| StorageError::deserialize_error(e.to_string()))?;
            let chunk_count = read_u32_from(cursor)? as usize;
            let mut chunks = Vec::with_capacity(chunk_count);
            for chunk_idx in 0..chunk_count {
                let start = cursor.position();
                let row_offset = read_u32_from(cursor)? as usize;
                let row_count = read_u32_from(cursor)? as usize;
                let mut form = [0u8; 1];
                cursor.read_exact(&mut form)?;
                match form[0] {
                    0 => {
                        let data_len = read_u32_from(cursor)? as u64;
                        cursor.skip_exact(data_len)?;
                        let offsets_count = read_u32_from(cursor)? as u64;
                        cursor.skip_exact(offsets_count.saturating_mul(4))?;
                        let mut bitmap_flag = [0u8; 1];
                        cursor.read_exact(&mut bitmap_flag)?;
                        if bitmap_flag[0] == 1 {
                            let _bit_len = read_u32_from(cursor)?;
                            let bytes_len = read_u32_from(cursor)? as u64;
                            cursor.skip_exact(bytes_len)?;
                        } else if bitmap_flag[0] != 0 {
                            return Err(StorageError::deserialize_error(format!(
                                "unsupported chunk bitmap flag {}",
                                bitmap_flag[0]
                            )));
                        }
                    }
                    1 => {
                        let meta_len = read_u32_from(cursor)? as u64;
                        cursor.skip_exact(meta_len)?;
                        let enc_len = read_u32_from(cursor)? as u64;
                        cursor.skip_exact(enc_len)?;
                    }
                    other => {
                        return Err(StorageError::deserialize_error(format!(
                            "unsupported chunk form {}",
                            other
                        )));
                    }
                }
                let overlay_len = read_u32_from(cursor)? as u64;
                cursor.skip_exact(overlay_len)?;
                chunks.push(ChunkDirEntry {
                    chunk_idx,
                    start,
                    form: form[0],
                    row_offset,
                    row_count,
                });
            }
            let trailer_start = cursor.position();
            let mut flag = [0u8; 1];
            cursor.read_exact(&mut flag)?;
            let mut has_stats = [0u8; 1];
            cursor.read_exact(&mut has_stats)?;
            if has_stats[0] == 1 {
                let stats_len = read_u32_from(cursor)? as u64;
                cursor.skip_exact(stats_len)?;
            } else if has_stats[0] != 0 {
                return Err(StorageError::deserialize_error(format!(
                    "unsupported stats flag {}",
                    has_stats[0]
                )));
            }
            columns.push(ColumnDir {
                name,
                chunks,
                trailer_start,
            });
        }
        Ok(ColumnsDirectory { columns })
    }

    /// Restore one column's version chains from its segmented
    /// `.versions` sidecar: parse the index over a mapping and install
    /// segment references plus visibility stamps. Segment bodies stay
    /// unread until a history read or covering write touches the chunk.
    /// Returns whether chains were restored. A sidecar that vanished
    /// between the caller's check and this open (concurrent sweep)
    /// reads as absent — no persisted history — instead of failing
    /// the open over a derived-adjacent race; a present-but-corrupt
    /// sidecar still fails closed below.
    fn load_version_chain_sidecar(
        columns: &crate::vertex::column::ColumnStore,
        sidecar: &Path,
        name: &str,
    ) -> StorageResult<bool> {
        if !sidecar.exists() {
            return Ok(false);
        }
        let file = match crate::vertex::column::chain_sidecar::ChainSidecarFile::parse(sidecar) {
            Ok(file) => file,
            Err(e) => {
                if !sidecar.exists() {
                    log::warn!(
                        "version-chain sidecar for {name} vanished during load at {}: treating as no persisted history",
                        sidecar.display()
                    );
                    return Ok(false);
                }
                return Err(StorageError::deserialize_error(format!(
                    "version-chain sidecar for {name} corrupt: {e}"
                )));
            }
        };
        let col = columns.get_column(name).ok_or_else(|| {
            StorageError::deserialize_error(format!(
                "version-chain sidecar for {name} names a missing column"
            ))
        })?;
        col.install_version_chain_segments(std::sync::Arc::new(file))?;
        Ok(true)
    }

    /// Decode one chunk record at its directory start and append it to the
    /// column. The record header must agree with the directory entry the
    /// scan recorded; any drift refuses the open instead of decoding a
    /// shifted window. Returns the installed chunk index.
    fn decode_column_chunk(
        col: &crate::vertex::column::Column,
        name: &str,
        cursor: &mut crate::compression::PageWindowCursor,
        entry: &ChunkDirEntry,
    ) -> StorageResult<usize> {
        use crate::vertex::column::ColumnChunk;
        use linkrs_core::Value;

        let data_type = col.data_type.clone();
        let nullable = col.nullable;

        let row_offset = read_u32_from(cursor)? as usize;
        let row_count = read_u32_from(cursor)? as usize;
        let mut form = [0u8; 1];
        cursor.read_exact(&mut form)?;
        if row_offset != entry.row_offset || row_count != entry.row_count || form[0] != entry.form {
            return Err(StorageError::deserialize_error(format!(
                "columns directory drifts from chunk record in column {} chunk {}: \
                 directory=({}, {}, form {}), record=({}, {}, form {})",
                name,
                entry.chunk_idx,
                entry.row_offset,
                entry.row_count,
                entry.form,
                row_offset,
                row_count,
                form[0]
            )));
        }

        let chunk = ColumnChunk::new(row_offset, row_count, &data_type, nullable);
        let mut state = chunk.write_state();
        match form[0] {
            0 => {
                let data_len = read_u32_from(cursor)?;
                let data = take_read_bytes(cursor, data_len, "chunk raw data")?;
                let offsets_count = read_u32_from(cursor)? as usize;
                let mut offsets = Vec::with_capacity(offsets_count);
                for _ in 0..offsets_count {
                    offsets.push(read_u32_from(cursor)?);
                }
                let mut bitmap_flag = [0u8; 1];
                cursor.read_exact(&mut bitmap_flag)?;
                let (bitmap_raw, bit_len) = if bitmap_flag[0] == 1 {
                    let bit_len = read_u32_from(cursor)?;
                    let bytes_len = read_u32_from(cursor)?;
                    let bytes = take_read_bytes(cursor, bytes_len, "chunk null bitmap")?;
                    (Some(bytes), bit_len)
                } else {
                    (None, 0)
                };
                state.raw.as_storage_mut().load_data_from_raw(
                    data,
                    offsets,
                    bitmap_raw,
                    bit_len as usize,
                );
            }
            1 => {
                let meta_len = read_u32_from(cursor)?;
                let meta_bytes = take_read_bytes(cursor, meta_len, "chunk meta")?;
                state.encoding_meta = if meta_bytes.is_empty() {
                    crate::encoding::ChunkEncodingMeta::default()
                } else {
                    crate::encoding::ChunkEncodingMeta::deserialize(&mut &meta_bytes[..])?
                };
                let enc_len = read_u32_from(cursor)?;
                let enc_bytes = take_read_bytes(cursor, enc_len, "chunk encoding")?;
                if enc_bytes.is_empty() {
                    return Err(StorageError::deserialize_error(
                        "empty chunk encoding".to_string(),
                    ));
                }
                let encoding_type = EncodingType::from_u8(enc_bytes[0]);
                let mut enc_cursor = &enc_bytes[1..];
                state.encoding = Self::decode_encoding(encoding_type, &mut enc_cursor, &data_type)?;
            }
            other => {
                return Err(StorageError::deserialize_error(format!(
                    "unsupported chunk form {}",
                    other
                )));
            }
        }
        let overlay_len = read_u32_from(cursor)?;
        let overlay_bytes = take_read_bytes(cursor, overlay_len, "chunk overlay")?;
        if !overlay_bytes.is_empty() {
            let overlay: Vec<(u32, Option<Value>)> = postcard::from_bytes(&overlay_bytes)
                .map_err(|e| StorageError::deserialize_error(e.to_string()))?;
            for (local, v) in overlay {
                state.overlay.put(local, v);
            }
        }
        state.updates_since_encode = state.overlay.len() as u64;
        // Restored windows carry no per-row MVCC deltas (checkpoints
        // persist current values), but the state slices must still span
        // the window so later splits and truncates stay in bounds.
        state.visibility.ensure_len(row_count);
        drop(state);
        let chunk_idx = col.chunk_count();
        col.append_chunk(chunk);
        Ok(chunk_idx)
    }

    /// Restore of a `<col>.overflow` sidecar flagged present by the column
    /// record. The sidecar holds real payloads, not a derived cache, so a
    /// missing or corrupt file fails the load instead of degrading to
    /// placeholder reads that would present data loss as empty values.
    fn load_overflow_sidecar(
        columns: &mut crate::vertex::ColumnStore,
        dir: Option<&std::path::Path>,
        name: &str,
    ) -> StorageResult<()> {
        let dir = match dir {
            Some(d) => d,
            None => {
                return Err(StorageError::deserialize_error(format!(
                    "overflow sidecar for {} has no directory",
                    name
                )));
            }
        };
        let sidecar = dir.join(format!("{}.overflow", name));
        let bytes = std::fs::read(&sidecar).map_err(|e| {
            StorageError::deserialize_error(format!(
                "overflow sidecar for {} unreadable: {}",
                name, e
            ))
        })?;
        match columns.get_column(name) {
            Some(col) => col.load_overflow_bytes(&bytes).map_err(|e| {
                StorageError::deserialize_error(format!(
                    "overflow sidecar for {} corrupt: {}",
                    name, e
                ))
            }),
            None => Err(StorageError::deserialize_error(format!(
                "overflow sidecar for {} names a missing column",
                name
            ))),
        }
    }

    fn load_stats_suffix(
        columns: &crate::vertex::ColumnStore,
        name: &str,
        cursor: &mut impl std::io::Read,
    ) -> StorageResult<()> {
        let mut has_stats_bytes = [0u8; 1];
        cursor.read_exact(&mut has_stats_bytes)?;
        if has_stats_bytes[0] == 1 {
            let stats_len = read_u32_from(cursor)?;
            let stats_bytes = take_read_bytes(cursor, stats_len, "column stats")?;
            let stats = crate::column_stats::ColumnStats::deserialize_meta(&mut &stats_bytes[..])?;
            if let Some(col) = columns.get_column(name) {
                col.set_stats(stats);
            }
        } else if has_stats_bytes[0] != 0 {
            return Err(StorageError::deserialize_error(format!(
                "unsupported stats flag {}",
                has_stats_bytes[0]
            )));
        }
        Ok(())
    }

    /// Decode one chunk encoding body.
    fn decode_encoding(
        encoding_type: EncodingType,
        meta_cursor: &mut &[u8],
        data_type: &linkrs_core::DataType,
    ) -> StorageResult<crate::encoding::ColumnEncoding> {
        use crate::encoding::{
            AlpColumn, BitPackedIntColumn, ColumnEncoding, ConstantColumn, DictionaryColumn,
            FsstColumn, RleBoolColumn, RleIntColumn,
        };
        match encoding_type {
            EncodingType::Fsst => Ok(ColumnEncoding::Fsst(FsstColumn::deserialize_meta(
                meta_cursor,
            )?)),
            EncodingType::Dictionary => Ok(ColumnEncoding::Dictionary(
                DictionaryColumn::deserialize_meta(meta_cursor)?,
            )),
            EncodingType::Rle => {
                if *data_type == linkrs_core::DataType::Bool {
                    Ok(ColumnEncoding::RleBool(RleBoolColumn::deserialize_meta(
                        meta_cursor,
                    )?))
                } else {
                    Ok(ColumnEncoding::RleInt(RleIntColumn::deserialize_meta(
                        meta_cursor,
                    )?))
                }
            }
            EncodingType::BitPacking => Ok(ColumnEncoding::BitPacked(
                BitPackedIntColumn::deserialize_meta(meta_cursor)?,
            )),
            EncodingType::Alp => Ok(ColumnEncoding::Alp(AlpColumn::deserialize_meta(
                meta_cursor,
            )?)),
            EncodingType::Constant => Ok(ColumnEncoding::Constant(
                ConstantColumn::deserialize_meta(meta_cursor)?,
            )),
            EncodingType::None => Ok(ColumnEncoding::None),
        }
    }

    pub(crate) fn load_timestamps(&mut self, path: &Path) -> StorageResult<()> {
        let (file_header, mut cursor) = crate::compression::PageWindowCursor::open(path)?;
        let total_rows = file_header.total_rows;
        let mut header_buf = [0u8; HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = read_header(&mut slice)?;
            if sid != section::VERTEX_TIMESTAMPS {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in vertex timestamps: expected {:#06x}, got {:#06x}",
                    section::VERTEX_TIMESTAMPS,
                    sid
                )));
            }
        }

        let mut count_bytes = [0u8; 4];
        cursor.read_exact(&mut count_bytes)?;
        let count = u32::from_le_bytes(count_bytes) as usize;

        if total_rows > 0 && total_rows != count as u32 {
            return Err(StorageError::deserialize_error(format!(
                "timestamps total_rows mismatch: header={}, actual={}",
                total_rows, count
            )));
        }
        if (count as u64).saturating_mul(8) != cursor.remaining() {
            return Err(StorageError::deserialize_error(format!(
                "timestamps payload mismatch: {} rows need {} bytes, remaining {}",
                count,
                count as u64 * 8,
                cursor.remaining()
            )));
        }

        let mut timestamps = Vec::with_capacity(count);
        for _ in 0..count {
            let mut ts_bytes = [0u8; 8];
            cursor.read_exact(&mut ts_bytes)?;
            timestamps.push(u64::from_le_bytes(ts_bytes));
        }

        self.timestamps.write().load(&timestamps);

        self.is_open
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

/// One chunk record located by the directory pass: logical start offset
/// in the columns stream, storage form, and row window. Fixed-size and
/// small enough to stay resident for the whole table.
struct ChunkDirEntry {
    chunk_idx: usize,
    start: u64,
    form: u8,
    row_offset: usize,
    row_count: usize,
}

/// One column located by the directory pass, with its trailer offset
/// (overflow flag plus statistics suffix).
struct ColumnDir {
    name: String,
    chunks: Vec<ChunkDirEntry>,
    trailer_start: u64,
}

/// Whole-file directory built before any chunk decodes.
struct ColumnsDirectory {
    columns: Vec<ColumnDir>,
}

fn read_u32_from(reader: &mut impl std::io::Read) -> StorageResult<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

/// Read one length-prefixed field through a streaming reader. The length
/// was already validated against the logical stream during the directory
/// pass; the hard cap only refuses corrupt lengths before allocation.
fn take_read_bytes(
    reader: &mut impl std::io::Read,
    len: u32,
    field: &str,
) -> StorageResult<Vec<u8>> {
    const MAX_FIELD_BYTES: u32 = 1 << 30;
    if len > MAX_FIELD_BYTES {
        return Err(StorageError::deserialize_error(format!(
            "{} length {} exceeds streaming cap {}",
            field, len, MAX_FIELD_BYTES
        )));
    }
    let mut buf = vec![0u8; len as usize];
    reader
        .read_exact(&mut buf)
        .map_err(|e| StorageError::deserialize_error(format!("{} truncated: {}", field, e)))?;
    Ok(buf)
}
