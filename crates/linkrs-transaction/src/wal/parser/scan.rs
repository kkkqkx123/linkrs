//! Byte-scan engine: header decode, LSN chain validation, length /
//! op-type / checksum validation, compression decode and record reassembly.

use linkrs_core::wal::types::{
    Lsn, RecordType, WalCompression, WalError, WalFileHeader, WalHeader, WalOpType,
    WalRecoveryMode, WalResult, WAL_FILE_HEADER_SIZE, WAL_HEADER_SIZE,
};

use super::fragment::FragmentBuffer;
use super::types::{ParsedWalEntry, RecoveryResult};

/// Scan one whole WAL file buffer into a recovery result.
pub(super) fn parse_wal_file_bytes(
    buffer: &[u8],
    file_start_lsn: Lsn,
    recovery_mode: WalRecoveryMode,
    verify_checksum: bool,
) -> WalResult<RecoveryResult> {
    let mut result = RecoveryResult::default();
    let mut fragment_buffer = FragmentBuffer::new();
    let mut expected_prev_lsn = file_start_lsn;

    let mut offset = WAL_FILE_HEADER_SIZE;
    while offset + WAL_HEADER_SIZE <= buffer.len() {
        let header = match WalHeader::from_bytes(&buffer[offset..offset + WAL_HEADER_SIZE]) {
            Some(h) => h,
            None => match recovery_mode {
                WalRecoveryMode::AbortOnCorruption => {
                    return Err(WalError::Corrupted(format!(
                        "Invalid WAL header at offset {}",
                        offset
                    )));
                }
                _ => {
                    result.corrupted_count += 1;
                    offset += 1;
                    continue;
                }
            },
        };

        if is_zero_padding(&header) {
            break;
        }

        validate_lsn_chain(
            &header,
            expected_prev_lsn,
            file_start_lsn,
            offset,
            buffer.len(),
        )?;

        let remaining = buffer.len() - offset - WAL_HEADER_SIZE;
        if !header.is_length_valid(remaining) {
            result.corrupted_count += 1;
            break;
        }

        let payload_start = offset + WAL_HEADER_SIZE;
        let payload_end = payload_start + header.length() as usize;

        if let Err(error) = WalOpType::try_from(header.op_type) {
            match recovery_mode {
                WalRecoveryMode::AbortOnCorruption => return Err(error),
                _ => {
                    result.corrupted_count += 1;
                    offset = payload_end;
                    continue;
                }
            }
        }

        let payload = buffer[payload_start..payload_end].to_vec();

        if let Some(computed) = checksum_mismatch(&header, &payload, verify_checksum) {
            match recovery_mode {
                WalRecoveryMode::AbortOnCorruption => {
                    return Err(WalError::ChecksumMismatch {
                        expected: header.checksum,
                        actual: computed,
                    });
                }
                _ => {
                    result.corrupted_count += 1;
                    offset = payload_end;
                    continue;
                }
            }
        }

        let final_payload = match decode_record_payload(&header, payload) {
            Ok(decompressed) => decompressed,
            Err(e) => match recovery_mode {
                WalRecoveryMode::AbortOnCorruption => return Err(e),
                _ => {
                    result.corrupted_count += 1;
                    offset = payload_end;
                    continue;
                }
            },
        };

        let record_type = header.record_type;
        let entry_lsn = header.lsn();
        expected_prev_lsn = entry_lsn;

        if record_type == RecordType::Full {
            push_entry(
                &mut result,
                ParsedWalEntry {
                    header,
                    payload: final_payload,
                    checksum_valid: true,
                    offset,
                    lsn: entry_lsn,
                    prev_lsn: header.prev_lsn(),
                    file_start_lsn,
                },
            );
        } else {
            let is_complete = fragment_buffer.add_fragment(header, final_payload);
            if is_complete {
                let assembled = fragment_buffer.assemble().unwrap_or_default();
                let first_header = fragment_buffer
                    .get_first_header()
                    .cloned()
                    .unwrap_or(header);
                fragment_buffer.reset();

                push_entry(
                    &mut result,
                    ParsedWalEntry {
                        header: first_header,
                        payload: assembled,
                        checksum_valid: true,
                        offset,
                        lsn: first_header.lsn(),
                        prev_lsn: first_header.prev_lsn(),
                        file_start_lsn,
                    },
                );
            }
        }

        offset = payload_end;
    }

    Ok(result)
}

/// A zero timestamp, zero length and zero LSN marks the zero-filled tail.
fn is_zero_padding(header: &WalHeader) -> bool {
    header.timestamp == 0 && header.length() == 0 && header.lsn == 0
}

/// Verify `header` continues the LSN chain from `expected_prev_lsn`.
fn validate_lsn_chain(
    header: &WalHeader,
    expected_prev_lsn: Lsn,
    file_start_lsn: Lsn,
    offset: usize,
    buffer_len: usize,
) -> WalResult<()> {
    let expected_lsn = header
        .prev_lsn()
        .as_u64()
        .checked_add(WAL_HEADER_SIZE as u64)
        .and_then(|lsn| lsn.checked_add(header.length() as u64))
        .ok_or_else(|| WalError::Corrupted(format!("LSN overflow at offset {}", offset)))?;
    if header.prev_lsn() != expected_prev_lsn || header.lsn() != Lsn::new(expected_lsn) {
        log::error!(
            "WAL LSN CHAIN DEBUG: file_start_lsn={}, expected_prev={}, got_prev={}, got_lsn={}, offset={}, buffer_len={}",
            file_start_lsn, expected_prev_lsn, header.prev_lsn(), header.lsn(), offset, buffer_len
        );
        return Err(WalError::Corrupted(format!(
            "Invalid LSN chain at offset {}: expected prev {}, got prev {}, lsn {}",
            offset,
            expected_prev_lsn,
            header.prev_lsn(),
            header.lsn()
        )));
    }
    Ok(())
}

/// `Some(computed)` when the stored checksum disagrees with the payload.
fn checksum_mismatch(header: &WalHeader, payload: &[u8], verify_checksum: bool) -> Option<u32> {
    if verify_checksum && header.checksum != 0 {
        let computed = compute_checksum(header, payload);
        if computed != header.checksum {
            return Some(computed);
        }
    }
    None
}

fn decode_record_payload(header: &WalHeader, payload: Vec<u8>) -> WalResult<Vec<u8>> {
    if header.is_compressed() {
        decompress_payload(&payload, header.compression())
    } else {
        Ok(payload)
    }
}

/// Append an entry and fold its timestamp/LSN into the running watermarks.
fn push_entry(result: &mut RecoveryResult, entry: ParsedWalEntry) {
    let timestamp = entry.header.timestamp;
    let lsn = entry.lsn;
    result.all_entries.push(entry);
    result.last_timestamp = result.last_timestamp.max(timestamp);
    if lsn > result.last_lsn {
        result.last_lsn = lsn;
    }
}

fn compute_checksum(header: &WalHeader, payload: &[u8]) -> u32 {
    use crc32fast::Hasher;
    let mut hasher = Hasher::new();
    hasher.update(&header.length.to_le_bytes());
    hasher.update(&[
        header.op_type,
        header.is_update as u8,
        header.record_type as u8,
    ]);
    hasher.update(&header.flags.to_le_bytes());
    hasher.update(&header.timestamp.to_le_bytes());
    hasher.update(&header.lsn.to_le_bytes());
    hasher.update(&header.prev_lsn.to_le_bytes());
    hasher.update(payload);
    hasher.finalize()
}

pub fn compute_checksum_public(header: &WalHeader, payload: &[u8]) -> u32 {
    compute_checksum(header, payload)
}

pub fn verify_entry_checksum(entry: &ParsedWalEntry) -> bool {
    if entry.header.checksum == 0 {
        return true;
    }
    compute_checksum(&entry.header, &entry.payload) == entry.header.checksum
}

fn decompress_payload(payload: &[u8], compression: WalCompression) -> WalResult<Vec<u8>> {
    match compression {
        WalCompression::Zstd => {
            zstd::decode_all(payload).map_err(|e| WalError::DeserializationError(e.to_string()))
        }
        WalCompression::None => Ok(payload.to_vec()),
    }
}

/// Streaming sibling of [`parse_wal_file_bytes`]: yields one assembled
/// entry at a time from a buffered file cursor, so recovery memory stays
/// bounded by the largest single record/batch instead of the whole WAL.
/// With `retain_payloads` false, payloads are seek-skipped (headers and
/// the LSN chain still validate), which serves boundary probes that only
/// need watermarks. A torn or corrupt record ends the stream at the
/// last valid entry, mirroring tail truncation.
pub(super) struct WalFileStream {
    reader: std::io::BufReader<std::fs::File>,
    expected_prev_lsn: Lsn,
    file_start_lsn: Lsn,
    remaining: u64,
    offset: usize,
    recovery_mode: WalRecoveryMode,
    verify_checksum: bool,
    retain_payloads: bool,
    fragment_buffer: FragmentBuffer,
    done: bool,
    corrupted: usize,
    probe_seen: u64,
}

impl WalFileStream {
    /// Open one segment file and validate its file header. Empty files
    /// yield an immediately exhausted stream.
    pub(super) fn open(
        path: &std::path::Path,
        recovery_mode: WalRecoveryMode,
        verify_checksum: bool,
        retain_payloads: bool,
    ) -> WalResult<Self> {
        eprintln!("[stage] stream-open: {:?}", path);
        use std::io::{Read, Seek, SeekFrom};
        let metadata =
            std::fs::metadata(path).map_err(|e| WalError::IoError(e.to_string()))?;
        let mut file = std::fs::File::open(path).map_err(|e| WalError::IoError(e.to_string()))?;
        let file_len = metadata.len();
        if file_len == 0 {
            return Ok(Self {
                reader: std::io::BufReader::new(file),
                expected_prev_lsn: Lsn::ZERO,
                file_start_lsn: Lsn::ZERO,
                remaining: 0,
                offset: WAL_FILE_HEADER_SIZE,
                recovery_mode,
                verify_checksum,
                retain_payloads,
                fragment_buffer: FragmentBuffer::new(),
                done: true,
                corrupted: 0,
                probe_seen: 0,
            });
        }
        if file_len < WAL_FILE_HEADER_SIZE as u64 {
            return Err(WalError::InvalidFileHeader);
        }
        let mut header_buf = vec![0u8; WAL_FILE_HEADER_SIZE];
        file.read_exact(&mut header_buf)
            .map_err(|e| WalError::IoError(e.to_string()))?;
        let file_header = WalFileHeader::from_bytes(&header_buf)
            .ok_or(WalError::InvalidFileHeader)?;
        if !file_header.is_valid() {
            return Err(WalError::InvalidFileHeader);
        }
        let file_start_lsn = file_header.start_lsn();
        file.seek(SeekFrom::Start(WAL_FILE_HEADER_SIZE as u64))
            .map_err(|e| WalError::IoError(e.to_string()))?;
        Ok(Self {
            reader: std::io::BufReader::with_capacity(64 * 1024, file),
            expected_prev_lsn: file_start_lsn,
            file_start_lsn,
            remaining: file_len - WAL_FILE_HEADER_SIZE as u64,
            offset: WAL_FILE_HEADER_SIZE,
            recovery_mode,
            verify_checksum,
            retain_payloads,
            fragment_buffer: FragmentBuffer::new(),
            done: false,
            corrupted: 0,
            probe_seen: 0,
        })
    }

    /// Records skipped as corrupted so far.
    pub(super) fn corrupted_count(&self) -> usize {
        self.corrupted
    }
}

impl Iterator for WalFileStream {
    type Item = WalResult<ParsedWalEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        use std::io::{Read, Seek, SeekFrom};
        loop {
            if self.done || self.remaining < WAL_HEADER_SIZE as u64 {
                self.done = true;
                return None;
            }
            let mut header_buf = [0u8; WAL_HEADER_SIZE];
            match self.reader.read_exact(&mut header_buf) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.done = true;
                    return None;
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(WalError::IoError(error.to_string())));
                }
            }
            self.remaining -= WAL_HEADER_SIZE as u64;
            self.offset += WAL_HEADER_SIZE;
            let header = match WalHeader::from_bytes(&header_buf) {
                Some(header) => header,
                None => {
                    self.corrupted += 1;
                    self.done = true;
                    if self.recovery_mode == WalRecoveryMode::AbortOnCorruption {
                        return Some(Err(WalError::Corrupted(format!(
                            "Invalid WAL header at offset {}",
                            self.offset
                        ))));
                    }
                    return None;
                }
            };
            if is_zero_padding(&header) {
                self.done = true;
                return None;
            }
            if let Err(error) = validate_lsn_chain(
                &header,
                self.expected_prev_lsn,
                self.file_start_lsn,
                self.offset,
                self.offset + self.remaining as usize,
            ) {
                self.done = true;
                return Some(Err(error));
            }
            let payload_len = header.length() as usize;
            if !header.is_length_valid(self.remaining as usize) {
                self.corrupted += 1;
                self.done = true;
                return None;
            }
            let record_offset = self.offset;
            let entry_lsn = header.lsn();
            if !self.retain_payloads {
                // Discard through the buffer instead of seeking: a
                // relative seek on BufReader discards the buffered
                // window and forces an lseek per record, which turns
                // a header-only probe of a large segment into minutes
                // of syscalls. Reading through costs memcpy at cache
                // speed and stays strictly monotonic.
                // Stack scratch reuse: no per-record allocation, so a
                // header-only probe over a fragmented post-bootstrap
                // heap does not fault in fresh pages per record.
                let mut scratch = [0u8; 8192];
                let mut left = payload_len as u64;
                let mut discard_error: Option<std::io::Error> = None;
                while left > 0 {
                    let chunk = left.min(scratch.len() as u64) as usize;
                    match self.reader.read_exact(&mut scratch[..chunk]) {
                        Ok(()) => left -= chunk as u64,
                        Err(error) => {
                            discard_error = Some(error);
                            break;
                        }
                    }
                }
                if let Some(error) = discard_error {
                    self.done = true;
                    if error.kind() == std::io::ErrorKind::UnexpectedEof {
                        return None;
                    }
                    return Some(Err(WalError::IoError(error.to_string())));
                }
                self.remaining -= payload_len as u64;
                self.offset += payload_len;
                self.expected_prev_lsn = entry_lsn;
                self.probe_seen += 1;
                if self.probe_seen % 10_000_000 == 0 {
                    eprintln!("[stage] probe {} offset={}", self.probe_seen, self.offset);
                }
                return Some(Ok(ParsedWalEntry {
                    header,
                    payload: Vec::new(),
                    checksum_valid: true,
                    offset: record_offset,
                    lsn: entry_lsn,
                    prev_lsn: header.prev_lsn(),
                    file_start_lsn: self.file_start_lsn,
                }));
            }
            let mut payload = vec![0u8; payload_len];
            match self.reader.read_exact(&mut payload) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.done = true;
                    return None;
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(WalError::IoError(error.to_string())));
                }
            }
            self.remaining -= payload_len as u64;
            self.offset += payload_len;
            if WalOpType::try_from(header.op_type).is_err() {
                self.corrupted += 1;
                if self.recovery_mode == WalRecoveryMode::AbortOnCorruption {
                    self.done = true;
                    return Some(Err(WalError::Corrupted(format!(
                        "Invalid WAL operation {} at offset {}",
                        header.op_type, record_offset
                    ))));
                }
                // Mirrors the slice scan: the skipped entry does not
                // advance the chain, so the next record ends the stream.
                continue;
            }
            if checksum_mismatch(&header, &payload, self.verify_checksum).is_some() {
                self.corrupted += 1;
                if self.recovery_mode == WalRecoveryMode::AbortOnCorruption {
                    self.done = true;
                    return Some(Err(WalError::ChecksumMismatch {
                        expected: header.checksum,
                        actual: compute_checksum(&header, &payload),
                    }));
                }
                continue;
            }
            let final_payload = match decode_record_payload(&header, payload) {
                Ok(decompressed) => decompressed,
                Err(error) => {
                    self.corrupted += 1;
                    if self.recovery_mode == WalRecoveryMode::AbortOnCorruption {
                        self.done = true;
                        return Some(Err(error));
                    }
                    continue;
                }
            };
            self.expected_prev_lsn = entry_lsn;
            let record_type = header.record_type;
            if record_type == RecordType::Full {
                return Some(Ok(ParsedWalEntry {
                    header,
                    payload: final_payload,
                    checksum_valid: true,
                    offset: record_offset,
                    lsn: entry_lsn,
                    prev_lsn: header.prev_lsn(),
                    file_start_lsn: self.file_start_lsn,
                }));
            }
            let is_complete = self.fragment_buffer.add_fragment(header, final_payload);
            if is_complete {
                let assembled = self.fragment_buffer.assemble().unwrap_or_default();
                let first_header =
                    self.fragment_buffer.get_first_header().cloned().unwrap_or(header);
                self.fragment_buffer.reset();
                return Some(Ok(ParsedWalEntry {
                    header: first_header,
                    payload: assembled,
                    checksum_valid: true,
                    offset: record_offset,
                    lsn: first_header.lsn(),
                    prev_lsn: first_header.prev_lsn(),
                    file_start_lsn: self.file_start_lsn,
                }));
            }
            // Fragment record incomplete: continue to the next record.
        }
    }
}
