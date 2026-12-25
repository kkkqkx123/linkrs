use linkrs_core::Value;

use super::Column;

/// Rows per zone-map chunk of a [`Column`].
pub const ZONE_MAP_CHUNK_ROWS: usize = 1024;

/// Versioned writes after which a column becomes eligible for an exact zone
/// rebuild. Long update histories leave widened bounds permanently stale;
/// crossing this threshold marks the bounds for a shrink-safe rebuild that
/// still covers retained version chains.
pub const ZONE_STALE_REBUILD_THRESHOLD: u64 = 1024;

pub fn zone_stale_rebuild_threshold() -> u64 {
    ZONE_STALE_REBUILD_THRESHOLD
}

/// Conservative min/max bounds over the non-null values of one chunk.
#[derive(Debug, Clone, Default)]
pub struct ZoneBounds {
    pub min: Option<Value>,
    pub max: Option<Value>,
}

/// Prunable length summary for complex and variable-length values.
///
/// Opaque nested values keep whole-value min/max for ordering-based pruning,
/// but ordering alone cannot prune equality queries whose values differ only
/// in content length. This summary tracks the minimum and maximum container
/// or payload length observed in the chunk so equality queries whose probe
/// length falls outside the interval can skip the whole chunk. Bounds only
/// widen, matching the conservative contract of [`ZoneBounds`].
///
/// `leaf_min`/`leaf_max` extend the same idea below the container surface: the
/// minimum and maximum scalar leaf over every nested value in the chunk
/// (list elements, map values, struct fields, vector components, JSON
/// leaves, graph property values). An equality probe whose own leaf interval
/// is disjoint cannot match any value in the chunk even when outer lengths
/// coincide. `key_fp` is a 64-bit bloom over map keys, struct field names,
/// JSON object keys, and graph property names; a probe key fingerprint with
/// bits outside the chunk fingerprint cannot match either. Both widen only
/// (interval expansion, bit OR), so pruning stays sound for any snapshot.
#[derive(Debug, Clone, Default)]
pub struct ComplexZoneSummary {
    pub len_min: Option<usize>,
    pub len_max: Option<usize>,
    pub leaf_min: Option<Value>,
    pub leaf_max: Option<Value>,
    pub key_fp: u64,
    pub count: u64,
}

/// Container or payload length of `value` when it carries a prunable length.
///
/// Scalars without a meaningful length return `None` and leave the summary
/// untouched. Strings, blobs and all nested containers report their element
/// or byte length so equality probes can prune on length first.
pub fn complex_len(value: &Value) -> Option<usize> {
    match value {
        Value::String(s) => Some(s.len()),
        Value::FixedString(s) => Some(s.len()),
        Value::Blob(b) => Some(b.len()),
        Value::List(l) => Some(l.len()),
        Value::Map(m) => Some(m.len()),
        Value::Set(s) => Some(s.len()),
        Value::Vector(v) => Some(v.dimension()),
        Value::Json(j) => Some(j.as_str().len()),
        Value::JsonB(j) => Some(j.to_json_string().len()),
        Value::DataSet(ds) => Some(ds.rows.len()),
        Value::Vertex(v) => Some(v.tag.properties.len()),
        Value::Edge(e) => Some(e.props.len()),
        Value::Path(p) => Some(p.steps.len()),
        _ => None,
    }
}

/// Scalar-leaf interval of a complex value, if it carries prunable leaves.
///
/// Flattens one level of nesting recursively (list elements, map values,
/// struct fields, vector components, JSON leaves, graph property values)
/// and returns the minimum and maximum leaf under [`compare_values`].
/// Values without leaves (empty containers, opaque path steps) return
/// `None` and leave the summary untouched. The same flattening applies to
/// chunk values and equality probes, so an exactly equal pair always shares
/// its interval and pruning on disjoint intervals stays sound.
pub fn complex_leaf_range(value: &Value) -> Option<(Value, Value)> {
    let mut leaves = Vec::new();
    collect_leaves(value, &mut leaves);
    let mut iter = leaves.into_iter();
    let first = iter.next()?;
    let mut lo = first.clone();
    let mut hi = first;
    for leaf in iter {
        if compare_values(&leaf, &lo) == std::cmp::Ordering::Less {
            lo = leaf.clone();
        }
        if compare_values(&leaf, &hi) == std::cmp::Ordering::Greater {
            hi = leaf;
        }
    }
    Some((lo, hi))
}

/// Key fingerprint of a complex value for bloom pre-pruning.
///
/// ORs two-tap 64-bit bloom bits over map keys, struct field names, JSON
/// object keys, dataset column names, and graph property names. Values
/// without keys contribute zero. An exactly equal pair shares its key set,
/// so a probe fingerprint with bits outside the chunk fingerprint cannot
/// match any value in the chunk.
pub fn complex_key_fp(value: &Value) -> u64 {
    let mut fp = 0u64;
    collect_key_fp(value, &mut fp);
    fp
}

fn bloom_bits_for_str(name: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let hash = hasher.finish();
    (1u64 << (hash & 63)) | (1u64 << ((hash >> 7) & 63))
}

fn bloom_bits_for_key(key: &Value) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let hash = hasher.finish();
    (1u64 << (hash & 63)) | (1u64 << ((hash >> 7) & 63))
}

fn collect_leaves(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::List(l) => {
            for element in &l.values {
                collect_leaves(element, out);
            }
        }
        Value::Array(a) => {
            for element in &a.values {
                collect_leaves(element, out);
            }
        }
        Value::Map(m) => {
            for element in m.values() {
                collect_leaves(element, out);
            }
        }
        Value::Set(s) => {
            for element in s.iter() {
                collect_leaves(element, out);
            }
        }
        Value::Struct(s) => {
            for (_, element) in &s.fields {
                collect_leaves(element, out);
            }
        }
        Value::Vector(v) => {
            for component in v.to_dense() {
                out.push(Value::Double(component as f64));
            }
        }
        Value::DataSet(ds) => {
            for row in &ds.rows {
                for element in row {
                    collect_leaves(element, out);
                }
            }
        }
        Value::Json(j) => {
            if let Ok(parsed) = j.to_value() {
                collect_json_leaves(&parsed, out);
            }
        }
        Value::JsonB(j) => {
            collect_json_leaves(j.as_value(), out);
        }
        Value::Vertex(v) => {
            for element in v.tag.properties.values() {
                collect_leaves(element, out);
            }
        }
        Value::Edge(e) => {
            for element in e.props.values() {
                collect_leaves(element, out);
            }
        }
        Value::String(_) | Value::FixedString(_) | Value::Blob(_) => {
            out.push(value.clone());
        }
        _ => {
            out.push(value.clone());
        }
    }
}

fn collect_json_leaves(value: &serde_json::Value, out: &mut Vec<Value>) {
    match value {
        serde_json::Value::Number(n) => {
            if let Some(number) = n.as_f64() {
                out.push(Value::Double(number));
            }
        }
        serde_json::Value::String(s) => {
            out.push(Value::string(s));
        }
        serde_json::Value::Bool(b) => {
            out.push(Value::Bool(*b));
        }
        serde_json::Value::Array(elements) => {
            for element in elements {
                collect_json_leaves(element, out);
            }
        }
        serde_json::Value::Object(fields) => {
            for element in fields.values() {
                collect_json_leaves(element, out);
            }
        }
        serde_json::Value::Null => {}
    }
}

fn collect_key_fp(value: &Value, fp: &mut u64) {
    match value {
        Value::Map(m) => {
            for key in m.keys() {
                *fp |= bloom_bits_for_key(key);
            }
            for element in m.values() {
                collect_key_fp(element, fp);
            }
        }
        Value::Struct(s) => {
            for (name, element) in &s.fields {
                *fp |= bloom_bits_for_str(name);
                collect_key_fp(element, fp);
            }
        }
        Value::Json(j) => {
            if let Ok(parsed) = j.to_value() {
                collect_json_key_fp(&parsed, fp);
            }
        }
        Value::JsonB(j) => {
            collect_json_key_fp(j.as_value(), fp);
        }
        Value::DataSet(ds) => {
            for name in &ds.col_names {
                *fp |= bloom_bits_for_str(name);
            }
        }
        Value::Vertex(v) => {
            for (name, element) in &v.tag.properties {
                *fp |= bloom_bits_for_str(name);
                collect_key_fp(element, fp);
            }
        }
        Value::Edge(e) => {
            for (name, element) in &e.props {
                *fp |= bloom_bits_for_str(name);
                collect_key_fp(element, fp);
            }
        }
        Value::List(l) => {
            for element in &l.values {
                collect_key_fp(element, fp);
            }
        }
        Value::Array(a) => {
            for element in &a.values {
                collect_key_fp(element, fp);
            }
        }
        Value::Set(s) => {
            for element in s.iter() {
                collect_key_fp(element, fp);
            }
        }
        _ => {}
    }
}

fn collect_json_key_fp(value: &serde_json::Value, fp: &mut u64) {
    match value {
        serde_json::Value::Object(fields) => {
            for (name, element) in fields {
                *fp |= bloom_bits_for_str(name);
                collect_json_key_fp(element, fp);
            }
        }
        serde_json::Value::Array(elements) => {
            for element in elements {
                collect_json_key_fp(element, fp);
            }
        }
        _ => {}
    }
}

/// Compare two scalar values with the same ordering as expression
/// evaluation and pushed predicates.
///
/// Zone bounds are only pruning envelopes: using the exact evaluator
/// ordering prevents a zone from being skipped for a value the filter would
/// have accepted, including NaN and cross-kind numeric comparisons.
pub fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    Value::cmp(a, b)
}

// ---------------------------------------------------------------------------
// Column zone-map methods
// ---------------------------------------------------------------------------

/// Zone-map state shared across a column's segments.
///
/// Zone granularity (`ZONE_MAP_CHUNK_ROWS`) is independent of the segment
/// (chunk) capacity: one zone spans many segments when the capacity is
/// small, so zones cannot be sliced per segment without duplicating shared
/// entries. They live here behind a dedicated latch instead. Widening takes
/// the latch once per write and only does a few comparisons, so the shared
/// section stays around a hundred nanoseconds and never nests inside a
/// segment latch (segment-before-zone order holds on every path).
#[derive(Debug, Clone, Default)]
pub(super) struct ZoneMaps {
    /// Per-zone min/max bounds over written values, used by scans for
    /// zone-map pruning. Bounds only ever widen after writes (deletes and
    /// nulls leave them stale but conservative), so pruning stays correct
    /// for any MVCC snapshot.
    pub maps: Vec<ZoneBounds>,
    /// Per-zone length summaries for complex and variable-length values,
    /// parallel to `maps`. Used for equality length pre-pruning when
    /// whole-value ordering alone cannot skip a zone.
    pub complex: Vec<ComplexZoneSummary>,
}

impl Column {
    /// Widen the zone bounds covering `row_idx` with `value`.
    ///
    /// Bounds never shrink: a later update that removes a zone's extreme
    /// leaves stale-but-conservative bounds, which keeps pruning sound
    /// for any MVCC snapshot.
    pub(super) fn update_zone_maps(&self, row_idx: usize, value: Option<&Value>) {
        let Some(v) = value else {
            return;
        };
        if v.is_null() {
            return;
        }
        let mut zone = self.zone.write();
        let chunk = row_idx / ZONE_MAP_CHUNK_ROWS;
        if chunk >= zone.maps.len() {
            zone.maps.resize_with(chunk + 1, ZoneBounds::default);
        }
        if chunk >= zone.complex.len() {
            zone.complex
                .resize_with(chunk + 1, ComplexZoneSummary::default);
        }
        let bounds = &mut zone.maps[chunk];
        match &bounds.min {
            Some(min) if compare_values(min, v) != std::cmp::Ordering::Greater => {}
            _ => bounds.min = Some(v.clone()),
        }
        match &bounds.max {
            Some(max) if compare_values(max, v) != std::cmp::Ordering::Less => {}
            _ => bounds.max = Some(v.clone()),
        }
        if let Some(len) = complex_len(v) {
            let summary = &mut zone.complex[chunk];
            summary.count += 1;
            match summary.len_min {
                Some(cur) if cur <= len => {}
                _ => summary.len_min = Some(len),
            }
            match summary.len_max {
                Some(cur) if cur >= len => {}
                _ => summary.len_max = Some(len),
            }
            if let Some((leaf_lo, leaf_hi)) = complex_leaf_range(v) {
                match &summary.leaf_min {
                    Some(cur) if compare_values(cur, &leaf_lo) != std::cmp::Ordering::Greater => {}
                    _ => summary.leaf_min = Some(leaf_lo),
                }
                match &summary.leaf_max {
                    Some(cur) if compare_values(cur, &leaf_hi) != std::cmp::Ordering::Less => {}
                    _ => summary.leaf_max = Some(leaf_hi),
                }
            }
            summary.key_fp |= complex_key_fp(v);
        }
    }

    /// Recompute zone bounds from the current column contents without
    /// shrinking them.
    ///
    /// Recomputation only widens: historical extrema stay, so the bounds
    /// contain every non-null value any snapshot can still observe through
    /// a version chain, not just the current contents. Pruning against
    /// these bounds is therefore sound for any snapshot timestamp; the
    /// price is the documented stale-but-conservative tradeoff.
    ///
    /// Exclusive-only (load/analyze path): it rewrites shared zone state.
    pub fn rebuild_zone_maps(&self) {
        self.for_each_current_value(|row_idx, value| {
            self.update_zone_maps(row_idx, value);
        });
    }

    /// Feed every current base value to `visit` in row order.
    ///
    /// Evicted chunks decode their pages once through the batch base
    /// read instead of re-decompressing the covering page per row
    /// (the per-row lenient read stays the fallback for resident
    /// chunks and corrupt evicted pages, preserving missing-on-error
    /// semantics). Rows outside every chunk window visit as `None`,
    /// matching per-row reads over the same range.
    fn for_each_current_value(&self, mut visit: impl FnMut(usize, Option<&Value>)) {
        let total = self.len();
        let chunks = self.chunks.read();
        let mut covered_end = 0usize;
        for chunk in chunks.iter() {
            let start = chunk.row_offset;
            let end = (start + chunk.row_count).min(total);
            if start > covered_end {
                for row in covered_end..start.min(total) {
                    visit(row, None);
                }
            }
            if end <= start {
                covered_end = covered_end.max(end);
                continue;
            }
            let mut batched = false;
            if chunk.read_state().residency.is_evicted() {
                let rows: Vec<usize> = (start..end).collect();
                if let Ok(values) = self.try_get_many_in(&chunks, &rows) {
                    for (row, value) in rows.iter().zip(values.iter()) {
                        visit(*row, value.as_ref());
                    }
                    batched = true;
                }
            }
            if !batched {
                for row in start..end {
                    let value = self.get_in(&chunks, row);
                    visit(row, value.as_ref());
                }
            }
            covered_end = end;
        }
        for row in covered_end..total {
            visit(row, None);
        }
    }

    /// Exact rebuild covering current values plus retained version chains.
    ///
    /// Unlike [`Self::rebuild_zone_maps`], this clears the bounds first and
    /// recomputes from every value a retained snapshot can still observe
    /// (current plus all before-images). Extremes whose versions have been
    /// garbage-collected shrink away, while live history stays covered, so
    /// pruning regains precision without breaking historical reads. The
    /// stale-write counter resets on success.
    ///
    /// Exclusive-only (GC path): it rewrites shared zone state.
    pub fn rebuild_zone_maps_exact(&self) {
        self.zone.write().maps.clear();
        self.zone.write().complex.clear();
        self.zone_stale_writes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.for_each_current_value(|row_idx, value| {
            self.update_zone_maps(row_idx, value);
        });
        let chained: Vec<(usize, Option<Value>)> = self.collect_chained_values();
        for (row_idx, value) in chained {
            self.update_zone_maps(row_idx, value.as_ref());
        }
    }

    /// Whether accumulated versioned writes make an exact rebuild worthwhile.
    pub fn zone_needs_exact_rebuild(&self) -> bool {
        self.zone_stale_writes
            .load(std::sync::atomic::Ordering::Relaxed)
            >= zone_stale_rebuild_threshold()
    }

    /// Rebuild exactly when the stale-write threshold is crossed. Returns
    /// whether a rebuild happened.
    pub fn maybe_rebuild_zone_maps_exact(&self) -> bool {
        if !self.zone_needs_exact_rebuild() {
            return false;
        }
        self.rebuild_zone_maps_exact();
        true
    }

    /// Per-zone min/max bounds (one entry per [`ZONE_MAP_CHUNK_ROWS`] rows).
    pub fn zone_maps(&self) -> Vec<ZoneBounds> {
        self.zone.read().maps.clone()
    }

    /// Bounds of one zone chunk, if the zone exists.
    pub fn zone_for_chunk(&self, chunk: usize) -> Option<ZoneBounds> {
        self.zone.read().maps.get(chunk).cloned()
    }

    /// Borrow one zone chunk under the lock without cloning.
    ///
    /// Hot pruning probes prefer this over `zone_for_chunk` when they only
    /// need a predicate test: no `ZoneBounds` clone crosses the probe.
    pub fn with_zone_for_chunk<T>(
        &self,
        chunk: usize,
        f: impl FnOnce(Option<&ZoneBounds>) -> T,
    ) -> T {
        let guard = self.zone.read();
        f(guard.maps.get(chunk))
    }

    /// Borrow one complex summary under the lock without cloning.
    ///
    /// Equality probes use this together with [`Self::with_zone_for_chunk`]
    /// so the full prune path stays borrow-based.
    pub fn with_zone_complex_for_chunk<T>(
        &self,
        chunk: usize,
        f: impl FnOnce(Option<&ComplexZoneSummary>) -> T,
    ) -> T {
        let guard = self.zone.read();
        f(guard.complex.get(chunk))
    }

    /// Length interval of one zone chunk, if any measured value exists.
    pub fn complex_len_bounds(&self, chunk: usize) -> Option<(usize, usize)> {
        self.zone
            .read()
            .complex
            .get(chunk)
            .and_then(|s| match (s.len_min, s.len_max) {
                (Some(lo), Some(hi)) => Some((lo, hi)),
                _ => None,
            })
    }
}
