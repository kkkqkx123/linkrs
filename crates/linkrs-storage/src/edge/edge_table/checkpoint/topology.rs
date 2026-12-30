//! Topology group persistence: base payloads plus append-log sidecars.

use super::super::core::EdgeStore;
use super::layout::{in_append_path, in_group_path, out_append_path, out_group_path};
use super::snapshot_cache::{backfill_snapshot_file, pack_variant_snapshot, sync_snapshot_file};
use crate::edge::edge_table::checkpoint::snapshot::{
    snapshot_path_for, write_snapshot_file, MappedFrozen,
};
use crate::edge::node_group::{decode_append_ops, encode_append_ops, TableShardManifest};
use crate::edge::{CsrBase, CsrVariant};
use linkrs_core::{StorageError, StorageResult};
use std::path::Path;

/// One-direction checkpoint context for group flushes: destination layout,
/// compression knobs, section ids and the shard manifest used for append-op
/// encoding.
pub(crate) struct GroupFlush<'a> {
    pub dir: &'a Path,
    pub page_size: usize,
    pub level: i32,
    pub outgoing: bool,
    pub section_id: u32,
    pub append_section_id: u32,
    pub manifest: &'a TableShardManifest,
}

impl EdgeStore {
    /// Write one direction group by group, each in its own mode.
    ///
    /// Groups carrying delete dirt rewrite the base file and absorb (then
    /// delete) their append sidecar. Insert-only groups persist the
    /// cumulative append sidecar alone: the on-disk sidecar is read back,
    /// merged with the in-memory log, and rewritten, then the memory row
    /// index is dropped. When the merged op count reaches the configured
    /// per-group append bound, the group rewrites the base instead so the
    /// sidecar stays bounded; the bound-triggered rewrite never marks the
    /// checkpoint as rebalanced. Clean groups whose base files exist are
    /// skipped and contribute zero bytes. Returns `(bytes, rebalanced_any)`.
    pub(crate) fn flush_group_set(&mut self, flush: &GroupFlush<'_>) -> StorageResult<(u64, bool)> {
        let dir = flush.dir;
        let page_size = flush.page_size;
        let level = flush.level;
        let outgoing = flush.outgoing;
        let section_id = flush.section_id;
        let append_section_id = flush.append_section_id;
        let manifest = flush.manifest;
        let existing: Vec<usize> = if outgoing {
            self.out_csr.existing_group_ids()
        } else {
            self.in_csr.existing_group_ids()
        };
        let mut written = 0u64;
        let mut rebalanced = false;
        let mut dump_scratch = crate::edge::mutable_csr::persistence::CsrDumpScratch::new();
        for gid in existing {
            let base_path = if outgoing {
                out_group_path(dir, gid)
            } else {
                in_group_path(dir, gid)
            };
            let append_path = if outgoing {
                out_append_path(dir, gid)
            } else {
                in_append_path(dir, gid)
            };
            // Shells flush through their heap form: a group whose base
            // is missing in this directory or whose dirt must persist
            // materializes first, so the empty placeholder never writes.
            let needs_materialize = {
                let gate = if outgoing {
                    &self.out_csr
                } else {
                    &self.in_csr
                };
                gate.group_is_shell(gid)
                    && (gate.needs_checkpoint(gid)
                        || gate.group_has_append_log(gid)
                        || !base_path.exists())
            };
            if needs_materialize {
                if outgoing {
                    self.out_csr.materialize_group(gid)?;
                } else {
                    self.in_csr.materialize_group(gid)?;
                }
            }
            let shards = if outgoing {
                &self.out_csr
            } else {
                &self.in_csr
            };
            if !shards.needs_checkpoint(gid)
                && !shards.group_has_append_log(gid)
                && base_path.exists()
            {
                if shards.group_is_shell(gid) {
                    // Clean shell with its base already in this
                    // directory: re-point the locator at this copy and
                    // skip the snapshot backfill a placeholder would
                    // corrupt.
                    if outgoing {
                        self.out_csr.refresh_shell_locator(
                            gid,
                            base_path.clone(),
                            append_path.clone(),
                        );
                    } else {
                        self.in_csr.refresh_shell_locator(
                            gid,
                            base_path.clone(),
                            append_path.clone(),
                        );
                    }
                    continue;
                }
                backfill_snapshot_file(
                    &base_path,
                    shards.group_variant(gid).ok_or_else(|| {
                        StorageError::deserialize_error(format!("group {} missing on flush", gid))
                    })?,
                )?;
                continue;
            }
            if shards.group_needs_rebalance(gid) || !base_path.exists() {
                let had_delete_dirt = shards.group_needs_rebalance(gid);
                let variant = shards.group_variant(gid).ok_or_else(|| {
                    StorageError::deserialize_error(format!("group {} missing on flush", gid))
                })?;
                let demote = !matches!(variant, CsrVariant::Frozen(_));
                let demote_edges = variant.edge_count() as u64;
                let mut payload = Vec::new();
                super::super::persistence::serialize_csr_with_scratch(
                    variant,
                    section_id,
                    &mut payload,
                    &mut dump_scratch,
                )?;
                super::super::persistence::write_pages_to_file_without_dir_sync(
                    &base_path,
                    &payload,
                    page_size,
                    level,
                    variant.edge_count() as u32,
                )?;
                written += super::layout::file_bytes(&base_path);
                if append_path.exists() {
                    let _ = std::fs::remove_file(&append_path);
                }
                sync_snapshot_file(&base_path, variant)?;
                let shards = if outgoing {
                    &mut self.out_csr
                } else {
                    &mut self.in_csr
                };
                shards.clear_group_dirty(gid);
                shards.clear_group_append_log(gid);
                if demote {
                    shards.demote_group_to_shell(
                        gid,
                        crate::edge::node_group::shell::GroupShell {
                            base_path: base_path.clone(),
                            append_path: append_path.clone(),
                            expected_section: section_id,
                            append_section: append_section_id,
                            manifest: manifest.clone(),
                            frozen: false,
                            dir_edge_count: demote_edges,
                        },
                    )?;
                    drop(shards);
                    self.attach_fresh_snapshot(outgoing, gid, &base_path);
                }
                rebalanced |= had_delete_dirt;
            } else {
                let shards = if outgoing {
                    &self.out_csr
                } else {
                    &self.in_csr
                };
                let mut merged_inserts = Vec::new();
                let mut merged_deletes = Vec::new();
                if append_path.exists() {
                    let (raw, _) = super::super::persistence::read_pages_from_file(&append_path)?;
                    let carried = Self::unwrap_append_sidecar(&raw, append_section_id)?;
                    let (prior_inserts, prior_deletes) = decode_append_ops(&carried, manifest)?;
                    merged_inserts = prior_inserts;
                    merged_deletes = prior_deletes;
                }
                let (mem_inserts, mem_deletes) = shards.group_append_ops(gid);
                merged_inserts.extend(mem_inserts);
                merged_deletes.extend(mem_deletes);
                let op_count = merged_inserts.len() + merged_deletes.len();
                let bound = self.config.max_append_ops_per_group;
                if bound != 0 && op_count >= bound {
                    let variant = shards.group_variant(gid).ok_or_else(|| {
                        StorageError::deserialize_error(format!("group {} missing on flush", gid))
                    })?;
                    let demote = !matches!(variant, CsrVariant::Frozen(_));
                    let demote_edges = variant.edge_count() as u64;
                    let mut payload = Vec::new();
                    super::super::persistence::serialize_csr_with_scratch(
                        variant,
                        section_id,
                        &mut payload,
                        &mut dump_scratch,
                    )?;
                    super::super::persistence::write_pages_to_file_without_dir_sync(
                        &base_path,
                        &payload,
                        page_size,
                        level,
                        variant.edge_count() as u32,
                    )?;
                    written += super::layout::file_bytes(&base_path);
                    if append_path.exists() {
                        let _ = std::fs::remove_file(&append_path);
                    }
                    sync_snapshot_file(&base_path, variant)?;
                    let shards = if outgoing {
                        &mut self.out_csr
                    } else {
                        &mut self.in_csr
                    };
                    shards.clear_group_dirty(gid);
                    shards.clear_group_append_log(gid);
                    if demote {
                        shards.demote_group_to_shell(
                            gid,
                            crate::edge::node_group::shell::GroupShell {
                                base_path: base_path.clone(),
                                append_path: append_path.clone(),
                                expected_section: section_id,
                                append_section: append_section_id,
                                manifest: manifest.clone(),
                                frozen: false,
                                dir_edge_count: demote_edges,
                            },
                        )?;
                        drop(shards);
                        self.attach_fresh_snapshot(outgoing, gid, &base_path);
                    }
                } else {
                    let ops = encode_append_ops(manifest, &merged_inserts, &merged_deletes);
                    let mut payload = Vec::new();
                    crate::persistence::write_header_to(&mut payload, append_section_id).map_err(
                        |e| StorageError::io_error(format!("Failed to write append header: {}", e)),
                    )?;
                    payload.extend_from_slice(&(ops.len() as u64).to_le_bytes());
                    payload.extend_from_slice(&ops);
                    super::super::persistence::write_pages_to_file_without_dir_sync(
                        &append_path,
                        &payload,
                        page_size,
                        level,
                        op_count as u32,
                    )?;
                    written += super::layout::file_bytes(&append_path);
                    let shards = if outgoing {
                        &mut self.out_csr
                    } else {
                        &mut self.in_csr
                    };
                    shards.clear_group_dirty(gid);
                    shards.clear_group_append_log(gid);
                }
            }
        }
        Ok((written, rebalanced))
    }

    /// Attach the just-synced snapshot sidecar to a group demoted to a
    /// mutable shell by this flush, so post-flush reads serve from the
    /// mapping instead of the lazy decode cache. An open failure leaves
    /// the decode path in charge and is counted, mirroring the load-side
    /// fallback accounting.
    fn attach_fresh_snapshot(&mut self, outgoing: bool, gid: usize, base_path: &Path) {
        let snapshot = snapshot_path_for(base_path);
        match MappedFrozen::open_with_intent(&snapshot, self.config.memory_intent) {
            Ok(mapped) => {
                let shards = if outgoing {
                    &mut self.out_csr
                } else {
                    &mut self.in_csr
                };
                if let Err(error) = shards.attach_shell_mapped(gid, mapped) {
                    log::debug!(
                        "demoted group {} snapshot attach declined: {}",
                        gid,
                        error
                    );
                }
            }
            Err(error) => {
                log::debug!(
                    "demoted group {} snapshot attach unavailable ({}): {}",
                    gid,
                    snapshot.display(),
                    error,
                );
                if let Some(stats) = &self.stats_manager {
                    stats.add_value(linkrs_metrics::MetricType::SnapshotFallbackCount);
                }
            }
        }
    }

    /// Unwrap one append-sidecar page payload: checks the section header,
    /// length prefix and trailing bytes, returning the append-op bytes.
    pub(crate) fn unwrap_append_sidecar(
        raw: &[u8],
        expected_section: u32,
    ) -> StorageResult<Vec<u8>> {
        use std::io::Read;
        let mut cursor = raw;
        let mut header_buf = [0u8; crate::persistence::HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = crate::persistence::read_header(&mut slice)?;
            if sid != expected_section {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in append sidecar: expected {:#06x}, got {:#06x}",
                    expected_section, sid
                )));
            }
        }
        let mut len_bytes = [0u8; 8];
        cursor.read_exact(&mut len_bytes)?;
        let len = u64::from_le_bytes(len_bytes) as usize;
        let mut data = vec![0u8; len];
        cursor.read_exact(&mut data)?;
        if !cursor.is_empty() {
            return Err(StorageError::deserialize_error(
                "unexpected trailing data in append sidecar".to_string(),
            ));
        }
        Ok(data)
    }

    pub(crate) fn load_group_set(
        &mut self,
        dir: &Path,
        outgoing: bool,
        listed: &[u32],
        manifest: &TableShardManifest,
    ) -> StorageResult<()> {
        let append_section = if outgoing {
            crate::persistence::section::EDGE_OUT_APPEND
        } else {
            crate::persistence::section::EDGE_IN_APPEND
        };
        for gid_u32 in listed {
            let gid = *gid_u32 as usize;
            let path = if outgoing {
                out_group_path(dir, gid)
            } else {
                in_group_path(dir, gid)
            };
            let append_path = if outgoing {
                out_append_path(dir, gid)
            } else {
                in_append_path(dir, gid)
            };
            let expected = if outgoing {
                crate::persistence::section::EDGE_OUT_CSR
            } else {
                crate::persistence::section::EDGE_IN_CSR
            };
            let dir_entry = (if outgoing {
                manifest.out_dir(*gid_u32)
            } else {
                manifest.in_dir(*gid_u32)
            })
            .copied()
            .ok_or_else(|| {
                StorageError::deserialize_error(format!(
                    "group directory missing entry for {} group {}: refusing open on a directory that does not mirror the group list",
                    if outgoing { "out" } else { "in" },
                    gid
                ))
            })?;
            let shell = crate::edge::node_group::shell::GroupShell {
                base_path: path.clone(),
                append_path: append_path.clone(),
                expected_section: expected,
                append_section,
                manifest: manifest.clone(),
                frozen: dir_entry.frozen,
                dir_edge_count: dir_entry.edge_count,
            };
            let shards = if outgoing {
                &mut self.out_csr
            } else {
                &mut self.in_csr
            };
            // Shell-first opening: the group directory decides the
            // persisted form, and neither form decodes its base file at
            // open. Frozen groups attach their mapped snapshot (pages
            // fault in on first read); mutable groups keep only the
            // locator until a read or write touches them — a pending
            // append sidecar rides along in the locator and replays
            // during materialization, so incremental generations open
            // exactly as lazily as rewritten ones. Frozen groups with a
            // pending delta keep the heap path below, since a mapped
            // read view cannot absorb the delta.
            // A missing base file means a torn epoch for this group only: the
            // manifest is the sole validity bit, so the group is rebuilt
            // empty and its residuals are cleaned instead of stitching
            // cross-epoch files or failing the whole table.
            if !path.exists() {
                self.remove_invalid_group_files(dir, *gid_u32);
                let shards = if outgoing {
                    &mut self.out_csr
                } else {
                    &mut self.in_csr
                };
                shards.clear_group_to_empty(gid);
                shards.clear_group_dirty(gid);
                shards.clear_group_append_log(gid);
                continue;
            }
            let snapshot = snapshot_path_for(&path);
            let has_append_delta = append_path.exists();
            if !dir_entry.frozen {
                // A pending append sidecar rides in the locator and
                // replays on materialization, so the group keeps the
                // lazy decode path: a mapped read view cannot absorb
                // the delta. The delta is validated at open so a torn
                // sidecar fails the load closed here, not on first
                // touch; the decoded ops are discarded.
                if has_append_delta {
                    let (raw, _) = super::super::persistence::read_pages_from_file(&append_path)?;
                    let carried = Self::unwrap_append_sidecar(&raw, append_section)?;
                    decode_append_ops(&carried, manifest)?;
                    shards.install_mutable_shell(gid, shell)?;
                    shards.clear_group_dirty(gid);
                    continue;
                }
                // No delta: the base is immutable inside this epoch
                // directory, so a snapshot sidecar derived from it is a
                // valid mapped read source. Attach it when it opens and
                // its live edge count matches the directory record;
                // otherwise transcode this one group (decode once,
                // rewrite the sidecar, attach the mapping) and drop the
                // heap transient back to the shell placeholder. Any
                // failure leaves the lazy decode path in charge and is
                // counted, never fatal to the open.
                let mut mapped_attached = false;
                if snapshot.exists() {
                    match MappedFrozen::open_with_intent(&snapshot, self.config.memory_intent) {
                        Ok(mapped) if mapped.edge_count() == dir_entry.edge_count => {
                            shards.install_mutable_shell(gid, shell.clone())?;
                            shards.attach_shell_mapped(gid, mapped)?;
                            mapped_attached = true;
                        }
                        Ok(mapped) => log::debug!(
                            "mutable group {} snapshot edge count {} differs from directory {}; transcoding",
                            gid,
                            mapped.edge_count(),
                            dir_entry.edge_count,
                        ),
                        Err(error) => log::debug!(
                            "snapshot cache miss for mutable group {} ({}), transcoding single group: {}",
                            gid,
                            snapshot.display(),
                            error,
                        ),
                    }
                }
                if !mapped_attached {
                    let transcoded = (|| -> StorageResult<MappedFrozen> {
                        let variant = shards.group_variant_mut(gid).ok_or_else(|| {
                            StorageError::deserialize_error(format!(
                                "group {} missing on load",
                                gid
                            ))
                        })?;
                        super::super::persistence::load_csr(&path, variant, expected)?;
                        let packed = pack_variant_snapshot(variant).ok_or_else(|| {
                            StorageError::deserialize_error(format!(
                                "mutable group {} base holds no packable rows",
                                gid
                            ))
                        })?;
                        if packed.edge_count() != dir_entry.edge_count {
                            return Err(StorageError::deserialize_error(format!(
                                "mutable group {} packed edge count {} differs from directory {}",
                                gid,
                                packed.edge_count(),
                                dir_entry.edge_count,
                            )));
                        }
                        write_snapshot_file(&packed, &snapshot)?;
                        MappedFrozen::open_with_intent(&snapshot, self.config.memory_intent)
                    })();
                    shards.clear_group_to_empty(gid);
                    match transcoded {
                        Ok(mapped) => {
                            shards.install_mutable_shell(gid, shell)?;
                            shards.attach_shell_mapped(gid, mapped)?;
                        }
                        Err(error) => {
                            log::warn!(
                                "mutable group {} snapshot transcode unavailable ({}); serving from lazy decode",
                                gid,
                                error,
                            );
                            if let Some(stats) = &self.stats_manager {
                                stats.add_value(linkrs_metrics::MetricType::SnapshotFallbackCount);
                            }
                            shards.install_mutable_shell(gid, shell)?;
                        }
                    }
                }
                shards.clear_group_dirty(gid);
                continue;
            }
            if !has_append_delta && dir_entry.frozen {
                match MappedFrozen::open_with_intent(&snapshot, self.config.memory_intent) {
                    Ok(mapped) => {
                        shards.install_frozen_shell(gid, mapped, shell)?;
                        shards.clear_group_dirty(gid);
                        continue;
                    }
                    Err(error) => {
                        log::debug!(
                            "snapshot cache miss for frozen group {} ({}), transcoding single group: {}",
                            gid,
                            snapshot.display(),
                            error,
                        );
                    }
                }
                // Transcode this one group: decode the authoritative
                // base, (re)write its snapshot file, then drop the heap
                // form for the mapping. The transient is one group.
                let loaded_frozen = {
                    let variant = shards.group_variant_mut(gid).ok_or_else(|| {
                        StorageError::deserialize_error(format!("group {} missing on load", gid))
                    })?;
                    super::super::persistence::load_csr(&path, variant, expected)?;
                    if let CsrVariant::Frozen(csr) = &*variant {
                        if let Err(error) = write_snapshot_file(csr, &snapshot) {
                            log::warn!(
                                "snapshot cache rebuild failed for group {}: {}",
                                gid,
                                error,
                            );
                            if let Some(stats) = &self.stats_manager {
                                stats.add_value(linkrs_metrics::MetricType::SnapshotFallbackCount);
                            }
                            false
                        } else {
                            true
                        }
                    } else {
                        false
                    }
                };
                if loaded_frozen {
                    match MappedFrozen::open_with_intent(&snapshot, self.config.memory_intent) {
                        Ok(mapped) => {
                            shards.install_frozen_shell(gid, mapped, shell)?;
                            shards.clear_group_dirty(gid);
                            continue;
                        }
                        Err(error) => {
                            log::debug!(
                                "snapshot cache miss for group {} ({}), falling back to authority: {}",
                                gid,
                                snapshot.display(),
                                error,
                            );
                            if let Some(stats) = &self.stats_manager {
                                stats.add_value(linkrs_metrics::MetricType::SnapshotFallbackCount);
                            }
                        }
                    }
                } else {
                    log::warn!(
                        "group {} frozen shell transcode unavailable; serving from heap authority",
                        gid
                    );
                }
                shards.clear_group_dirty(gid);
                continue;
            }
            // Heap path: pending append delta present. The base file
            // holds the authoritative heap bytes and decodes first, then
            // the append sidecar replays on top. Snapshot caches never
            // attach here, since a read-only view cannot absorb the
            // write-through delta.
            {
                let variant = shards.group_variant_mut(gid).ok_or_else(|| {
                    StorageError::deserialize_error(format!("group {} missing on load", gid))
                })?;
                super::super::persistence::load_csr(&path, variant, expected)?;
            }
            if append_path.exists() {
                let (raw, _) = super::super::persistence::read_pages_from_file(&append_path)?;
                let carried = Self::unwrap_append_sidecar(&raw, append_section)?;
                shards.replay_group_append_log(gid, &carried, manifest)?;
                shards.clear_group_append_log(gid);
            }
            shards.clear_group_dirty(gid);
        }
        Ok(())
    }
}
