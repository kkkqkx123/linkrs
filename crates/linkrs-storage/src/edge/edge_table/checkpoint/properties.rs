//! Per-group property shard persistence and dirty tracking.

use super::super::core::EdgeStore;
use super::layout::props_group_path;
use crate::edge::csr_with_properties::FSST_MAX_SYMBOLS;
use linkrs_core::StorageResult;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

impl EdgeStore {
    /// Mark property columns dirty. Every operation mutating property state
    /// calls this so checkpoints can skip the property file when clean.
    pub(crate) fn mark_properties_dirty(&mut self) {
        self.properties_dirty = true;
    }

    /// Mark property columns dirty and trace the owning groups.
    ///
    /// Property-only writes leave topology files untouched, so the group
    /// trace records column dirt only and never forces a topology rewrite.
    /// The trace is precise: every write marks its owning group, and the
    /// table-level flag remains only as a correctness insurance.
    pub(crate) fn mark_properties_dirty_for_edge(&mut self, src: u32, dst: u32) {
        self.properties_dirty = true;
        self.out_csr.mark_column_updated_for(src);
        self.in_csr.mark_column_updated_for(dst);
    }

    /// Mark named property columns dirty for the edge `(src, dst)`.
    ///
    /// Column-precise counterpart of [`Self::mark_properties_dirty_for_edge`]:
    /// besides the table flag and the group trace it records which columns
    /// the owning group touched, so the incremental patch rewrites only
    /// those columns instead of the whole row. Unknown or empty column lists
    /// degrade to the traced-group behavior.
    pub(crate) fn mark_property_columns_dirty_for_edge(
        &mut self,
        src: u32,
        dst: u32,
        columns: &[Arc<str>],
    ) {
        self.mark_properties_dirty_for_edge(src, dst);
        if columns.is_empty() {
            return;
        }
        let owner = self.owner_gid_for(src, dst);
        self.property_column_dirt
            .entry(owner)
            .or_default()
            .extend(columns.iter().cloned());
    }

    /// Mark property dirt for one owner group without column detail.
    ///
    /// Used when the touched columns are unknown (authority revives,
    /// property-slot reclaims): the group joins the dirty set through its
    /// trace and the flush falls back to the table-wide column set for it,
    /// so the write is never missed.
    pub(crate) fn mark_properties_dirty_for_owner(&mut self, owner: u32) {
        self.properties_dirty = true;
        if self.schema.oe_strategy != crate::edge::EdgeStrategy::None {
            self.out_csr.mark_column_updated_for_group(owner as usize);
        } else if self.schema.ie_strategy != crate::edge::EdgeStrategy::None {
            self.in_csr.mark_column_updated_for_group(owner as usize);
        }
    }

    /// Dirty columns recorded for one owner group, if any.
    ///
    /// `None` means the group carries no column-precise trace and the caller
    /// must fall back to the table-wide dirty set.
    fn property_dirty_columns_for_group(&self, gid: u32) -> Option<Vec<Arc<str>>> {
        self.property_column_dirt.get(&gid).map(|set| {
            let mut out: Vec<Arc<str>> = set.iter().cloned().collect();
            out.sort();
            out
        })
    }

    /// Drop per-group column traces for groups a flush persisted.
    fn clear_property_column_dirt_for_groups(&mut self, gids: &[u32]) {
        for gid in gids {
            self.property_column_dirt.remove(gid);
        }
    }

    /// Trace every existing owner group for `columns`.
    ///
    /// Schema fills, drops and renames touch rows in all owners at once, so
    /// they cannot rely on the per-edge trace left by point writes. Tracing
    /// every owner keeps those groups in the dirty set even when no other
    /// write marked them, and records the column scope for the incremental
    /// patch. Dropped columns are removed from the traces instead.
    pub(crate) fn trace_all_owner_groups_for_columns(&mut self, columns: &[Arc<str>]) {
        self.properties_dirty = true;
        let owners = self.owner_group_ids();
        let use_out = self.schema.oe_strategy != crate::edge::EdgeStrategy::None;
        for gid in &owners {
            if use_out {
                self.out_csr.mark_column_updated_for_group(*gid as usize);
            } else {
                self.in_csr.mark_column_updated_for_group(*gid as usize);
            }
            if !columns.is_empty() {
                self.property_column_dirt
                    .entry(*gid)
                    .or_default()
                    .extend(columns.iter().cloned());
            }
        }
    }

    /// Forget one column in every per-group trace after a drop publish.
    pub(crate) fn forget_property_column_in_dirt(&mut self, name: &str) {
        for set in self.property_column_dirt.values_mut() {
            set.remove(name);
        }
    }

    /// Rename one column inside every per-group trace after a rename publish.
    pub(crate) fn rename_property_column_in_dirt(&mut self, old_name: &str, new_name: &str) {
        let new_name: Arc<str> = new_name.into();
        for set in self.property_column_dirt.values_mut() {
            if set.iter().any(|name| &**name == old_name) {
                set.retain(|name| &**name != old_name);
                set.insert(new_name.clone());
            }
        }
    }

    /// Owner groups whose timestamp or property shards must be rewritten.
    /// Topology dirt always covers inserts and deletes; precise column
    /// traces cover property-only writes. When the table flag reports
    /// property dirt but no group trace exists, every owner rewrites as a
    /// correctness insurance that the regular path never needs. Each
    /// insurance rewrite increments the fallback counter for observability.
    pub(crate) fn property_dirty_owners(&mut self) -> Vec<u32> {
        let (dirty, column_traced, existing) =
            if self.schema.oe_strategy != crate::edge::EdgeStrategy::None {
                (
                    self.out_csr.dirty_group_ids(),
                    self.out_csr.column_dirty_group_ids(),
                    self.out_csr.existing_group_ids(),
                )
            } else if self.schema.ie_strategy != crate::edge::EdgeStrategy::None {
                (
                    self.in_csr.dirty_group_ids(),
                    self.in_csr.column_dirty_group_ids(),
                    self.in_csr.existing_group_ids(),
                )
            } else {
                return Vec::new();
            };
        let mut set: HashSet<u32> = HashSet::new();
        for gid in dirty.into_iter().chain(column_traced) {
            set.insert(gid as u32);
        }
        if set.is_empty() && self.properties_dirty {
            for gid in existing {
                set.insert(gid as u32);
            }
            self.property_fallback_rewrites += 1;
        }
        let mut out: Vec<u32> = set.into_iter().collect();
        out.sort_unstable();
        out
    }

    pub(crate) fn flush_property_shards(
        &mut self,
        dir: &Path,
        page_size: usize,
        level: i32,
    ) -> StorageResult<u64> {
        use crate::edge::property_schema::PropertySchema;
        let mut dirty_set: HashSet<u32> = if self.properties_dirty {
            self.property_dirty_owners().into_iter().collect()
        } else {
            HashSet::new()
        };
        // Store-level group dirt joins the write set: routed property
        // writes mark their group in the sharded store even when the
        // topology traces above did not observe them.
        for gid in self.properties.group_ids() {
            if self.properties.is_group_dirty(gid) {
                dirty_set.insert(gid);
            }
        }
        // Same fresh-directory completeness rule as timestamp shards:
        // a new checkpoint must carry property rows even when the
        // preceding save already cleared the dirty flags.
        for gid in self.owner_group_ids() {
            if !props_group_path(dir, gid).exists() {
                dirty_set.insert(gid);
            }
        }
        if dirty_set.is_empty() {
            return Ok(0);
        }
        let mut dirty: Vec<u32> = dirty_set.into_iter().collect();
        dirty.sort_unstable();
        // Inline forms hold no columnar rows anywhere: the flush is a
        // dirt-clearing no-op, exactly as the eager global store behaved.
        if self.properties.is_inline_stub() {
            self.properties.clear_dirty_columns();
            self.clear_property_column_dirt_for_groups(&dirty);
            return Ok(0);
        }
        // Rows filed under owners that no longer exist converge into
        // the fallback group before any shard is written, preserving
        // the smallest-owner filing the eager merge applied.
        let owners = self.owner_group_ids();
        let live: HashSet<u32> = owners.iter().copied().collect();
        let fallback = owners.first().copied();
        self.properties.absorb_orphan_groups(&live, fallback)?;
        if let Some(fallback) = fallback {
            if self.properties.is_group_dirty(fallback) && !dirty.contains(&fallback) {
                dirty.push(fallback);
                dirty.sort_unstable();
            }
        }
        let schema: Vec<PropertySchema> = self.properties.property_schema();
        let dirty_columns: Vec<Arc<str>> = self.properties.dirty_column_names();
        // Per-group patch scopes, snapshotted before the write loop: groups
        // with a precise trace patch only their own columns, groups without
        // one fall back to the table-wide set so no write is ever missed.
        let mut group_scopes: HashMap<u32, Vec<Arc<str>>> = HashMap::new();
        for gid in &dirty {
            if let Some(scoped) = self.property_dirty_columns_for_group(*gid) {
                if !scoped.is_empty() {
                    group_scopes.insert(*gid, scoped);
                }
            }
        }
        let topology_dirty: HashSet<u32> = self
            .out_csr
            .dirty_group_ids()
            .into_iter()
            .map(|gid| gid as u32)
            .chain(
                self.in_csr
                    .dirty_group_ids()
                    .into_iter()
                    .map(|gid| gid as u32),
            )
            .collect();
        let mut written = 0u64;
        for gid in &dirty {
            let gid = *gid;
            let path = props_group_path(dir, gid);
            let edges = self.properties.edge_ids_in_group(gid)?;
            if edges.is_empty() {
                if path.exists() {
                    let _ = std::fs::remove_file(&path);
                }
                // Point the shell at the (now absent) target so a later
                // materialization cannot resurrect rows from the old
                // checkpoint's shard.
                self.properties.set_group_shell_path(gid, path.clone());
                self.properties.demote_group(gid);
                continue;
            }
            let scope: &[Arc<str>] = group_scopes
                .get(&gid)
                .map(Vec::as_slice)
                .unwrap_or(&dirty_columns);
            let group_dirty = self.properties.is_group_dirty(gid);
            // Clean shelled groups carry their shard bytes verbatim:
            // no materialization, no re-encode, no row walk.
            if !group_dirty && !topology_dirty.contains(&gid) {
                if let Some(shell) = self.properties.group_shell_path(gid) {
                    if shell != path {
                        std::fs::copy(&shell, &path).map_err(|e| {
                            linkrs_core::StorageError::io_error(format!(
                                "copy clean property shard {} -> {}: {}",
                                shell.display(),
                                path.display(),
                                e
                            ))
                        })?;
                    }
                    written += super::layout::file_bytes(&path);
                    self.properties.mark_group_flushed(gid);
                    self.properties.set_group_shell_path(gid, path);
                    continue;
                }
            }
            self.properties.refresh_group_stats(gid)?;
            if self.config.auto_encode_on_checkpoint {
                let scope_opt: Option<&[Arc<str>]> = (!scope.is_empty()).then_some(scope);
                let adapted = self.properties.adapt_encodings_for_group(
                    gid,
                    scope_opt,
                    self.config.auto_encode_min_rows,
                )?;
                if adapted > 0 {
                    log::debug!(
                        "flush_property_shards: adapted {} column encodings on checkpoint",
                        adapted
                    );
                }
            }
            if !topology_dirty.contains(&gid) && path.exists() && !scope.is_empty() {
                let incremental = match self.properties.with_group_store_mut(gid, |live| {
                    Self::flush_property_shard_incremental(live, &path, &schema, &edges, scope)
                }) {
                    Ok(Some(Some(bytes))) => Some(bytes),
                    _ => None,
                };
                if let Some(bytes) = incremental {
                    super::super::persistence::write_pages_to_file_without_dir_sync(
                        &path,
                        &bytes,
                        page_size,
                        level,
                        edges.len() as u32,
                    )?;
                    written += super::layout::file_bytes(&path);
                    self.properties.mark_group_flushed(gid);
                    self.properties.set_group_shell_path(gid, path);
                    self.properties.demote_group(gid);
                    continue;
                }
            }
            // Full rewrite from the materialized group store, whose
            // dump already carries its encodings and statistics.
            let payload = self
                .properties
                .with_group_store_mut(gid, |live| {
                    let mut payload = Vec::new();
                    super::super::persistence::serialize_property_shard(
                        live,
                        crate::persistence::section::EDGE_PROPS_SHARD,
                        &mut payload,
                    )?;
                    Ok(payload)
                })?
                .ok_or_else(|| {
                    linkrs_core::StorageError::invalid_operation(
                        "property group missing at flush".to_string(),
                    )
                })?;
            super::super::persistence::write_pages_to_file_without_dir_sync(
                &path,
                &payload,
                page_size,
                level,
                edges.len() as u32,
            )?;
            written += super::layout::file_bytes(&path);
            self.properties.mark_group_flushed(gid);
            self.properties.set_group_shell_path(gid, path);
            self.properties.demote_group(gid);
        }
        self.properties.clear_dirty_columns();
        self.clear_property_column_dirt_for_groups(&dirty);
        Ok(written)
    }

    /// Incremental property-shard rewrite for property-only dirt.
    ///
    /// Loads the last flushed shard, patches only `dirty_columns` from the
    /// live property store, re-encodes only those columns and refreshes only
    /// their statistics. Clean columns reuse the last flushed bytes without
    /// re-export or re-encode, so checkpoint work follows dirty columns
    /// rather than the full row. Returns `Ok(None)` when the row set or
    /// schema changed, signalling the caller to take the full rewrite path
    /// rather than risking a missed write.
    fn flush_property_shard_incremental(
        live: &mut crate::edge::CsrWithProperties,
        path: &Path,
        schema: &[crate::edge::property_schema::PropertySchema],
        edges: &[linkrs_core::types::EdgeId],
        dirty_columns: &[Arc<str>],
    ) -> StorageResult<Option<Vec<u8>>> {
        use std::io::Read as _;
        let Ok((raw, _)) = super::super::persistence::read_pages_from_file(path) else {
            return Ok(None);
        };
        let mut cursor = &raw[..];
        let mut header_buf = [0u8; crate::persistence::HEADER_SIZE];
        if cursor.read_exact(&mut header_buf).is_err() {
            return Ok(None);
        }
        {
            let mut slice = &header_buf[..];
            let Ok(sid) = crate::persistence::read_header(&mut slice) else {
                return Ok(None);
            };
            if sid != crate::persistence::section::EDGE_PROPS_SHARD {
                return Ok(None);
            }
        }
        let mut len_bytes = [0u8; 8];
        if cursor.read_exact(&mut len_bytes).is_err() {
            return Ok(None);
        }
        let len = u64::from_le_bytes(len_bytes) as usize;
        let mut data = vec![0u8; len];
        if cursor.read_exact(&mut data).is_err() || !cursor.is_empty() {
            return Ok(None);
        }
        let mut shard = crate::edge::CsrWithProperties::new(schema.to_vec());
        if shard.load(&data).is_err() {
            return Ok(None);
        }
        let mut shard_edges = crate::edge::csr_shared::EdgeIdBitSet::default();
        shard_edges.extend(shard.edge_ids());
        let mut live_set = crate::edge::csr_shared::EdgeIdBitSet::default();
        live_set.extend(edges.iter().copied());
        if shard_edges.len() != live_set.len() || !edges.iter().all(|id| shard_edges.contains(id)) {
            return Ok(None);
        }
        let shard_cols: HashSet<Arc<str>> = shard
            .property_schema()
            .iter()
            .map(|schema| schema.name.clone())
            .collect();
        for name in dirty_columns {
            if !shard_cols.contains(name) {
                return Ok(None);
            }
        }
        for edge_id in edges {
            let Some((create_ts, _, values)) = live.export_row(*edge_id) else {
                return Ok(None);
            };
            // Patch with the live row stamp, not a sentinel: the shard is
            // re-serialized below, and a reserved stamp would poison the
            // next incremental load of this shard.
            if !linkrs_core::types::is_allocatable_timestamp(create_ts) {
                return Ok(None);
            }
            let value_map: HashMap<&str, &Option<linkrs_core::Value>> = values
                .iter()
                .map(|(name, value)| (&**name, value))
                .collect();
            for name in dirty_columns {
                let value = value_map.get(&**name).and_then(|cell| (*cell).clone());
                if shard
                    .set_property_for_edge(*edge_id, name, value, create_ts)
                    .is_err()
                {
                    return Ok(None);
                }
            }
        }
        for name in dirty_columns {
            if let Some(enc) = live.column_encoding_type(name) {
                if enc != crate::encoding::EncodingType::None {
                    let _ = shard.apply_encoding_to_column(name, enc, FSST_MAX_SYMBOLS);
                }
            }
            shard.refresh_column_stats_for(name);
        }
        let mut payload = Vec::new();
        super::super::persistence::serialize_property_shard(
            &shard,
            crate::persistence::section::EDGE_PROPS_SHARD,
            &mut payload,
        )?;
        Ok(Some(payload))
    }

    pub(crate) fn load_property_shards(
        &mut self,
        dir: &Path,
        manifest: &crate::edge::node_group::TableShardManifest,
    ) -> StorageResult<()> {
        use crate::edge::edge_table::property_store::ShardedPropertyStore;
        use crate::edge::property_schema::PropertySchema;
        let prop_schemas: Vec<PropertySchema> = self
            .schema
            .properties
            .iter()
            .enumerate()
            .map(|(i, p)| {
                PropertySchema::new(p.name.clone(), i as i32, p.data_type.clone())
                    .nullable(p.nullable)
                    .with_default_value(p.default_value.clone())
            })
            .collect();
        // Inline forms keep no columnar rows: values live in the CSR value
        // column persisted with the group files, so the stub is restored and
        // no shard files are read or merged.
        if matches!(
            self.schema.record_form,
            crate::edge::RecordForm::Pure | crate::edge::RecordForm::Bundled
        ) {
            self.properties = ShardedPropertyStore::inline_stub(prop_schemas);
            return Ok(());
        }
        // Columnar load registers one shell per owner group and reads
        // no property rows: shard headers are validated strictly
        // (section id, declared length) exactly as the eager merge
        // did, but payloads fault in only on first touch per group.
        let mut store = ShardedPropertyStore::new(prop_schemas);
        store.set_history_floor(self.mvcc.max_create_ts());
        let owners = self.owner_list_for_load(manifest);
        let mut row_estimates: std::collections::HashMap<u32, usize> =
            std::collections::HashMap::new();
        let manifest_dirs = if self.schema.oe_strategy != crate::edge::EdgeStrategy::None {
            &manifest.out_dirs
        } else {
            &manifest.in_dirs
        };
        for entry in manifest_dirs {
            row_estimates.insert(entry.gid, entry.edge_count as usize);
        }
        for gid in &owners {
            let path = props_group_path(dir, *gid);
            let rows = row_estimates.get(gid).copied().unwrap_or(0);
            if path.exists() {
                ShardedPropertyStore::validate_shell(&path)?;
                store.register_shell(*gid, path, rows);
            } else {
                store.register_empty_group(*gid, rows);
            }
        }
        self.properties = store;
        Ok(())
    }
}
