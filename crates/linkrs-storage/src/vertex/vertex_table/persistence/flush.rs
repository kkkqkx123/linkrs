use std::path::Path;

use crate::compression::CompressionType;
use crate::encoding::EncodingType;
use crate::persistence::{section, write_header_to};
use linkrs_core::{StorageError, StorageResult};

use super::super::core::VertexTable;
use super::encoding_select::COLUMNS_FORMAT_VERSION;

impl VertexTable {
    pub fn flush<P: AsRef<Path>>(
        &mut self,
        path: P,
        compression: crate::compression::CompressionType,
    ) -> StorageResult<()> {
        let path = path.as_ref();
        crate::compression::with_table_flush_lock(path, || {
            self.flush_unsynchronized(path, compression)
        })
    }

    pub fn flush_unsynchronized<P: AsRef<Path>>(
        &mut self,
        path: P,
        compression: crate::compression::CompressionType,
    ) -> StorageResult<()> {
        use std::fs;

        let path = path.as_ref();
        fs::create_dir_all(path)?;
        crate::compression::cleanup_shadow_files(path)?;

        let CompressionType::Zstd { level } = compression;
        let page_size = crate::compression::DEFAULT_PAGE_SIZE;

        let meta_path = path.join("meta.bin");
        let meta_payload = self.build_meta_payload()?;
        Self::write_pages_to_file(&meta_path, &meta_payload, page_size, level, 1)?;

        let id_indexer_path = path.join("id_indexer.bin");
        self.flush_id_indexer_baseline(path, &id_indexer_path)?;

        let columns_path = path.join("columns.bin");
        // Encoding is a flush-time concern. Columns stream through one at a
        // time (clone, promote evicted chunks, select encoding, serialize,
        // drop) so the flush peak stays near one column instead of the whole
        // store. The live table stays evicted throughout; only each
        // per-column snapshot is promoted.
        let selections = self.flush_columns(&columns_path)?;

        // Persist evicted chunks into mmap sidecars before the in-memory
        // re-encode below promotes them: the pin must capture the
        // pre-flush eviction state so reload restores it. Sidecars stay
        // derived caches pinned in the commit manifest, never authoritative.
        self.columns.flush_evict_snapshots(path)?;
        // Apply encoding to in-memory columns so data stays compressed after flush.
        // This moves compression from "flush-time only" to "post-flush in-memory",
        // reducing memory footprint for the lifetime of the column store.
        // Failures propagate: a silent skip would diverge the disk image
        // from memory and serve different values on reload.
        for (name, encoding_type) in &selections {
            if *encoding_type != EncodingType::None {
                self.columns.apply_encoding_to_column(
                    name,
                    *encoding_type,
                    self.encoding_selector.thresholds().fsst_max_symbols,
                )?;
            }
        }

        let timestamps_path = path.join("timestamps.bin");
        self.flush_timestamps(&timestamps_path)?;
        // Successful full flush clears dirty tracking (data now persisted).
        self.clear_dirty();

        Ok(())
    }

    pub(super) fn build_meta_payload(&self) -> StorageResult<Vec<u8>> {
        let mut buf = Vec::new();
        write_header_to(&mut buf, section::VERTEX_META)
            .map_err(|e| StorageError::io_error(format!("Failed to write meta header: {}", e)))?;

        let label_bytes = self.label.to_le_bytes();
        let label_name_bytes = self.label_name.as_bytes();
        let label_name_len = label_name_bytes.len() as u32;

        buf.extend_from_slice(&label_bytes);
        buf.extend_from_slice(&label_name_len.to_le_bytes());
        buf.extend_from_slice(label_name_bytes);

        let schema_json = serde_json::to_string(&self.schema)
            .map_err(|e| StorageError::serialize_error(e.to_string()))?;
        let schema_bytes = schema_json.as_bytes();
        buf.extend_from_slice(&(schema_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(schema_bytes);

        Ok(buf)
    }

    /// Persist one column's version chains to its segmented `.versions`
    /// sidecar in the shard directory. Untouched segments are reused
    /// byte-for-byte from their current sidecar; resident maps encode as
    /// fresh segments. Empty histories remove any stale sidecar so a
    /// later open never resurrects folded-away history. Written before
    /// the checkpoint commit point, so a crash before publish leaves the
    /// old sidecar-generation pairing untouched (same discipline as
    /// overflow). The live column argument is the same object the
    /// snapshot was cloned from, so segment references refresh onto the
    /// just-written file.
    pub(super) fn write_version_chain_sidecar(
        dir: &Path,
        name: &str,
        col: &crate::vertex::column::Column,
    ) -> StorageResult<()> {
        Self::write_version_chain_sidecar_live(dir, name, col, col)
    }

    /// Segmented-sidecar write from a prepared snapshot onto the live
    /// column: exports come from the snapshot (already promoted and
    /// encoding-ready), segment references refresh on the live column.
    pub(super) fn write_version_chain_sidecar_live(
        dir: &Path,
        name: &str,
        snapshot: &crate::vertex::column::Column,
        live: &crate::vertex::column::Column,
    ) -> StorageResult<()> {
        use crate::vertex::column::chain_sidecar::ChainSegmentData;
        let exports = snapshot.export_version_chains()?;
        let sidecar = dir.join(format!("{name}.versions"));
        if exports.is_empty() {
            if sidecar.exists() {
                std::fs::remove_file(&sidecar)?;
            }
            live.clear_chain_segments();
            return Ok(());
        }
        let segments: Vec<ChainSegmentData> = exports
            .into_iter()
            .map(|export| ChainSegmentData {
                chunk_idx: export.chunk_idx as u32,
                body: export.body,
                entry_count: export.entry_count as u32,
                stamps: export.stamps,
            })
            .collect();
        let bytes = crate::vertex::column::chain_sidecar::encode_chain_sidecar(&segments);
        crate::compression::write_shadow_file(&sidecar, &bytes).map_err(|e| {
            StorageError::io_error(format!(
                "failed to write version-chain sidecar for {name}: {e}"
            ))
        })?;
        // Refresh live segment references onto the file just published
        // (still pre-commit), so later reuse reads the current sidecar.
        let file = crate::vertex::column::chain_sidecar::ChainSidecarFile::parse(&sidecar)
            .map_err(|e| {
                StorageError::io_error(format!(
                    "failed to reopen version-chain sidecar for {name}: {e}"
                ))
            })?;
        live.replace_chain_segments(std::sync::Arc::new(file));
        Ok(())
    }

    pub(super) fn flush_id_indexer(&self, path: &Path) -> StorageResult<()> {
        let mut payload = Vec::new();
        write_header_to(&mut payload, section::VERTEX_ID_INDEXER).map_err(|e| {
            StorageError::io_error(format!("Failed to write id_indexer header: {}", e))
        })?;

        // Use the new serialize method for cleaner code
        let index_data = self.id_indexer.serialize();
        payload.extend_from_slice(&index_data);

        let page_size = crate::compression::DEFAULT_PAGE_SIZE;
        let total_rows = self.id_indexer.len() as u32;
        Self::write_pages_to_file(path, &payload, page_size, 3, total_rows)
    }

    /// Anchor a new primary-key baseline: full snapshot plus removal of any
    /// superseded `id_indexer.delta`, with the live delta log cleared.
    /// Full-flush path only.
    pub(super) fn flush_id_indexer_baseline(&self, dir: &Path, path: &Path) -> StorageResult<()> {
        self.flush_id_indexer(path)?;
        let delta_path = dir.join("id_indexer.delta");
        if delta_path.exists() {
            std::fs::remove_file(&delta_path)?;
        }
        self.id_indexer.clear_index_delta();
        // Tier the new baseline out beside it (integer baselines only,
        // size-gated inside). Derived file: failure keeps the heap form.
        self.id_indexer
            .spill_baseline_to_disk(&dir.join("id_indexer.disk"));
        Ok(())
    }

    /// Persist the since-baseline primary-key delta (`id_indexer.delta`).
    /// Skipped by the caller when the delta is empty; shares the checkpoint
    /// commit with the column delta pages.
    pub(super) fn flush_id_indexer_delta(&self, path: &Path) -> StorageResult<()> {
        let mut payload = Vec::new();
        write_header_to(&mut payload, section::VERTEX_ID_INDEXER_DELTA).map_err(|e| {
            StorageError::io_error(format!("Failed to write id_indexer delta header: {}", e))
        })?;

        let delta_data = self.id_indexer.serialize_delta();
        payload.extend_from_slice(&delta_data);

        let page_size = crate::compression::DEFAULT_PAGE_SIZE;
        let total_rows = self.id_indexer.delta_len() as u32;
        Self::write_pages_to_file(path, &payload, page_size, 3, total_rows)
    }

    /// Persist every column in one pass, streaming page by page.
    ///
    /// Each column is cloned, promoted, encoded, and serialized into the
    /// page stream before the next one is touched, and each chunk record
    /// is written from its flush view then dropped, so the flush peak is
    /// one column snapshot plus one chunk view instead of the whole
    /// columns payload. Returns the per-column encoding selections for
    /// the in-memory post-flush encoding pass.
    fn flush_columns(
        &mut self,
        path: &Path,
    ) -> StorageResult<Vec<(String, crate::encoding::EncodingType)>> {

        let column_count = self.columns.column_count() as u32;
        let total_rows = self.columns.row_count() as u32;
        let page_size = crate::compression::DEFAULT_PAGE_SIZE;
        let col_names: Vec<String> = self.columns.column_names();
        let mut selections = Vec::with_capacity(col_names.len());
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();

        crate::compression::write_paged_file_streaming(
            path,
            page_size,
            3,
            total_rows,
            |writer| {
                writer
                    .write_all(&crate::persistence::PERSISTENCE_MAGIC)
                    .and_then(|()| {
                        writer.write_all(&section::VERTEX_COLUMNS.to_le_bytes())
                    })
                    .map_err(|e| {
                        StorageError::io_error(format!("Failed to write columns header: {}", e))
                    })?;
                writer
                    .write_all(&column_count.to_le_bytes())
                    .map_err(|e| StorageError::io_error(format!("columns header write: {}", e)))?;
                writer
                    .write_all(&[COLUMNS_FORMAT_VERSION])
                    .map_err(|e| StorageError::io_error(format!("columns version write: {}", e)))?;

                for name in &col_names {
                    let snapshot = self
                        .columns
                        .get_column(name)
                        .map(|col| col.clone())
                        .ok_or_else(|| StorageError::column_not_found(name.clone()))?;
                    // Rebuild overflow sidecars from live rows so deleted payloads shrink.
                    snapshot.rebuild_overflow()?;
                    // Evicted chunks promote on the snapshot only: persisted output
                    // keeps full fidelity while the live table stays evicted.
                    // Promotion failures fail the flush: persisting a partial
                    // snapshot would drop the unpromoted rows from the baseline.
                    match snapshot.ensure_all_resident() {
                        Ok(0) => {}
                        Ok(loaded) => {
                            log::debug!("flush promoted {} evicted chunks", loaded);
                        }
                        Err(e) => {
                            return Err(StorageError::io_error(format!(
                                "flush chunk promotion failed for column {}: {}",
                                name, e
                            )));
                        }
                    }
                    // Version-chain sidecar first: encoding application below
                    // rebuilds chunk state and would drop the histories.
                    {
                        let live = self.columns.get_column(name).ok_or_else(|| {
                            StorageError::column_not_found(name.clone())
                        })?;
                        Self::write_version_chain_sidecar_live(&dir, name, &snapshot, &live)?;
                    }
                    // Use the persistent encoding selector so compression feedback
                    // accumulates across flushes, enabling the re-encoding detector.
                    // Selection is streaming per chunk: each chunk profiles its own
                    // rows without materializing a column-wide value vector.
                    let selection = snapshot.select_encoding(&self.encoding_selector);
                    if selection != EncodingType::None {
                        snapshot.apply_selected_encoding(
                            selection,
                            self.encoding_selector.thresholds().fsst_max_symbols,
                        )?;
                        if let Ok(stats) = snapshot.compute_stats() {
                            log::debug!(
                                "flush column={} encoding={:?} ratio={:.2}% savings={:.2}% raw={} compressed={}",
                                name,
                                selection,
                                stats.compression_ratio() * 100.0,
                                stats.space_savings() * 100.0,
                                stats.raw_size,
                                stats.compressed_size,
                            );
                            let family: crate::encoding::DataTypeFamily =
                                crate::encoding::data_type_family(&snapshot.data_type);
                            self.encoding_selector.record_compression_result_for(
                                selection,
                                family,
                                stats.compression_ratio(),
                            );
                            if self
                                .encoding_selector
                                .should_reencode_for(selection, family)
                            {
                                log::debug!(
                                    "column={} encoding={:?} avg_ratio={:.2} exceeds threshold, \
                             future flushes keep re-evaluating selection",
                                    name,
                                    selection,
                                    self.encoding_selector.thresholds().reencode_threshold,
                                );
                            }
                        }
                    }
                    Self::append_column_payload(writer, &snapshot)?;
                    if crate::vertex::column::overflow::OverflowStore::routes_for(
                        &snapshot.data_type,
                    ) && snapshot.has_overflow()
                    {
                        let bytes = snapshot.serialize_overflow().map_err(|e| {
                            StorageError::serialize_error(format!(
                                "failed to serialize overflow for {}: {}",
                                name, e
                            ))
                        })?;
                        let sidecar = dir.join(format!("{}.overflow", name));
                        crate::compression::write_shadow_file(&sidecar, &bytes).map_err(|e| {
                            StorageError::io_error(format!(
                                "failed to write overflow sidecar for {}: {}",
                                name, e
                            ))
                        })?;
                    }
                    selections.push((name.clone(), selection));
                }
                Ok(())
            },
        )?;

        Ok(selections)
    }

    /// Serialize one prepared column snapshot into the page stream.
    /// Layout: name, chunk count, then one record per chunk carrying either
    /// its encoding (plus compression metadata) or its raw buffers, followed
    /// by the chunk overlay. Overflow and statistics trail all records.
    /// Each chunk view is materialized, written, and dropped in turn, so
    /// the transient is a single chunk.
    fn append_column_payload(
        writer: &mut dyn std::io::Write,
        col: &crate::vertex::column::Column,
    ) -> StorageResult<()> {
        let write_err = |stage: &str, e: std::io::Error| {
            StorageError::io_error(format!("columns payload {}: {}", stage, e))
        };
        let name_bytes = col.name.as_bytes();
        writer
            .write_all(&(name_bytes.len() as u32).to_le_bytes())
            .map_err(|e| write_err("name length", e))?;
        writer
            .write_all(name_bytes)
            .map_err(|e| write_err("name", e))?;

        let chunk_count = col.chunk_count();
        writer
            .write_all(&(chunk_count as u32).to_le_bytes())
            .map_err(|e| write_err("chunk count", e))?;
        for idx in 0..chunk_count {
            let view = col.chunk_flush_view(idx).ok_or_else(|| {
                StorageError::deserialize_error(format!(
                    "column {} chunk {} missing on flush",
                    col.name, idx
                ))
            })?;
            writer
                .write_all(&(view.row_offset as u32).to_le_bytes())
                .map_err(|e| write_err("row offset", e))?;
            writer
                .write_all(&(view.row_count as u32).to_le_bytes())
                .map_err(|e| write_err("row count", e))?;
            if view.raw_form {
                writer
                    .write_all(&[0u8])
                    .map_err(|e| write_err("raw form tag", e))?;
                writer
                    .write_all(&(view.raw_data.len() as u32).to_le_bytes())
                    .map_err(|e| write_err("raw data length", e))?;
                writer
                    .write_all(&view.raw_data)
                    .map_err(|e| write_err("raw data", e))?;
                writer
                    .write_all(&(view.raw_offsets.len() as u32).to_le_bytes())
                    .map_err(|e| write_err("raw offsets length", e))?;
                for &off in &view.raw_offsets {
                    writer
                        .write_all(&off.to_le_bytes())
                        .map_err(|e| write_err("raw offset", e))?;
                }
                match &view.raw_bitmap {
                    Some(bitmap) => {
                        writer
                            .write_all(&[1u8])
                            .map_err(|e| write_err("bitmap flag", e))?;
                        let bitmap_bytes = bitmap.as_raw_slice();
                        writer
                            .write_all(&(bitmap.len() as u32).to_le_bytes())
                            .map_err(|e| write_err("bitmap bit length", e))?;
                        writer
                            .write_all(&(bitmap_bytes.len() as u32).to_le_bytes())
                            .map_err(|e| write_err("bitmap bytes length", e))?;
                        writer
                            .write_all(bitmap_bytes)
                            .map_err(|e| write_err("bitmap bytes", e))?;
                    }
                    None => {
                        writer
                            .write_all(&[0u8])
                            .map_err(|e| write_err("bitmap flag", e))?;
                    }
                }
            } else {
                writer
                    .write_all(&[1u8])
                    .map_err(|e| write_err("encoded form tag", e))?;
                let mut meta_buf = Vec::new();
                view.encoding_meta.serialize(&mut meta_buf)?;
                writer
                    .write_all(&(meta_buf.len() as u32).to_le_bytes())
                    .map_err(|e| write_err("encoding meta length", e))?;
                writer
                    .write_all(&meta_buf)
                    .map_err(|e| write_err("encoding meta", e))?;
                let mut enc_buf = Vec::new();
                view.encoding.serialize_meta(&mut enc_buf)?;
                writer
                    .write_all(&(enc_buf.len() as u32).to_le_bytes())
                    .map_err(|e| write_err("encoding length", e))?;
                writer
                    .write_all(&enc_buf)
                    .map_err(|e| write_err("encoding", e))?;
            }
            let overlay_bytes = postcard::to_allocvec(&view.overlay)
                .map_err(|e| StorageError::serialize_error(e.to_string()))?;
            writer
                .write_all(&(overlay_bytes.len() as u32).to_le_bytes())
                .map_err(|e| write_err("overlay length", e))?;
            writer
                .write_all(&overlay_bytes)
                .map_err(|e| write_err("overlay", e))?;
        }

        // Overflow sidecar presence flag.
        let overflow_present = (col.has_overflow()
            && crate::vertex::column::overflow::OverflowStore::routes_for(&col.data_type))
            as u8;
        writer
            .write_all(&[overflow_present])
            .map_err(|e| write_err("overflow flag", e))?;

        Self::write_stats_with_fallback(writer, col);
        Ok(())
    }

    /// Serialize column stats, degrading to `has_stats=0` for composite
    /// columns whose bounds cannot be represented instead of failing flush.
    fn write_stats_with_fallback(
        writer: &mut dyn std::io::Write,
        col: &crate::vertex::column::Column,
    ) {
        match col.compute_stats() {
            Ok(stats) => {
                let mut stats_buf = Vec::new();
                match stats.serialize_meta(&mut stats_buf) {
                    Ok(_) => {
                        let _ = writer.write_all(&[1u8]);
                        let _ = writer.write_all(&(stats_buf.len() as u32).to_le_bytes());
                        let _ = writer.write_all(&stats_buf);
                    }
                    Err(e) => {
                        log::warn!(
                            "column {} stats not representable, skipping stats: {}",
                            col.name,
                            e
                        );
                        let _ = writer.write_all(&[0u8]);
                    }
                }
            }
            Err(e) => {
                log::warn!("column {} stats failed, skipping stats: {}", col.name, e);
                let _ = writer.write_all(&[0u8]);
            }
        }
    }

    pub(super) fn flush_timestamps(&self, path: &Path) -> StorageResult<()> {
        let timestamps = self.timestamps.read().dump();
        let count = timestamps.len() as u32;
        let page_size = crate::compression::DEFAULT_PAGE_SIZE;
        crate::compression::write_paged_file_streaming(
            path,
            page_size,
            3,
            count,
            |writer| {
                writer
                    .write_all(&crate::persistence::PERSISTENCE_MAGIC)
                    .and_then(|()| {
                        writer.write_all(&section::VERTEX_TIMESTAMPS.to_le_bytes())
                    })
                    .map_err(|e| {
                        StorageError::io_error(format!("Failed to write timestamps header: {}", e))
                    })?;
                writer
                    .write_all(&count.to_le_bytes())
                    .map_err(|e| StorageError::io_error(format!("timestamps count write: {}", e)))?;
                // Stream in blocks: the dump vector is the resident form,
                // the page stream never holds a second whole-file copy.
                let mut block = Vec::with_capacity(4096 * 8);
                for ts in &timestamps {
                    block.extend_from_slice(&ts.to_le_bytes());
                    if block.len() >= 4096 * 8 {
                        writer
                            .write_all(&block)
                            .map_err(|e| StorageError::io_error(format!("timestamps write: {}", e)))?;
                        block.clear();
                    }
                }
                writer
                    .write_all(&block)
                    .map_err(|e| StorageError::io_error(format!("timestamps write: {}", e)))?;
                Ok(())
            },
        )
    }
}
