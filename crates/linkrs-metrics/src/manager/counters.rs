//! Primitive counter store: global, per-space and per-index read/write.
//!
//! The global set is a fixed-size array indexed by `MetricType as usize`:
//! every metric is a compile-time constant, so the store pre-registers all
//! slots and every update is a single relaxed `fetch_add`/`store` with no lock,
//! no hash lookup and no reference counting on the hot path.
//!
//! Space and index dimensions stay sparse (`DashMap`) because their keys are
//! runtime data; each leaf is a plain atomic counter.

use dashmap::DashMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::core::StatsManager;
use super::metric_type::MetricType;

/// Leaf counter of the sparse space/index dimensions.
pub(crate) type ScopedCounter = Arc<AtomicU64>;

/// One space's or index's metric set.
pub(crate) type SpaceMetrics = Arc<DashMap<MetricType, ScopedCounter>>;

/// Fixed-size lock-free store for the global metric set.
#[derive(Debug)]
pub(crate) struct CounterStore {
    slots: Box<[AtomicU64]>,
}

impl CounterStore {
    pub(crate) fn new() -> Self {
        let slots: Vec<AtomicU64> = MetricType::ALL
            .iter()
            .map(|_| AtomicU64::new(0))
            .collect();
        Self {
            slots: slots.into_boxed_slice(),
        }
    }

    #[inline]
    fn slot(&self, metric_type: MetricType) -> &AtomicU64 {
        &self.slots[metric_type as usize]
    }

    #[inline]
    pub(crate) fn add(&self, metric_type: MetricType, amount: u64) {
        self.slot(metric_type).fetch_add(amount, Ordering::Relaxed);
    }

    /// Saturating decrement: gauges that count in-flight work never go below 0.
    #[inline]
    pub(crate) fn dec(&self, metric_type: MetricType) {
        let _ = self.slot(metric_type).fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_sub(1)),
        );
    }

    #[inline]
    pub(crate) fn set(&self, metric_type: MetricType, value: u64) {
        self.slot(metric_type).store(value, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn get(&self, metric_type: MetricType) -> u64 {
        self.slot(metric_type).load(Ordering::Relaxed)
    }

    pub(crate) fn reset(&self) {
        for slot in self.slots.iter() {
            slot.store(0, Ordering::Relaxed);
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<(MetricType, u64)> {
        MetricType::ALL
            .iter()
            .map(|metric_type| (*metric_type, self.get(*metric_type)))
            .collect()
    }
}

fn scoped_add(map: &SpaceMetrics, metric_type: MetricType, amount: u64) {
    let counter = map
        .entry(metric_type)
        .or_insert_with(|| Arc::new(AtomicU64::new(0)))
        .clone();
    counter.fetch_add(amount, Ordering::Relaxed);
}

fn scoped_set(map: &SpaceMetrics, metric_type: MetricType, value: u64) {
    let counter = map
        .entry(metric_type)
        .or_insert_with(|| Arc::new(AtomicU64::new(0)))
        .clone();
    counter.store(value, Ordering::Relaxed);
}

fn scoped_dec(map: &SpaceMetrics, metric_type: MetricType) {
    if let Some(counter) = map.get(&metric_type) {
        let _ = counter.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_sub(1)),
        );
    }
}

fn scoped_get(map: &SpaceMetrics, metric_type: MetricType) -> Option<u64> {
    map.get(&metric_type)
        .map(|counter| counter.load(Ordering::Relaxed))
}

impl StatsManager {
    /// One predictable branch guards every write, so `monitoring.enabled =
    /// false` costs a load and a jump instead of a full record.
    #[inline]
    fn recording_enabled(&self) -> bool {
        self.monitoring_enabled
    }

    pub fn add_value(&self, metric_type: MetricType) {
        if !self.recording_enabled() {
            return;
        }
        self.counters.add(metric_type, 1);
    }

    pub fn add_value_with_amount(&self, metric_type: MetricType, amount: u64) {
        if !self.recording_enabled() {
            return;
        }
        self.counters.add(metric_type, amount);
    }

    pub fn dec_value(&self, metric_type: MetricType) {
        if !self.recording_enabled() {
            return;
        }
        self.counters.dec(metric_type);
    }

    pub fn set_value(&self, metric_type: MetricType, value: u64) {
        if !self.recording_enabled() {
            return;
        }
        self.counters.set(metric_type, value);
    }

    pub fn add_space_metric(&self, space_name: &str, metric_type: MetricType) {
        self.add_space_metric_with_amount(space_name, metric_type, 1);
    }

    pub fn add_space_metric_with_amount(
        &self,
        space_name: &str,
        metric_type: MetricType,
        amount: u64,
    ) {
        if !self.recording_enabled() {
            return;
        }
        let Some(map) = self.space_map(space_name) else {
            return;
        };
        scoped_add(&map, metric_type, amount);
    }

    pub fn set_space_metric_with_amount(
        &self,
        space_name: &str,
        metric_type: MetricType,
        amount: u64,
    ) {
        if !self.recording_enabled() {
            return;
        }
        let Some(map) = self.space_map(space_name) else {
            return;
        };
        scoped_set(&map, metric_type, amount);
    }

    pub fn add_index_metric(&self, index_name: &str, metric_type: MetricType) {
        self.add_index_metric_with_amount(index_name, metric_type, 1);
    }

    pub fn add_index_metric_with_amount(
        &self,
        index_name: &str,
        metric_type: MetricType,
        amount: u64,
    ) {
        if !self.recording_enabled() {
            return;
        }
        let Some(map) = self.index_map(index_name) else {
            return;
        };
        scoped_add(&map, metric_type, amount);
    }

    pub fn dec_space_metric(&self, space_name: &str, metric_type: MetricType) {
        if !self.recording_enabled() {
            return;
        }
        if let Some(map) = self.space_metrics.get(space_name) {
            scoped_dec(&map, metric_type);
        }
    }

    pub fn get_value(&self, metric_type: MetricType) -> Option<u64> {
        Some(self.counters.get(metric_type))
    }

    pub fn get_space_value(&self, space_name: &str, metric_type: MetricType) -> Option<u64> {
        self.space_metrics
            .get(space_name)
            .and_then(|map| scoped_get(&map, metric_type))
    }

    pub fn get_index_value(&self, index_name: &str, metric_type: MetricType) -> Option<u64> {
        self.index_metrics
            .get(index_name)
            .and_then(|map| scoped_get(&map, metric_type))
    }

    pub fn get_all_index_metrics(&self, index_name: &str) -> Option<HashMap<MetricType, u64>> {
        self.index_metrics.get(index_name).map(|map| {
            map.iter()
                .map(|entry| (*entry.key(), entry.value().load(Ordering::Relaxed)))
                .collect()
        })
    }

    /// Snapshot of every registered global metric, in registry order.
    pub fn get_all_metrics(&self) -> HashMap<MetricType, u64> {
        self.counters.snapshot().into_iter().collect()
    }

    pub fn get_all_space_metrics(&self, space_name: &str) -> Option<HashMap<MetricType, u64>> {
        self.space_metrics.get(space_name).map(|map| {
            map.iter()
                .map(|entry| (*entry.key(), entry.value().load(Ordering::Relaxed)))
                .collect()
        })
    }

    /// Every space-scoped metric set, keyed by space key.
    pub fn all_space_metrics(&self) -> HashMap<String, HashMap<MetricType, u64>> {
        self.space_metrics
            .iter()
            .map(|entry| {
                let metrics = entry
                    .value()
                    .iter()
                    .map(|metric| (*metric.key(), metric.value().load(Ordering::Relaxed)))
                    .collect();
                (entry.key().clone(), metrics)
            })
            .collect()
    }

    /// Every index-scoped metric set, keyed by index key.
    pub fn all_index_metrics(&self) -> HashMap<String, HashMap<MetricType, u64>> {
        self.index_metrics
            .iter()
            .map(|entry| {
                let metrics = entry
                    .value()
                    .iter()
                    .map(|metric| (*metric.key(), metric.value().load(Ordering::Relaxed)))
                    .collect();
                (entry.key().clone(), metrics)
            })
            .collect()
    }

    pub fn reset_metric(&self, metric_type: MetricType) {
        self.counters.set(metric_type, 0);
    }

    pub fn reset_all_metrics(&self) {
        self.counters.reset();
    }

    /// Drop every space- and index-scoped counter set.
    pub fn reset_all_scoped_metrics(&self) {
        self.space_metrics.clear();
        self.index_metrics.clear();
    }

    pub fn reset_space_metrics(&self, space_name: &str) {
        if let Some(map) = self.space_metrics.get(space_name) {
            for counter in map.iter() {
                counter.value().store(0, Ordering::Relaxed);
            }
        }
    }

    /// Resolve the counter set of one space, creating it while under the
    /// tracked limit. Scopes past the limit are refused and counted, so an
    /// unbounded key space (per-tenant names, per-index keys) cannot turn the
    /// scrape payload into the dominant memory consumer.
    fn space_map(&self, space_name: &str) -> Option<SpaceMetrics> {
        if let Some(map) = self.space_metrics.get(space_name) {
            return Some(map.clone());
        }
        if self.space_metrics.len() >= self.space_limit.load(Ordering::Relaxed) {
            self.counters.add(MetricType::CardinalityDropped, 1);
            return None;
        }
        Some(
            self.space_metrics
                .entry(space_name.to_string())
                .or_insert_with(|| Arc::new(DashMap::new()))
                .clone(),
        )
    }

    fn index_map(&self, index_name: &str) -> Option<SpaceMetrics> {
        if let Some(map) = self.index_metrics.get(index_name) {
            return Some(map.clone());
        }
        if self.index_metrics.len() >= self.index_limit.load(Ordering::Relaxed) {
            self.counters.add(MetricType::CardinalityDropped, 1);
            return None;
        }
        Some(
            self.index_metrics
                .entry(index_name.to_string())
                .or_insert_with(|| Arc::new(DashMap::new()))
                .clone(),
        )
    }

    /// Change the tracked-scope limits. Existing scopes are never dropped:
    /// lowering a limit only stops new ones from being created.
    pub fn set_scope_limits(&self, spaces: usize, indexes: usize) {
        self.space_limit
            .store(spaces.max(1), Ordering::Relaxed);
        self.index_limit
            .store(indexes.max(1), Ordering::Relaxed);
    }

    pub fn scope_limits(&self) -> (usize, usize) {
        (
            self.space_limit.load(Ordering::Relaxed),
            self.index_limit.load(Ordering::Relaxed),
        )
    }
}
