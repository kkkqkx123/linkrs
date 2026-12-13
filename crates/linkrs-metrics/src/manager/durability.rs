//! Durability and contention metrics.
//!
//! Counters alone cannot separate "commits got slower" from "commits got more
//! frequent", and a single slow `fsync` disappears inside an average. These
//! recorders keep one fixed-size histogram per concern so `/v1/metrics` can
//! export a real `histogram_quantile` series and the JSON API can report p99
//! without rescanning samples.
//!
//! All three are recorded from below the server crate: the storage layer calls
//! [`StatsManager::record_wal_fsync`] before a commit returns, the transaction
//! manager calls [`StatsManager::record_txn_commit_latency`] around commit, and
//! the MVCC layer reports waits through [`StatsManager::record_lock_wait`].

use super::core::StatsManager;
use super::metric_type::MetricType;

impl StatsManager {
    /// Record one WAL `fsync`: latency, the slow-sync counter and the
    /// histogram bucket.
    ///
    /// `slow_threshold_us` is supplied by the caller because the meaningful
    /// threshold depends on the device: an NVMe stall starts far below the
    /// 50ms that already hurts a spinning disk.
    pub fn record_wal_fsync(&self, elapsed_us: u64, slow_threshold_us: u64) {
        if !self.monitoring_enabled {
            return;
        }
        self.add_value_with_amount(MetricType::WalFsyncLatencyUs, elapsed_us);
        if slow_threshold_us > 0 && elapsed_us >= slow_threshold_us {
            self.add_value(MetricType::WalSlowFsyncs);
        }
        self.wal_fsync_histogram.record_micros(elapsed_us);
    }

    /// Record bytes appended to the WAL.
    ///
    /// Appended bytes and fsynced bytes differ once group commit batches
    /// several appends behind one fsync, so they are separate counters.
    pub fn record_wal_append(&self, bytes: u64) {
        if !self.monitoring_enabled || bytes == 0 {
            return;
        }
        self.add_value_with_amount(MetricType::WalAppendedBytes, bytes);
    }

    /// Record the wall clock of one transaction commit, including its fsync.
    pub fn record_txn_commit_latency(&self, elapsed_us: u64) {
        if !self.monitoring_enabled {
            return;
        }
        self.add_value_with_amount(MetricType::TxnCommitLatencyUs, elapsed_us);
        self.txn_commit_histogram.record_micros(elapsed_us);
    }

    /// Record one wait for a lock or a snapshot before a statement could run.
    pub fn record_lock_wait(&self, elapsed_us: u64) {
        if !self.monitoring_enabled {
            return;
        }
        self.add_value(MetricType::TxnLockWaitTotal);
        self.add_value_with_amount(MetricType::TxnLockWaitLatencyUs, elapsed_us);
        self.lock_wait_histogram.record_micros(elapsed_us);
    }

    /// WAL fsync latency buckets as `(le_seconds, cumulative_count)`.
    pub fn wal_fsync_buckets(&self) -> Vec<(f64, u64)> {
        self.wal_fsync_histogram.buckets()
    }

    /// Cumulative WAL fsync time in microseconds.
    pub fn wal_fsync_sum_us(&self) -> u64 {
        self.wal_fsync_histogram.sum_us()
    }

    /// Number of recorded WAL fsyncs.
    pub fn wal_fsync_count(&self) -> usize {
        self.wal_fsync_histogram.count()
    }

    /// Transaction commit latency buckets as `(le_seconds, cumulative_count)`.
    pub fn txn_commit_buckets(&self) -> Vec<(f64, u64)> {
        self.txn_commit_histogram.buckets()
    }

    /// Cumulative transaction commit time in microseconds.
    pub fn txn_commit_sum_us(&self) -> u64 {
        self.txn_commit_histogram.sum_us()
    }

    /// Number of recorded commits.
    pub fn txn_commit_count(&self) -> usize {
        self.txn_commit_histogram.count()
    }

    /// Lock/snapshot wait buckets as `(le_seconds, cumulative_count)`.
    pub fn lock_wait_buckets(&self) -> Vec<(f64, u64)> {
        self.lock_wait_histogram.buckets()
    }

    /// Cumulative lock wait time in microseconds.
    pub fn lock_wait_sum_us(&self) -> u64 {
        self.lock_wait_histogram.sum_us()
    }

    /// Number of recorded lock waits.
    pub fn lock_wait_count(&self) -> usize {
        self.lock_wait_histogram.count()
    }

    /// Clear every durability and contention histogram.
    pub fn clear_durability_histograms(&self) {
        self.wal_fsync_histogram.clear();
        self.txn_commit_histogram.clear();
        self.lock_wait_histogram.clear();
    }
}
