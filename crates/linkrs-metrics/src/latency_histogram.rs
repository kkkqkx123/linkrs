//! Latency histogram with fixed log-linear buckets.
//!
//! Recording is a single relaxed increment per sample: no sampling ring, no
//! sorting, no write lock. Percentiles are interpolated from the bucket
//! counters on read, which keeps the hot path flat and lets the Prometheus
//! export expose real `le` buckets (aggregatable with `histogram_quantile`).
//!
//! Buckets are geometric: bucket `i` spans `[10^(i/k), 10^((i+1)/k))`
//! microseconds, where `k` is the configured buckets-per-decade. The covered
//! range is 1µs .. 100s, which spans both the microsecond-scale control path
//! and the multi-second traversals a graph query can produce; anything slower
//! lands in the `+Inf` bucket.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Covered decades: 1µs to 100s.
///
/// Six decades (1µs..1s) used to be enough for control-plane latencies, but a
/// graph traversal routinely crosses the one-second line, and every sample
/// above the last finite bound was folded into `+Inf`. That made p95/p99
/// collapse onto the single slowest query, so the range now reaches 100s.
const DECADES: usize = 8;
/// Highest supported buckets-per-decade.
const MAX_BUCKETS_PER_DECADE: usize = 32;
/// Default buckets-per-decade (~7% worst-case percentile error with linear
/// interpolation inside a bucket).
const DEFAULT_BUCKETS_PER_DECADE: usize = 16;
/// Smallest representable latency in microseconds.
const MIN_US: u64 = 1;
/// Upper bound of the bucketed range in microseconds.
const MAX_US: u64 = 100_000_000;
/// Number of counter slots: every bucket plus the `+Inf` overflow bucket.
const SLOTS: usize = DECADES * MAX_BUCKETS_PER_DECADE + 1;

/// Latency histogram for percentile estimation.
#[derive(Debug)]
pub struct LatencyHistogram {
    counts: Box<[AtomicU64]>,
    sum_us: AtomicU64,
    samples: AtomicU64,
    min_us: AtomicU64,
    max_us: AtomicU64,
    buckets_per_decade: AtomicUsize,
}

impl Clone for LatencyHistogram {
    fn clone(&self) -> Self {
        let histogram = Self::with_buckets_per_decade(self.buckets_per_decade());
        for index in 0..self.active_slots() {
            histogram.counts[index].store(
                self.counts[index].load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
        }
        histogram
            .sum_us
            .store(self.sum_us.load(Ordering::Relaxed), Ordering::Relaxed);
        histogram
            .samples
            .store(self.samples.load(Ordering::Relaxed), Ordering::Relaxed);
        histogram
            .min_us
            .store(self.min_us.load(Ordering::Relaxed), Ordering::Relaxed);
        histogram
            .max_us
            .store(self.max_us.load(Ordering::Relaxed), Ordering::Relaxed);
        histogram
    }
}

impl LatencyHistogram {
    /// Create a histogram with the default resolution.
    pub fn new() -> Self {
        Self::with_buckets_per_decade(DEFAULT_BUCKETS_PER_DECADE)
    }

    /// Create a histogram with an explicit buckets-per-decade resolution.
    pub fn with_buckets_per_decade(buckets_per_decade: usize) -> Self {
        let counts: Vec<AtomicU64> = (0..SLOTS).map(|_| AtomicU64::new(0)).collect();
        Self {
            counts: counts.into_boxed_slice(),
            sum_us: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            min_us: AtomicU64::new(u64::MAX),
            max_us: AtomicU64::new(0),
            buckets_per_decade: AtomicUsize::new(Self::clamp_buckets(buckets_per_decade)),
        }
    }

    fn clamp_buckets(buckets_per_decade: usize) -> usize {
        buckets_per_decade.clamp(4, MAX_BUCKETS_PER_DECADE)
    }

    /// Buckets per decade currently in use.
    pub fn buckets_per_decade(&self) -> usize {
        self.buckets_per_decade.load(Ordering::Relaxed)
    }

    /// Change the resolution. Existing samples are discarded because bucket
    /// boundaries move; the counter slots stay allocated.
    pub fn set_buckets_per_decade(&self, buckets_per_decade: usize) {
        let buckets = Self::clamp_buckets(buckets_per_decade);
        if buckets == self.buckets_per_decade() {
            return;
        }
        self.buckets_per_decade.store(buckets, Ordering::Relaxed);
        self.clear();
    }

    /// Number of bucket slots in use at the current resolution.
    fn active_slots(&self) -> usize {
        self.buckets_per_decade() * DECADES + 1
    }

    /// Record a latency sample from a `Duration`.
    pub fn record(&self, duration: Duration) {
        self.record_micros(duration.as_micros() as u64);
    }

    /// Record a latency sample in microseconds.
    pub fn record_micros(&self, micros: u64) {
        let index = self.bucket_index(micros);
        self.counts[index].fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(micros, Ordering::Relaxed);
        self.samples.fetch_add(1, Ordering::Relaxed);
        self.min_us.fetch_min(micros, Ordering::Relaxed);
        self.max_us.fetch_max(micros, Ordering::Relaxed);
    }

    fn bucket_index(&self, micros: u64) -> usize {
        if micros < MIN_US {
            return 0;
        }
        if micros >= MAX_US {
            return self.active_slots() - 1;
        }
        let per_decade = self.buckets_per_decade() as f64;
        let position = per_decade * (micros as f64).log10();
        let index = position as usize;
        index.min(self.active_slots() - 2)
    }

    /// Upper bound (`le`) of bucket `index`, in microseconds.
    fn bucket_upper_us(&self, index: usize) -> f64 {
        let per_decade = self.buckets_per_decade() as f64;
        10f64.powf((index + 1) as f64 / per_decade)
    }

    fn bucket_lower_us(&self, index: usize) -> f64 {
        if index == 0 {
            return 0.0;
        }
        let per_decade = self.buckets_per_decade() as f64;
        10f64.powf(index as f64 / per_decade)
    }

    /// Calculate arbitrary percentile (0.0 - 100.0) in microseconds.
    ///
    /// Samples above the covered range all share the overflow bucket, so the
    /// percentile inside it is interpolated geometrically between the last
    /// finite bound and the observed maximum. Returning the maximum outright
    /// (the previous behaviour) made p95 and p99 both report the slowest single
    /// query as soon as one multi-second sample appeared.
    pub fn percentile(&self, percentile: f64) -> u64 {
        let total = self.samples.load(Ordering::Relaxed);
        if total == 0 {
            return 0;
        }
        let clamped = percentile.clamp(0.0, 100.0);
        let target = (clamped / 100.0 * total as f64).ceil().max(1.0) as u64;
        let overflow = self.active_slots() - 1;
        let mut cumulative = 0u64;
        for index in 0..self.active_slots() {
            let bucket = self.counts[index].load(Ordering::Relaxed);
            if bucket == 0 {
                continue;
            }
            if cumulative + bucket >= target {
                let before = cumulative as f64;
                let fraction = (target as f64 - before) / bucket as f64;
                if index == overflow {
                    return self.interpolate_overflow(fraction);
                }
                let lower = self.bucket_lower_us(index);
                let upper = self.bucket_upper_us(index);
                let value = lower + (upper - lower) * fraction;
                // A bucket's upper bound can exceed the largest sample actually
                // seen, so the interpolated value is clamped to it: a percentile
                // must never read above the maximum.
                let max = self.max_us.load(Ordering::Relaxed);
                return (value.max(0.0) as u64).min(max);
            }
            cumulative += bucket;
        }
        self.max_us.load(Ordering::Relaxed)
    }

    /// Interpolate a percentile that falls inside the `+Inf` bucket.
    ///
    /// The bucket spans `[last_finite_bound, observed_max]`. Geometric
    /// interpolation matches the log-linear layout of the finite buckets and
    /// keeps ordering, so a p95 inside the tail still reads below `max`.
    fn interpolate_overflow(&self, fraction: f64) -> u64 {
        let max = self.max_us.load(Ordering::Relaxed);
        let lower = self.bucket_lower_us(self.active_slots() - 1);
        let upper = max as f64;
        if !(upper > lower) {
            return max;
        }
        let value = lower * (upper / lower).powf(fraction.clamp(0.0, 1.0));
        (value as u64).min(max)
    }

    /// Calculate P50 (median) in microseconds.
    pub fn p50(&self) -> u64 {
        self.percentile(50.0)
    }

    /// Calculate P95 in microseconds.
    pub fn p95(&self) -> u64 {
        self.percentile(95.0)
    }

    /// Calculate P99 in microseconds.
    pub fn p99(&self) -> u64 {
        self.percentile(99.0)
    }

    /// Average latency in microseconds.
    pub fn avg(&self) -> u64 {
        let samples = self.samples.load(Ordering::Relaxed);
        if samples == 0 {
            0
        } else {
            self.sum_us.load(Ordering::Relaxed) / samples
        }
    }

    /// Total recorded latency in microseconds.
    pub fn sum_us(&self) -> u64 {
        self.sum_us.load(Ordering::Relaxed)
    }

    /// Minimum observed latency in microseconds.
    pub fn min(&self) -> u64 {
        let min = self.min_us.load(Ordering::Relaxed);
        if min == u64::MAX {
            0
        } else {
            min
        }
    }

    /// Maximum observed latency in microseconds.
    pub fn max(&self) -> u64 {
        self.max_us.load(Ordering::Relaxed)
    }

    /// Number of recorded samples.
    pub fn count(&self) -> usize {
        self.samples.load(Ordering::Relaxed) as usize
    }

    /// Cumulative bucket edges as `(le_seconds, cumulative_count)`, `+Inf` last.
    pub fn buckets(&self) -> Vec<(f64, u64)> {
        let mut out = Vec::with_capacity(self.active_slots());
        let overflow = self.active_slots() - 1;
        let mut cumulative = 0u64;
        for index in 0..self.active_slots() {
            cumulative += self.counts[index].load(Ordering::Relaxed);
            if index == overflow {
                out.push((f64::INFINITY, cumulative));
            } else {
                out.push((self.bucket_upper_us(index) / 1_000_000.0, cumulative));
            }
        }
        out
    }

    /// Clear all samples.
    pub fn clear(&self) {
        for slot in self.counts.iter() {
            slot.store(0, Ordering::Relaxed);
        }
        self.sum_us.store(0, Ordering::Relaxed);
        self.samples.store(0, Ordering::Relaxed);
        self.min_us.store(u64::MAX, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
    }

    /// Raw per-bucket counts for a snapshot.
    ///
    /// Only the slots in use at the current resolution are returned, so a
    /// restored histogram keeps meaning the same bounds.
    pub fn export_counts(&self) -> Vec<u64> {
        (0..self.active_slots())
            .map(|index| self.counts[index].load(Ordering::Relaxed))
            .collect()
    }

    /// Restore raw per-bucket counts.
    ///
    /// Returns `false` when the snapshot was taken at a different resolution:
    /// the bucket bounds would not line up, so the caller keeps the empty
    /// histogram instead of recording samples under wrong bounds.
    pub fn import_counts(&self, counts: &[u64], sum_us: u64) -> bool {
        if counts.len() != self.active_slots() {
            return false;
        }
        for (index, value) in counts.iter().enumerate() {
            self.counts[index].store(*value, Ordering::Relaxed);
        }
        let samples: u64 = counts.iter().sum();
        self.samples.store(samples, Ordering::Relaxed);
        self.sum_us.store(sum_us, Ordering::Relaxed);
        // `max_us` is not recoverable from bucket counts either; the last
        // finite bucket bound is the tightest upper bound the snapshot holds.
        let bound = self.bucket_upper_us(self.active_slots() - 2) as u64;
        self.max_us.store(
            if samples == 0 { 0 } else { bound.min(sum_us) },
            Ordering::Relaxed,
        );
        // `min_us` is not recoverable from bucket counts; reporting the
        // first finite bucket bound beats reporting an out-of-range sentinel.
        self.min_us.store(0, Ordering::Relaxed);
        true
    }

    /// Human-readable summary for logs.
    pub fn report(&self) -> String {
        format!(
            "Latency Stats ({} samples): avg={}us, min={}us, max={}us, P50={}us, P95={}us, P99={}us",
            self.count(),
            self.avg(),
            self.min(),
            self.max(),
            self.p50(),
            self.p95(),
            self.p99()
        )
    }
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_histogram_reports_zero() {
        let histogram = LatencyHistogram::new();
        assert_eq!(histogram.count(), 0);
        assert_eq!(histogram.avg(), 0);
        assert_eq!(histogram.min(), 0);
        assert_eq!(histogram.max(), 0);
        assert_eq!(histogram.p50(), 0);
    }

    #[test]
    fn percentiles_track_reference_values() {
        let histogram = LatencyHistogram::new();
        for micros in 1..=10_000u64 {
            histogram.record_micros(micros);
        }
        let p50 = histogram.p50() as f64;
        let p95 = histogram.p95() as f64;
        let p99 = histogram.p99() as f64;
        assert!((p50 - 5_000.0).abs() < 600.0, "p50={p50}");
        assert!((p95 - 9_500.0).abs() < 900.0, "p95={p95}");
        assert!((p99 - 9_900.0).abs() < 900.0, "p99={p99}");
        assert!(p50 <= p95 && p95 <= p99);
    }

    #[test]
    fn buckets_are_monotonic_and_end_at_infinity() {
        let histogram = LatencyHistogram::new();
        histogram.record_micros(10);
        histogram.record_micros(100_000);
        // Beyond the covered range, so it must land in the overflow bucket.
        histogram.record_micros(500_000_000);
        let buckets = histogram.buckets();
        assert_eq!(buckets.last().map(|(le, _)| *le), Some(f64::INFINITY));
        assert_eq!(buckets.last().map(|(_, count)| *count), Some(3));
        let mut previous = 0.0;
        let mut previous_count = 0;
        for (le, count) in buckets {
            assert!(le > previous || le.is_infinite());
            assert!(count >= previous_count);
            previous = le;
            previous_count = count;
        }
    }

    #[test]
    fn multi_second_samples_stay_ordered() {
        let histogram = LatencyHistogram::new();
        // One sample per bucket up to a second, then a multi-second tail.
        for micros in 1..=10_000u64 {
            histogram.record_micros(micros);
        }
        histogram.record_micros(3_000_000);
        histogram.record_micros(60_000_000);

        let p50 = histogram.p50();
        let p95 = histogram.p95();
        let p99 = histogram.p99();
        assert!(p50 < 10_000, "p50 must stay in the fast range, got {p50}");
        // 95% of the samples are still sub-millisecond: p95 must not be the max.
        assert!(
            p95 < 1_000_000,
            "p95 collapsed onto the tail: {p95}us (max {}us)",
            histogram.max()
        );
        assert!(p95 <= p99, "p95={p95} p99={p99}");
        assert!(p99 <= histogram.max(), "p99={p99} max={}", histogram.max());
    }

    #[test]
    fn tail_only_samples_are_interpolated_not_clamped() {
        let histogram = LatencyHistogram::new();
        // Half the samples sit in the covered range, half overflow it.
        for _ in 0..10 {
            histogram.record_micros(2_000_000);
        }
        for _ in 0..10 {
            histogram.record_micros(500_000_000);
        }

        let p50 = histogram.p50();
        let p95 = histogram.p95();
        assert!(p50 < p95, "p50={p50} p95={p95}");
        // Interpolation keeps the percentile strictly below the observed max.
        assert!(
            p95 < histogram.max(),
            "p95={p95} should stay below max={}",
            histogram.max()
        );
    }

    #[test]
    fn sum_and_count_feed_average() {
        let histogram = LatencyHistogram::new();
        histogram.record(Duration::from_micros(100));
        histogram.record(Duration::from_micros(300));
        assert_eq!(histogram.count(), 2);
        assert_eq!(histogram.sum_us(), 400);
        assert_eq!(histogram.avg(), 200);
        assert_eq!(histogram.min(), 100);
        assert_eq!(histogram.max(), 300);
    }

    #[test]
    fn clear_resets_every_series() {
        let histogram = LatencyHistogram::new();
        histogram.record_micros(500);
        histogram.clear();
        assert_eq!(histogram.count(), 0);
        assert_eq!(histogram.sum_us(), 0);
        assert!(histogram.buckets().iter().all(|(_, count)| *count == 0));
    }

    #[test]
    fn resolution_change_resets_samples() {
        let histogram = LatencyHistogram::with_buckets_per_decade(8);
        histogram.record_micros(1_000);
        histogram.set_buckets_per_decade(16);
        assert_eq!(histogram.buckets_per_decade(), 16);
        assert_eq!(histogram.count(), 0);
    }
}
