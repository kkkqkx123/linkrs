//! Compression type definition and compression/decompression helpers for storage layer.
//!
//! This module provides the `CompressionType` enum and page-level compression
//! helpers used by the table flush/load pipeline.
//!
//! Every persisted file uses the compression marker format:
//! - Marker 0x00: raw data follows
//! - Marker 0x01: [4-byte CRC32][4-byte compressed_len][zstd compressed data]
//!
//! Files without a marker (older format) are rejected. There is no
//! backward compatibility with pre-marker file formats.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use linkrs_core::{StorageError, StorageResult};

pub const DEFAULT_PAGE_SIZE: usize = 64 * 1024 - 1;
pub const MAX_PAGE_SIZE: usize = 64 * 1024 * 1024;
pub const PAGE_MAGIC: [u8; 4] = *b"PGZC";
pub const COLUMN_FILE_MAGIC: [u8; 8] = *b"GRPHDCOL";

const COMPRESSION_MARKER_NONE: u8 = 0x00;
const COMPRESSION_MARKER_ZSTD: u8 = 0x01;

/// Compression type with optional compression level
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionType {
    Zstd { level: i32 },
}

#[derive(Debug)]
pub struct ColumnFileHeader {
    pub page_size: usize,
    pub page_count: u32,
    pub total_rows: u32,
}

impl ColumnFileHeader {
    pub fn serialize(&self, writer: &mut impl std::io::Write) -> StorageResult<usize> {
        let mut written = 0usize;
        writer
            .write_all(&COLUMN_FILE_MAGIC)
            .map_err(|e| StorageError::io_error(format!("ColumnFileHeader write magic: {}", e)))?;
        written += 8;
        if self.page_size == 0 || self.page_size > MAX_PAGE_SIZE {
            return Err(StorageError::invalid_input(format!(
                "invalid column page size: {}",
                self.page_size
            )));
        }
        writer
            .write_all(&(self.page_size as u32).to_le_bytes())
            .map_err(|e| {
                StorageError::io_error(format!("ColumnFileHeader write page_size: {}", e))
            })?;
        written += 4;
        writer
            .write_all(&self.page_count.to_le_bytes())
            .map_err(|e| {
                StorageError::io_error(format!("ColumnFileHeader write page_count: {}", e))
            })?;
        written += 4;
        writer
            .write_all(&self.total_rows.to_le_bytes())
            .map_err(|e| {
                StorageError::io_error(format!("ColumnFileHeader write total_rows: {}", e))
            })?;
        written += 4;
        let reserved = [0u8; 30];
        writer.write_all(&reserved).map_err(|e| {
            StorageError::io_error(format!("ColumnFileHeader write reserved: {}", e))
        })?;
        written += 30;
        Ok(written)
    }

    pub fn deserialize(reader: &mut impl std::io::Read) -> StorageResult<Self> {
        let mut magic = [0u8; 8];
        reader
            .read_exact(&mut magic)
            .map_err(|e| StorageError::io_error(format!("ColumnFileHeader read magic: {}", e)))?;
        if magic != COLUMN_FILE_MAGIC {
            return Err(StorageError::deserialize_error(format!(
                "Invalid column file magic: {:?}, expected {:?}",
                magic, COLUMN_FILE_MAGIC
            )));
        }
        let mut page_size_bytes = [0u8; 4];
        reader.read_exact(&mut page_size_bytes).map_err(|e| {
            StorageError::io_error(format!("ColumnFileHeader read page_size: {}", e))
        })?;
        let page_size = u32::from_le_bytes(page_size_bytes) as usize;
        if page_size == 0 || page_size > MAX_PAGE_SIZE {
            return Err(StorageError::deserialize_error(format!(
                "invalid column page size: {}",
                page_size
            )));
        }
        let mut page_count_bytes = [0u8; 4];
        reader.read_exact(&mut page_count_bytes).map_err(|e| {
            StorageError::io_error(format!("ColumnFileHeader read page_count: {}", e))
        })?;
        let page_count = u32::from_le_bytes(page_count_bytes);
        let mut total_rows_bytes = [0u8; 4];
        reader.read_exact(&mut total_rows_bytes).map_err(|e| {
            StorageError::io_error(format!("ColumnFileHeader read total_rows: {}", e))
        })?;
        let total_rows = u32::from_le_bytes(total_rows_bytes);
        let mut _reserved = [0u8; 30];
        reader.read_exact(&mut _reserved).map_err(|e| {
            StorageError::io_error(format!("ColumnFileHeader read reserved: {}", e))
        })?;
        Ok(Self {
            page_size,
            page_count,
            total_rows,
        })
    }
}

pub struct PageHeader {
    pub page_size: u32,
    pub compression_type: u8,
    pub crc32: u32,
    pub compressed_len: u32,
}

impl PageHeader {
    pub fn serialize(&self, writer: &mut impl std::io::Write) -> StorageResult<usize> {
        let mut written = 0usize;
        writer
            .write_all(&PAGE_MAGIC)
            .map_err(|e| StorageError::io_error(format!("PageHeader write magic: {}", e)))?;
        written += 4;
        writer
            .write_all(&self.page_size.to_le_bytes())
            .map_err(|e| StorageError::io_error(format!("PageHeader write page_size: {}", e)))?;
        written += 4;
        writer.write_all(&[self.compression_type]).map_err(|e| {
            StorageError::io_error(format!("PageHeader write compression_type: {}", e))
        })?;
        written += 1;
        writer
            .write_all(&self.crc32.to_le_bytes())
            .map_err(|e| StorageError::io_error(format!("PageHeader write crc32: {}", e)))?;
        written += 4;
        writer
            .write_all(&self.compressed_len.to_le_bytes())
            .map_err(|e| {
                StorageError::io_error(format!("PageHeader write compressed_len: {}", e))
            })?;
        written += 4;
        Ok(written)
    }

    pub fn deserialize(reader: &mut impl std::io::Read) -> StorageResult<Self> {
        let mut magic = [0u8; 4];
        reader
            .read_exact(&mut magic)
            .map_err(|e| StorageError::io_error(format!("PageHeader read magic: {}", e)))?;
        if magic != PAGE_MAGIC {
            return Err(StorageError::deserialize_error(format!(
                "Invalid page magic: {:?}, expected {:?}",
                magic, PAGE_MAGIC
            )));
        }
        let mut page_size_bytes = [0u8; 4];
        reader
            .read_exact(&mut page_size_bytes)
            .map_err(|e| StorageError::io_error(format!("PageHeader read page_size: {}", e)))?;
        let page_size = u32::from_le_bytes(page_size_bytes);
        let mut compression_type_buf = [0u8; 1];
        reader.read_exact(&mut compression_type_buf).map_err(|e| {
            StorageError::io_error(format!("PageHeader read compression_type: {}", e))
        })?;
        let compression_type = compression_type_buf[0];
        let mut crc32_bytes = [0u8; 4];
        reader
            .read_exact(&mut crc32_bytes)
            .map_err(|e| StorageError::io_error(format!("PageHeader read crc32: {}", e)))?;
        let crc32 = u32::from_le_bytes(crc32_bytes);
        let mut compressed_len_bytes = [0u8; 4];
        reader.read_exact(&mut compressed_len_bytes).map_err(|e| {
            StorageError::io_error(format!("PageHeader read compressed_len: {}", e))
        })?;
        let compressed_len = u32::from_le_bytes(compressed_len_bytes);
        Ok(Self {
            page_size,
            compression_type,
            crc32,
            compressed_len,
        })
    }
}

pub struct PageWriter {
    page_size: usize,
    compression_level: i32,
    page_count: u32,
}

impl PageWriter {
    pub fn new(page_size: usize, level: i32) -> Self {
        Self {
            page_size,
            compression_level: level,
            page_count: 0,
        }
    }

    pub fn write_page<W: std::io::Write>(
        &mut self,
        writer: &mut W,
        data: &[u8],
    ) -> StorageResult<()> {
        let compression_type = if data.len() < 64 {
            COMPRESSION_MARKER_NONE
        } else {
            COMPRESSION_MARKER_ZSTD
        };
        let (compressed, crc32) = if compression_type == COMPRESSION_MARKER_ZSTD {
            let compressed = zstd::encode_all(data, self.compression_level)
                .map_err(|e| StorageError::io_error(format!("zstd compress failed: {}", e)))?;
            let crc = crc32fast::hash(&compressed);
            (compressed, crc)
        } else {
            let crc = crc32fast::hash(data);
            (data.to_vec(), crc)
        };
        let header = PageHeader {
            page_size: data.len() as u32,
            compression_type,
            crc32,
            compressed_len: compressed.len() as u32,
        };
        header.serialize(writer)?;
        writer
            .write_all(&compressed)
            .map_err(|e| StorageError::io_error(format!("PageWriter write page data: {}", e)))?;
        self.page_count += 1;
        Ok(())
    }

    pub fn write_all<W: std::io::Write>(
        &mut self,
        writer: &mut W,
        data: &[u8],
    ) -> StorageResult<()> {
        if self.page_size == 0 || self.page_size > MAX_PAGE_SIZE {
            return Err(StorageError::invalid_input(format!(
                "invalid page size: {}",
                self.page_size
            )));
        }
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + self.page_size).min(data.len());
            let chunk = &data[offset..end];
            self.write_page(writer, chunk)?;
            offset = end;
        }
        Ok(())
    }

    pub fn page_count(&self) -> u32 {
        self.page_count
    }
}

pub struct PageReader {
    page_size: usize,
}

impl PageReader {
    pub fn new(page_size: usize) -> Self {
        Self { page_size }
    }

    pub fn read_page<R: std::io::Read>(&self, reader: &mut R) -> StorageResult<Vec<u8>> {
        let header = PageHeader::deserialize(reader)?;
        if header.page_size == 0 || header.page_size as usize > self.page_size {
            return Err(StorageError::deserialize_error(format!(
                "invalid page size: {}, reader page size: {}",
                header.page_size, self.page_size
            )));
        }
        if !matches!(
            header.compression_type,
            COMPRESSION_MARKER_NONE | COMPRESSION_MARKER_ZSTD
        ) {
            return Err(StorageError::deserialize_error(format!(
                "unknown page compression type: {}",
                header.compression_type
            )));
        }
        let compressed_len = header.compressed_len as usize;
        if compressed_len > MAX_PAGE_SIZE.saturating_mul(2) {
            return Err(StorageError::deserialize_error(format!(
                "compressed page is too large: {}",
                compressed_len
            )));
        }
        let mut bounded = crate::safe_read::BoundedReader::new(reader, compressed_len);
        let mut compressed = vec![0u8; compressed_len];
        bounded.read_exact(&mut compressed).map_err(|e| {
            StorageError::io_error(format!("PageReader read compressed data: {}", e))
        })?;
        if bounded.remaining() != 0 {
            return Err(StorageError::deserialize_error(format!(
                "expected {} bytes of page data, but {} bytes remained",
                compressed_len,
                bounded.remaining()
            )));
        }
        let actual_crc = crc32fast::hash(&compressed);
        if actual_crc != header.crc32 {
            return Err(StorageError::deserialize_error(
                "Page data CRC32 mismatch".to_string(),
            ));
        }
        let decompressed = if header.compression_type == COMPRESSION_MARKER_ZSTD {
            let decoder = zstd::stream::read::Decoder::new(std::io::Cursor::new(&compressed))
                .map_err(|e| StorageError::io_error(format!("zstd decompress failed: {}", e)))?;
            let mut limited = decoder.take(header.page_size as u64 + 1);
            let mut decompressed = Vec::with_capacity(header.page_size as usize);
            std::io::Read::read_to_end(&mut limited, &mut decompressed)
                .map_err(|e| StorageError::io_error(format!("zstd decompress failed: {}", e)))?;
            decompressed
        } else {
            compressed
        };
        if decompressed.len() != header.page_size as usize {
            return Err(StorageError::deserialize_error(format!(
                "Page size mismatch: expected {}, got {}",
                header.page_size,
                decompressed.len()
            )));
        }
        Ok(decompressed)
    }

    pub fn read_all<R: std::io::Read>(
        &self,
        reader: &mut R,
        page_count: u32,
    ) -> StorageResult<Vec<u8>> {
        let mut result = Vec::new();
        for _ in 0..page_count {
            let page = self.read_page(reader)?;
            result.extend_from_slice(&page);
        }
        Ok(result)
    }
}

/// One compressed page located by the page scan: where its header sits in
/// the file and which logical decompressed range it covers.
#[derive(Debug, Clone, Copy)]
pub struct PageIndexEntry {
    pub file_offset: u64,
    pub logical_offset: u64,
    pub logical_len: u32,
}

/// Directory of every page in one paged file, built by reading page
/// headers and seeking over compressed bodies. Building it decompresses
/// nothing, so opening a large file into a directory costs one small
/// fixed record per page instead of the whole logical payload.
#[derive(Debug, Clone)]
pub struct PageFileIndex {
    pub page_size: usize,
    pub entries: Vec<PageIndexEntry>,
    pub total_logical: u64,
}

impl PageFileIndex {
    /// Scan `path`: parse the file header, then walk page headers seeking
    /// past bodies. Any structural mismatch (magic, page width, unknown
    /// marker, oversized body, trailing bytes) fails the scan loudly.
    pub fn scan(path: &Path) -> StorageResult<(ColumnFileHeader, Self)> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let header = ColumnFileHeader::deserialize(&mut file)?;
        let mut entries = Vec::with_capacity(header.page_count as usize);
        let mut logical_offset = 0u64;
        for page_no in 0..header.page_count {
            let file_offset = file
                .stream_position()
                .map_err(|e| StorageError::io_error(format!("page scan position failed: {}", e)))?;
            let page = PageHeader::deserialize(&mut file)?;
            if page.page_size == 0 || page.page_size as usize > header.page_size {
                return Err(StorageError::deserialize_error(format!(
                    "page {} declares invalid size {} (file page size {})",
                    page_no, page.page_size, header.page_size
                )));
            }
            if !matches!(
                page.compression_type,
                COMPRESSION_MARKER_NONE | COMPRESSION_MARKER_ZSTD
            ) {
                return Err(StorageError::deserialize_error(format!(
                    "page {} has unknown compression type {}",
                    page_no, page.compression_type
                )));
            }
            if page.compressed_len as usize > MAX_PAGE_SIZE.saturating_mul(2) {
                return Err(StorageError::deserialize_error(format!(
                    "page {} compressed body too large: {}",
                    page_no, page.compressed_len
                )));
            }
            entries.push(PageIndexEntry {
                file_offset,
                logical_offset,
                logical_len: page.page_size,
            });
            logical_offset += page.page_size as u64;
            file.seek(SeekFrom::Current(page.compressed_len as i64))
                .map_err(|e| {
                    StorageError::io_error(format!("page {} seek over body failed: {}", page_no, e))
                })?;
        }
        let mut trailing = [0u8; 1];
        if file.read(&mut trailing)? != 0 {
            return Err(StorageError::deserialize_error(
                "trailing bytes after paged file pages",
            ));
        }
        Ok((
            header,
            Self {
                // Patched to the header page size by `PageWindowCursor::open`;
                // the scan itself never decompresses through this field.
                page_size: 0,
                entries,
                total_logical: logical_offset,
            },
        ))
    }

    /// Index of the page covering logical offset `pos`, if any.
    fn page_for(&self, pos: u64) -> Option<usize> {
        let idx = self
            .entries
            .partition_point(|entry| entry.logical_offset <= pos);
        if idx == 0 {
            return None;
        }
        let candidate = idx - 1;
        let entry = &self.entries[candidate];
        (pos < entry.logical_offset + entry.logical_len as u64).then_some(candidate)
    }
}

/// Decompressed pages retained by the window cursor at any moment.
const WINDOW_PAGES: usize = 4;

/// Streaming reader over one paged file with a bounded decompressed
/// window. Pages are decompressed on demand, pages behind the cursor are
/// dropped, and `seek_to` repositions by file offset from the page index
/// so random chunk starts never materialize the whole logical payload.
/// Peak heap is the window plus one record being parsed.
pub struct PageWindowCursor {
    file: std::fs::File,
    index: std::sync::Arc<PageFileIndex>,
    window: std::collections::VecDeque<(usize, Vec<u8>)>,
    pos: u64,
}

impl PageWindowCursor {
    pub fn open(path: &Path) -> StorageResult<(ColumnFileHeader, Self)> {
        let (header, index) = PageFileIndex::scan(path)?;
        let page_size = header.page_size;
        let file = std::fs::File::open(path).map_err(|e| {
            StorageError::io_error(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let mut index = index;
        index.page_size = page_size;
        Ok((
            header,
            Self {
                file,
                index: std::sync::Arc::new(index),
                window: std::collections::VecDeque::new(),
                pos: 0,
            },
        ))
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn total_logical(&self) -> u64 {
        self.index.total_logical
    }

    pub fn remaining(&self) -> u64 {
        self.index.total_logical.saturating_sub(self.pos)
    }

    /// Reposition to an absolute logical offset. Window pages outside the
    /// landing page are dropped; the landing page is re-read from its file
    /// offset on the next read.
    pub fn seek_to(&mut self, pos: u64) -> StorageResult<()> {
        if pos > self.index.total_logical {
            return Err(StorageError::deserialize_error(format!(
                "window seek to {} exceeds logical length {}",
                pos, self.index.total_logical
            )));
        }
        self.pos = pos;
        if let Some(idx) = self.index.page_for(pos) {
            let still_windowed = self.window.iter().any(|(page_idx, _)| *page_idx == idx);
            if !still_windowed {
                self.window.clear();
            } else {
                while self
                    .window
                    .front()
                    .is_some_and(|(page_idx, _)| *page_idx < idx)
                {
                    self.window.pop_front();
                }
                while self
                    .window
                    .back()
                    .is_some_and(|(page_idx, _)| *page_idx > idx)
                {
                    self.window.pop_back();
                }
            }
        } else {
            self.window.clear();
        }
        Ok(())
    }

    /// Skip exactly `n` logical bytes without copying them anywhere: pages
    /// stream through the bounded window and are dropped behind the cursor.
    pub fn skip_exact(&mut self, mut n: u64) -> StorageResult<()> {
        let mut scratch = [0u8; 8192];
        while n > 0 {
            let want = n.min(scratch.len() as u64) as usize;
            let read = std::io::Read::read(self, &mut scratch[..want])?;
            if read == 0 {
                return Err(StorageError::deserialize_error(format!(
                    "window skip of {} bytes hit end of stream",
                    n
                )));
            }
            n -= read as u64;
        }
        Ok(())
    }

    fn load_page(&mut self, idx: usize) -> StorageResult<()> {
        use std::io::Seek;
        if self.window.iter().any(|(page_idx, _)| *page_idx == idx) {
            return Ok(());
        }
        let entry = self.index.entries[idx];
        self.file
            .seek(std::io::SeekFrom::Start(entry.file_offset))
            .map_err(|e| StorageError::io_error(format!("page seek failed: {}", e)))?;
        let reader = PageReader::new(self.index.page_size);
        let page = reader.read_page(&mut self.file)?;
        if page.len() as u32 != entry.logical_len {
            return Err(StorageError::deserialize_error(format!(
                "page {} size drifted between scan and read: {} vs {}",
                idx,
                page.len(),
                entry.logical_len
            )));
        }
        self.window.push_back((idx, page));
        while self.window.len() > WINDOW_PAGES {
            self.window.pop_front();
        }
        Ok(())
    }
}

impl std::io::Read for PageWindowCursor {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.index.total_logical {
            return Ok(0);
        }
        let idx = self.index.page_for(self.pos).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "logical offset outside page index",
            )
        })?;
        self.load_page(idx)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        let entry = self.index.entries[idx];
        let within = (self.pos - entry.logical_offset) as usize;
        let page = &self
            .window
            .iter()
            .find(|(page_idx, _)| *page_idx == idx)
            .expect("loaded page is windowed")
            .1;
        let available = page.len() - within;
        let take = available.min(buf.len());
        buf[..take].copy_from_slice(&page[within..within + take]);
        self.pos += take as u64;
        // Drop pages fully behind the cursor so the window never carries
        // more than the landing pages.
        let next_idx = self.index.page_for(self.pos);
        while self
            .window
            .front()
            .is_some_and(|(page_idx, _)| next_idx.is_none_or(|next| *page_idx < next))
        {
            self.window.pop_front();
        }
        Ok(take)
    }
}

/// Streaming page writer: buffers at most one decompressed page and emits
/// each full page through `PageWriter`, so writing a large logical payload
/// never materializes it as one heap buffer.
pub struct PageStreamWriter<W: std::io::Write> {
    inner: W,
    page_writer: PageWriter,
    page_size: usize,
    buf: Vec<u8>,
}

impl<W: std::io::Write> PageStreamWriter<W> {
    pub fn new(inner: W, page_size: usize, level: i32) -> Self {
        Self {
            inner,
            page_writer: PageWriter::new(page_size, level),
            page_size,
            buf: Vec::with_capacity(page_size),
        }
    }

    pub fn page_count(&self) -> u32 {
        self.page_writer.page_count()
    }

    /// Flush the buffered tail page (if any) and return the total page
    /// count, for patching the file header afterwards.
    pub fn finish(mut self) -> StorageResult<u32> {
        if !self.buf.is_empty() {
            let tail = std::mem::take(&mut self.buf);
            self.page_writer.write_page(&mut self.inner, &tail)?;
        }
        self.inner
            .flush()
            .map_err(|e| StorageError::io_error(format!("streaming page flush failed: {}", e)))?;
        Ok(self.page_writer.page_count())
    }
}

impl<W: std::io::Write> std::io::Write for PageStreamWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        while self.buf.len() >= self.page_size {
            let page: Vec<u8> = self.buf.drain(..self.page_size).collect();
            self.page_writer
                .write_page(&mut self.inner, &page)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Write one paged file by streaming logical bytes through `writer_fn`:
/// a placeholder header goes first, pages stream behind it, then the real
/// page count is seek-patched into the header before the shadow file is
/// synced and renamed into place (same publish discipline as the
/// whole-buffer writer).
pub fn write_paged_file_streaming<P, F>(
    path: P,
    page_size: usize,
    level: i32,
    total_rows: u32,
    writer_fn: F,
) -> StorageResult<()>
where
    P: AsRef<Path>,
    F: FnOnce(&mut dyn std::io::Write) -> StorageResult<()>,
{
    use std::io::{Seek, SeekFrom, Write};
    let path = path.as_ref();
    let shadow_path = path.with_extension("tmp");
    let page_count = {
        let mut file = std::fs::File::create(&shadow_path).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to write shadow file {}: {}",
                shadow_path.display(),
                e
            ))
        })?;
        ColumnFileHeader {
            page_size,
            page_count: 0,
            total_rows,
        }
        .serialize(&mut file)?;
        let count = {
            let mut stream = PageStreamWriter::new(&mut file, page_size, level);
            writer_fn(&mut stream)?;
            stream.finish()?
        };
        file.seek(SeekFrom::Start(0))
            .map_err(|e| StorageError::io_error(format!("header patch seek failed: {}", e)))?;
        ColumnFileHeader {
            page_size,
            page_count: count,
            total_rows,
        }
        .serialize(&mut file)?;
        file.sync_all().map_err(|e| {
            StorageError::io_error(format!(
                "Failed to sync shadow file {}: {}",
                shadow_path.display(),
                e
            ))
        })?;
        count
    };
    let _ = page_count;
    std::fs::rename(&shadow_path, path).map_err(|e| {
        StorageError::io_error(format!(
            "Failed to rename shadow file {} to {}: {}",
            shadow_path.display(),
            path.display(),
            e
        ))
    })?;
    sync_dir_for_path(path)?;
    Ok(())
}

pub fn write_shadow_file<P: AsRef<std::path::Path>>(path: P, data: &[u8]) -> StorageResult<()> {
    write_shadow_file_without_dir_sync(&path, data)?;
    sync_dir_for_path(path.as_ref())?;
    Ok(())
}

pub fn write_shadow_file_without_dir_sync<P: AsRef<std::path::Path>>(
    path: P,
    data: &[u8],
) -> StorageResult<()> {
    use std::io::Write;
    let path = path.as_ref();
    let shadow_path = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&shadow_path).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to write shadow file {}: {}",
                shadow_path.display(),
                e
            ))
        })?;
        file.write_all(data).map_err(|e| {
            StorageError::io_error(format!(
                "Failed to write shadow file {}: {}",
                shadow_path.display(),
                e
            ))
        })?;
        file.sync_all().map_err(|e| {
            StorageError::io_error(format!(
                "Failed to sync shadow file {}: {}",
                shadow_path.display(),
                e
            ))
        })?;
    }
    std::fs::rename(&shadow_path, path).map_err(|e| {
        StorageError::io_error(format!(
            "Failed to rename shadow file {} to {}: {}",
            shadow_path.display(),
            path.display(),
            e
        ))
    })?;
    Ok(())
}

pub fn sync_dir_for_path(path: &std::path::Path) -> StorageResult<()> {
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

pub fn sync_dir<P: AsRef<std::path::Path>>(dir: P) -> StorageResult<()> {
    let dir = dir.as_ref();
    linkrs_core::fs::sync_dir(dir).map_err(|e| {
        StorageError::io_error(format!(
            "Failed to sync parent dir for {}: {}",
            dir.display(),
            e
        ))
    })?;
    Ok(())
}

pub fn cleanup_shadow_files<P: AsRef<std::path::Path>>(dir: P) -> StorageResult<usize> {
    let mut cleaned = 0usize;
    let dir = dir.as_ref();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "tmp") {
                std::fs::remove_file(&path).map_err(|e| {
                    StorageError::io_error(format!(
                        "Failed to remove shadow file {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                cleaned += 1;
            }
        }
    }
    Ok(cleaned)
}

type TableFlushLock = Arc<Mutex<()>>;

static TABLE_FLUSH_LOCKS: LazyLock<Mutex<HashMap<PathBuf, TableFlushLock>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run a whole-table flush holding the process-wide lock for its directory.
///
/// A flush starts by deleting leftover `*.tmp` shadow files and finishes by
/// renaming fresh ones into place. Two flushes overlapping on one directory
/// let the second one's cleanup delete the first one's in-flight shadow
/// file, failing its rename. The lock spans the entire flush so cleanup and
/// publish stay in one critical section. Sharing one path across processes
/// is unsupported and remains unguarded.
pub fn with_table_flush_lock<R>(dir: &Path, flush: impl FnOnce() -> R) -> R {
    with_process_dir_lock(dir, flush)
}

/// Serialize whole checkpoints (and open-time checkpoint cleanup) that target
/// the same checkpoint directory within this process.
///
/// Checkpoint attempts reuse sequence-numbered temp directories, and `open`
/// deletes leftover temp/unpublished checkpoint directories. Without
/// process-wide exclusion a second checkpoint (or a fresh `open`) can remove
/// the temp tree of an in-flight checkpoint, failing its file renames. The
/// lock spans the entire checkpoint and the open-time cleanup.
pub fn with_checkpoint_dir_lock<R>(dir: &Path, op: impl FnOnce() -> R) -> R {
    with_process_dir_lock(dir, op)
}

fn with_process_dir_lock<R>(dir: &Path, op: impl FnOnce() -> R) -> R {
    let key = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let lock = {
        let mut table = TABLE_FLUSH_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.get(&key).cloned().unwrap_or_else(|| {
            let lock: TableFlushLock = Arc::new(Mutex::new(()));
            table.insert(key.clone(), Arc::clone(&lock));
            lock
        })
    };
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    op()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe_read::BoundedReader;

    #[test]
    fn test_page_write_read_roundtrip() {
        let data = b"test page data for compression";
        let mut buffer = Vec::new();
        let mut writer = PageWriter::new(1024, 3);
        writer.write_page(&mut buffer, data).unwrap();
        let mut cursor = std::io::Cursor::new(&buffer);
        let reader = PageReader::new(1024);
        let result = reader.read_page(&mut cursor).unwrap();
        assert_eq!(&result, data);
    }

    #[test]
    fn test_column_file_header_roundtrip() {
        let header = ColumnFileHeader {
            page_size: 4096,
            page_count: 10,
            total_rows: 1000,
        };
        let mut buffer = Vec::new();
        header.serialize(&mut buffer).unwrap();
        let mut cursor = std::io::Cursor::new(&buffer);
        let result = ColumnFileHeader::deserialize(&mut cursor).unwrap();
        assert_eq!(result.page_size, header.page_size);
        assert_eq!(result.page_count, header.page_count);
        assert_eq!(result.total_rows, header.total_rows);
    }

    #[test]
    fn test_column_file_header_rejects_corrupt_magic() {
        let header = ColumnFileHeader {
            page_size: 4096,
            page_count: 10,
            total_rows: 1000,
        };
        let mut buffer = Vec::new();
        header.serialize(&mut buffer).unwrap();
        buffer[0] = 0xFF;
        let mut cursor = std::io::Cursor::new(&buffer);
        let result = ColumnFileHeader::deserialize(&mut cursor);
        assert!(result.is_err());
    }

    #[test]
    fn window_cursor_reads_skips_and_seeks_across_pages() {
        use std::io::Read;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windowed.bin");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        write_paged_file_streaming(&path, 4096, 3, 7, |writer| {
            writer.write_all(&payload)?;
            writer.write_all(b"tail-marker")?;
            Ok(())
        })
        .expect("streaming write");
        let (header, mut cursor) = PageWindowCursor::open(&path).expect("window open");
        assert_eq!(header.total_rows, 7);
        assert_eq!(cursor.total_logical(), (payload.len() + 11) as u64);
        // Sequential read crosses page boundaries.
        let mut head = vec![0u8; 10_000];
        cursor.read_exact(&mut head).expect("head read");
        assert_eq!(&head, &payload[..10_000]);
        // Skip lands exactly in the tail.
        cursor
            .skip_exact((payload.len() - 10_000) as u64)
            .expect("skip to tail");
        let mut tail = Vec::new();
        cursor.read_to_end(&mut tail).expect("tail read");
        assert_eq!(tail, b"tail-marker");
        // Seek back into an earlier page re-reads from the index.
        cursor.seek_to(8192).expect("seek back");
        let mut mid = vec![0u8; 100];
        cursor.read_exact(&mut mid).expect("mid read");
        assert_eq!(&mid, &payload[8192..8292]);
        assert!(cursor.seek_to(cursor.total_logical() + 1).is_err());
    }

    #[test]
    fn streaming_writer_roundtrips_through_page_reader() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("streamed.bin");
        let payload: Vec<u8> = (0..150_000u32).map(|i| ((i * 31) % 253) as u8).collect();
        write_paged_file_streaming(&path, 8192, 3, 3, |writer| {
            writer.write_all(&payload)?;
            Ok(())
        })
        .expect("streaming write");
        let (data, total_rows) =
            crate::vertex::vertex_table::core::VertexTable::read_pages_from_file(&path)
                .expect("streamed file reads back through the legacy whole reader");
        assert_eq!(total_rows, 3);
        assert_eq!(data, payload);
    }

    #[test]
    fn test_safe_read_prevents_over_read() {
        let data = [0u8; 100];
        let mut cursor = std::io::Cursor::new(&data[..]);
        let mut reader = BoundedReader::new(&mut cursor, 10);
        let mut buf = [0u8; 20];
        let result = reader.read_exact(&mut buf);
        assert!(result.is_err());
    }
}
