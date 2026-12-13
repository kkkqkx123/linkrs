//! Lightweight numeric query metrics and latency histograms.
use serde::{Deserialize, Serialize};

use crate::metrics::QueryMetrics;

use super::core::StatsManager;
use super::metric_type::MetricType;

/// Graph query latency snapshot derived from the shared histogram.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct QueryLatencySnapshot {
    pub count: usize,
    pub avg_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
}

impl StatsManager {
    pub fn record_query_metrics(&self, metrics: &QueryMetrics) {
        if !self.monitoring_enabled {
            return;
        }
        // A single lock-free histogram update per query. The stage sums below
        // are plain atomic adds on the pre-registered slots.
        self.query_latency_histogram
            .record_micros(metrics.total_time_us);

        // Cumulative sums plus a query count so means are computable;
        // never overwrite with a single query's values.
        let updates = [
            (MetricType::QueryParseTimeUs, metrics.parse_time_us),
            (MetricType::QueryValidateTimeUs, metrics.validate_time_us),
            (MetricType::QueryPlanTimeUs, metrics.plan_time_us),
            (MetricType::QueryOptimizeTimeUs, metrics.optimize_time_us),
            (MetricType::QueryExecuteTimeUs, metrics.execute_time_us),
            (
                MetricType::QueryStatisticsTimeUs,
                metrics.statistics_time_us,
            ),
            (MetricType::QueryTotalTimeUs, metrics.total_time_us),
            (
                MetricType::QueryPlanNodeCount,
                metrics.plan_node_count as u64,
            ),
            (
                MetricType::QueryResultRowCount,
                metrics.result_row_count as u64,
            ),
        ];

        for (metric_type, value) in updates {
            if value > 0 {
                self.add_value_with_amount(metric_type, value);
            }
        }
        self.add_value(MetricType::NumQueries);
    }

    /// Get latency percentiles (avg, p50, p95, p99) in microseconds
    pub fn get_latency_percentiles(&self) -> (u64, u64, u64, u64) {
        let histogram = &self.query_latency_histogram;
        (
            histogram.avg(),
            histogram.p50(),
            histogram.p95(),
            histogram.p99(),
        )
    }

    pub fn query_latency_snapshot(&self) -> QueryLatencySnapshot {
        let histogram = &self.query_latency_histogram;
        QueryLatencySnapshot {
            count: histogram.count(),
            avg_us: histogram.avg(),
            p50_us: histogram.p50(),
            p95_us: histogram.p95(),
            p99_us: histogram.p99(),
        }
    }

    /// Cumulative query latency buckets as `(le_seconds, cumulative_count)`.
    pub fn query_latency_buckets(&self) -> Vec<(f64, u64)> {
        self.query_latency_histogram.buckets()
    }

    /// Cumulative query latency sum in microseconds.
    pub fn query_latency_sum_us(&self) -> u64 {
        self.query_latency_histogram.sum_us()
    }

    /// Get search latency percentiles (avg, p50, p95, p99) in microseconds
    pub fn get_search_latency_percentiles(&self) -> (u64, u64, u64, u64) {
        let histogram = &self.search_latency_histogram;
        (
            histogram.avg(),
            histogram.p50(),
            histogram.p95(),
            histogram.p99(),
        )
    }

    /// Get latency histogram report
    pub fn get_latency_report(&self) -> String {
        self.query_latency_histogram.report()
    }

    /// Clear latency histogram
    pub fn clear_latency_histogram(&self) {
        self.query_latency_histogram.clear();
    }

    /// Record per-statement resource attribution.
    ///
    /// Only spill traffic has a real measurement point in the executor today
    /// (`DiskQuota::try_reserve`), so only spill traffic is recorded here.
    /// Rows examined and peak memory would need per-operator accounting; a
    /// derived guess would look precise and be wrong.
    pub fn record_query_attribution(&self, spill_bytes: u64) {
        if !self.monitoring_enabled {
            return;
        }
        if spill_bytes > 0 {
            self.add_value_with_amount(MetricType::QuerySpillBytes, spill_bytes);
        }
    }
}
