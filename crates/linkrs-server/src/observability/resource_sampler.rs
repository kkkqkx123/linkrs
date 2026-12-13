//! Background host/process sampling.
//!
//! Resource samples used to be collected inside `GET /v1/statistics/system`,
//! which made the sample rate a function of how many dashboards were open and
//! put a 100ms `sleep` plus two full process-table refreshes on the request
//! path. This sampler runs on its own thread at a fixed cadence, keeps one
//! long-lived `System` (so CPU usage is the average over the sample interval
//! instead of a hand-rolled two-sample pair) and publishes the last snapshot for
//! handlers to read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use linkrs_metrics::StatsManager;
use parking_lot::RwLock;
use sysinfo::{Pid, System};

/// How often directory sizes are recomputed. Directory walks are much more
/// expensive than the rest of the sample, so they run on their own cadence.
const DIR_SCAN_INTERVAL: Duration = Duration::from_secs(60);

/// Last successfully collected host/process sample.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceSnapshot {
    pub sampled_at_secs: u64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub cpu_usage_percent: f64,
    pub process_memory_bytes: Option<u64>,
    pub uptime_secs: Option<u64>,
    pub data_dir_size_bytes: Option<u64>,
    pub wal_dir_size_bytes: Option<u64>,
}

impl ResourceSnapshot {
    pub fn age_secs(&self) -> u64 {
        unix_now().saturating_sub(self.sampled_at_secs)
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Publishes the latest sample and feeds the shared timeseries ring.
#[derive(Debug)]
pub struct ResourceSampler {
    snapshot: RwLock<Option<ResourceSnapshot>>,
}

static GLOBAL: OnceLock<Arc<ResourceSampler>> = OnceLock::new();

impl ResourceSampler {
    /// Start the background sampler.
    ///
    /// `interval_secs` of 0 disables background sampling; handlers then fall
    /// back to one on-demand sample without the old sleep-based CPU probe.
    pub fn start(
        stats: Arc<StatsManager>,
        storage_path: PathBuf,
        interval_secs: u64,
    ) -> Arc<Self> {
        let sampler = Arc::new(Self {
            snapshot: RwLock::new(None),
        });
        let _ = GLOBAL.set(sampler.clone());
        if interval_secs == 0 {
            return sampler;
        }

        let interval = Duration::from_secs(interval_secs.clamp(1, 3600));
        let worker = sampler.clone();
        let spawned = std::thread::Builder::new()
            .name("linkrs-resource-sampler".to_string())
            .spawn(move || worker.run(stats, storage_path, interval));
        if let Err(error) = spawned {
            log::error!("Failed to start resource sampler: {}", error);
        }
        sampler
    }

    /// The process-wide sampler, when the service started one.
    pub fn global() -> Option<&'static Arc<ResourceSampler>> {
        GLOBAL.get()
    }

    /// Latest snapshot, if a sample has been taken already.
    pub fn snapshot(&self) -> Option<ResourceSnapshot> {
        *self.snapshot.read()
    }

    fn publish(&self, snapshot: ResourceSnapshot) {
        *self.snapshot.write() = Some(snapshot);
    }

    fn run(self: Arc<Self>, stats: Arc<StatsManager>, storage_path: PathBuf, interval: Duration) {
        let mut system = System::new();
        let pid = sysinfo::get_current_pid().ok();
        let mut directory_sizes: (Option<u64>, Option<u64>) = (None, None);
        let mut last_scan: Option<Instant> = None;

        loop {
            // A long-lived System makes `cpu_usage()` the average over the
            // interval since the previous refresh; no second sample and no
            // sleep are needed.
            system.refresh_cpu_usage();
            system.refresh_memory();
            if let Some(ref current) = pid {
                system.refresh_process(*current);
            }

            let scan_due = last_scan
                .map(|last| last.elapsed() >= DIR_SCAN_INTERVAL)
                .unwrap_or(true);
            if scan_due {
                directory_sizes = (
                    dir_size(&storage_path),
                    dir_size(&storage_path.join("wal")),
                );
                last_scan = Some(Instant::now());
            }

            let snapshot = sample_from(
                &system,
                pid.as_ref(),
                directory_sizes.0,
                directory_sizes.1,
            );
            stats.record_resource_sample(
                snapshot.memory_used_bytes,
                snapshot.memory_total_bytes,
                snapshot.cpu_usage_percent,
            );
            self.publish(snapshot);

            std::thread::sleep(interval);
        }
    }

    /// One on-demand sample for the window before the first background tick.
    ///
    /// Shares the cached snapshot when it is fresh; otherwise samples inline
    /// without the sleep-based CPU probe.
    pub fn snapshot_or_sample(&self, storage_path: &Path) -> ResourceSnapshot {
        if let Some(snapshot) = self.snapshot() {
            return snapshot;
        }
        let mut system = System::new();
        system.refresh_memory();
        let pid = sysinfo::get_current_pid().ok();
        if let Some(ref current) = pid {
            system.refresh_process(*current);
        }
        let snapshot = sample_from(
            &system,
            pid.as_ref(),
            dir_size(storage_path),
            dir_size(&storage_path.join("wal")),
        );
        self.publish(snapshot);
        snapshot
    }
}

fn sample_from(
    system: &System,
    pid: Option<&Pid>,
    data_dir_size_bytes: Option<u64>,
    wal_dir_size_bytes: Option<u64>,
) -> ResourceSnapshot {
    let cpus = system.cpus();
    let cpu_usage_percent = if cpus.is_empty() {
        0.0
    } else {
        let total: f32 = cpus.iter().map(|cpu| cpu.cpu_usage()).sum();
        (total / cpus.len() as f32) as f64
    };

    let process = pid.and_then(|pid| system.process(*pid));

    ResourceSnapshot {
        sampled_at_secs: unix_now(),
        memory_used_bytes: system.used_memory(),
        memory_total_bytes: system.total_memory(),
        cpu_usage_percent,
        process_memory_bytes: process.map(|process| process.memory()),
        uptime_secs: process.map(|process| process.run_time()),
        data_dir_size_bytes,
        wal_dir_size_bytes,
    }
}

/// Recursively sum file sizes. Returns `None` when the path cannot be read.
pub(crate) fn dir_size(path: &Path) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.is_file() {
        return Some(metadata.len());
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            visited += 1;
            if visited > 200_000 {
                return Some(total);
            }
            if let Ok(md) = entry.metadata() {
                if md.is_dir() {
                    stack.push(entry.path());
                } else {
                    total = total.saturating_add(md.len());
                }
            }
        }
    }
    Some(total)
}
