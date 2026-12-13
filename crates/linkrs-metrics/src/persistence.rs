//! Persistence for cumulative statistics.
//!
//! Cumulative counters restart at zero with the process, which makes every
//! restart look like a monitoring gap to a dashboard and destroys the only
//! history a small deployment keeps. This module writes a compact JSON
//! snapshot on a timer and on shutdown, and restores it at startup.
//!
//! Scope is deliberately narrow: counters, error tallies and histogram bucket
//! counts. The portrait ring, pattern table and timeseries ring stay in memory
//! because they are windowed data whose value decays within minutes, and
//! persisting them would trade correctness (a stale p99) for size.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error_stats::{index_to_error_type, index_to_query_phase};
use crate::manager::{MetricType, StatsManager};

/// Snapshot format version. A mismatch discards the file instead of
/// misinterpreting it.
pub const SNAPSHOT_VERSION: u32 = 1;

/// File name inside the storage directory.
pub const SNAPSHOT_FILE: &str = "statistics.json";

const QUERY_LATENCY: &str = "query_latency";
const SEARCH_LATENCY: &str = "search_latency";
const WAL_FSYNC: &str = "wal_fsync";
const TXN_COMMIT: &str = "txn_commit";
const LOCK_WAIT: &str = "lock_wait";

/// Raw bucket counts of one histogram.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistogramSnapshot {
    pub counts: Vec<u64>,
    pub sum_us: u64,
}

/// Everything that survives a restart.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub version: u32,
    /// Unix seconds when the snapshot was taken.
    pub saved_at_secs: u64,
    /// `prometheus name -> counter value`, so renames stay visible as drift
    /// instead of silently restoring into the wrong slot.
    pub counters: BTreeMap<String, u64>,
    /// Indexed by `error_type_to_index`.
    pub errors_by_type: Vec<u64>,
    /// Indexed by `query_phase_to_index`.
    pub errors_by_phase: Vec<u64>,
    pub histograms: BTreeMap<String, HistogramSnapshot>,
}

impl StatsManager {
    /// Capture the persistable part of the statistics state.
    pub fn export_snapshot(&self) -> StatsSnapshot {
        let counters = self
            .get_all_metrics()
            .into_iter()
            .filter(|(_, value)| *value > 0)
            .map(|(metric_type, value)| (metric_type.prometheus_name().to_string(), value))
            .collect();

        let errors_by_type = self
            .get_all_error_counts()
            .into_iter()
            .fold(vec![0u64; 11], |mut acc, (error_type, value)| {
                acc[crate::error_stats::error_type_to_index(error_type)] = value;
                acc
            });
        let errors_by_phase = self
            .get_all_error_counts_by_phase()
            .into_iter()
            .fold(vec![0u64; 5], |mut acc, (phase, value)| {
                acc[crate::error_stats::query_phase_to_index(phase)] = value;
                acc
            });

        let mut histograms = BTreeMap::new();
        histograms.insert(
            QUERY_LATENCY.to_string(),
            HistogramSnapshot {
                counts: self.query_latency_histogram.export_counts(),
                sum_us: self.query_latency_histogram.sum_us(),
            },
        );
        histograms.insert(
            SEARCH_LATENCY.to_string(),
            HistogramSnapshot {
                counts: self.search_latency_histogram.export_counts(),
                sum_us: self.search_latency_histogram.sum_us(),
            },
        );
        histograms.insert(
            WAL_FSYNC.to_string(),
            HistogramSnapshot {
                counts: self.wal_fsync_histogram.export_counts(),
                sum_us: self.wal_fsync_histogram.sum_us(),
            },
        );
        histograms.insert(
            TXN_COMMIT.to_string(),
            HistogramSnapshot {
                counts: self.txn_commit_histogram.export_counts(),
                sum_us: self.txn_commit_histogram.sum_us(),
            },
        );
        histograms.insert(
            LOCK_WAIT.to_string(),
            HistogramSnapshot {
                counts: self.lock_wait_histogram.export_counts(),
                sum_us: self.lock_wait_histogram.sum_us(),
            },
        );

        StatsSnapshot {
            version: SNAPSHOT_VERSION,
            saved_at_secs: unix_secs_now(),
            counters,
            errors_by_type,
            errors_by_phase,
            histograms,
        }
    }

    /// Restore a snapshot.
    ///
    /// Returns the number of counters restored. Unknown series names (renamed
    /// or removed metrics), version mismatches and resolution changes are
    /// skipped rather than treated as errors: a stale file must never stop a
    /// service from starting.
    pub fn import_snapshot(&self, snapshot: &StatsSnapshot) -> usize {
        if snapshot.version != SNAPSHOT_VERSION {
            log::warn!(
                "Ignoring statistics snapshot with version {} (expected {})",
                snapshot.version,
                SNAPSHOT_VERSION
            );
            return 0;
        }

        let mut restored = 0usize;
        for (name, value) in &snapshot.counters {
            if let Some(metric_type) = MetricType::from_prometheus_name(name) {
                self.set_value(metric_type, *value);
                restored += 1;
            }
        }

        for (index, value) in snapshot.errors_by_type.iter().enumerate() {
            if let Some(error_type) = index_to_error_type(index) {
                self.error_stats.set_error_count(error_type, *value);
            }
        }
        for (index, value) in snapshot.errors_by_phase.iter().enumerate() {
            if let Some(phase) = index_to_query_phase(index) {
                self.error_stats.set_error_count_by_phase(phase, *value);
            }
        }

        let restore = |name: &str, histogram: &crate::latency_histogram::LatencyHistogram| {
            let Some(saved) = snapshot.histograms.get(name) else {
                return;
            };
            if !histogram.import_counts(&saved.counts, saved.sum_us) {
                log::warn!(
                    "Histogram '{}' was saved at a different resolution; keeping an empty one",
                    name
                );
            }
        };
        restore(QUERY_LATENCY, &self.query_latency_histogram);
        restore(SEARCH_LATENCY, &self.search_latency_histogram);
        restore(WAL_FSYNC, &self.wal_fsync_histogram);
        restore(TXN_COMMIT, &self.txn_commit_histogram);
        restore(LOCK_WAIT, &self.lock_wait_histogram);

        restored
    }

    /// Write a snapshot atomically.
    ///
    /// The temporary file is renamed over the target so a crash mid-write
    /// leaves the previous snapshot readable instead of a truncated file.
    pub fn save_snapshot(&self, path: &Path) -> io::Result<()> {
        let snapshot = self.export_snapshot();
        let json = serde_json::to_vec_pretty(&snapshot)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, &json)?;
        fs::rename(&temporary, path)
    }

    /// Load and apply a snapshot, if the file exists.
    pub fn load_snapshot(&self, path: &Path) -> io::Result<usize> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let snapshot: StatsSnapshot = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(self.import_snapshot(&snapshot))
    }
}

static WRITER: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Start the periodic snapshot writer.
///
/// Idempotent: a second call returns without spawning a thread, so embedded
/// shells that restart the server in-process do not accumulate writers.
pub fn spawn_snapshot_writer(stats: Arc<StatsManager>, path: PathBuf, interval: Duration) {
    let stop = Arc::new(AtomicBool::new(false));
    if WRITER.set(stop.clone()).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("linkrs-stats-snapshot".to_string())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(interval);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // The final write happens in `save_on_shutdown`; a failure
                // here only skips one interval of history.
                if let Err(error) = stats.save_snapshot(&path) {
                    log::warn!("Failed to persist statistics snapshot: {}", error);
                }
            }
        });
    if let Err(error) = spawned {
        log::error!("Failed to start statistics snapshot writer: {}", error);
    }
}

/// Write the last snapshot and stop the writer.
pub fn save_on_shutdown(stats: &StatsManager, path: &Path) {
    if let Some(stop) = WRITER.get() {
        stop.store(true, Ordering::Relaxed);
    }
    if let Err(error) = stats.save_snapshot(path) {
        log::warn!("Failed to persist statistics on shutdown: {}", error);
    }
}

fn unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Snapshot path for a storage directory.
pub fn snapshot_path(storage_path: &Path) -> PathBuf {
    storage_path.join(SNAPSHOT_FILE)
}

/// Snapshot with no counters restored, used by the round-trip tests.
#[cfg(test)]
pub(crate) fn empty_snapshot() -> StatsSnapshot {
    StatsSnapshot {
        version: SNAPSHOT_VERSION,
        ..StatsSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error_stats::{ErrorType, QueryPhase};
    use crate::manager::MetricType;

    #[test]
    fn round_trip_restores_counters_errors_and_histograms() {
        let source = StatsManager::new();
        source.add_value_with_amount(MetricType::NumQueries, 42);
        source.add_value_with_amount(MetricType::QueryTotalTimeUs, 9_000);
        source.record_error(ErrorType::ParseError, QueryPhase::Parse);
        source.record_query_metrics(&crate::metrics::QueryMetrics::new());
        source.record_wal_fsync(1_500, 50_000);

        let snapshot = source.export_snapshot();
        let target = StatsManager::new();
        let restored = target.import_snapshot(&snapshot);

        assert!(restored >= 2, "expected counters to be restored");
        // 42 recorded by hand plus the one that `record_query_metrics` adds.
        assert_eq!(target.get_value(MetricType::NumQueries), Some(43));
        assert_eq!(
            target.get_value(MetricType::QueryTotalTimeUs),
            Some(9_000)
        );
        assert_eq!(target.error_snapshot().total_errors, 1);
        assert_eq!(target.wal_fsync_count(), 1);
        assert_eq!(target.wal_fsync_sum_us(), 1_500);
    }

    #[test]
    fn snapshot_file_round_trips_through_disk() {
        let directory = std::env::temp_dir().join("linkrs-stats-snapshot-test");
        let _ = fs::remove_dir_all(&directory);
        let path = snapshot_path(&directory);

        let source = StatsManager::new();
        source.add_value_with_amount(MetricType::NumQueries, 7);
        source
            .save_snapshot(&path)
            .expect("snapshot must be written");
        assert!(path.exists());

        let target = StatsManager::new();
        let restored = target.load_snapshot(&path).expect("snapshot must load");
        assert_eq!(restored, 1);
        assert_eq!(target.get_value(MetricType::NumQueries), Some(7));

        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn missing_snapshot_is_not_an_error() {
        let target = StatsManager::new();
        let path = std::env::temp_dir().join("linkrs-stats-missing/statistics.json");
        assert_eq!(target.load_snapshot(&path).expect("not found is fine"), 0);
    }

    #[test]
    fn version_mismatch_is_ignored() {
        let mut snapshot = empty_snapshot();
        snapshot.version = SNAPSHOT_VERSION + 1;
        snapshot.counters.insert("linkrs_queries_total".to_string(), 5);
        let target = StatsManager::new();
        assert_eq!(target.import_snapshot(&snapshot), 0);
        assert_eq!(target.get_value(MetricType::NumQueries), Some(0));
    }
}
