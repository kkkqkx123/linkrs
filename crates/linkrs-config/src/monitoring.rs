//! Monitoring and slow query log configuration

use serde::{Deserialize, Serialize};

/// Monitoring configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct MonitoringConfig {
    /// Whether to enable monitoring
    pub enabled: bool,
    /// Memory cache size (retains the most recent N queries)
    pub memory_cache_size: usize,
    /// Slow query threshold (milliseconds, must be greater than 0)
    pub slow_query_threshold_ms: u64,
    /// Slow query log configuration
    #[serde(default)]
    pub slow_query_log: SlowQueryLogConfig,
    /// Row interval for query-progress notifications. `0` disables progress
    /// emission (zero hot-path overhead). When greater than zero, the execution
    /// runtime reports processed-row watermarks to attached progress observers.
    #[serde(default)]
    pub progress_report_rows_interval: u64,
    /// Latency histogram resolution in buckets per decade. Higher values give
    /// sharper percentiles; each bucket is one atomic counter.
    #[serde(default = "default_histogram_buckets_per_decade")]
    pub histogram_buckets_per_decade: usize,
    /// Timeseries ring retention in seconds.
    #[serde(default = "default_timeseries_retention_secs")]
    pub timeseries_retention_secs: usize,
    /// Resource sampling interval in seconds.
    #[serde(default = "default_resource_sample_interval_secs")]
    pub resource_sample_interval_secs: u64,
    /// Who may scrape `/v1/metrics`.
    #[serde(default)]
    pub metrics_access: MetricsAccess,
    /// Bearer token required when `metrics_access = "token"`.
    #[serde(default)]
    pub metrics_token: String,
    /// How often cumulative statistics are written to disk. `0` disables
    /// persistence, so counters restart at zero with the process.
    #[serde(default = "default_stats_persistence_interval_secs")]
    pub stats_persistence_interval_secs: u64,
    /// Maximum number of spaces tracked with per-space counters. Scopes past
    /// the limit are refused and counted in `linkrs_cardinality_dropped_total`.
    #[serde(default = "default_space_metric_limit")]
    pub space_metric_limit: usize,
    /// Maximum number of index keys tracked with per-index counters.
    #[serde(default = "default_index_metric_limit")]
    pub index_metric_limit: usize,
}

/// Access policy for the Prometheus endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MetricsAccess {
    /// Anyone who can reach the port may scrape.
    #[default]
    Public,
    /// Only an admin session; useful when the port is exposed to a shared
    /// network and space names must not leak.
    Admin,
    /// A static bearer token, which is what most scrapers can send.
    Token,
}

fn default_stats_persistence_interval_secs() -> u64 {
    30
}

fn default_space_metric_limit() -> usize {
    512
}

fn default_index_metric_limit() -> usize {
    4096
}

fn default_histogram_buckets_per_decade() -> usize {
    16
}

fn default_timeseries_retention_secs() -> usize {
    3600
}

fn default_resource_sample_interval_secs() -> u64 {
    60
}

impl Default for MonitoringConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            memory_cache_size: 1000,
            slow_query_threshold_ms: 1000,
            slow_query_log: SlowQueryLogConfig::default(),
            progress_report_rows_interval: 0,
            histogram_buckets_per_decade: default_histogram_buckets_per_decade(),
            timeseries_retention_secs: default_timeseries_retention_secs(),
            resource_sample_interval_secs: default_resource_sample_interval_secs(),
            metrics_access: MetricsAccess::default(),
            metrics_token: String::new(),
            stats_persistence_interval_secs: default_stats_persistence_interval_secs(),
            space_metric_limit: default_space_metric_limit(),
            index_metric_limit: default_index_metric_limit(),
        }
    }
}

impl MonitoringConfig {
    /// Validate the configuration
    pub fn validate(&self) -> Result<(), String> {
        if self.memory_cache_size == 0 {
            return Err("Memory cache size must be greater than 0".to_string());
        }
        if self.slow_query_threshold_ms == 0 {
            return Err("Slow query threshold must be greater than 0".to_string());
        }
        if !(4..=32).contains(&self.histogram_buckets_per_decade) {
            return Err("Histogram buckets per decade must be within 4..=32".to_string());
        }
        if self.metrics_access == MetricsAccess::Token && self.metrics_token.trim().is_empty() {
            return Err("metrics_token must be set when metrics_access = \"token\"".to_string());
        }
        if self.stats_persistence_interval_secs > 3600 {
            return Err(
                "Statistics persistence interval must be within 0..=3600 seconds".to_string(),
            );
        }
        if self.space_metric_limit == 0 || self.index_metric_limit == 0 {
            return Err("Space and index metric limits must be greater than 0".to_string());
        }
        if self.timeseries_retention_secs < 60 || self.timeseries_retention_secs > 86400 {
            return Err("Timeseries retention must be within 60..=86400 seconds".to_string());
        }
        if self.resource_sample_interval_secs == 0 || self.resource_sample_interval_secs > 3600 {
            return Err("Resource sample interval must be within 1..=3600 seconds".to_string());
        }

        Ok(())
    }
}

/// Slow query log configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SlowQueryLogConfig {
    /// Whether to enable slow query logging
    pub enabled: bool,
    /// Slow query threshold in milliseconds
    pub threshold_ms: u64,
    /// Log file name or absolute path. A bare file name resolves against
    /// `[log].dir`, so every log stream shares one root directory.
    pub log_file_path: String,
    /// Maximum file size in MB before rotation
    pub max_file_size_mb: u64,
    /// Maximum number of log files to keep
    pub max_files: u32,
    /// Whether to use verbose format
    pub verbose_format: bool,
    /// Bounded async write queue depth. Records beyond it are dropped and
    /// counted in `linkrs_slow_query_log_dropped_total` instead of growing
    /// memory.
    pub buffer_size: usize,
    /// Whether to use JSON format.
    pub json_format: bool,
    /// Write one in every `sample_rate` slow queries. `1` keeps every record.
    /// A larger value bounds the file size during a slowdown without dropping
    /// records that were already accepted (unlike a full queue, which is
    /// counted in `linkrs_slow_query_log_dropped_total`).
    #[serde(default = "default_slow_query_sample_rate")]
    pub sample_rate: u32,
}

fn default_slow_query_sample_rate() -> u32 {
    1
}

impl Default for SlowQueryLogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_ms: 1000,
            log_file_path: "slow_query.log".to_string(),
            max_file_size_mb: 100,
            max_files: 5,
            verbose_format: false,
            buffer_size: 1024,
            json_format: false,
            sample_rate: default_slow_query_sample_rate(),
        }
    }
}

impl SlowQueryLogConfig {
    /// Validate the configuration
    pub fn validate(&self) -> Result<(), String> {
        if self.log_file_path.is_empty() {
            return Err("Slow query log file path cannot be empty".to_string());
        }

        crate::validate_log_file_field(
            "monitoring.slow_query_log.log_file_path",
            &self.log_file_path,
            self.max_file_size_mb,
            self.max_files,
        )?;

        if self.threshold_ms == 0 {
            return Err("Slow query threshold must be greater than 0".to_string());
        }

        if !(1..=65_536).contains(&self.buffer_size) {
            return Err("Buffer size must be within 1..=65536".to_string());
        }

        if self.sample_rate == 0 {
            return Err("Sample rate must be greater than 0".to_string());
        }

        Ok(())
    }

    /// Convert to SlowQueryConfig
    pub fn to_slow_query_config(&self) -> linkrs_metrics::SlowQueryConfig {
        linkrs_metrics::SlowQueryConfig {
            enabled: self.enabled,
            threshold_ms: self.threshold_ms,
            log_file_path: self.log_file_path.clone(),
            max_file_size_mb: self.max_file_size_mb,
            max_files: self.max_files,
            verbose_format: self.verbose_format,
            buffer_size: self.buffer_size,
            json_format: self.json_format,
            sample_rate: self.sample_rate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_monitoring_config_default() {
        let config = MonitoringConfig::default();
        assert!(config.enabled);
        assert_eq!(config.memory_cache_size, 1000);
        assert_eq!(config.slow_query_threshold_ms, 1000);
    }

    #[test]
    fn test_slow_query_log_config_default() {
        let config = SlowQueryLogConfig::default();
        assert!(config.enabled);
        assert_eq!(config.threshold_ms, 1000);
        assert_eq!(config.log_file_path, "slow_query.log");
        assert_eq!(config.max_file_size_mb, 100);
        assert_eq!(config.max_files, 5);
    }

    #[test]
    fn test_monitoring_config_validate() {
        let config = MonitoringConfig::default();
        assert!(config.validate().is_ok());

        let invalid_config = MonitoringConfig {
            memory_cache_size: 0,
            ..Default::default()
        };
        assert!(invalid_config.validate().is_err());

        let zero_threshold = MonitoringConfig {
            slow_query_threshold_ms: 0,
            ..Default::default()
        };
        assert!(zero_threshold.validate().is_err());

        let invalid_histogram = MonitoringConfig {
            histogram_buckets_per_decade: 2,
            ..Default::default()
        };
        assert!(invalid_histogram.validate().is_err());

        let invalid_retention = MonitoringConfig {
            timeseries_retention_secs: 10,
            ..Default::default()
        };
        assert!(invalid_retention.validate().is_err());
    }

    #[test]
    fn test_slow_query_log_config_validate() {
        let config = SlowQueryLogConfig::default();
        assert!(config.validate().is_ok());

        let invalid_config = SlowQueryLogConfig {
            log_file_path: String::new(),
            ..Default::default()
        };
        assert!(invalid_config.validate().is_err());

        let nested_path = SlowQueryLogConfig {
            log_file_path: "logs/slow_query.log".to_string(),
            ..Default::default()
        };
        assert!(nested_path.validate().is_err());

        let zero_threshold = SlowQueryLogConfig {
            threshold_ms: 0,
            ..Default::default()
        };
        assert!(zero_threshold.validate().is_err());
    }
}
