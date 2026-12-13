//! Facade owner: state layout, construction and scoping keys.
//!
//! Holds every backing store but implements no recording policy itself.
//! Counter primitives live in `counters`, query observability in `profiles`
//! and `query_metrics`, error and pattern delegation in `errors` and
//! `aggregated`, and per-subsystem recorders in their own files.

use dashmap::DashMap;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::aggregated_stats::AggregatedStatsManager;
use crate::error_stats::ErrorStatsManager;
use crate::latency_histogram::LatencyHistogram;
use crate::profile::QueryProfile;
use crate::slow_query_logger::{SlowQueryConfig, SlowQueryLogger};

use super::counters::{CounterStore, SpaceMetrics};
use super::metric_type::MetricType;

/// Default number of distinct spaces tracked with per-space counters.
pub const DEFAULT_SPACE_LIMIT: usize = 512;

/// Default number of distinct index keys tracked with per-index counters.
pub const DEFAULT_INDEX_LIMIT: usize = 4096;

/// Per-second query bucket for the fixed-length ring.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TimeseriesBucket {
    pub second: u64,
    pub queries: u64,
    pub total_latency_us: u64,
    pub errors: u64,
}

impl TimeseriesBucket {
    pub fn avg_latency_ms(&self) -> f64 {
        if self.queries == 0 {
            0.0
        } else {
            self.total_latency_us as f64 / self.queries as f64 / 1000.0
        }
    }
}

/// Resource sample point recorded by the server layer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ResourceSample {
    pub second: u64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub cpu_usage_percent: f64,
}

/// Statement classes a query profile can be attributed to.
///
/// The labels are the ones `crate::aggregated_stats::statement_type_of`
/// extracts, so a per-statement latency series and a per-type query counter
/// always agree on the taxonomy.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatementType {
    Match,
    Create,
    Merge,
    Delete,
    Update,
    Insert,
    Go,
    Fetch,
    Lookup,
    Show,
    Find,
    Other,
}

impl StatementType {
    /// Number of statement classes, and therefore the number of per-statement
    /// latency histograms the manager keeps.
    pub const COUNT: usize = 12;

    /// Every class, in registry order.
    pub const ALL: [StatementType; Self::COUNT] = [
        StatementType::Match,
        StatementType::Create,
        StatementType::Merge,
        StatementType::Delete,
        StatementType::Update,
        StatementType::Insert,
        StatementType::Go,
        StatementType::Fetch,
        StatementType::Lookup,
        StatementType::Show,
        StatementType::Find,
        StatementType::Other,
    ];

    /// Label used in `statement_type` and in persistence keys.
    pub fn as_label(self) -> &'static str {
        match self {
            StatementType::Match => "match",
            StatementType::Create => "create",
            StatementType::Merge => "merge",
            StatementType::Delete => "delete",
            StatementType::Update => "update",
            StatementType::Insert => "insert",
            StatementType::Go => "go",
            StatementType::Fetch => "fetch",
            StatementType::Lookup => "lookup",
            StatementType::Show => "show",
            StatementType::Find => "find",
            StatementType::Other => "other",
        }
    }

    /// Classify a normalized type label. Unknown labels fall back to `Other`
    /// instead of dropping the sample.
    pub fn from_label(label: &str) -> Self {
        match label {
            "MATCH" | "match" => StatementType::Match,
            "CREATE" | "create" => StatementType::Create,
            "MERGE" | "merge" => StatementType::Merge,
            "DELETE" | "delete" => StatementType::Delete,
            "UPDATE" | "update" => StatementType::Update,
            "INSERT" | "insert" => StatementType::Insert,
            "GO" | "go" => StatementType::Go,
            "FETCH" | "fetch" => StatementType::Fetch,
            "LOOKUP" | "lookup" => StatementType::Lookup,
            "SHOW" | "show" => StatementType::Show,
            "FIND" | "find" => StatementType::Find,
            _ => StatementType::Other,
        }
    }

    /// Slot index of this class.
    pub fn index(self) -> usize {
        self as usize
    }
}

fn unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Ring of recent query portraits plus its `trace_id` index.
#[derive(Debug)]
pub struct PortraitRing {
    profiles: VecDeque<Arc<QueryProfile>>,
    index: HashMap<String, Arc<QueryProfile>>,
}

impl Default for PortraitRing {
    fn default() -> Self {
        Self {
            profiles: VecDeque::with_capacity(1024),
            index: HashMap::with_capacity(1024),
        }
    }
}

impl PortraitRing {
    /// Append one portrait, evicting from the front when the ring is full.
    ///
    /// Returns the number of portraits dropped, so the caller can bump the
    /// drop counter after releasing the lock instead of inside it.
    pub fn push(&mut self, profile: Arc<QueryProfile>, capacity: usize) -> u64 {
        let capacity = capacity.max(1);
        let mut evicted = 0u64;
        while self.profiles.len() >= capacity {
            match self.profiles.pop_front() {
                Some(old) => {
                    self.index.remove(&old.trace_id);
                    evicted += 1;
                }
                None => break,
            }
        }
        self.index.insert(profile.trace_id.clone(), profile.clone());
        self.profiles.push_back(profile);
        evicted
    }

    /// One portrait by `trace_id`, resolved through the index.
    pub fn get(&self, trace_id: &str) -> Option<Arc<QueryProfile>> {
        self.index.get(trace_id).cloned()
    }

    /// Portraits oldest first.
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, Arc<QueryProfile>> {
        self.profiles.iter()
    }

    /// Number of retained portraits.
    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    /// Whether the ring holds no portrait.
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// Drop every portrait and index entry.
    pub fn clear(&mut self) {
        self.profiles.clear();
        self.index.clear();
    }
}

/// Statistics Manager
///
/// Unified management of query metrics, query profiling and error statistics.
#[derive(Debug)]
pub struct StatsManager {
    pub(crate) counters: CounterStore,
    pub(crate) space_metrics: Arc<DashMap<String, SpaceMetrics>>,
    pub(crate) index_metrics: Arc<DashMap<String, SpaceMetrics>>,
    /// Recent portraits plus the `trace_id` index, behind one lock.
    ///
    /// Keeping both containers in one guard removes a second write lock from
    /// the per-query path and makes the index impossible to desynchronize from
    /// the ring: eviction is the only place that removes an entry, and it
    /// removes both halves together.
    pub(crate) portraits: Arc<RwLock<PortraitRing>>,
    pub(crate) query_latency_histogram: Arc<LatencyHistogram>,
    pub(crate) search_latency_histogram: Arc<LatencyHistogram>,
    /// WAL fsync latency, recorded by the storage layer before the commit
    /// returns so stalls show up as a distribution, not only as a counter.
    pub(crate) wal_fsync_histogram: Arc<LatencyHistogram>,
    /// Transaction commit latency, from the first statement to durable commit.
    pub(crate) txn_commit_histogram: Arc<LatencyHistogram>,
    /// Time spent waiting for a lock or a snapshot before the statement runs.
    pub(crate) lock_wait_histogram: Arc<LatencyHistogram>,
    /// Storage read latency, so the mean is not the only shape available.
    pub(crate) storage_read_histogram: Arc<LatencyHistogram>,
    /// Storage write latency.
    pub(crate) storage_write_histogram: Arc<LatencyHistogram>,
    /// Checkpoint wall clock, from the trigger to the last flushed page.
    pub(crate) checkpoint_histogram: Arc<LatencyHistogram>,
    /// Query latency split by statement class, indexed by
    /// [`StatementType::index`]. A single global curve cannot answer whether
    /// writes or traversals got slower.
    pub(crate) query_latency_by_statement: Arc<[LatencyHistogram; StatementType::COUNT]>,
    /// Unix seconds when this manager was created, exported as
    /// `process_start_time_seconds` so scrapers can see restart boundaries.
    pub(crate) started_at_secs: u64,
    /// Upper bounds for the sparse space/index dimensions. Reaching a bound
    /// drops new scopes and counts them instead of growing without limit.
    pub(crate) space_limit: Arc<AtomicUsize>,
    pub(crate) index_limit: Arc<AtomicUsize>,
    pub(crate) monitoring_enabled: bool,
    pub(crate) profile_cache_size: usize,
    pub(crate) slow_query_threshold_us: u64,
    pub(crate) error_stats: ErrorStatsManager,
    pub(crate) slow_query_logger: Option<Arc<SlowQueryLogger>>,
    pub(crate) aggregated_stats: AggregatedStatsManager,
    pub(crate) timeseries: Arc<RwLock<VecDeque<TimeseriesBucket>>>,
    pub(crate) resource_series: Arc<RwLock<VecDeque<ResourceSample>>>,
    pub(crate) timeseries_capacity: Arc<AtomicUsize>,
}

impl StatsManager {
    /// Single key rule: `space_{id}` for numeric spaces, `space_name:{name}`
    /// for named collections, `target:{name}` for sync targets,
    /// `rebuild:{target}:{phase}` for rebuild phases, and
    /// `space_{id}.{index}` for per-space indexes. Distinct prefixes keep
    /// same-named entities in different subsystems from polluting each other
    /// while identical spaces share one key.
    pub fn space_key(space_id: u64) -> String {
        format!("space_{}", space_id)
    }

    pub fn space_key_for_name(name: &str) -> String {
        format!("space_name:{name}")
    }

    pub fn target_key(target: &str) -> String {
        format!("target:{target}")
    }

    pub fn rebuild_key(target: &str, phase: &str) -> String {
        format!("rebuild:{target}:{phase}")
    }

    pub fn index_key(space_id: u64, index_name: &str) -> String {
        format!("space_{}.{}", space_id, index_name)
    }

    pub fn unknown_index_key(index_name: &str) -> String {
        format!("unknown.{}", index_name)
    }

    pub fn new() -> Self {
        Self {
            counters: CounterStore::new(),
            space_metrics: Arc::new(DashMap::new()),
            index_metrics: Arc::new(DashMap::new()),
            portraits: Arc::new(RwLock::new(PortraitRing::default())),
            query_latency_histogram: Arc::new(LatencyHistogram::default()),
            search_latency_histogram: Arc::new(LatencyHistogram::default()),
            wal_fsync_histogram: Arc::new(LatencyHistogram::default()),
            txn_commit_histogram: Arc::new(LatencyHistogram::default()),
            lock_wait_histogram: Arc::new(LatencyHistogram::default()),
            storage_read_histogram: Arc::new(LatencyHistogram::default()),
            storage_write_histogram: Arc::new(LatencyHistogram::default()),
            checkpoint_histogram: Arc::new(LatencyHistogram::default()),
            query_latency_by_statement: Arc::new(std::array::from_fn(|_| {
                LatencyHistogram::default()
            })),
            started_at_secs: unix_secs_now(),
            space_limit: Arc::new(AtomicUsize::new(DEFAULT_SPACE_LIMIT)),
            index_limit: Arc::new(AtomicUsize::new(DEFAULT_INDEX_LIMIT)),
            monitoring_enabled: true,
            profile_cache_size: 1000,
            slow_query_threshold_us: 1_000_000,
            error_stats: ErrorStatsManager::new(),
            slow_query_logger: None,
            aggregated_stats: AggregatedStatsManager::new(),
            timeseries: Arc::new(RwLock::new(VecDeque::with_capacity(3600))),
            resource_series: Arc::new(RwLock::new(VecDeque::with_capacity(3600))),
            timeseries_capacity: Arc::new(AtomicUsize::new(3600)),
        }
    }

    pub fn with_config(
        monitoring_enabled: bool,
        profile_cache_size: usize,
        slow_query_threshold_us: u64,
    ) -> Self {
        let mut manager = Self::new();
        manager.monitoring_enabled = monitoring_enabled;
        manager.profile_cache_size = profile_cache_size;
        manager.slow_query_threshold_us = slow_query_threshold_us;
        manager
    }

    /// Create a `StatsManager` that also writes a slow query log file.
    ///
    /// A disabled or unopenable log degrades to "no file logger": the manager
    /// keeps recording in memory and the caller sees a single error instead of
    /// a panic at startup.
    pub fn with_slow_query_logger(
        monitoring_enabled: bool,
        profile_cache_size: usize,
        slow_query_threshold_us: u64,
        slow_query_config: SlowQueryConfig,
    ) -> Self {
        let mut manager = Self::with_config(
            monitoring_enabled,
            profile_cache_size,
            slow_query_threshold_us,
        );
        match SlowQueryLogger::new(slow_query_config) {
            Ok(Some(logger)) => manager.slow_query_logger = Some(Arc::new(logger)),
            Ok(None) => {
                log::info!("Slow query log disabled by configuration");
            }
            Err(error) => {
                log::error!(
                    "Slow query log file unavailable, continuing without it: {}",
                    error
                );
            }
        }
        manager
    }

    pub fn slow_query_threshold_us(&self) -> u64 {
        self.slow_query_threshold_us
    }

    pub fn timeseries_capacity(&self) -> usize {
        self.timeseries_capacity.load(Ordering::Relaxed)
    }

    pub fn set_timeseries_capacity(&self, capacity: usize) {
        let capacity = capacity.clamp(60, 86400);
        self.timeseries_capacity.store(capacity, Ordering::Relaxed);
        let mut series = self.timeseries.write();
        let evicted = series.len().saturating_sub(capacity);
        while series.len() > capacity {
            series.pop_front();
        }
        drop(series);
        let mut resources = self.resource_series.write();
        while resources.len() > capacity {
            resources.pop_front();
        }
        if evicted > 0 {
            self.add_value_with_amount(MetricType::TimeseriesEvicted, evicted as u64);
        }
    }

    /// Set how many buckets per decade the latency histograms keep.
    ///
    /// Higher values give sharper percentiles at a fixed, tiny memory cost
    /// (each bucket is one atomic counter). Every histogram the manager owns is
    /// updated, so a configured resolution never applies to a subset.
    pub fn set_histogram_buckets_per_decade(&self, buckets_per_decade: usize) {
        for (_, histogram) in self.histograms() {
            histogram.set_buckets_per_decade(buckets_per_decade);
        }
    }

    /// Every latency histogram with its persistence key.
    ///
    /// Per-statement histograms use the `statement:<label>` prefix. Keeping one
    /// list means resolution changes, snapshot writes and export all see new
    /// histograms without a second registration point.
    pub fn histograms(&self) -> Vec<(&'static str, &LatencyHistogram)> {
        let mut out = vec![
            ("query_latency", self.query_latency_histogram.as_ref()),
            ("search_latency", self.search_latency_histogram.as_ref()),
            ("wal_fsync", self.wal_fsync_histogram.as_ref()),
            ("txn_commit", self.txn_commit_histogram.as_ref()),
            ("lock_wait", self.lock_wait_histogram.as_ref()),
            ("storage_read", self.storage_read_histogram.as_ref()),
            ("storage_write", self.storage_write_histogram.as_ref()),
            ("checkpoint", self.checkpoint_histogram.as_ref()),
        ];
        out.extend(self.statement_histograms());
        out
    }

    /// Per-statement latency histograms, in [`StatementType`] order.
    pub fn statement_histograms(&self) -> Vec<(&'static str, &LatencyHistogram)> {
        StatementType::ALL
            .iter()
            .map(|statement| {
                let key = match statement {
                    StatementType::Match => "statement:match",
                    StatementType::Create => "statement:create",
                    StatementType::Merge => "statement:merge",
                    StatementType::Delete => "statement:delete",
                    StatementType::Update => "statement:update",
                    StatementType::Insert => "statement:insert",
                    StatementType::Go => "statement:go",
                    StatementType::Fetch => "statement:fetch",
                    StatementType::Lookup => "statement:lookup",
                    StatementType::Show => "statement:show",
                    StatementType::Find => "statement:find",
                    StatementType::Other => "statement:other",
                };
                (key, &self.query_latency_by_statement[statement.index()])
            })
            .collect()
    }

    /// One latency histogram by persistence key.
    pub fn histogram(&self, key: &str) -> Option<&LatencyHistogram> {
        self.histograms()
            .into_iter()
            .find(|(name, _)| *name == key)
            .map(|(_, histogram)| histogram)
    }

    /// Unix seconds when this manager was created.
    pub fn started_at_secs(&self) -> u64 {
        self.started_at_secs
    }

    pub(crate) fn record_timeseries_query(&self, latency_us: u64, is_error: bool) {
        let second = unix_secs_now();
        let capacity = self.timeseries_capacity();
        let mut series = self.timeseries.write();
        if let Some(back) = series.back_mut() {
            if back.second == second {
                back.queries += 1;
                back.total_latency_us += latency_us;
                if is_error {
                    back.errors += 1;
                }
                return;
            }
        }
        series.push_back(TimeseriesBucket {
            second,
            queries: 1,
            total_latency_us: latency_us,
            errors: if is_error { 1 } else { 0 },
        });
        let mut evicted = 0u64;
        while series.len() > capacity {
            series.pop_front();
            evicted += 1;
        }
        drop(series);
        if evicted > 0 {
            self.add_value_with_amount(MetricType::TimeseriesEvicted, evicted);
        }
    }

    pub fn record_resource_sample(
        &self,
        memory_used_bytes: u64,
        memory_total_bytes: u64,
        cpu_usage_percent: f64,
    ) {
        let second = unix_secs_now();
        let capacity = self.timeseries_capacity();
        let mut series = self.resource_series.write();
        if let Some(back) = series.back_mut() {
            if back.second == second {
                back.memory_used_bytes = memory_used_bytes;
                back.memory_total_bytes = memory_total_bytes;
                back.cpu_usage_percent = cpu_usage_percent;
                return;
            }
        }
        series.push_back(ResourceSample {
            second,
            memory_used_bytes,
            memory_total_bytes,
            cpu_usage_percent,
        });
        while series.len() > capacity {
            series.pop_front();
        }
    }

    pub fn query_timeseries(&self, window_secs: u64) -> Vec<TimeseriesBucket> {
        let cutoff = unix_secs_now().saturating_sub(window_secs);
        self.timeseries
            .read()
            .iter()
            .filter(|bucket| bucket.second >= cutoff)
            .cloned()
            .collect()
    }

    pub fn resource_timeseries(&self, window_secs: u64) -> Vec<ResourceSample> {
        let cutoff = unix_secs_now().saturating_sub(window_secs);
        self.resource_series
            .read()
            .iter()
            .filter(|sample| sample.second >= cutoff)
            .cloned()
            .collect()
    }

    /// Copy counters that live in subsystems into the global registry.
    ///
    /// Cheap (a handful of atomic loads) and idempotent, so the export path and
    /// JSON snapshots can call it right before reading.
    pub fn refresh_derived_metrics(&self) {
        let dropped = self
            .slow_query_logger
            .as_ref()
            .map(|logger| logger.dropped())
            .unwrap_or(0);
        self.set_value(MetricType::SlowQueryLogDropped, dropped);
        self.set_value(
            MetricType::PatternEvicted,
            self.aggregated_stats.evicted_patterns(),
        );
        self.set_value(
            MetricType::ErrorLogsSuppressed,
            self.error_stats.suppressed_log_lines(),
        );
    }

    /// Queries per second over the last five complete seconds.
    ///
    /// Derived on read from the per-second ring. A per-second counter that is
    /// zeroed by the first query of each second looks like 0 to any scraper
    /// whose interval is longer than a second, so QPS is never exported as a
    /// gauge.
    pub fn queries_per_second(&self) -> f64 {
        const WINDOW_SECS: u64 = 5;
        let now = unix_secs_now();
        let series = self.timeseries.read();
        let mut queries = 0u64;
        for bucket in series.iter().rev() {
            if bucket.second >= now.saturating_sub(WINDOW_SECS) && bucket.second < now {
                queries += bucket.queries;
            }
        }
        queries as f64 / WINDOW_SECS as f64
    }
}

impl Default for StatsManager {
    fn default() -> Self {
        Self::new()
    }
}
