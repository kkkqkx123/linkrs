//! Parallel query execution configuration
//!
//! Controls intra-query parallel partitioning. The master switch stays off,
//! while the proven rowless single-hop shape is admitted through its narrow
//! gray-release flag with a conservative worker budget.

use serde::{Deserialize, Serialize};

/// Parallel query execution configuration.
///
/// Flattened into the top-level `[parallel]` TOML section.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ParallelConfig {
    /// Master switch for intra-query parallel partitioning.
    pub enabled: bool,
    /// Worker threads for the shared scheduler pool.
    pub workers: usize,
    /// Minimum rows per partition before a scan qualifies for partitioning.
    pub min_rows_per_partition: u64,
    /// Maximum number of partitions to create for one scan.
    pub max_partitions: usize,
    /// Maximum queued chunks per partition worker (backpressure).
    pub max_buffered_chunks: usize,
    /// Optional trusted lower bound of the vertex-id range covering the scan
    /// domain. Both bounds must be set for a range to be active.
    pub vertex_id_start: Option<i64>,
    /// Optional trusted upper bound (exclusive) of the vertex-id range.
    pub vertex_id_end: Option<i64>,
    /// Parallel fixed startup overhead in row-equivalents (fragment startup,
    /// exchange coordination). The three economic-gated cost terms carry
    /// calibrated defaults; explicit zeros disable the economic gate and
    /// leave the row-count threshold as the only gate. They are
    /// machine-dependent and should be calibrated per hardware.
    #[serde(default)]
    pub fixed_overhead_rows: u64,
    /// Scan-shape fixed startup overhead in row-equivalents. Scan rows are
    /// the cheapest per row, so partitioning them needs the highest bar;
    /// zero inherits the base triple. Calibrated at 16000 against the scan
    /// calibration matrix for the reference hardware.
    #[serde(default)]
    pub scan_fixed_overhead_rows: u64,
    /// Per-partition fixed overhead in row-equivalents.
    #[serde(default)]
    pub per_partition_rows: u64,
    /// Exchange cost per output row in row-equivalents, per mille
    /// (50 = 0.05 row-equivalents per row crossing the gather).
    #[serde(default)]
    pub exchange_row_per_mille: u32,
    /// Shape-level gray-release allowlist. These flags only take effect while
    /// `enabled` is false: each admits one additional query shape through the
    /// disabled master gate. When `enabled` is true the whole allowlist is
    /// short-circuited (every shape passes the master gate), so setting an
    /// `allow_*` flag has no additional effect. All other gates (self-proven
    /// domain, row threshold, structural checks) still apply either way.
    #[serde(default)]
    pub allow_pure_count_chain: bool,
    /// Gray-release allowlist: admit other aggregate-rooted plans through
    /// the disabled gate.
    #[serde(default)]
    pub allow_global_aggregate: bool,
    /// Gray-release allowlist: admit the de-materialized single-hop expand
    /// front end feeding count, group-count, or ordered distinct.
    #[serde(default)]
    pub allow_ordered_parallel_expand: bool,
    /// Gray-release allowlist: partition count-only expand frontiers whose
    /// partial results are scalar counts. Defaults to false.
    #[serde(default)]
    pub allow_parallel_count_frontier: bool,
}

impl Default for ParallelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            workers: 8,
            min_rows_per_partition: 100_000,
            max_partitions: 8,
            max_buffered_chunks: 10,
            vertex_id_start: None,
            vertex_id_end: None,
            fixed_overhead_rows: 2048,
            scan_fixed_overhead_rows: 16000,
            per_partition_rows: 256,
            exchange_row_per_mille: 50,
            allow_pure_count_chain: false,
            allow_global_aggregate: false,
            allow_ordered_parallel_expand: true,
            allow_parallel_count_frontier: true,
        }
    }
}

impl ParallelConfig {
    /// Return the configured trusted vertex-id range, if both bounds are set
    /// and the range is non-empty.
    pub fn vertex_id_range(&self) -> Option<std::ops::Range<i64>> {
        match (self.vertex_id_start, self.vertex_id_end) {
            (Some(start), Some(end)) if start < end => Some(start..end),
            _ => None,
        }
    }

    /// Validate the configuration.
    pub fn validate(&self) -> Result<(), String> {
        if self.workers == 0 {
            return Err("Parallel workers must be greater than 0".to_string());
        }
        if self.min_rows_per_partition == 0 {
            return Err("Parallel min_rows_per_partition must be greater than 0".to_string());
        }
        if self.max_partitions == 0 {
            return Err("Parallel max_partitions must be greater than 0".to_string());
        }
        if let Some(range) = self.vertex_id_range() {
            if range.start < 0 || range.end <= range.start {
                return Err("Parallel vertex-id range must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parallel_config_default() {
        let config = ParallelConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.workers, 8);
        assert_eq!(config.min_rows_per_partition, 100_000);
        assert_eq!(config.max_partitions, 8);
        assert_eq!(config.max_buffered_chunks, 10);
        assert!(config.vertex_id_range().is_none());
        assert!(!config.enabled);
        assert_eq!(config.fixed_overhead_rows, 2048);
        assert_eq!(config.scan_fixed_overhead_rows, 16000);
        assert_eq!(config.per_partition_rows, 256);
        assert_eq!(config.exchange_row_per_mille, 50);
        assert!(config.allow_ordered_parallel_expand);
        assert!(!config.allow_pure_count_chain);
        assert!(!config.allow_global_aggregate);
        assert!(config.allow_parallel_count_frontier);
    }

    #[test]
    fn test_parallel_config_validate() {
        let config = ParallelConfig::default();
        assert!(config.validate().is_ok());

        let invalid = ParallelConfig {
            workers: 0,
            ..Default::default()
        };
        assert!(invalid.validate().is_err());

        let range = ParallelConfig {
            enabled: true,
            workers: 4,
            vertex_id_start: Some(0),
            vertex_id_end: Some(100_000),
            ..Default::default()
        };
        assert!(range.validate().is_ok());
        assert_eq!(range.vertex_id_range(), Some(0..100_000));
    }
}
