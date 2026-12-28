//! Owner-group-sharded columnar edge property store.
//!
//! Each owner group keeps its checkpoint shard as a shell: opening a
//! table registers shell paths only, so resident property rows stay
//! decoupled from the edge count. A group materializes on first touch
//! (point read/write routed by owner) and clean groups demote back to
//! their shell under a bounded cache; dirty groups stay resident until
//! a checkpoint flush persists them and re-shells. Table-wide schema
//! operations materialize every group, flush, and demote afterward —
//! rare admin paths may pay the walk, steady-state opens never do.
//!
//! Inline record forms keep the historical schema-only stub semantics:
//! row operations delegate to one stub store and fail exactly as the
//! pre-shard global store did, so a missed dispatch can never fork a
//! second property truth beside the CSR value column.
#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use linkrs_core::types::{EdgeId, Timestamp};
use linkrs_core::{StorageError, StorageResult, Value};

use crate::edge::csr_with_properties::CsrWithProperties;
use crate::edge::property_schema::PropertySchema;
use crate::vertex::column::Column;

/// Clean materialized groups retained past a touch. Dirty groups are
/// pinned by correctness (their rows exist nowhere else until flush),
/// so the bound applies to the clean read cache only.
const DEFAULT_CLEAN_GROUP_LIMIT: usize = 8;
/// Byte bound for the clean materialized cache, cross-checked against
/// the group count bound on every materialization.
const DEFAULT_CLEAN_BYTES_LIMIT: usize = 16 * 1024 * 1024;

/// Process-wide clean-cache budget seeded from the configured
/// memory budget at engine open. Every live columnar property
/// store shares this total (see `effective_clean_bytes_limit`),
/// so a multi-edge-type database cannot multiply the budget per
/// table. Zero means unseeded: per-store limits apply unchanged
/// (direct-construction callers).
static PROPERTY_CLEAN_TOTAL_BUDGET: AtomicU64 = AtomicU64::new(0);
/// Live columnar property-store count sharing the total budget.
/// Registered at construction, unregistered at drop.
static PROPERTY_CLEAN_CONSUMERS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_property_clean_total_budget(bytes: usize) {
    PROPERTY_CLEAN_TOTAL_BUDGET.store(bytes as u64, Ordering::Relaxed);
}

fn property_clean_global_share() -> usize {
    let total = PROPERTY_CLEAN_TOTAL_BUDGET.load(Ordering::Relaxed) as usize;
    if total == 0 {
        return 0;
    }
    let consumers = PROPERTY_CLEAN_CONSUMERS.load(Ordering::Relaxed).max(1) as usize;
    total / consumers
}

pub(crate) fn property_clean_consumer_count() -> u64 {
    PROPERTY_CLEAN_CONSUMERS.load(Ordering::Relaxed)
}

struct GroupState {
    shell_path: RwLock<Option<PathBuf>>,
    /// Materialized columnar rows; `None` while shelled.
    inner: RwLock<Option<CsrWithProperties>>,
    dirty: AtomicBool,
    /// Cached physical row count: exact while materialized, the
    /// manifest edge count estimate while shelled.
    rows: AtomicUsize,
    /// Cached heap bytes of the materialized store (0 while shelled).
    bytes: AtomicUsize,
    last_used: AtomicU64,
}

impl GroupState {
    fn new(shell_path: Option<PathBuf>, rows: usize) -> Self {
        Self {
            shell_path: RwLock::new(shell_path),
            inner: RwLock::new(None),
            dirty: AtomicBool::new(false),
            rows: AtomicUsize::new(rows),
            bytes: AtomicUsize::new(0),
            last_used: AtomicU64::new(0),
        }
    }

    fn materialized(rows: usize) -> Self {
        let state = Self::new(None, rows);
        state
    }
}

pub(crate) struct ShardedPropertyStore {
    schemas: RwLock<Vec<PropertySchema>>,
    inline: bool,
    /// Schema-only delegate for inline forms; `None` for columnar.
    stub: Option<RwLock<CsrWithProperties>>,
    groups: RwLock<BTreeMap<u32, Arc<GroupState>>>,
    /// Last observed per-column encodings, kept across shell demotion
    /// so metadata probes answer from the last materialized state
    /// instead of faulting a group back in.
    encodings: RwLock<HashMap<Arc<str>, crate::encoding::EncodingType>>,
    /// Bounds for the clean materialized cache; seeded from the
    /// configured memory budget at table creation so a generous
    /// budget keeps bulk-write groups resident instead of evicting
    /// and reloading shards per touch.
    clean_group_limit: AtomicUsize,
    clean_bytes_limit: AtomicUsize,
    /// True when this store registered in the process-wide clean
    /// budget consumer count at construction (columnar stores only;
    /// inline stubs never join the sharing pool).
    clean_consumer_registered: bool,
    tick: AtomicU64,
    next_prop_id: AtomicI32,
    /// Table-wide attribute history floor applied to every group at
    /// materialization (zero disables the fence on fresh tables).
    history_floor: AtomicU64,
}

impl Drop for ShardedPropertyStore {
    fn drop(&mut self) {
        if self.clean_consumer_registered {
            PROPERTY_CLEAN_CONSUMERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn lock<'a, T>(lock: &'a RwLock<T>, what: &str) -> std::sync::RwLockReadGuard<'a, T> {
    lock.read().expect(what)
}

fn lock_w<'a, T>(lock: &'a RwLock<T>, what: &str) -> std::sync::RwLockWriteGuard<'a, T> {
    lock.write().expect(what)
}

impl ShardedPropertyStore {
    pub(crate) fn new(property_schema: Vec<PropertySchema>) -> Self {
        PROPERTY_CLEAN_CONSUMERS.fetch_add(1, Ordering::Relaxed);
        let next_prop_id = property_schema
            .iter()
            .map(|s| s.prop_id)
            .max()
            .unwrap_or(-1)
            .saturating_add(1)
            .max(property_schema.len() as i32);
        Self {
            schemas: RwLock::new(property_schema),
            inline: false,
            stub: None,
            groups: RwLock::new(BTreeMap::new()),
            encodings: RwLock::new(HashMap::new()),
            clean_group_limit: AtomicUsize::new(DEFAULT_CLEAN_GROUP_LIMIT),
            clean_bytes_limit: AtomicUsize::new(DEFAULT_CLEAN_BYTES_LIMIT),
            clean_consumer_registered: true,
            tick: AtomicU64::new(0),
            next_prop_id: AtomicI32::new(next_prop_id),
            history_floor: AtomicU64::new(0),
        }
    }

    pub(crate) fn inline_stub(property_schema: Vec<PropertySchema>) -> Self {
        let next_prop_id = property_schema
            .iter()
            .map(|s| s.prop_id)
            .max()
            .unwrap_or(-1)
            .saturating_add(1)
            .max(property_schema.len() as i32);
        // The stub carries its own schema copy for validation; the
        // store-level schemas stay authoritative for lookups.
        let stub = CsrWithProperties::inline_stub(property_schema.clone());
        Self {
            schemas: RwLock::new(property_schema),
            inline: true,
            stub: Some(RwLock::new(stub)),
            groups: RwLock::new(BTreeMap::new()),
            encodings: RwLock::new(HashMap::new()),
            clean_group_limit: AtomicUsize::new(DEFAULT_CLEAN_GROUP_LIMIT),
            clean_bytes_limit: AtomicUsize::new(DEFAULT_CLEAN_BYTES_LIMIT),
            clean_consumer_registered: false,
            tick: AtomicU64::new(0),
            next_prop_id: AtomicI32::new(next_prop_id),
            history_floor: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_inline_stub(&self) -> bool {
        self.inline
    }

    /// Set the table-wide history floor applied on materialization.
    pub(crate) fn set_history_floor(&self, floor: Timestamp) {
        self.history_floor.store(floor, Ordering::Relaxed);
    }

    pub(crate) fn history_floor(&self) -> Timestamp {
        self.history_floor.load(Ordering::Relaxed)
    }

    // -- registration -------------------------------------------------

    /// Register one loaded checkpoint shard as a shell. `rows` is the
    /// manifest edge-count estimate until the group materializes.
    pub(crate) fn register_shell(&self, gid: u32, path: PathBuf, rows: usize) {
        let mut groups = lock_w(&self.groups, "property groups poisoned");
        groups.insert(gid, Arc::new(GroupState::new(Some(path), rows)));
    }

    /// Register an owner group that has no property shard on disk.
    /// Reads miss; the first routed write creates the group store.
    pub(crate) fn register_empty_group(&self, gid: u32, rows: usize) {
        let mut groups = lock_w(&self.groups, "property groups poisoned");
        groups
            .entry(gid)
            .or_insert_with(|| Arc::new(GroupState::new(None, rows)));
    }

    fn group(&self, gid: u32) -> Option<Arc<GroupState>> {
        lock(&self.groups, "property groups poisoned")
            .get(&gid)
            .cloned()
    }

    fn group_or_create(&self, gid: u32) -> Arc<GroupState> {
        let mut groups = lock_w(&self.groups, "property groups poisoned");
        groups
            .entry(gid)
            .or_insert_with(|| Arc::new(GroupState::materialized(0)))
            .clone()
    }

    pub(crate) fn group_ids(&self) -> Vec<u32> {
        lock(&self.groups, "property groups poisoned")
            .keys()
            .copied()
            .collect()
    }

    pub(crate) fn is_group_dirty(&self, gid: u32) -> bool {
        self.group(gid)
            .is_some_and(|state| state.dirty.load(Ordering::Relaxed))
    }

    pub(crate) fn mark_group_dirty(&self, gid: u32) {
        if let Some(state) = self.group(gid) {
            state.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Shell path that currently resolves on disk (published or temp
    /// checkpoint form), for flush-time clean copies and reloads.
    pub(crate) fn group_shell_path(&self, gid: u32) -> Option<PathBuf> {
        let state = self.group(gid)?;
        let recorded = lock(&state.shell_path, "property shell path poisoned").clone()?;
        resolve_existing(&recorded)
    }

    pub(crate) fn set_group_shell_path(&self, gid: u32, path: PathBuf) {
        if let Some(state) = self.group(gid) {
            *lock_w(&state.shell_path, "property shell path poisoned") = Some(path);
        }
    }

    /// Drop one group entry entirely (orphan absorption after its rows
    /// were filed under the fallback owner).
    pub(crate) fn remove_group(&self, gid: u32) {
        lock_w(&self.groups, "property groups poisoned").remove(&gid);
    }

    fn touch(&self, state: &GroupState) {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        state.last_used.store(tick, Ordering::Relaxed);
    }

    // -- materialization ----------------------------------------------

    fn schemas_snapshot(&self) -> Vec<PropertySchema> {
        lock(&self.schemas, "property schemas poisoned").clone()
    }

    /// Load one shell shard payload with the same strict validation the
    /// eager loader applied (section id, declared length, no trailing
    /// bytes). The payload is one group's rows: bounded by group size.
    fn read_shell_payload(path: &Path) -> StorageResult<Vec<u8>> {
        use std::io::Read as _;
        let (_file_header, mut cursor) = crate::compression::PageWindowCursor::open(path)?;
        let mut header_buf = [0u8; crate::persistence::HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = crate::persistence::read_header(&mut slice)?;
            if sid != crate::persistence::section::EDGE_PROPS_SHARD {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in props shard: expected {:#06x}, got {:#06x}",
                    crate::persistence::section::EDGE_PROPS_SHARD,
                    sid
                )));
            }
        }
        let mut len_bytes = [0u8; 8];
        cursor.read_exact(&mut len_bytes)?;
        let len = u64::from_le_bytes(len_bytes) as usize;
        if len as u64 != cursor.remaining() {
            return Err(StorageError::deserialize_error(format!(
                "props shard length mismatch: declared {} payload bytes, remaining {}",
                len,
                cursor.remaining()
            )));
        }
        let mut data = vec![0u8; len];
        cursor.read_exact(&mut data)?;
        if cursor.remaining() != 0 {
            return Err(StorageError::deserialize_error(
                "unexpected trailing data in props shard".to_string(),
            ));
        }
        Ok(data)
    }

    /// Validate one shell shard header without reading its payload:
    /// the load path fails loudly on section/length damage exactly as
    /// the eager merge did, but never faulted the rows in.
    pub(crate) fn validate_shell(path: &Path) -> StorageResult<()> {
        use std::io::Read as _;
        let (_file_header, mut cursor) = crate::compression::PageWindowCursor::open(path)?;
        let mut header_buf = [0u8; crate::persistence::HEADER_SIZE];
        cursor.read_exact(&mut header_buf)?;
        {
            let mut slice = &header_buf[..];
            let sid = crate::persistence::read_header(&mut slice)?;
            if sid != crate::persistence::section::EDGE_PROPS_SHARD {
                return Err(StorageError::deserialize_error(format!(
                    "unexpected section id in props shard: expected {:#06x}, got {:#06x}",
                    crate::persistence::section::EDGE_PROPS_SHARD,
                    sid
                )));
            }
        }
        let mut len_bytes = [0u8; 8];
        cursor.read_exact(&mut len_bytes)?;
        let len = u64::from_le_bytes(len_bytes) as usize;
        if len as u64 != cursor.remaining() {
            return Err(StorageError::deserialize_error(format!(
                "props shard length mismatch: declared {} payload bytes, remaining {}",
                len,
                cursor.remaining()
            )));
        }
        Ok(())
    }

    /// Materialize one group (load its shell shard or create an empty
    /// store for writes). Returns the group state; callers then lock
    /// its inner store for the actual operation.
    fn materialize(&self, gid: u32, for_write: bool) -> StorageResult<Option<Arc<GroupState>>> {
        let state = match self.group(gid) {
            Some(state) => state,
            None => {
                if for_write {
                    self.group_or_create(gid)
                } else {
                    return Ok(None);
                }
            }
        };
        self.touch(&state);
        {
            let exists = lock(&state.inner, "property group poisoned").is_some();
            if exists {
                return Ok(Some(state));
            }
        }
        // Load outside the lock so a slow shard read does not stall
        // sibling groups; recheck under the write lock before install.
        let shell_path = lock(&state.shell_path, "property shell path poisoned")
            .clone()
            .and_then(|recorded| resolve_existing(&recorded));
        let mut loaded = match &shell_path {
            Some(path) => {
                let data = Self::read_shell_payload(path)?;
                let mut store = CsrWithProperties::new(self.schemas_snapshot());
                store.load(&data)?;
                store
            }
            None => CsrWithProperties::new(self.schemas_snapshot()),
        };
        let floor = self.history_floor();
        if floor > 0 {
            loaded.set_history_floor(floor);
        }
        // Stable ids recorded in shard payloads are authoritative:
        // fold them into the store-level schemas once, at the first
        // materialization that carries them.
        self.sync_schema_ids(&loaded);
        let rows = loaded.row_count();
        let bytes = loaded.used_memory_size();
        let mut inner = lock_w(&state.inner, "property group poisoned");
        if inner.is_none() {
            *inner = Some(loaded);
            state.rows.store(rows, Ordering::Relaxed);
            state.bytes.store(bytes, Ordering::Relaxed);
        }
        drop(inner);
        self.evict_clean(Some(gid));
        Ok(Some(state))
    }

    fn sync_schema_ids(&self, store: &CsrWithProperties) {
        let mut schemas = lock_w(&self.schemas, "property schemas poisoned");
        let mut changed = false;
        for schema in schemas.iter_mut() {
            if let Some(id) = store.prop_id_of(&schema.name) {
                if schema.prop_id != id {
                    schema.prop_id = id;
                    changed = true;
                }
            }
            if let Some(enc) = store.column_encoding_type(&schema.name) {
                if schema.encoding_type != enc {
                    schema.encoding_type = enc;
                    changed = true;
                }
            }
        }
        {
            let mut encodings = lock_w(&self.encodings, "property encodings poisoned");
            for schema in store.property_schema() {
                encodings.insert(schema.name.clone(), schema.encoding_type);
            }
        }
        if changed {
            // Keep the allocator ahead of every restored identifier.
            let max_id = schemas.iter().map(|s| s.prop_id).max().unwrap_or(-1);
            self.next_prop_id.fetch_max(
                max_id.saturating_add(1).max(schemas.len() as i32),
                Ordering::Relaxed,
            );
        }
    }

    /// Evict least-recently-used clean materialized groups with a shell
    /// to fall back on, until the clean cache fits both bounds.
    /// Seed the clean-cache bounds from the configured memory
    /// budget. The group bound derives at roughly one group per
    /// 2 MiB of budget so the byte bound is the binding constraint
    /// at both bulk-load and tight-budget scales.
    pub(crate) fn set_clean_cache_limits(&self, bytes: usize) {
        let bytes = if bytes == 0 { usize::MAX / 4 } else { bytes };
        self.clean_bytes_limit.store(bytes, Ordering::Relaxed);
        self.clean_group_limit.store(
            (bytes / (2 * 1024 * 1024)).max(DEFAULT_CLEAN_GROUP_LIMIT),
            Ordering::Relaxed,
        );
    }

    pub(crate) fn clean_cache_bytes(&self) -> usize {
        self.clean_bytes_limit.load(Ordering::Relaxed)
    }

    /// Byte bound actually enforced for this store: its local seed
    /// capped by the process-wide share when a total is seeded.
    /// Without a seeded total the local bound applies unchanged
    /// (the unbounded sentinel stays unbounded).
    pub(crate) fn effective_clean_bytes_limit(&self) -> usize {
        let local = self.clean_bytes_limit.load(Ordering::Relaxed);
        let share = property_clean_global_share();
        if share == 0 {
            local
        } else if local >= usize::MAX / 4 {
            share
        } else {
            local.min(share)
        }
    }

    fn effective_clean_group_limit(&self, bytes_limit: usize) -> usize {
        let derived = (bytes_limit / (2 * 1024 * 1024)).max(DEFAULT_CLEAN_GROUP_LIMIT);
        derived.min(
            self.clean_group_limit
                .load(Ordering::Relaxed)
                .max(DEFAULT_CLEAN_GROUP_LIMIT),
        )
    }

    /// Evict clean groups down to this store's process-wide share.
    /// Relief calls this so admission pressure shrinks every store
    /// toward its share without waiting for further touches; the
    /// configured local bound is restored afterward.
    pub(crate) fn shrink_clean_to_effective(&self) {
        if self.inline {
            return;
        }
        let bytes = self.effective_clean_bytes_limit();
        let groups = self.effective_clean_group_limit(bytes);
        let prev_bytes = self.clean_bytes_limit.swap(bytes, Ordering::Relaxed);
        let prev_groups = self.clean_group_limit.swap(groups, Ordering::Relaxed);
        self.evict_clean(None);
        self.clean_bytes_limit.store(prev_bytes, Ordering::Relaxed);
        self.clean_group_limit.store(prev_groups, Ordering::Relaxed);
    }

    pub(crate) fn evict_clean(&self, except: Option<u32>) {
        if self.inline {
            return;
        }
        let bytes_limit = self.effective_clean_bytes_limit();
        let group_limit = self.effective_clean_group_limit(bytes_limit);
        // Fast path: an atomic-only scan decides whether any eviction
        // is needed, so the common under-limit touch never takes a
        // group inner lock.
        {
            let groups = lock(&self.groups, "property groups poisoned");
            let mut clean_count = 0usize;
            let mut clean_bytes = 0usize;
            for state in groups.values() {
                if state.dirty.load(Ordering::Relaxed) {
                    continue;
                }
                let bytes = state.bytes.load(Ordering::Relaxed);
                if bytes == 0 {
                    continue;
                }
                clean_count += 1;
                clean_bytes = clean_bytes.saturating_add(bytes);
            }
            if clean_count <= group_limit && clean_bytes <= bytes_limit {
                return;
            }
        }
        loop {
            let groups = lock(&self.groups, "property groups poisoned").clone();
            let mut clean_count = 0usize;
            let mut clean_bytes = 0usize;
            let mut victim: Option<(u64, u32)> = None;
            for (gid, state) in &groups {
                if state.dirty.load(Ordering::Relaxed) {
                    continue;
                }
                let bytes = state.bytes.load(Ordering::Relaxed);
                if bytes == 0 && lock(&state.inner, "property group poisoned").is_none() {
                    continue;
                }
                clean_count += 1;
                clean_bytes = clean_bytes.saturating_add(bytes);
                if Some(*gid) == except {
                    continue;
                }
                let has_shell = lock(&state.shell_path, "property shell path poisoned").is_some();
                if has_shell {
                    let used = state.last_used.load(Ordering::Relaxed);
                    if victim.is_none_or(|(tick, _)| used < tick) {
                        victim = Some((used, *gid));
                    }
                }
            }
            if clean_count <= group_limit && clean_bytes <= bytes_limit {
                return;
            }
            let Some((_, gid)) = victim else {
                return;
            };
            let Some(state) = groups.get(&gid).cloned() else {
                return;
            };
            if state.dirty.load(Ordering::Relaxed) {
                return;
            }
            let mut inner = lock_w(&state.inner, "property group poisoned");
            if state.dirty.load(Ordering::Relaxed) || inner.is_none() {
                return;
            }
            *inner = None;
            drop(inner);
            state.bytes.store(0, Ordering::Relaxed);
        }
    }

    /// Materialized heap bytes currently held by one group (0 while
    /// shelled). Dirty groups scheduled for spilling size their
    /// candidates from this figure.
    pub(crate) fn group_resident_bytes(&self, gid: u32) -> usize {
        self.group(gid)
            .map_or(0, |state| state.bytes.load(Ordering::Relaxed))
    }

    /// Serialize one dirty materialized group into a derived spill
    /// file and demote it to a shell over that file, keeping the
    /// dirty flag: the rows still owe the next checkpoint flush,
    /// which materializes from the spill image and writes the
    /// authoritative shard. Returns heap bytes freed, or zero when
    /// the group is clean, inline, or not materialized.
    pub(crate) fn spill_dirty_group(
        &self,
        gid: u32,
        spill_path: &Path,
        page_size: usize,
        level: i32,
    ) -> StorageResult<usize> {
        if self.inline {
            return Ok(0);
        }
        let Some(state) = self.group(gid) else {
            return Ok(0);
        };
        if !state.dirty.load(Ordering::Relaxed) {
            return Ok(0);
        }
        if lock(&state.inner, "property group poisoned").is_none() {
            return Ok(0);
        }
        let rows = state.rows.load(Ordering::Relaxed);
        let payload = self
            .with_group_store_mut(gid, |live| {
                let mut payload = Vec::new();
                crate::edge::edge_table::persistence::serialize_property_shard(
                    live,
                    crate::persistence::section::EDGE_PROPS_SHARD,
                    &mut payload,
                )?;
                Ok(payload)
            })?
            .ok_or_else(|| {
                StorageError::invalid_operation("property group missing at spill".to_string())
            })?;
        crate::edge::edge_table::persistence::write_pages_to_file_without_dir_sync(
            spill_path,
            &payload,
            page_size,
            level,
            rows as u32,
        )?;
        let freed = state.bytes.load(Ordering::Relaxed);
        self.set_group_shell_path(gid, spill_path.to_path_buf());
        self.demote_group(gid);
        Ok(freed)
    }

    /// Demote one clean group back to its shell after a flush
    /// persisted it (shell path updated by the caller first).
    pub(crate) fn demote_group(&self, gid: u32) {
        let Some(state) = self.group(gid) else {
            return;
        };
        let mut inner = lock_w(&state.inner, "property group poisoned");
        if let Some(store) = inner.as_ref() {
            state.rows.store(store.row_count(), Ordering::Relaxed);
        }
        *inner = None;
        drop(inner);
        state.bytes.store(0, Ordering::Relaxed);
    }

    pub(crate) fn materialize_all(&self) -> StorageResult<()> {
        if self.inline {
            return Ok(());
        }
        for gid in self.group_ids() {
            self.materialize(gid, false)?;
        }
        Ok(())
    }

    /// Run `f` on one materialized group store for reading. Returns
    /// `None` when the group is unknown or (for reads) never existed.
    fn with_group_read<R>(
        &self,
        gid: u32,
        f: impl FnOnce(&CsrWithProperties) -> R,
    ) -> StorageResult<Option<R>> {
        if self.inline {
            return Ok(None);
        }
        let Some(state) = self.materialize(gid, false)? else {
            return Ok(None);
        };
        let inner = lock(&state.inner, "property group poisoned");
        Ok(inner.as_ref().map(f))
    }

    /// Run `f` on one group store for writing, creating the group when
    /// `create` holds. `changed` reports whether the operation mutated
    /// rows, which pins the group dirty until the next flush.
    fn with_group_write<R>(
        &self,
        gid: u32,
        create: bool,
        f: impl FnOnce(&mut CsrWithProperties) -> StorageResult<R>,
    ) -> StorageResult<Option<R>> {
        if self.inline {
            return Ok(None);
        }
        let Some(state) = self.materialize(gid, create)? else {
            return Ok(None);
        };
        let mut inner = lock_w(&state.inner, "property group poisoned");
        let Some(store) = inner.as_mut() else {
            return Ok(None);
        };
        let out = f(store)?;
        state.rows.store(store.row_count(), Ordering::Relaxed);
        state
            .bytes
            .store(store.used_memory_size(), Ordering::Relaxed);
        Ok(Some(out))
    }

    /// Run `f` on the inline stub. Only called on inline stores,
    /// which always carry one.
    fn with_stub_read<R>(&self, f: impl FnOnce(&CsrWithProperties) -> R) -> R {
        let stub = self.stub.as_ref().expect("inline store carries a stub");
        let inner = lock(stub, "property stub poisoned");
        f(&inner)
    }

    fn with_stub_write<R>(
        &self,
        f: impl FnOnce(&mut CsrWithProperties) -> StorageResult<R>,
    ) -> StorageResult<R> {
        let stub = self.stub.as_ref().expect("inline store carries a stub");
        let mut inner = lock_w(stub, "property stub poisoned");
        f(&mut inner)
    }

    // -- schema-level reads --------------------------------------------

    pub(crate) fn property_schema(&self) -> Vec<PropertySchema> {
        self.schemas_snapshot()
    }

    pub(crate) fn has_property(&self, name: &str) -> bool {
        lock(&self.schemas, "property schemas poisoned")
            .iter()
            .any(|schema| schema.name.as_ref() == name)
    }

    pub(crate) fn get_property_id(&self, name: &str) -> Option<crate::types::PropertyId> {
        lock(&self.schemas, "property schemas poisoned")
            .iter()
            .find(|schema| schema.name.as_ref() == name)
            .map(|schema| crate::types::PropertyId::new(schema.prop_id as u16))
    }

    pub(crate) fn prop_id_of(&self, name: &str) -> Option<i32> {
        lock(&self.schemas, "property schemas poisoned")
            .iter()
            .find(|schema| schema.name.as_ref() == name)
            .map(|schema| schema.prop_id)
    }

    pub(crate) fn column_name_by_prop_id(&self, prop_id: i32) -> Option<Arc<str>> {
        lock(&self.schemas, "property schemas poisoned")
            .iter()
            .find(|schema| schema.prop_id == prop_id)
            .map(|schema| schema.name.clone())
    }

    pub(crate) fn column_encoding_type(
        &self,
        column: &str,
    ) -> Option<crate::encoding::EncodingType> {
        if self.inline {
            return self.with_stub_read(|store| store.column_encoding_type(column));
        }
        if let Some(enc) = lock(&self.encodings, "property encodings poisoned").get(column) {
            return Some(*enc);
        }
        // The first materialized group carrying the column answers
        // (including an explicit None encoding, matching the global
        // store contract); shells report unknown rather than
        // materializing for a metadata probe.
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let inner = lock(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_ref() {
                if let Some(enc) = store.column_encoding_type(column) {
                    lock_w(&self.encodings, "property encodings poisoned")
                        .insert(Arc::from(column), enc);
                    return Some(enc);
                }
            }
        }
        None
    }

    // -- schema-level mutations (materialize-all admin paths) ----------

    pub(crate) fn add_property(
        &self,
        name: String,
        data_type: linkrs_core::DataType,
        nullable: bool,
    ) -> StorageResult<crate::types::PropertyId> {
        if self.inline {
            let out = self.with_stub_write(|store| {
                store.add_property(name.clone(), data_type.clone(), nullable)
            })?;
            // Sync store-level schemas with the stub's new entry.
            if let Some(stub) = self.stub.as_ref() {
                let inner = lock(stub, "property stub poisoned");
                *lock_w(&self.schemas, "property schemas poisoned") =
                    inner.property_schema().to_vec();
            }
            return Ok(out);
        }
        let prop_id = {
            let mut schemas = lock_w(&self.schemas, "property schemas poisoned");
            if schemas
                .iter()
                .any(|schema| schema.name.as_ref() == name.as_str())
            {
                return Err(StorageError::column_already_exists(name));
            }
            let prop_id = self.next_prop_id.fetch_add(1, Ordering::Relaxed);
            schemas.push(
                PropertySchema::new(name.clone(), prop_id, data_type.clone()).nullable(nullable),
            );
            prop_id
        };
        self.materialize_all()?;
        for gid in self.group_ids() {
            let mut group_dirty = false;
            self.with_group_write(gid, true, |store| {
                let result =
                    store.add_property_with_id(name.clone(), data_type.clone(), nullable, prop_id);
                group_dirty = result.is_ok();
                result.map(|_| ())
            })?;
            if group_dirty {
                self.mark_group_dirty(gid);
            }
        }
        Ok(crate::types::PropertyId::new(prop_id as u16))
    }

    pub(crate) fn remove_property(&self, name: &str) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.remove_property(name))?;
            if let Some(stub) = self.stub.as_ref() {
                let inner = lock(stub, "property stub poisoned");
                *lock_w(&self.schemas, "property schemas poisoned") =
                    inner.property_schema().to_vec();
            }
            return Ok(());
        }
        {
            let mut schemas = lock_w(&self.schemas, "property schemas poisoned");
            let Some(idx) = schemas
                .iter()
                .position(|schema| schema.name.as_ref() == name)
            else {
                return Err(StorageError::column_not_found(name.to_string()));
            };
            schemas.remove(idx);
        }
        self.materialize_all()?;
        for gid in self.group_ids() {
            self.with_group_write(gid, true, |store| store.remove_property(name))?;
            self.mark_group_dirty(gid);
        }
        Ok(())
    }

    pub(crate) fn rename_property(&self, old_name: &str, new_name: &str) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.rename_property(old_name, new_name))?;
            if let Some(stub) = self.stub.as_ref() {
                let inner = lock(stub, "property stub poisoned");
                *lock_w(&self.schemas, "property schemas poisoned") =
                    inner.property_schema().to_vec();
            }
            return Ok(());
        }
        {
            let mut schemas = lock_w(&self.schemas, "property schemas poisoned");
            if schemas
                .iter()
                .any(|schema| schema.name.as_ref() == new_name)
            {
                return Err(StorageError::column_already_exists(new_name.to_string()));
            }
            let Some(schema) = schemas
                .iter_mut()
                .find(|schema| schema.name.as_ref() == old_name)
            else {
                return Err(StorageError::column_not_found(old_name.to_string()));
            };
            schema.name = new_name.into();
        }
        self.materialize_all()?;
        for gid in self.group_ids() {
            self.with_group_write(gid, true, |store| store.rename_property(old_name, new_name))?;
            self.mark_group_dirty(gid);
        }
        Ok(())
    }

    pub(crate) fn backfill_column(&self, column: &str, default: &Value) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.backfill_column(column, default))?;
            return Ok(());
        }
        self.materialize_all()?;
        for gid in self.group_ids() {
            self.with_group_write(gid, true, |store| store.backfill_column(column, default))?;
            self.mark_group_dirty(gid);
        }
        Ok(())
    }

    /// Per-group physical columns for a staged drop snapshot, plus the
    /// per-group dirt marks so an abort restores positions exactly.
    pub(crate) fn backup_column(
        &self,
        name: &str,
    ) -> Option<(HashMap<u32, Column>, HashMap<u32, bool>)> {
        if !self.has_property(name) {
            return None;
        }
        if self.inline {
            return self.with_stub_read(|store| {
                store.column_cloned(name).map(|column| {
                    let dirt = store.has_column_dirt(name);
                    let mut columns = HashMap::new();
                    columns.insert(0, column);
                    let mut dirt_map = HashMap::new();
                    dirt_map.insert(0, dirt);
                    (columns, dirt_map)
                })
            });
        }
        self.materialize_all().ok()?;
        let mut columns = HashMap::new();
        let mut dirt = HashMap::new();
        for gid in self.group_ids() {
            if let Ok(Some(Some((column, had_dirt)))) = self.with_group_read(gid, |store| {
                store
                    .column_cloned(name)
                    .map(|column| (column, store.has_column_dirt(name)))
            }) {
                columns.insert(gid, column);
                dirt.insert(gid, had_dirt);
            }
        }
        Some((columns, dirt))
    }

    /// Undo a staged drop across every group at the exact schema
    /// position, restoring per-group dirt marks.
    pub(crate) fn restore_dropped_column(
        &self,
        index: usize,
        schema_backup: PropertySchema,
        backups: &HashMap<u32, Column>,
        dirt: &HashMap<u32, bool>,
    ) {
        if self.inline {
            if let Some(column) = backups.values().next() {
                let _ = self.with_stub_write(|store| {
                    store.restore_property_at(
                        index,
                        schema_backup.clone(),
                        column.clone(),
                        dirt.values().copied().next().unwrap_or(false),
                    );
                    Ok(())
                });
            }
            return;
        }
        // (columnar path below)
        {
            let mut schemas = lock_w(&self.schemas, "property schemas poisoned");
            let at = index.min(schemas.len());
            schemas.insert(at, schema_backup.clone());
        }
        let _ = self.materialize_all();
        for gid in self.group_ids() {
            let had_dirt = dirt.get(&gid).copied().unwrap_or(false);
            if let Some(column) = backups.get(&gid) {
                let _ = self.with_group_write(gid, true, |store| {
                    store.restore_property_at(
                        index,
                        schema_backup.clone(),
                        column.clone(),
                        had_dirt,
                    );
                    Ok(())
                });
            } else {
                // A group created after the snapshot holds no backed-up
                // cells; append a fresh empty column under the same id
                // so later flushes stay schema-coherent.
                let name: String = schema_backup.name.to_string();
                let data_type = schema_backup.data_type.clone();
                let nullable = schema_backup.nullable;
                let prop_id = schema_backup.prop_id;
                let _ = self.with_group_write(gid, true, |store| {
                    store.add_property_with_id(name, data_type, nullable, prop_id)
                });
            }
            self.mark_group_dirty(gid);
        }
    }

    pub(crate) fn has_column_dirt(&self, name: &str) -> bool {
        if self.inline {
            return self.with_stub_read(|store| store.has_column_dirt(name));
        }
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let inner = lock(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_ref() {
                if store.has_column_dirt(name) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn dirty_column_names(&self) -> Vec<Arc<str>> {
        if self.inline {
            return self.with_stub_read(|store| store.dirty_column_names());
        }
        let mut names: Vec<Arc<str>> = Vec::new();
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            if !state.dirty.load(Ordering::Relaxed) {
                continue;
            }
            let inner = lock(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_ref() {
                for name in store.dirty_column_names() {
                    if seen.insert(name.clone()) {
                        names.push(name);
                    }
                }
            }
        }
        names
    }

    pub(crate) fn clear_dirty_columns(&self) {
        if self.inline {
            let _ = self.with_stub_write(|store| {
                store.clear_dirty_columns();
                Ok(())
            });
            return;
        }
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let mut inner = lock_w(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_mut() {
                store.clear_dirty_columns();
            }
        }
    }

    /// Mark one group flushed: clear its column dirt and pin state so
    /// the next flush can take the clean-copy path.
    pub(crate) fn mark_group_flushed(&self, gid: u32) {
        let _ = self.with_group_write(gid, false, |store| {
            store.clear_dirty_columns();
            Ok(())
        });
        if let Some(state) = self.group(gid) {
            state.dirty.store(false, Ordering::Relaxed);
        }
    }

    // -- per-edge operations (owner-routed) -----------------------------

    pub(crate) fn get_projected_physical_by_edge_id(
        &self,
        gid: u32,
        edge_id: EdgeId,
        query_ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Option<Vec<(Arc<str>, Option<Value>)>>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.get_projected_physical_by_edge_id(edge_id, query_ts, projection)
            }));
        }
        match self.with_group_read(gid, |store| {
            store.get_projected_physical_by_edge_id(edge_id, query_ts, projection)
        })? {
            Some(row) => Ok(row),
            None => Ok(None),
        }
    }

    pub(crate) fn try_get_projected_physical_by_edge_id(
        &self,
        gid: u32,
        edge_id: EdgeId,
        query_ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Option<Vec<(Arc<str>, Option<Value>)>>> {
        if self.inline {
            return self.with_stub_read(|store| {
                store.try_get_projected_physical_by_edge_id(edge_id, query_ts, projection)
            });
        }
        match self.with_group_read(gid, |store| {
            store.try_get_projected_physical_by_edge_id(edge_id, query_ts, projection)
        })? {
            Some(result) => result,
            None => Ok(None),
        }
    }

    pub(crate) fn try_get_projected_physical_batch_by_edge_ids(
        &self,
        gid: u32,
        edge_ids: &[EdgeId],
        query_ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Vec<Option<Vec<(Arc<str>, Option<Value>)>>>> {
        if self.inline {
            return self.with_stub_read(|store| {
                store.try_get_projected_physical_batch_by_edge_ids(edge_ids, query_ts, projection)
            });
        }
        match self.with_group_read(gid, |store| {
            store.try_get_projected_physical_batch_by_edge_ids(edge_ids, query_ts, projection)
        })? {
            Some(result) => result,
            None => Ok(vec![None; edge_ids.len()]),
        }
    }

    pub(crate) fn latest_properties_by_edge_id(
        &self,
        gid: u32,
        edge_id: EdgeId,
    ) -> StorageResult<Option<Vec<(Arc<str>, Value)>>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| store.latest_properties_by_edge_id(edge_id)));
        }
        match self.with_group_read(gid, |store| store.latest_properties_by_edge_id(edge_id))? {
            Some(row) => Ok(row),
            None => Ok(None),
        }
    }

    pub(crate) fn get_projected_physical_batch_by_edge_ids(
        &self,
        gid: u32,
        edge_ids: &[EdgeId],
        query_ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Vec<Option<Vec<(Arc<str>, Option<Value>)>>>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.get_projected_physical_batch_by_edge_ids(edge_ids, query_ts, projection)
            }));
        }
        match self.with_group_read(gid, |store| {
            store.get_projected_physical_batch_by_edge_ids(edge_ids, query_ts, projection)
        })? {
            Some(rows) => Ok(rows),
            None => Ok(vec![None; edge_ids.len()]),
        }
    }

    pub(crate) fn get_typed_columns_batch_by_edge_ids(
        &self,
        gid: u32,
        edge_ids: &[EdgeId],
        query_ts: Timestamp,
        projection: Option<&[Arc<str>]>,
    ) -> StorageResult<Vec<(Arc<str>, crate::cursor::ColumnValues)>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.get_typed_columns_batch_by_edge_ids(edge_ids, query_ts, projection)
            }));
        }
        match self.with_group_read(gid, |store| {
            store.get_typed_columns_batch_by_edge_ids(edge_ids, query_ts, projection)
        })? {
            Some(columns) => Ok(columns),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn matches_predicates_for_edge(
        &self,
        gid: u32,
        edge_id: EdgeId,
        query_ts: Timestamp,
        predicates: &[crate::cursor::ScanPredicate],
    ) -> StorageResult<bool> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.matches_predicates_for_edge(edge_id, query_ts, predicates)
            }));
        }
        Ok(self
            .with_group_read(gid, |store| {
                store.matches_predicates_for_edge(edge_id, query_ts, predicates)
            })?
            .unwrap_or(false))
    }

    pub(crate) fn contains_edge(&self, gid: u32, edge_id: EdgeId) -> StorageResult<bool> {
        if self.inline {
            return Ok(self.with_stub_read(|store| store.contains_edge(edge_id)));
        }
        Ok(self
            .with_group_read(gid, |store| store.contains_edge(edge_id))?
            .unwrap_or(false))
    }

    /// Deleted-state projection for one edge (consistency audits):
    /// `None` when the owning group holds no row for the edge.
    pub(crate) fn row_deleted_for_edge(
        &self,
        gid: u32,
        edge_id: EdgeId,
    ) -> StorageResult<Option<bool>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store
                    .get_row_for_edge(edge_id)
                    .map(|row| store.is_deleted_at_row(row))
            }));
        }
        match self.with_group_read(gid, |store| {
            store
                .get_row_for_edge(edge_id)
                .map(|row| store.is_deleted_at_row(row))
        })? {
            Some(value) => Ok(value),
            None => Ok(None),
        }
    }

    pub(crate) fn mark_deleted(
        &self,
        gid: u32,
        edge_id: EdgeId,
        ts: Timestamp,
    ) -> StorageResult<bool> {
        if self.inline {
            return self.with_stub_write(|store| Ok(store.mark_deleted(edge_id, ts)));
        }
        let changed = self
            .with_group_write(gid, true, |store| Ok(store.mark_deleted(edge_id, ts)))?
            .unwrap_or(false);
        if changed {
            self.mark_group_dirty(gid);
        }
        Ok(changed)
    }

    pub(crate) fn revert_deletion_for_edge(
        &self,
        gid: u32,
        edge_id: EdgeId,
    ) -> StorageResult<bool> {
        if self.inline {
            return self.with_stub_write(|store| Ok(store.revert_deletion_for_edge(edge_id)));
        }
        let changed = self
            .with_group_write(gid, true, |store| {
                Ok(store.revert_deletion_for_edge(edge_id))
            })?
            .unwrap_or(false);
        if changed {
            self.mark_group_dirty(gid);
        }
        Ok(changed)
    }

    /// Remove an edge's mapping and release its row in its group.
    /// Returns whether a row was removed. Mirrors the historical
    /// remove-then-release pair, which always ran on one store.
    pub(crate) fn remove_row_for_edge(&self, gid: u32, edge_id: EdgeId) -> StorageResult<bool> {
        if self.inline {
            return self.with_stub_write(|store| {
                if let Some(row) = store.remove_edge_mapping(edge_id) {
                    store.release_row(row);
                    Ok(true)
                } else {
                    Ok(false)
                }
            });
        }
        let removed = self
            .with_group_write(gid, true, |store| {
                if let Some(row) = store.remove_edge_mapping(edge_id) {
                    store.release_row(row);
                    Ok(true)
                } else {
                    Ok(false)
                }
            })?
            .unwrap_or(false);
        if removed {
            self.mark_group_dirty(gid);
        }
        Ok(removed)
    }

    pub(crate) fn insert_for_edge_at(
        &self,
        gid: u32,
        edge_id: EdgeId,
        positioned: &[(usize, Value)],
        create_ts: Timestamp,
    ) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.insert_for_edge_at(edge_id, positioned, create_ts))?;
            return Ok(());
        }
        self.with_group_write(gid, true, |store| {
            store.insert_for_edge_at(edge_id, positioned, create_ts)
        })?;
        self.mark_group_dirty(gid);
        Ok(())
    }

    pub(crate) fn set_property_for_edge(
        &self,
        gid: u32,
        edge_id: EdgeId,
        name: &str,
        value: Option<Value>,
        ts: Timestamp,
    ) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.set_property_for_edge(edge_id, name, value, ts))?;
            return Ok(());
        }
        self.with_group_write(gid, true, |store| {
            store.set_property_for_edge(edge_id, name, value, ts)
        })?;
        self.mark_group_dirty(gid);
        Ok(())
    }

    pub(crate) fn set_property_by_id_for_edge(
        &self,
        gid: u32,
        edge_id: EdgeId,
        prop_id: crate::types::PropertyId,
        value: Option<Value>,
        ts: Timestamp,
    ) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| {
                store.set_property_by_id_for_edge(edge_id, prop_id, value, ts)
            })?;
            return Ok(());
        }
        self.with_group_write(gid, true, |store| {
            store.set_property_by_id_for_edge(edge_id, prop_id, value, ts)
        })?;
        self.mark_group_dirty(gid);
        Ok(())
    }

    pub(crate) fn export_row(
        &self,
        gid: u32,
        edge_id: EdgeId,
    ) -> StorageResult<Option<crate::edge::csr_with_properties::ExportedRow>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| store.export_row(edge_id)));
        }
        match self.with_group_read(gid, |store| store.export_row(edge_id))? {
            Some(row) => Ok(row),
            None => Ok(None),
        }
    }

    pub(crate) fn import_row(
        &self,
        gid: u32,
        edge_id: EdgeId,
        create_ts: Timestamp,
        delete_ts: Option<Timestamp>,
        values: &[(Arc<str>, Option<Value>)],
    ) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| store.import_row(edge_id, create_ts, delete_ts, values))?;
            return Ok(());
        }
        self.with_group_write(gid, true, |store| {
            store.import_row(edge_id, create_ts, delete_ts, values)
        })?;
        self.mark_group_dirty(gid);
        Ok(())
    }

    // -- scans -----------------------------------------------------------

    /// Visit every row-bearing edge id of one group. Materializes the
    /// group (audit/maintenance seam), then releases it to eviction.
    pub(crate) fn for_each_edge_id_in_group(
        &self,
        gid: u32,
        visit: &mut dyn FnMut(EdgeId),
    ) -> StorageResult<()> {
        if self.inline {
            let ids = self.with_stub_read(|store| store.edge_ids().collect::<Vec<_>>());
            for edge_id in ids {
                visit(edge_id);
            }
            return Ok(());
        }
        let ids = match self.with_group_read(gid, |store| store.edge_ids().collect::<Vec<_>>())? {
            Some(ids) => ids,
            None => Vec::new(),
        };
        for edge_id in ids {
            visit(edge_id);
        }
        self.evict_clean(Some(gid));
        Ok(())
    }

    /// Visit every edge id in every group sequentially; peak residency
    /// is one group plus the visitor's own state.
    pub(crate) fn for_each_edge_id(&self, visit: &mut dyn FnMut(EdgeId)) -> StorageResult<()> {
        if self.inline {
            return self.for_each_edge_id_in_group(0, visit);
        }
        for gid in self.group_ids() {
            self.for_each_edge_id_in_group(gid, visit)?;
        }
        Ok(())
    }

    /// All edge ids of one group (group-bounded collect).
    pub(crate) fn edge_ids_in_group(&self, gid: u32) -> StorageResult<Vec<EdgeId>> {
        let mut ids = Vec::new();
        self.for_each_edge_id_in_group(gid, &mut |edge_id| ids.push(edge_id))?;
        Ok(ids)
    }

    pub(crate) fn edge_mappings_in_group(&self, gid: u32) -> StorageResult<Vec<(EdgeId, u32)>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| store.edge_mappings().collect()));
        }
        Ok(self
            .with_group_read(gid, |store| store.edge_mappings().collect())?
            .unwrap_or_default())
    }

    /// Predicate filter inside one group for the given candidates
    /// (already owner-filtered by the caller).
    pub(crate) fn filter_edge_ids_in_group(
        &self,
        gid: u32,
        predicates: &[crate::cursor::ScanPredicate],
        query_ts: Timestamp,
        candidates: Option<&[EdgeId]>,
    ) -> StorageResult<Vec<EdgeId>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.filter_edge_ids_by_predicates(predicates, query_ts, candidates)
            }));
        }
        let out = match self.with_group_read(gid, |store| {
            store.filter_edge_ids_by_predicates(predicates, query_ts, candidates)
        })? {
            Some(hits) => hits,
            None => Vec::new(),
        };
        self.evict_clean(Some(gid));
        Ok(out)
    }

    /// Predicate filter over every group sequentially.
    pub(crate) fn filter_all_edge_ids(
        &self,
        predicates: &[crate::cursor::ScanPredicate],
        query_ts: Timestamp,
    ) -> StorageResult<Vec<EdgeId>> {
        if self.inline {
            return Ok(self.with_stub_read(|store| {
                store.filter_edge_ids_by_predicates(predicates, query_ts, None)
            }));
        }
        let mut out = Vec::new();
        for gid in self.group_ids() {
            out.extend(self.filter_edge_ids_in_group(gid, predicates, query_ts, None)?);
        }
        Ok(out)
    }

    /// Export every row of one group (flush/full-rewrite seam).
    pub(crate) fn export_group_rows(
        &self,
        gid: u32,
    ) -> StorageResult<Vec<(EdgeId, crate::edge::csr_with_properties::ExportedRow)>> {
        let mut rows = Vec::new();
        let ids = self.edge_ids_in_group(gid)?;
        for edge_id in ids {
            if let Some(row) = self.export_row(gid, edge_id)? {
                rows.push((edge_id, row));
            }
        }
        Ok(rows)
    }

    /// Absorb groups whose owner vanished into the fallback group,
    /// keeping the historical smallest-owner filing with loud
    /// duplicate disagreement (the eager loader's corruption rule).
    pub(crate) fn absorb_orphan_groups(
        &self,
        live: &HashSet<u32>,
        fallback: Option<u32>,
    ) -> StorageResult<()> {
        if self.inline {
            return Ok(());
        }
        let Some(fallback) = fallback else {
            return Ok(());
        };
        let orphans: Vec<u32> = self
            .group_ids()
            .into_iter()
            .filter(|gid| !live.contains(gid))
            .collect();
        for gid in orphans {
            let rows = self.export_group_rows(gid)?;
            for (edge_id, (create_ts, delete_ts, values)) in rows {
                if let Some((prev_create, prev_delete, prev_values)) =
                    self.export_row(fallback, edge_id)?
                {
                    if prev_create != create_ts || prev_delete != delete_ts || prev_values != values
                    {
                        return Err(StorageError::data_corruption(format!(
                            "duplicate property shard entry for edge {:?}",
                            edge_id
                        )));
                    }
                    continue;
                }
                self.import_row(fallback, edge_id, create_ts, delete_ts, &values)?;
            }
            self.remove_group(gid);
        }
        Ok(())
    }

    // -- aggregates ------------------------------------------------------

    pub(crate) fn row_count(&self) -> usize {
        if self.inline {
            return self.with_stub_read(|store| store.row_count());
        }
        self.group_ids()
            .iter()
            .map(|gid| {
                self.group(*gid)
                    .map_or(0, |state| state.rows.load(Ordering::Relaxed))
            })
            .sum()
    }

    pub(crate) fn used_memory_size(&self) -> usize {
        if self.inline {
            return self.with_stub_read(|store| store.used_memory_size());
        }
        self.group_ids()
            .iter()
            .map(|gid| {
                self.group(*gid)
                    .map_or(0, |state| state.bytes.load(Ordering::Relaxed))
            })
            .sum()
    }

    /// Resident group bytes split by dirtiness: reloadable clean
    /// groups, dirty groups that must flush before they can leave,
    /// and the inline stub total. The three sum to `used_memory_size`
    /// by construction (same per-group byte counters).
    pub(crate) fn clean_dirty_inline_bytes(&self) -> (usize, usize, usize) {
        if self.inline {
            return (0, 0, self.used_memory_size());
        }
        let (mut clean, mut dirty) = (0usize, 0usize);
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let bytes = state.bytes.load(Ordering::Relaxed);
            if state.dirty.load(Ordering::Relaxed) {
                dirty = dirty.saturating_add(bytes);
            } else {
                clean = clean.saturating_add(bytes);
            }
        }
        (clean, dirty, 0)
    }

    pub(crate) fn mapping_row_bytes(&self) -> (usize, usize) {
        if self.inline {
            return self.with_stub_read(|store| store.mapping_row_bytes());
        }
        let (mut mapping, mut rows) = (0usize, 0usize);
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let inner = lock(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_ref() {
                let (m, r) = store.mapping_row_bytes();
                mapping = mapping.saturating_add(m);
                rows = rows.saturating_add(r);
            }
        }
        (mapping, rows)
    }

    pub(crate) fn compaction_stats(&self) -> crate::edge::property_schema::PropertyCompactionStats {
        if self.inline {
            return self.with_stub_read(|store| store.compaction_stats());
        }
        let mut total = crate::edge::property_schema::PropertyCompactionStats::default();
        for gid in self.group_ids() {
            if let Ok(Some(stats)) = self.with_group_read(gid, |store| store.compaction_stats()) {
                total.tombstone_count = total.tombstone_count.saturating_add(stats.tombstone_count);
                total.total_records = total.total_records.saturating_add(stats.total_records);
                total.live_records = total.live_records.saturating_add(stats.live_records);
                total.reclaimable_bytes = total
                    .reclaimable_bytes
                    .saturating_add(stats.reclaimable_bytes);
            }
            self.evict_clean(Some(gid));
        }
        total
    }

    pub(crate) fn gc_property_versions(&self, bound: Timestamp) -> StorageResult<usize> {
        if self.inline {
            return Ok(self.with_stub_read(|store| store.gc_property_versions(bound)));
        }
        // Version before-images are memory-only history: a shelled group
        // carries current values only, so materializing it just to find no
        // versions would defeat residency shaping on the write path.
        let mut removed = 0usize;
        let groups = lock(&self.groups, "property groups poisoned");
        for state in groups.values() {
            let inner = lock(&state.inner, "property group poisoned");
            if let Some(store) = inner.as_ref() {
                let group_removed = store.gc_property_versions(bound);
                if group_removed > 0 {
                    removed += group_removed;
                    state
                        .bytes
                        .store(store.used_memory_size(), Ordering::Relaxed);
                }
            }
        }
        Ok(removed)
    }

    pub(crate) fn reclaim_slots_in_group(
        &self,
        gid: u32,
        valid: &crate::edge::csr_shared::EdgeIdBitSet,
        bound: Timestamp,
    ) -> StorageResult<usize> {
        if self.inline {
            return self.with_stub_write(|store| Ok(store.reclaim_slots(valid, bound)));
        }
        let reclaimed = self
            .with_group_write(gid, false, |store| Ok(store.reclaim_slots(valid, bound)))?
            .unwrap_or(0);
        if reclaimed > 0 {
            self.mark_group_dirty(gid);
        }
        Ok(reclaimed)
    }

    pub(crate) fn refresh_column_stats(&self) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| {
                store.refresh_column_stats();
                Ok(())
            })?;
            return Ok(());
        }
        self.materialize_all()?;
        for gid in self.group_ids() {
            self.with_group_write(gid, false, |store| {
                store.refresh_column_stats();
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(crate) fn auto_encode_properties(&self) -> StorageResult<usize> {
        if self.inline {
            return self.with_stub_write(|store| Ok(store.auto_encode_properties()));
        }
        self.materialize_all()?;
        let mut adapted = 0usize;
        for gid in self.group_ids() {
            let count = self
                .with_group_write(gid, false, |store| Ok(store.auto_encode_properties()))?
                .unwrap_or(0);
            if count > 0 {
                adapted += count;
                self.mark_group_dirty(gid);
            }
            self.cache_group_encodings(gid);
        }
        Ok(adapted)
    }

    pub(crate) fn adapt_encodings_for_group(
        &self,
        gid: u32,
        scope: Option<&[Arc<str>]>,
        min_rows: usize,
    ) -> StorageResult<usize> {
        if self.inline {
            return self.with_stub_write(|store| {
                Ok(store.adapt_encodings_for_checkpoint(scope, min_rows))
            });
        }
        let adapted = self
            .with_group_write(gid, true, |store| {
                Ok(store.adapt_encodings_for_checkpoint(scope, min_rows))
            })?
            .unwrap_or(0);
        if adapted > 0 {
            self.mark_group_dirty(gid);
        }
        self.cache_group_encodings(gid);
        Ok(adapted)
    }

    /// Refresh the encoding cache from one materialized group.
    fn cache_group_encodings(&self, gid: u32) {
        let Some(state) = self.group(gid) else {
            return;
        };
        let inner = lock(&state.inner, "property group poisoned");
        if let Some(store) = inner.as_ref() {
            let mut encodings = lock_w(&self.encodings, "property encodings poisoned");
            for schema in store.property_schema() {
                encodings.insert(schema.name.clone(), schema.encoding_type);
            }
        }
    }

    /// Move every row whose owning group changed (remap/reshard) into
    /// its new owner's store, preserving the duplicate-agreement rule
    /// the eager global store applied implicitly by keying rows on
    /// edge id alone.
    pub(crate) fn redistribute_rows(
        &self,
        owner_of: &dyn Fn(EdgeId) -> Option<u32>,
    ) -> StorageResult<()> {
        if self.inline {
            return Ok(());
        }
        for gid in self.group_ids() {
            let ids = self.edge_ids_in_group(gid)?;
            for edge_id in ids {
                let Some(target) = owner_of(edge_id) else {
                    continue;
                };
                if target == gid {
                    continue;
                }
                let Some((create_ts, delete_ts, values)) = self.export_row(gid, edge_id)? else {
                    continue;
                };
                if let Some(existing) = self.export_row(target, edge_id)? {
                    if existing != (create_ts, delete_ts, values.clone()) {
                        return Err(StorageError::data_corruption(format!(
                            "duplicate property shard entry for edge {:?}",
                            edge_id
                        )));
                    }
                } else {
                    self.import_row(target, edge_id, create_ts, delete_ts, &values)?;
                }
                self.remove_row_for_edge(gid, edge_id)?;
            }
        }
        Ok(())
    }

    /// Flush one group: refresh its stats, then dump its shard payload
    /// through the caller's serializer. Returns the rows written.
    pub(crate) fn refresh_group_stats(&self, gid: u32) -> StorageResult<()> {
        if self.inline {
            self.with_stub_write(|store| {
                store.refresh_column_stats();
                Ok(())
            })?;
            return Ok(());
        }
        self.with_group_write(gid, true, |store| {
            store.refresh_column_stats();
            Ok(())
        })?;
        Ok(())
    }

    /// Access one materialized group store mutably for checkpoint
    /// helpers (incremental patch). Returns `None` for inline forms;
    /// the caller falls back to full rewrite.
    pub(crate) fn with_group_store_mut<R>(
        &self,
        gid: u32,
        f: impl FnOnce(&mut CsrWithProperties) -> StorageResult<R>,
    ) -> StorageResult<Option<R>> {
        if self.inline {
            return Ok(None);
        }
        self.with_group_write(gid, true, f)
    }

    pub(crate) fn column_stats_snapshot(
        &self,
        column: &str,
    ) -> Option<crate::stats_reader::ColumnStatsSnapshot> {
        if self.inline {
            return self.with_stub_read(|store| store.column_stats_snapshot(column));
        }
        let mut merged: Option<crate::stats_reader::ColumnStatsSnapshot> = None;
        for gid in self.group_ids() {
            if let Ok(Some(Some(snapshot))) =
                self.with_group_read(gid, |store| store.column_stats_snapshot(column))
            {
                match &mut merged {
                    None => merged = Some(snapshot),
                    Some(acc) => {
                        acc.row_count = acc.row_count.saturating_add(snapshot.row_count);
                        acc.null_count = match (acc.null_count, snapshot.null_count) {
                            (Some(a), Some(b)) => Some(a.saturating_add(b)),
                            _ => None,
                        };
                        // Distinct estimates from disjoint shards cannot
                        // merge without the underlying sketches aligning;
                        // stay unknown across groups rather than sum
                        // overlapping estimates.
                        acc.distinct_count = None;
                        if snapshot.hll.is_some() {
                            acc.hll = None;
                        }
                        acc.min_value = match (&acc.min_value, &snapshot.min_value) {
                            (Some(a), Some(b)) => Some(
                                if crate::vertex::column::compare_values(a, b)
                                    == std::cmp::Ordering::Greater
                                {
                                    b.clone()
                                } else {
                                    a.clone()
                                },
                            ),
                            (Some(a), None) => Some(a.clone()),
                            (None, Some(b)) => Some(b.clone()),
                            (None, None) => None,
                        };
                        acc.max_value = match (&acc.max_value, &snapshot.max_value) {
                            (Some(a), Some(b)) => Some(
                                if crate::vertex::column::compare_values(a, b)
                                    == std::cmp::Ordering::Less
                                {
                                    b.clone()
                                } else {
                                    a.clone()
                                },
                            ),
                            (Some(a), None) => Some(a.clone()),
                            (None, Some(b)) => Some(b.clone()),
                            (None, None) => None,
                        };
                    }
                }
            }
            self.evict_clean(Some(gid));
        }
        // A known column on an empty (or fully shelled) store answers
        // a zero snapshot instead of unknown, matching the global
        // store contract callers merge over: only a genuinely absent
        // column reports None here.
        match merged {
            Some(snapshot) => Some(snapshot),
            None if self.has_property(column) => Some(crate::stats_reader::ColumnStatsSnapshot {
                row_count: self.row_count() as u64,
                null_count: None,
                distinct_count: None,
                hll: None,
                min_value: None,
                max_value: None,
                bounds_are_exact: false,
            }),
            None => None,
        }
    }

    pub(crate) fn prune_bounds(&self, column: &str) -> Option<(Value, Value)> {
        if self.inline {
            return self.with_stub_read(|store| store.prune_bounds(column));
        }
        let mut min: Option<Value> = None;
        let mut max: Option<Value> = None;
        for gid in self.group_ids() {
            if let Ok(Some(Some((lo, hi)))) =
                self.with_group_read(gid, |store| store.prune_bounds(column))
            {
                min = Some(match (min, lo) {
                    (Some(cur), next) => {
                        if crate::vertex::column::compare_values(&cur, &next)
                            == std::cmp::Ordering::Greater
                        {
                            next
                        } else {
                            cur
                        }
                    }
                    (None, next) => next,
                });
                max = Some(match (max, hi) {
                    (Some(cur), next) => {
                        if crate::vertex::column::compare_values(&cur, &next)
                            == std::cmp::Ordering::Less
                        {
                            next
                        } else {
                            cur
                        }
                    }
                    (None, next) => next,
                });
            }
            self.evict_clean(Some(gid));
        }
        match (min, max) {
            (Some(lo), Some(hi)) => Some((lo, hi)),
            _ => None,
        }
    }

    /// Deep snapshot for record-form rebuilds: materializes every
    /// group once and clones it into a fresh store with identical
    /// shell/dirty disposition.
    pub(crate) fn clone_snapshot(&self) -> StorageResult<Self> {
        if self.inline {
            let schemas = self.schemas_snapshot();
            let mut cloned = Self::inline_stub(schemas);
            if let (Some(stub), Some(new_stub)) = (self.stub.as_ref(), cloned.stub.as_ref()) {
                let src = lock(stub, "property stub poisoned");
                *lock_w(new_stub, "property stub poisoned") = src.clone();
            }
            cloned.set_history_floor(self.history_floor());
            cloned.set_clean_cache_limits(self.clean_cache_bytes());
            return Ok(cloned);
        }
        let cloned = Self::new(self.schemas_snapshot());
        cloned.set_history_floor(self.history_floor());
        cloned.set_clean_cache_limits(self.clean_cache_bytes());
        for gid in self.group_ids() {
            let Some(state) = self.group(gid) else {
                continue;
            };
            let shell_path = lock(&state.shell_path, "property shell path poisoned").clone();
            self.materialize(gid, false)?;
            let snapshot = {
                let inner = lock(&state.inner, "property group poisoned");
                inner.as_ref().cloned()
            };
            let fresh = cloned.group_or_create(gid);
            if let Some(store) = snapshot {
                *lock_w(&fresh.inner, "property group poisoned") = Some(store);
                fresh
                    .rows
                    .store(state.rows.load(Ordering::Relaxed), Ordering::Relaxed);
                fresh
                    .bytes
                    .store(state.bytes.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            *lock_w(&fresh.shell_path, "property shell path poisoned") = shell_path;
            fresh
                .dirty
                .store(state.dirty.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        Ok(cloned)
    }

    /// Reserve hint from batch inserts. Group sizes are not known ahead
    /// of routing, so the hint is intentionally a no-op: the historical
    /// global reserve only pre-sized vectors the per-group stores now
    /// grow on their own first writes.
    pub(crate) fn reserve_for_batch(&self, _additional: usize) {}
}

/// Resolve a recorded shell path against publication forms: the stored
/// path, its published form, and its pre-publication temp form.
fn resolve_existing(path: &Path) -> Option<PathBuf> {
    for candidate in [path.to_path_buf(), published_form(path), tmp_form(path)] {
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Published form of a checkpoint-relative path: a `checkpoint_N.tmp`
/// component loses its suffix once the checkpoint publishes.
fn published_form(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        let s = component.as_os_str().to_string_lossy();
        if s.starts_with("checkpoint_") && s.ends_with(".tmp") {
            out.push(s.trim_end_matches(".tmp").to_string());
        } else {
            out.push(component.as_os_str());
        }
    }
    out
}

/// Temp form of a published checkpoint path (inverse of `published_form`).
fn tmp_form(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        let s = component.as_os_str().to_string_lossy();
        if s.starts_with("checkpoint_") && !s.ends_with(".tmp") {
            out.push(format!("{s}.tmp"));
        } else {
            out.push(component.as_os_str());
        }
    }
    out
}
