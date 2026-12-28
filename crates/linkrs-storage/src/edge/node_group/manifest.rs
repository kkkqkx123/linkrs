//! Per-table group layout manifest: the existing-group directory that
//! drives sparse checkpoint and lazy load.
//!
//! Format version 2 layout, everything little-endian:
//! - version byte (2)
//! - group bits (u32)
//! - out group ids: count (u32) then ids
//! - out directory entries: count (u32) then per entry
//!   `(gid u32, frozen u8, live edge count u64)`
//! - in group ids, then in directory entries, same shape
//!
//! The directory mirrors the id lists exactly (one entry per listed
//! group, either direction): a mismatch is corruption and refuses the
//! open. Entries tell the loader each group's persisted form and live
//! count before any group file is touched, which is what makes
//! shell-first opening possible. There is no pre-version format branch:
//! any other version byte is rejected loudly.

use linkrs_core::{StorageError, StorageResult};

use super::validate_group_bits;

/// Manifest format version written and accepted by this build.
pub const GROUP_MANIFEST_VERSION: u8 = 2;

/// One group's persisted directory record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupDirEntry {
    pub gid: u32,
    /// Whether the group's base file holds the packed frozen form.
    pub frozen: bool,
    /// Live edge count at manifest build time.
    pub edge_count: u64,
}

/// Per-table group layout shared by both directions.
///
/// Records existing group ids rather than contiguous counts:
/// sparse endpoints materialize only groups holding rows, missing groups
/// read as empty and never produce files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableShardManifest {
    pub group_bits: u32,
    pub out_groups: Vec<u32>,
    pub in_groups: Vec<u32>,
    pub out_dirs: Vec<GroupDirEntry>,
    pub in_dirs: Vec<GroupDirEntry>,
}

fn sorted_ids(ids: &[u32]) -> Vec<u32> {
    let mut out = ids.to_vec();
    out.sort_unstable();
    out.dedup();
    out
}

fn sorted_dirs(dirs: &[GroupDirEntry], groups: &[u32]) -> Vec<GroupDirEntry> {
    let mut out: Vec<GroupDirEntry> = dirs
        .iter()
        .copied()
        .filter(|entry| groups.contains(&entry.gid))
        .collect();
    out.sort_by_key(|entry| entry.gid);
    out.dedup_by_key(|entry| entry.gid);
    // Groups without a recorded entry get a mutable zero-count record:
    // the flush builder always records real entries, so synthesis only
    // covers hand-built manifests in tests and tools.
    for gid in groups {
        if !out.iter().any(|entry| entry.gid == *gid) {
            out.push(GroupDirEntry {
                gid: *gid,
                frozen: false,
                edge_count: 0,
            });
        }
    }
    out.sort_by_key(|entry| entry.gid);
    out
}

impl TableShardManifest {
    pub fn encode(&self) -> Vec<u8> {
        let out_groups = sorted_ids(&self.out_groups);
        let in_groups = sorted_ids(&self.in_groups);
        let out_dirs = sorted_dirs(&self.out_dirs, &out_groups);
        let in_dirs = sorted_dirs(&self.in_dirs, &in_groups);
        let mut out = Vec::with_capacity(
            1 + 4
                + (out_groups.len() + in_groups.len()) * 4
                + (out_dirs.len() + in_dirs.len()) * 17
                + 8,
        );
        out.push(GROUP_MANIFEST_VERSION);
        out.extend_from_slice(&self.group_bits.to_le_bytes());
        let write_dir = |out: &mut Vec<u8>, dirs: &[GroupDirEntry]| {
            out.extend_from_slice(&(dirs.len() as u32).to_le_bytes());
            for entry in dirs {
                out.extend_from_slice(&entry.gid.to_le_bytes());
                out.push(u8::from(entry.frozen));
                out.extend_from_slice(&entry.edge_count.to_le_bytes());
            }
        };
        out.extend_from_slice(&(out_groups.len() as u32).to_le_bytes());
        for gid in &out_groups {
            out.extend_from_slice(&gid.to_le_bytes());
        }
        write_dir(&mut out, &out_dirs);
        out.extend_from_slice(&(in_groups.len() as u32).to_le_bytes());
        for gid in &in_groups {
            out.extend_from_slice(&gid.to_le_bytes());
        }
        write_dir(&mut out, &in_dirs);
        out
    }

    pub fn decode(data: &[u8]) -> StorageResult<Self> {
        let bad_slice = || StorageError::deserialize_error("group manifest slice too short");
        if data.is_empty() {
            return Err(StorageError::deserialize_error(
                "group manifest too short: got 0 bytes",
            ));
        }
        if data[0] != GROUP_MANIFEST_VERSION {
            return Err(StorageError::deserialize_error(format!(
                "unsupported group manifest version {} (expected {}): this data \
                 directory was written by an incompatible layout and cannot be \
                 opened; rebuild it by flushing from a compatible source",
                data[0], GROUP_MANIFEST_VERSION
            )));
        }
        if data.len() < 9 {
            return Err(StorageError::deserialize_error(format!(
                "group manifest too short: got {}",
                data.len()
            )));
        }
        let group_bits = u32::from_le_bytes(data[1..5].try_into().map_err(|_| bad_slice())?);
        validate_group_bits(group_bits)?;
        let mut cursor = 5usize;
        let take_u32 = |data: &[u8], cursor: &mut usize| -> StorageResult<u32> {
            if data.len() - *cursor < 4 {
                return Err(StorageError::deserialize_error(
                    "group manifest slice too short",
                ));
            }
            let value = u32::from_le_bytes(
                data[*cursor..*cursor + 4]
                    .try_into()
                    .map_err(|_| bad_slice())?,
            );
            *cursor += 4;
            Ok(value)
        };
        let take_u64 = |data: &[u8], cursor: &mut usize| -> StorageResult<u64> {
            if data.len() - *cursor < 8 {
                return Err(StorageError::deserialize_error(
                    "group manifest slice too short",
                ));
            }
            let value = u64::from_le_bytes(
                data[*cursor..*cursor + 8]
                    .try_into()
                    .map_err(|_| bad_slice())?,
            );
            *cursor += 8;
            Ok(value)
        };
        let take_byte = |data: &[u8], cursor: &mut usize| -> StorageResult<u8> {
            if data.len() - *cursor < 1 {
                return Err(StorageError::deserialize_error(
                    "group manifest slice too short",
                ));
            }
            let value = data[*cursor];
            *cursor += 1;
            Ok(value)
        };
        let read_groups = |data: &[u8],
                           cursor: &mut usize|
         -> StorageResult<(Vec<u32>, Vec<GroupDirEntry>)> {
            let group_len = take_u32(data, cursor)? as usize;
            if data.len() - *cursor < group_len.saturating_mul(4) {
                return Err(StorageError::deserialize_error(format!(
                    "group manifest too short for {} groups",
                    group_len
                )));
            }
            let mut groups = Vec::with_capacity(group_len);
            for _ in 0..group_len {
                groups.push(take_u32(data, cursor)?);
            }
            let dir_len = take_u32(data, cursor)? as usize;
            if dir_len != group_len {
                return Err(StorageError::deserialize_error(format!(
                    "group directory holds {} entries for {} groups: directory must mirror the group list exactly",
                    dir_len, group_len
                )));
            }
            let mut dirs = Vec::with_capacity(dir_len);
            for _ in 0..dir_len {
                let gid = take_u32(data, cursor)?;
                let frozen_byte = take_byte(data, cursor)?;
                if frozen_byte > 1 {
                    return Err(StorageError::deserialize_error(format!(
                        "group directory entry for {} has invalid frozen flag {}",
                        gid, frozen_byte
                    )));
                }
                let edge_count = take_u64(data, cursor)?;
                dirs.push(GroupDirEntry {
                    gid,
                    frozen: frozen_byte == 1,
                    edge_count,
                });
            }
            Ok((groups, dirs))
        };
        let (mut out_groups, mut out_dirs) = read_groups(data, &mut cursor)?;
        let (mut in_groups, mut in_dirs) = read_groups(data, &mut cursor)?;
        if cursor != data.len() {
            return Err(StorageError::deserialize_error(format!(
                "group manifest trailing bytes: {} bytes remain",
                data.len() - cursor
            )));
        }
        out_groups = sorted_ids(&out_groups);
        in_groups = sorted_ids(&in_groups);
        out_dirs = sorted_dirs(&out_dirs, &out_groups);
        in_dirs = sorted_dirs(&in_dirs, &in_groups);
        if out_dirs.len() != out_groups.len() || in_dirs.len() != in_groups.len() {
            return Err(StorageError::deserialize_error(
                "group directory does not mirror the group lists",
            ));
        }
        Ok(Self {
            group_bits,
            out_groups,
            in_groups,
            out_dirs,
            in_dirs,
        })
    }

    /// Directory entry of one outgoing group, when listed.
    pub fn out_dir(&self, gid: u32) -> Option<&GroupDirEntry> {
        self.out_dirs.iter().find(|entry| entry.gid == gid)
    }

    /// Directory entry of one incoming group, when listed.
    pub fn in_dir(&self, gid: u32) -> Option<&GroupDirEntry> {
        self.in_dirs.iter().find(|entry| entry.gid == gid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_roundtrips_and_mirrors_groups() {
        let manifest = TableShardManifest {
            group_bits: 12,
            out_groups: vec![0, 3],
            in_groups: vec![1],
            out_dirs: vec![
                GroupDirEntry {
                    gid: 0,
                    frozen: true,
                    edge_count: 42,
                },
                GroupDirEntry {
                    gid: 3,
                    frozen: false,
                    edge_count: 7,
                },
            ],
            in_dirs: vec![GroupDirEntry {
                gid: 1,
                frozen: false,
                edge_count: 9,
            }],
        };
        let decoded = TableShardManifest::decode(&manifest.encode()).expect("decode");
        assert_eq!(decoded, manifest);
        assert_eq!(decoded.out_dir(3).expect("dir").edge_count, 7);
        assert!(decoded.out_dir(0).expect("dir").frozen);
        assert!(decoded.in_dir(2).is_none());
    }

    #[test]
    fn decode_rejects_foreign_version_and_count_drift() {
        let manifest = TableShardManifest {
            group_bits: 12,
            out_groups: vec![0],
            in_groups: vec![],
            out_dirs: vec![GroupDirEntry {
                gid: 0,
                frozen: false,
                edge_count: 1,
            }],
            in_dirs: vec![],
        };
        let mut bytes = manifest.encode();
        bytes[0] = 1;
        assert!(TableShardManifest::decode(&bytes).is_err());
        let mut bytes = manifest.encode();
        // Shrink the out directory count field: version(1)+bits(4)+groups(4+4)=13.
        bytes[13..17].copy_from_slice(&9u32.to_le_bytes());
        assert!(TableShardManifest::decode(&bytes).is_err());
        let mut bytes = manifest.encode();
        bytes.push(0xff);
        assert!(TableShardManifest::decode(&bytes).is_err());
    }
}
