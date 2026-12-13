//! Slow Query Logger
//!
//! Independent slow query log file with async writing and log rotation.
//!
//! The writer queue is bounded: a slow-query storm increments the drop counter
//! instead of growing memory without limit, and the query thread never blocks
//! on file I/O.

use chrono::Local;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::sync::Arc;
use std::thread;

use super::profile::{QueryProfile, QueryStatus};
use super::utils::micros_to_millis;

/// Slow query log configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlowQueryConfig {
    /// Whether to enable slow query logging
    pub enabled: bool,
    /// Slow query threshold in milliseconds
    pub threshold_ms: u64,
    /// Log file path
    pub log_file_path: String,
    /// Maximum file size in MB before rotation
    pub max_file_size_mb: u64,
    /// Maximum number of log files to keep
    pub max_files: u32,
    /// Whether to use verbose format
    pub verbose_format: bool,
    /// Bounded async write queue depth
    pub buffer_size: usize,
    /// Whether to use JSON format
    pub json_format: bool,
    /// Write one in every `sample_rate` slow queries. `1` keeps every record;
    /// `N` keeps one in N, which bounds the file size during a slow-query storm
    /// without dropping records that were actually accepted.
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
}

fn default_sample_rate() -> u32 {
    1
}

impl Default for SlowQueryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_ms: 1000,
            log_file_path: "logs/slow_query.log".to_string(),
            max_file_size_mb: 100,
            max_files: 5,
            verbose_format: false,
            buffer_size: 1024,
            json_format: false,
            sample_rate: default_sample_rate(),
        }
    }
}

/// Slow query logger
#[derive(Debug)]
pub struct SlowQueryLogger {
    config: SlowQueryConfig,
    tx: Option<mpsc::SyncSender<String>>,
    dropped: Arc<AtomicU64>,
    /// Monotonic counter behind the sampling gate.
    sample_counter: AtomicU64,
    writer_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for SlowQueryLogger {
    fn drop(&mut self) {
        // Drop the sender to signal the writer thread to exit
        // Take the sender first to ensure it's dropped before joining
        let _ = self.tx.take();

        // Wait for the writer thread to finish
        let mut handle_guard = self.writer_handle.lock();
        if let Some(handle) = handle_guard.take() {
            let _ = handle.join();
        }
    }
}

impl SlowQueryLogger {
    /// Create a new slow query logger.
    ///
    /// Returns `Ok(None)` when logging is disabled by configuration: no
    /// directory is created and no writer thread is spawned. Returns `Err` only
    /// when the log file cannot be opened, so callers can degrade to in-memory
    /// statistics instead of panicking at startup.
    pub fn new(config: SlowQueryConfig) -> Result<Option<Self>, std::io::Error> {
        if !config.enabled {
            return Ok(None);
        }

        if let Some(parent) = Path::new(&config.log_file_path).parent() {
            fs::create_dir_all(parent)?;
        }

        let initial_path = PathBuf::from(&config.log_file_path);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&initial_path)?;
        let file_size = file.metadata().map(|meta| meta.len()).unwrap_or(0);

        let (tx, rx) = mpsc::sync_channel::<String>(config.buffer_size.clamp(1, 65_536));
        let dropped = Arc::new(AtomicU64::new(0));

        let writer_handle = Self::spawn_writer_thread(
            rx,
            config.clone(),
            AtomicU64::new(file_size),
            BufWriter::new(file),
        );

        Ok(Some(Self {
            config,
            tx: Some(tx),
            dropped,
            sample_counter: AtomicU64::new(0),
            writer_handle: Mutex::new(Some(writer_handle)),
        }))
    }

    /// Entries dropped because the writer queue was full or closed.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Log a slow query.
    ///
    /// Filtering happens here as well as at the recording site because the two
    /// thresholds are configured separately: the file only receives statements
    /// slower than `threshold_ms`.
    pub fn log(&self, profile: &QueryProfile) {
        if !self.config.enabled {
            return;
        }
        if profile.total_duration_us < self.config.threshold_ms.saturating_mul(1000) {
            return;
        }
        if !self.should_sample() {
            return;
        }
        let Some(ref tx) = self.tx else {
            return;
        };

        let log_entry = if self.config.json_format {
            self.format_json_log(profile)
        } else if self.config.verbose_format {
            self.format_verbose_log(profile)
        } else {
            self.format_standard_log(profile)
        };

        match tx.try_send(log_entry) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Sampling gate for the log file.
    ///
    /// Skipped records are not counted in [`Self::dropped`]: that counter means
    /// "accepted but could not be written", while this is a deliberate rate
    /// limit applied before the queue.
    fn should_sample(&self) -> bool {
        let rate = u64::from(self.config.sample_rate.max(1));
        if rate == 1 {
            return true;
        }
        self.sample_counter.fetch_add(1, Ordering::Relaxed) % rate == 0
    }

    /// Update configuration
    pub fn update_config(&mut self, config: SlowQueryConfig) {
        self.config = config;
    }

    /// Format standard log entry
    fn format_standard_log(&self, profile: &QueryProfile) -> String {
        let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let status_str = match profile.status {
            QueryStatus::Success => "success",
            QueryStatus::Failed => "failed",
        };

        format!(
            "[{}] [SLOW_QUERY] [trace_id={}] [session_id={}] [duration={}ms] [status={}] {}\n",
            timestamp,
            profile.trace_id,
            profile.session_id,
            micros_to_millis(profile.total_duration_us),
            status_str,
            profile.query_text
        )
    }

    /// Format verbose log entry
    fn format_verbose_log(&self, profile: &QueryProfile) -> String {
        let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let mut log = String::new();

        log.push_str(&format!("[{}] [SLOW_QUERY]\n", timestamp));
        log.push_str(&format!("  trace_id: {}\n", profile.trace_id));
        log.push_str(&format!("  session_id: {}\n", profile.session_id));
        log.push_str(&format!("  query_text: {}\n", profile.query_text));
        log.push_str(&format!(
            "  duration: {}ms\n",
            micros_to_millis(profile.total_duration_us)
        ));

        let status_str = match profile.status {
            QueryStatus::Success => "success",
            QueryStatus::Failed => "failed",
        };
        log.push_str(&format!("  status: {}\n", status_str));

        if let Some(ref error_info) = profile.error_info {
            log.push_str(&format!("  error_type: {}\n", error_info.error_type));
            log.push_str(&format!("  error_phase: {}\n", error_info.error_phase));
            log.push_str(&format!("  error_message: {}\n", error_info.error_message));
        }

        // Stage statistics
        log.push_str("  stages:\n");
        log.push_str(&format!("    parse: {}ms\n", profile.stages.parse_ms()));
        log.push_str(&format!(
            "    validate: {}ms\n",
            profile.stages.validate_ms()
        ));
        log.push_str(&format!("    plan: {}ms\n", profile.stages.plan_ms()));
        log.push_str(&format!(
            "    optimize: {}ms\n",
            profile.stages.optimize_ms()
        ));
        log.push_str(&format!("    execute: {}ms\n", profile.stages.execute_ms()));

        log.push_str(&format!("  result_count: {}\n", profile.result_count));

        // Executor statistics
        if !profile.executor_stats.is_empty() {
            log.push_str("  executor_stats:\n");
            for stat in &profile.executor_stats {
                log.push_str(&format!(
                    "    - executor: {}, duration: {}ms, rows: {}\n",
                    stat.executor_type,
                    stat.duration_ms(),
                    stat.rows_processed()
                ));
            }
        }

        log.push('\n');
        log
    }

    /// Format JSON log entry
    fn format_json_log(&self, profile: &QueryProfile) -> String {
        #[derive(Serialize)]
        struct SlowQueryLogEntry {
            timestamp: String,
            trace_id: String,
            session_id: i64,
            query_text: String,
            duration_ms: f64,
            status: String,
            stages: StageStats,
            result_count: usize,
            executor_stats: Vec<ExecutorStatOutput>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error_info: Option<ErrorInfoOutput>,
        }

        #[derive(Serialize)]
        struct StageStats {
            parse_ms: f64,
            validate_ms: f64,
            plan_ms: f64,
            optimize_ms: f64,
            execute_ms: f64,
            statistics_ms: f64,
        }

        #[derive(Serialize)]
        struct ExecutorStatOutput {
            executor_type: String,
            duration_ms: f64,
            rows_processed: usize,
        }

        #[derive(Serialize)]
        struct ErrorInfoOutput {
            error_type: String,
            error_phase: String,
            error_message: String,
        }

        let error_info = profile.error_info.as_ref().map(|e| ErrorInfoOutput {
            error_type: format!("{:?}", e.error_type),
            error_phase: format!("{:?}", e.error_phase),
            error_message: e.error_message.clone(),
        });

        let log_entry = SlowQueryLogEntry {
            timestamp: Local::now().to_rfc3339(),
            trace_id: profile.trace_id.clone(),
            session_id: profile.session_id,
            query_text: profile.query_text.clone(),
            duration_ms: micros_to_millis(profile.total_duration_us),
            status: match profile.status {
                QueryStatus::Success => "success",
                QueryStatus::Failed => "failed",
            }
            .to_string(),
            stages: StageStats {
                parse_ms: profile.stages.parse_ms(),
                validate_ms: profile.stages.validate_ms(),
                plan_ms: profile.stages.plan_ms(),
                optimize_ms: profile.stages.optimize_ms(),
                execute_ms: profile.stages.execute_ms(),
                statistics_ms: profile.stages.statistics_ms(),
            },
            result_count: profile.result_count,
            executor_stats: profile
                .executor_stats
                .iter()
                .map(|stat| ExecutorStatOutput {
                    executor_type: stat.executor_type.clone(),
                    duration_ms: stat.duration_ms(),
                    rows_processed: stat.rows_processed(),
                })
                .collect(),
            error_info,
        };

        serde_json::to_string(&log_entry).unwrap_or_default() + "\n"
    }

    /// Spawn the writer thread. The file handle is opened by the caller so a
    /// failure surfaces before the thread starts.
    fn spawn_writer_thread(
        rx: mpsc::Receiver<String>,
        config: SlowQueryConfig,
        file_size: AtomicU64,
        initial_writer: BufWriter<File>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut writer = Some(initial_writer);
            let mut lines_written = 0u64;

            while let Ok(log_entry) = rx.recv() {
                let bytes = log_entry.as_bytes();
                let current_size = file_size.load(Ordering::Relaxed);

                // Check if rotation is needed
                if current_size + bytes.len() as u64 > config.max_file_size_mb * 1024 * 1024 {
                    if let Err(e) = Self::rotate_logs(&config) {
                        log::error!("Failed to rotate slow query log: {}", e);
                    }

                    match OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&config.log_file_path)
                    {
                        Ok(file) => {
                            writer = Some(BufWriter::new(file));
                            file_size.store(0, Ordering::Relaxed);
                        }
                        Err(e) => {
                            log::error!("Failed to reopen slow query log after rotation: {}", e);
                            writer = None;
                        }
                    }
                }

                match writer.as_mut() {
                    Some(buffer) => {
                        if let Err(e) = buffer.write_all(bytes) {
                            log::error!("Failed to write slow query log: {}", e);
                            writer = None;
                        }
                    }
                    None => continue,
                }

                lines_written += 1;

                // Periodic flush
                if lines_written % 10 == 0 {
                    if let Some(buffer) = writer.as_mut() {
                        let _ = buffer.flush();
                    }
                }

                file_size.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            }

            // Ensure all data is written
            if let Some(buffer) = writer.as_mut() {
                let _ = buffer.flush();
            }
        })
    }

    /// Rotate log files
    fn rotate_logs(config: &SlowQueryConfig) -> std::io::Result<()> {
        let base_path = Path::new(&config.log_file_path);

        // Delete oldest file
        let oldest_path = format!("{}.{}", base_path.display(), config.max_files);
        if Path::new(&oldest_path).exists() {
            fs::remove_file(&oldest_path)?;
        }

        // Rotate existing files
        for i in (1..config.max_files).rev() {
            let old_path = if i == 1 {
                base_path.to_path_buf()
            } else {
                PathBuf::from(format!("{}.{}", base_path.display(), i))
            };

            let new_path = PathBuf::from(format!("{}.{}", base_path.display(), i + 1));

            if old_path.exists() {
                fs::rename(&old_path, &new_path)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp_config(name: &str) -> SlowQueryConfig {
        let path = std::env::temp_dir().join(format!(
            "linkrs-slow-log-{}-{}.log",
            name,
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        SlowQueryConfig {
            log_file_path: path.to_string_lossy().to_string(),
            ..Default::default()
        }
    }

    fn slow_profile() -> QueryProfile {
        let mut profile = QueryProfile::new(123, "MATCH (n) RETURN n".to_string());
        profile.total_duration_us = 2_000_000;
        profile
    }

    #[test]
    fn sample_rate_keeps_one_record_in_n() {
        let config = SlowQueryConfig {
            sample_rate: 4,
            ..temp_config("sample-rate")
        };
        let path = config.log_file_path.clone();
        let logger = SlowQueryLogger::new(config)
            .expect("logger")
            .expect("enabled logger");

        for _ in 0..20 {
            logger.log(&slow_profile());
        }
        drop(logger);

        let mut contents = String::new();
        fs::File::open(&path)
            .expect("log file")
            .read_to_string(&mut contents)
            .expect("read log");
        let lines = contents.lines().filter(|line| !line.is_empty()).count();
        assert_eq!(lines, 5, "expected one record in four, got {lines}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn disabled_logger_creates_no_file() {
        let config = SlowQueryConfig {
            enabled: false,
            ..temp_config("disabled")
        };
        let logger = SlowQueryLogger::new(config.clone()).expect("logger");
        assert!(logger.is_none());
        assert!(!Path::new(&config.log_file_path).exists());
    }

    #[test]
    fn entries_below_threshold_are_not_written() {
        let config = SlowQueryConfig {
            threshold_ms: 5_000,
            ..temp_config("threshold")
        };
        let path = config.log_file_path.clone();
        let logger = SlowQueryLogger::new(config)
            .expect("logger")
            .expect("enabled");
        logger.log(&slow_profile());
        drop(logger);
        let written = fs::read_to_string(&path).unwrap_or_default();
        assert!(written.is_empty(), "unexpected log content: {written}");
    }

    #[test]
    fn standard_entry_records_trace_and_duration() {
        let config = temp_config("standard");
        let path = config.log_file_path.clone();
        let logger = SlowQueryLogger::new(config)
            .expect("logger")
            .expect("enabled");
        logger.log(&slow_profile());
        drop(logger);

        let mut written = String::new();
        File::open(&path)
            .expect("log file")
            .read_to_string(&mut written)
            .expect("read log");
        assert!(written.contains("SLOW_QUERY"), "{written}");
        assert!(written.contains("trace_id="), "{written}");
        assert!(written.contains("duration=2000ms"), "{written}");
    }

    #[test]
    fn json_format_is_one_object_per_line() {
        let config = SlowQueryConfig {
            json_format: true,
            ..temp_config("json")
        };
        let path = config.log_file_path.clone();
        let logger = SlowQueryLogger::new(config)
            .expect("logger")
            .expect("enabled");
        logger.log(&slow_profile());
        drop(logger);

        let written = fs::read_to_string(&path).expect("log file");
        for line in written.lines().filter(|line| !line.trim().is_empty()) {
            let parsed: serde_json::Value = serde_json::from_str(line).expect("json line");
            assert!(parsed.get("trace_id").is_some());
        }
    }

    #[test]
    fn full_queue_counts_drops_instead_of_blocking() {
        let config = SlowQueryConfig {
            buffer_size: 1,
            ..temp_config("bounded")
        };
        let logger = SlowQueryLogger::new(config)
            .expect("logger")
            .expect("enabled");
        for _ in 0..10_000 {
            logger.log(&slow_profile());
        }
        // The writer thread drains concurrently, so drops are not guaranteed to
        // happen; the contract under test is that logging never blocks and the
        // counter only grows.
        let dropped = logger.dropped();
        drop(logger);
        assert!(dropped < 10_000);
    }
}
