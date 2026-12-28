//! Partition-local distinct TopK state.
//!
//! The operator has two modes chosen from the first input chunk. A typed
//! integer key column (I64 or I32, widened to i64 for ordering) is truncated
//! to the k best keys in O(k) space and emitted in the input's original
//! integer type. Any other shape switches to pass-through: every visible row
//! is emitted unchanged and the global Distinct/TopN above the exchange
//! remains authoritative.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;

use linkrs_core::columnar::MaterializedBatch;
use linkrs_core::error::QueryError;
use linkrs_core::value::NullType;
use linkrs_core::Value;

use crate::executor::base::MemoryTracker;
use crate::executor::streaming::chunk::{bitmap_is_valid, DataChunk, TypedColumn};
use crate::executor::streaming::executor::{SortDirection, StreamingExecutor};
use crate::executor::streaming::helpers::compare_values;

use super::helpers::{emit_batch_slice, BlockingContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypedKeyKind {
    I64,
    I32,
}

impl TypedKeyKind {
    fn emit(self, key: i64) -> Value {
        match self {
            TypedKeyKind::I64 => Value::BigInt(key),
            TypedKeyKind::I32 => i32::try_from(key)
                .map(Value::Int)
                .unwrap_or(Value::BigInt(key)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Undecided,
    Typed,
    PassThrough,
}

#[derive(Debug)]
pub struct LocalTopKDistinctState {
    limit: usize,
    direction: SortDirection,
    key_name: String,
    mode: Mode,
    key_kind: Option<TypedKeyKind>,
    heap: BinaryHeap<i64>,
    reversed_heap: BinaryHeap<Reverse<i64>>,
    seen_keys: HashSet<i64>,
    saw_null: bool,
    batch: MaterializedBatch,
    emitted_offset: usize,
    col_names: Vec<String>,
}

impl LocalTopKDistinctState {
    pub fn new(limit: u32, direction: SortDirection, key_name: String) -> Self {
        Self {
            limit: limit as usize,
            direction,
            key_name,
            mode: Mode::Undecided,
            key_kind: None,
            heap: BinaryHeap::new(),
            reversed_heap: BinaryHeap::new(),
            seen_keys: HashSet::new(),
            saw_null: false,
            batch: MaterializedBatch::new(0, 0),
            emitted_offset: 0,
            col_names: Vec::new(),
        }
    }

    /// Returns true when the key is retained and needs memory accounting.
    fn insert_key(&mut self, key: i64) -> bool {
        if self.limit == 0 {
            return false;
        }
        match self.direction {
            SortDirection::Ascending => {
                if self.heap.len() >= self.limit
                    && self.heap.peek().is_some_and(|&worst| key >= worst)
                {
                    return false;
                }
            }
            SortDirection::Descending => {
                if self.reversed_heap.len() >= self.limit
                    && self
                        .reversed_heap
                        .peek()
                        .is_some_and(|&Reverse(worst)| key <= worst)
                {
                    return false;
                }
            }
        }
        if self.seen_keys.contains(&key) {
            return false;
        }
        match self.direction {
            SortDirection::Ascending => {
                if self.heap.len() < self.limit {
                    self.heap.push(key);
                } else if let Some(worst) = self.heap.pop() {
                    self.seen_keys.remove(&worst);
                    self.heap.push(key);
                }
                self.seen_keys.insert(key);
            }
            SortDirection::Descending => {
                if self.reversed_heap.len() < self.limit {
                    self.reversed_heap.push(Reverse(key));
                } else if let Some(Reverse(worst)) = self.reversed_heap.pop() {
                    self.seen_keys.remove(&worst);
                    self.reversed_heap.push(Reverse(key));
                }
                self.seen_keys.insert(key);
            }
        }
        true
    }

    fn accept_typed_keys(
        &mut self,
        keys: Vec<Option<i64>>,
        memory_tracker: &mut MemoryTracker,
    ) -> Result<(), QueryError> {
        for key in keys {
            match key {
                Some(key) => {
                    if self.insert_key(key) {
                        memory_tracker.try_reserve(32)?;
                    }
                }
                None => {
                    if !self.saw_null {
                        self.saw_null = true;
                        memory_tracker.try_reserve(32)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_typed_batch(&mut self) {
        let mut keys: Vec<i64> = match self.direction {
            SortDirection::Ascending => self.heap.clone().into_vec(),
            SortDirection::Descending => self.reversed_heap.iter().map(|Reverse(k)| *k).collect(),
        };
        match self.direction {
            SortDirection::Ascending => keys.sort_unstable(),
            SortDirection::Descending => keys.sort_unstable_by(|a, b| b.cmp(a)),
        }
        let kind = self.key_kind.unwrap_or(TypedKeyKind::I64);
        self.batch.clear();
        // The global comparator puts NULL after numbers before reversing the
        // direction, so NULL is last for ASC and first for DESC. It is kept
        // as one deduplicated key and can evict a non-null candidate in DESC.
        if self.saw_null && self.direction == SortDirection::Descending {
            self.batch.append_row(vec![Value::Null(NullType::Null)]);
            keys.truncate(self.limit.saturating_sub(1));
        }
        for key in keys {
            self.batch.append_row(vec![kind.emit(key)]);
        }
        if self.saw_null
            && self.direction == SortDirection::Ascending
            && self.batch.num_rows() < self.limit
        {
            self.batch.append_row(vec![Value::Null(NullType::Null)]);
        }
    }

    fn typed_keys(
        chunk: &mut DataChunk,
        key_name: &str,
    ) -> Option<(Vec<Option<i64>>, TypedKeyKind)> {
        let slot = chunk.get_layout().slot_id(key_name)?;
        chunk.ensure_typed_columns();
        let column = chunk.typed_column(slot)?;
        let kind = match column {
            TypedColumn::I64(_) | TypedColumn::NullableI64(..) => TypedKeyKind::I64,
            TypedColumn::I32(_) | TypedColumn::NullableI32(..) => TypedKeyKind::I32,
            _ => return None,
        };
        let (values_i64, values_i32, validity) = match column {
            TypedColumn::I64(values) => (Some(values.as_slice()), None, None),
            TypedColumn::NullableI64(values, bitmap) => {
                (Some(values.as_slice()), None, Some(bitmap.as_slice()))
            }
            TypedColumn::I32(values) => (None, Some(values.as_slice()), None),
            TypedColumn::NullableI32(values, bitmap) => {
                (None, Some(values.as_slice()), Some(bitmap.as_slice()))
            }
            _ => return None,
        };
        let values_len = values_i64
            .map(<[i64]>::len)
            .or(values_i32.map(<[i32]>::len))?;
        let len = if chunk.rows.is_empty() {
            values_len
        } else {
            chunk.rows.len()
        };
        let indices = match chunk.selection() {
            Some(indices) => indices.to_vec(),
            None => (0..len).collect(),
        };
        if indices.iter().any(|&idx| idx >= values_len) {
            return None;
        }
        let keys = indices
            .into_iter()
            .map(|idx| match validity {
                Some(bitmap) if !bitmap_is_valid(bitmap, idx) => None,
                _ => {
                    if let Some(values) = values_i64 {
                        Some(values[idx])
                    } else if let Some(values) = values_i32 {
                        Some(i64::from(values[idx]))
                    } else {
                        None
                    }
                }
            })
            .collect();
        Some((keys, kind))
    }

    fn check_key_kind(&mut self, kind: TypedKeyKind) -> Result<(), QueryError> {
        match self.key_kind {
            Some(existing) if existing != kind => Err(QueryError::execution(format!(
                "LocalTopKDistinct typed key '{}' changed after the first chunk",
                self.key_name
            ))),
            Some(_) => Ok(()),
            None => {
                self.key_kind = Some(kind);
                Ok(())
            }
        }
    }
}

fn packed_typed_keys(
    payload: &crate::executor::streaming::chunk::PackedExpandPayload,
) -> Option<(Vec<Option<i64>>, TypedKeyKind)> {
    let mut kind: Option<TypedKeyKind> = None;
    let mut keys = Vec::with_capacity(payload.keys.len());
    for value in &payload.keys {
        match value {
            Value::BigInt(value) => {
                if let Some(existing) = kind {
                    if existing != TypedKeyKind::I64 {
                        return None;
                    }
                } else {
                    kind = Some(TypedKeyKind::I64);
                }
                keys.push(Some(*value));
            }
            Value::Int(value) => {
                if let Some(existing) = kind {
                    if existing != TypedKeyKind::I32 {
                        return None;
                    }
                } else {
                    kind = Some(TypedKeyKind::I32);
                }
                keys.push(Some(i64::from(*value)));
            }
            Value::VertexId(value) => {
                if let Some(existing) = kind {
                    if existing != TypedKeyKind::I64 {
                        return None;
                    }
                } else {
                    kind = Some(TypedKeyKind::I64);
                }
                keys.push(value.as_int64());
            }
            Value::Null(_) => keys.push(None),
            _ => return None,
        }
    }
    Some((keys, kind.unwrap_or(TypedKeyKind::I64)))
}

pub(super) fn next(
    memory_tracker: &mut MemoryTracker,
    state: &mut LocalTopKDistinctState,
    ctx: &BlockingContext<'_>,
    input: &mut crate::executor::streaming::executor::StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    if state.emitted_offset < state.batch.num_rows() {
        return Ok(Some(emit_batch_slice(
            &state.batch,
            &mut state.emitted_offset,
            ctx,
        )));
    }
    if state.emitted_offset > 0 {
        return Ok(None);
    }

    while let Some(mut chunk) = input.advance()? {
        if let Some(rt) = ctx.runtime.as_ref() {
            rt.ensure_not_cancelled()?;
        }
        if let Some(payload) = chunk.take_packed_expand() {
            let typed_keys: Option<(Vec<Option<i64>>, TypedKeyKind)> =
                if payload.key_name == state.key_name && state.mode != Mode::PassThrough {
                    packed_typed_keys(&payload)
                } else {
                    None
                };
            if let Some((keys, kind)) = typed_keys {
                state.mode = Mode::Typed;
                state.check_key_kind(kind)?;
                state.accept_typed_keys(keys, memory_tracker)?;
                if state.col_names.is_empty() {
                    state.col_names = chunk.col_names();
                }
                continue;
            }
            let width = chunk.get_layout().len();
            let slot = chunk
                .get_layout()
                .slot_id(&payload.key_name)
                .unwrap_or(width.saturating_sub(1));
            let null = Value::Null(NullType::Null);
            let mut rows = Vec::with_capacity(payload.keys.len());
            for key in payload.keys {
                let mut row = vec![null.clone(); width];
                if slot < width {
                    row[slot] = key;
                }
                rows.push(row);
            }
            chunk.rows = rows;
            chunk.typed_columns = None;
            chunk.selection = None;
        }
        if state.col_names.is_empty() {
            state.col_names = chunk.col_names();
        }
        let keys = LocalTopKDistinctState::typed_keys(&mut chunk, &state.key_name);
        if state.mode == Mode::Undecided {
            state.mode = if keys.is_some() {
                Mode::Typed
            } else {
                Mode::PassThrough
            };
        }

        match state.mode {
            Mode::Typed => {
                let (keys, kind) = keys.ok_or_else(|| {
                    QueryError::execution(format!(
                        "LocalTopKDistinct typed key '{}' changed after the first chunk",
                        state.key_name
                    ))
                })?;
                state.check_key_kind(kind)?;
                state.accept_typed_keys(keys, memory_tracker)?;
            }
            Mode::PassThrough => {
                let slot = chunk
                    .get_layout()
                    .slot_id(&state.key_name)
                    .unwrap_or_else(|| chunk.get_layout().len().saturating_sub(1));
                chunk.materialize_typed_rows();
                for row in chunk.visible_rows() {
                    let value = row
                        .get(slot)
                        .cloned()
                        .unwrap_or(Value::Null(linkrs_core::value::NullType::Null));
                    memory_tracker.try_reserve(32)?;
                    state.batch.append_row(vec![value]);
                }
            }
            Mode::Undecided => unreachable!("mode is decided for every input chunk"),
        }
    }

    if state.mode == Mode::Typed {
        state.emit_typed_batch();
    }
    if !state.col_names.is_empty() {
        state
            .batch
            .set_schema_names(Arc::from(state.col_names.clone().into_boxed_slice()));
    }
    state.emitted_offset = 0;
    if state.batch.is_empty() {
        return Ok(None);
    }
    Ok(Some(emit_batch_slice(
        &state.batch,
        &mut state.emitted_offset,
        ctx,
    )))
}

pub(super) fn close(state: &mut Option<LocalTopKDistinctState>) {
    *state = None;
}

/// Partition-local TopK that keeps complete rows.
///
/// Used after a partial aggregate when the global sort key is the group key.
/// The aggregate already made keys unique per partition, so keeping the best
/// k rows by that key is exact and leaves the final aggregate authoritative.
#[derive(Debug)]
pub struct LocalTopKRowsState {
    limit: usize,
    direction: SortDirection,
    key_name: String,
    key_slot: Option<usize>,
    rows: Vec<Vec<Value>>,
    batch: MaterializedBatch,
    emitted_offset: usize,
}

impl LocalTopKRowsState {
    pub fn new(limit: u32, direction: SortDirection, key_name: String) -> Self {
        Self {
            limit: limit as usize,
            direction,
            key_name,
            key_slot: None,
            rows: Vec::new(),
            batch: MaterializedBatch::new(0, 0),
            emitted_offset: 0,
        }
    }

    fn better(&self, candidate: &Value, current: &Value) -> bool {
        match self.direction {
            SortDirection::Ascending => compare_values(candidate, current) == Ordering::Less,
            SortDirection::Descending => compare_values(candidate, current) == Ordering::Greater,
        }
    }

    fn accept(
        &mut self,
        row: &[Value],
        memory_tracker: &mut MemoryTracker,
    ) -> Result<(), QueryError> {
        if self.limit == 0 {
            return Ok(());
        }
        let Some(slot) = self.key_slot else {
            return Err(QueryError::execution(
                "LocalTopKRows accepted a row before its key slot was resolved".to_string(),
            ));
        };
        let Some(key) = row.get(slot).cloned() else {
            return Err(QueryError::execution(
                "LocalTopKRows row is missing its key".to_string(),
            ));
        };
        if self
            .rows
            .iter()
            .any(|existing| compare_values(&existing[slot], &key) == Ordering::Equal)
        {
            return Ok(());
        }
        if self.rows.len() < self.limit {
            memory_tracker.try_reserve_row(&row.to_vec())?;
            self.rows.push(row.to_vec());
            return Ok(());
        }
        let mut worst = 0usize;
        for index in 1..self.rows.len() {
            let candidate = &self.rows[index][slot];
            let current = &self.rows[worst][slot];
            let replace = match self.direction {
                SortDirection::Ascending => compare_values(candidate, current) == Ordering::Greater,
                SortDirection::Descending => compare_values(candidate, current) == Ordering::Less,
            };
            if replace {
                worst = index;
            }
        }
        if !self.better(&key, &self.rows[worst][slot]) {
            return Ok(());
        }
        memory_tracker.try_reserve_row(&row.to_vec())?;
        self.rows[worst] = row.to_vec();
        Ok(())
    }

    fn emit(&mut self) {
        let Some(slot) = self.key_slot else {
            self.batch.clear();
            self.emitted_offset = 0;
            return;
        };
        let direction = self.direction;
        self.rows.sort_by(|left, right| {
            let ordering = compare_values(&left[slot], &right[slot]);
            match direction {
                SortDirection::Ascending => ordering,
                SortDirection::Descending => ordering.reverse(),
            }
        });
        self.batch.clear();
        for row in &self.rows {
            self.batch.append_row(row.clone());
        }
        self.emitted_offset = 0;
    }
}

pub(super) fn next_rows(
    state: &mut LocalTopKRowsState,
    memory_tracker: &mut MemoryTracker,
    ctx: &BlockingContext<'_>,
    input: &mut StreamingExecutor,
) -> Result<Option<DataChunk>, QueryError> {
    if state.emitted_offset < state.batch.num_rows() {
        return Ok(Some(emit_batch_slice(
            &state.batch,
            &mut state.emitted_offset,
            ctx,
        )));
    }
    if state.emitted_offset > 0 {
        return Ok(None);
    }
    while let Some(mut chunk) = input.advance()? {
        if let Some(rt) = ctx.runtime.as_ref() {
            rt.ensure_not_cancelled()?;
        }
        if state.key_slot.is_none() {
            state.key_slot = chunk.get_layout().slot_id(&state.key_name);
            if state.key_slot.is_none() {
                return Err(QueryError::execution(format!(
                    "LocalTopKRows key '{}' is not in the input layout",
                    state.key_name
                )));
            }
        }
        chunk.normalize_for_opaque("LocalTopKRows");
        chunk.materialize_typed_rows();
        for index in chunk.visible_indices() {
            state.accept(&chunk.rows[index], memory_tracker)?;
        }
    }
    state.emit();
    if state.batch.is_empty() {
        return Ok(None);
    }
    Ok(Some(emit_batch_slice(
        &state.batch,
        &mut state.emitted_offset,
        ctx,
    )))
}

pub(super) fn close_rows(state: &mut Option<LocalTopKRowsState>) {
    *state = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascending_keeps_smallest_unique_keys() {
        let mut state = LocalTopKDistinctState::new(3, SortDirection::Ascending, "k".into());
        for key in [5, 1, 5, 9, 2, 7] {
            let _ = state.insert_key(key);
        }
        let mut keys: Vec<_> = state.heap.into_vec();
        keys.sort_unstable();
        assert_eq!(keys, vec![1, 2, 5]);
    }

    #[test]
    fn descending_keeps_largest_unique_keys() {
        let mut state = LocalTopKDistinctState::new(2, SortDirection::Descending, "k".into());
        for key in [5, 1, 9, 9, 7] {
            let _ = state.insert_key(key);
        }
        let mut keys: Vec<_> = state.reversed_heap.iter().map(|Reverse(k)| *k).collect();
        keys.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(keys, vec![9, 7]);
    }

    #[test]
    fn zero_limit_keeps_no_keys() {
        let mut state = LocalTopKDistinctState::new(0, SortDirection::Ascending, "k".into());
        assert!(!state.insert_key(1));
        assert!(state.heap.is_empty());
        assert!(state.seen_keys.is_empty());
    }

    #[test]
    fn limit_larger_than_input_keeps_every_unique_key() {
        let mut state = LocalTopKDistinctState::new(10, SortDirection::Ascending, "k".into());
        for key in [5, 1, 5, 9, 2] {
            let _ = state.insert_key(key);
        }
        let mut keys: Vec<_> = state.heap.clone().into_vec();
        keys.sort_unstable();
        assert_eq!(keys, vec![1, 2, 5, 9]);
    }

    #[test]
    fn typed_keys_gather_rowless_and_selected_values() {
        use crate::executor::streaming::slot::SlotLayout;

        let layout = Arc::new(SlotLayout::from_names(&["k".to_string()]));
        let mut rowless = DataChunk::new_with_layout(Vec::new(), Arc::clone(&layout));
        rowless.typed_columns = Some(vec![TypedColumn::I64(vec![5, 1, 5, 9])]);
        assert_eq!(
            LocalTopKDistinctState::typed_keys(&mut rowless, "k"),
            Some((vec![Some(5), Some(1), Some(5), Some(9)], TypedKeyKind::I64))
        );

        let mut selected = DataChunk::new_with_layout(
            vec![
                vec![Value::BigInt(5)],
                vec![Value::BigInt(1)],
                vec![Value::BigInt(9)],
            ],
            layout,
        )
        .with_selection(vec![0, 2]);
        selected.typed_columns = Some(vec![TypedColumn::I64(vec![5, 1, 9])]);
        assert_eq!(
            LocalTopKDistinctState::typed_keys(&mut selected, "k"),
            Some((vec![Some(5), Some(9)], TypedKeyKind::I64))
        );
    }

    #[test]
    fn typed_keys_read_nullable_i64_validity() {
        use crate::executor::streaming::slot::SlotLayout;

        let layout = Arc::new(SlotLayout::from_names(&["k".to_string()]));
        let mut chunk = DataChunk::new_with_layout(Vec::new(), Arc::clone(&layout));
        chunk.typed_columns = Some(vec![TypedColumn::NullableI64(vec![5, 1, 9], vec![0b101])]);
        assert_eq!(
            LocalTopKDistinctState::typed_keys(&mut chunk, "k"),
            Some((vec![Some(5), None, Some(9)], TypedKeyKind::I64))
        );
    }

    #[test]
    fn typed_keys_widen_i32_values() {
        use crate::executor::streaming::slot::SlotLayout;

        let layout = Arc::new(SlotLayout::from_names(&["k".to_string()]));
        let mut chunk = DataChunk::new_with_layout(Vec::new(), Arc::clone(&layout));
        chunk.typed_columns = Some(vec![TypedColumn::I32(vec![5, 1, 9])]);
        assert_eq!(
            LocalTopKDistinctState::typed_keys(&mut chunk, "k"),
            Some((vec![Some(5), Some(1), Some(9)], TypedKeyKind::I32))
        );

        let mut nullable = DataChunk::new_with_layout(Vec::new(), Arc::clone(&layout));
        nullable.typed_columns = Some(vec![TypedColumn::NullableI32(vec![5, 1, 9], vec![0b101])]);
        assert_eq!(
            LocalTopKDistinctState::typed_keys(&mut nullable, "k"),
            Some((vec![Some(5), None, Some(9)], TypedKeyKind::I32))
        );
    }

    #[test]
    fn i32_emission_preserves_int_type() {
        use crate::executor::base::MemoryBudget;

        let mut tracker = MemoryTracker::new(MemoryBudget::default_budget());
        let mut state = LocalTopKDistinctState::new(2, SortDirection::Ascending, "k".into());
        state
            .check_key_kind(TypedKeyKind::I32)
            .expect("set i32 kind");
        state
            .accept_typed_keys(vec![Some(5), Some(1), Some(9)], &mut tracker)
            .expect("accept i32 keys");
        state.emit_typed_batch();
        let rows: Vec<Vec<Value>> = state.batch.rows().collect();
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(5)]]);
    }

    #[test]
    fn mixed_key_kind_change_is_rejected() {
        let mut state = LocalTopKDistinctState::new(2, SortDirection::Ascending, "k".into());
        state.check_key_kind(TypedKeyKind::I64).expect("first kind");
        assert!(state.check_key_kind(TypedKeyKind::I32).is_err());
    }

    #[test]
    fn packed_keys_accept_int_and_reject_mixed() {
        use crate::executor::streaming::chunk::PackedExpandPayload;

        let int_payload = PackedExpandPayload {
            key_name: "k".to_string(),
            keys: vec![Value::Int(3), Value::Int(1), Value::Null(NullType::Null)],
            weights: Vec::new(),
        };
        assert_eq!(
            packed_typed_keys(&int_payload),
            Some((vec![Some(3), Some(1), None], TypedKeyKind::I32))
        );

        let mixed_payload = PackedExpandPayload {
            key_name: "k".to_string(),
            keys: vec![Value::Int(1), Value::BigInt(2)],
            weights: Vec::new(),
        };
        assert_eq!(packed_typed_keys(&mixed_payload), None);
    }

    #[test]
    fn nullable_keys_follow_global_null_placement() {
        use crate::executor::base::MemoryBudget;

        let mut tracker = MemoryTracker::new(MemoryBudget::default_budget());
        let mut ascending = LocalTopKDistinctState::new(3, SortDirection::Ascending, "k".into());
        ascending
            .accept_typed_keys(vec![Some(5), None, Some(1), Some(9)], &mut tracker)
            .expect("accept nullable keys");
        ascending.emit_typed_batch();
        let rows: Vec<Vec<Value>> = ascending.batch.rows().collect();
        assert_eq!(
            rows,
            vec![
                vec![Value::BigInt(1)],
                vec![Value::BigInt(5)],
                vec![Value::BigInt(9)],
            ]
        );

        let mut ascending_with_room =
            LocalTopKDistinctState::new(3, SortDirection::Ascending, "k".into());
        ascending_with_room
            .accept_typed_keys(vec![Some(5), None, Some(1), Some(5)], &mut tracker)
            .expect("accept nullable keys");
        ascending_with_room.emit_typed_batch();
        let rows: Vec<Vec<Value>> = ascending_with_room.batch.rows().collect();
        assert_eq!(
            rows,
            vec![
                vec![Value::BigInt(1)],
                vec![Value::BigInt(5)],
                vec![Value::Null(NullType::Null)],
            ]
        );

        let mut descending = LocalTopKDistinctState::new(3, SortDirection::Descending, "k".into());
        descending
            .accept_typed_keys(vec![Some(5), None, Some(9), Some(7)], &mut tracker)
            .expect("accept nullable keys");
        descending.emit_typed_batch();
        let rows: Vec<Vec<Value>> = descending.batch.rows().collect();
        assert_eq!(
            rows,
            vec![
                vec![Value::Null(NullType::Null)],
                vec![Value::BigInt(9)],
                vec![Value::BigInt(7)],
            ]
        );
    }

    #[test]
    fn boundary_rejection_keeps_duplicates_and_ties() {
        use crate::executor::base::MemoryBudget;
        let mut tracker = MemoryTracker::new(MemoryBudget::default_budget());
        let mut state = LocalTopKDistinctState::new(2, SortDirection::Ascending, "k".into());
        state
            .accept_typed_keys(
                vec![Some(5), Some(1), Some(5), Some(1), Some(9)],
                &mut tracker,
            )
            .expect("accept keys beyond the boundary");
        state.emit_typed_batch();
        let rows: Vec<Vec<Value>> = state.batch.rows().collect();
        assert_eq!(rows, vec![vec![Value::BigInt(1)], vec![Value::BigInt(5)]]);
    }

    #[test]
    fn pass_through_preserves_null_and_non_i64_values() {
        use crate::executor::base::MemoryBudget;
        use crate::executor::streaming::executor::StreamingExecutor;
        use crate::executor::streaming::operators::source_operator::{
            OperatorConfig, SourceOperator, SourceOperatorKind,
        };
        use crate::executor::streaming::slot::SlotLayout;
        use crate::executor::streaming::OperatorBase;
        use linkrs_core::value::NullType;

        let layout = Arc::new(SlotLayout::from_names(&["k".to_string()]));
        let input_rows = vec![
            vec![Value::BigInt(5)],
            vec![Value::Null(NullType::Null)],
            vec![Value::string("abc")],
            vec![Value::BigInt(5)],
        ];
        let mut source = StreamingExecutor::Source(
            OperatorBase::new(0),
            SourceOperator::new(
                SourceOperatorKind::ScanVertices {
                    buffer: input_rows.clone(),
                    current_index: 0,
                    col_names: vec!["k".to_string()],
                },
                Arc::clone(&layout),
            ),
        );
        source.open().expect("open source");

        let runtime = None;
        let config = OperatorConfig::default();
        let ctx = BlockingContext {
            runtime: &runtime,
            output_layout: &layout,
            config: &config,
        };
        let mut tracker = MemoryTracker::new(MemoryBudget::default_budget());
        let mut state = LocalTopKDistinctState::new(2, SortDirection::Ascending, "k".into());
        let emitted = next(&mut tracker, &mut state, &ctx, &mut source)
            .expect("pass through")
            .expect("emitted chunk");
        let actual: Vec<_> = emitted.visible_rows().cloned().collect();
        assert_eq!(actual, input_rows);
        assert_eq!(state.mode, Mode::PassThrough);
    }
}
