//! Cost of recording one query into `StatsManager`.
//!
//! The overhead numbers drive a simple question: how much throughput does
//! monitoring cost? Comparing `monitoring_on` with `monitoring_off` (and with a
//! bare `AtomicU64` increment) keeps that answer measurable instead of assumed.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use linkrs_metrics::{MetricType, QueryMetrics, QueryProfile, StatsManager};
use std::time::Instant;

fn query_metrics(rows: usize) -> QueryMetrics {
    let mut metrics = QueryMetrics::new();
    metrics.parse_time_us = 120;
    metrics.validate_time_us = 30;
    metrics.plan_time_us = 210;
    metrics.optimize_time_us = 80;
    metrics.execute_time_us = 1_800;
    metrics.statistics_time_us = 40;
    metrics.total_time_us = 2_280;
    metrics.set_plan_node_count(7);
    metrics.set_result_row_count(rows);
    metrics
}

fn profile(session_id: i64, text: &str, total_us: u64) -> QueryProfile {
    let mut profile = QueryProfile::new(session_id, text.to_string());
    profile.total_duration_us = total_us;
    profile.stages.execute_us = total_us;
    profile.result_count = 10;
    profile
}

fn bench_record_query(c: &mut Criterion) {
    let mut group = c.benchmark_group("metrics_overhead");
    group.sample_size(100);

    // Floor: a single relaxed atomic increment.
    group.bench_function("baseline_atomic_increment", |b| {
        let stats = StatsManager::new();
        b.iter(|| {
            stats.add_value(black_box(MetricType::NumQueries));
        });
    });

    // Metrics only (counters + latency histogram).
    group.bench_function("record_query_metrics", |b| {
        let stats = StatsManager::new();
        let metrics = query_metrics(10);
        b.iter(|| {
            stats.record_query_metrics(black_box(&metrics));
        });
    });

    // Same call with monitoring off: one branch and a return.
    group.bench_function("record_query_metrics_when_disabled", |b| {
        let stats = StatsManager::with_config(false, 1000, 1_000_000);
        let metrics = query_metrics(10);
        b.iter(|| {
            stats.record_query_metrics(black_box(&metrics));
        });
    });

    // Full record: metrics + portrait + timeseries + pattern aggregation.
    //
    // Criterion's `iter_batched` includes the setup in the reported time, so
    // these two numbers carry the cost of building one `QueryProfile`
    // (~45ns, an id plus one string) that production never pays twice.
    // `iter_batched` keeps the profile clone (the engine hands over an owned
    // profile) out of the measurement, so this is the real per-query cost.
    group.bench_function("record_query_metrics_and_profile", |b| {
        let stats = StatsManager::new();
        stats.set_timeseries_capacity(3600);
        let metrics = query_metrics(10);
        b.iter_batched(
            || profile(1, "MATCH (n:Person) WHERE n.id = 1 RETURN n", 2_280),
            |profile| {
                stats.record_query_metrics(black_box(&metrics));
                // The profile is moved, not copied: black_box on a by-value
                // struct would add a memcpy the engine never pays.
                stats.record_query_profile(profile);
            },
            BatchSize::LargeInput,
        );
    });

    // Monitoring off: the switch must actually remove the work.
    group.bench_function("record_with_monitoring_disabled", |b| {
        let stats = StatsManager::with_config(false, 1000, 1_000_000);
        let metrics = query_metrics(10);
        b.iter_batched(
            || profile(2, "MATCH (n) RETURN n", 2_280),
            |profile| {
                stats.record_query_metrics(black_box(&metrics));
                stats.record_query_profile(profile);
            },
            BatchSize::LargeInput,
        );
    });

    // Portrait lookup must not scan the ring.
    group.bench_function("portrait_lookup_by_trace_id", |b| {
        let stats = StatsManager::with_config(true, 1000, 1_000_000);
        let mut last_trace_id = String::new();
        for index in 0..1000i64 {
            let mut entry = profile(index, "MATCH (n) RETURN n", 1_000);
            entry.trace_id = format!("trace-{index}");
            last_trace_id = entry.trace_id.clone();
            stats.record_query_profile(entry);
        }
        b.iter(|| {
            black_box(stats.get_query_profile(black_box(&last_trace_id)));
        });
    });

    group.finish();
}

fn bench_render(c: &mut Criterion) {
    let mut group = c.benchmark_group("metrics_export");
    group.sample_size(50);
    group.bench_function("collect_all_metrics", |b| {
        let stats = StatsManager::new();
        for metric_type in MetricType::ALL {
            stats.add_value_with_amount(metric_type, 1);
        }
        b.iter(|| {
            black_box(stats.get_all_metrics());
        });
    });
    group.finish();
}

/// Report the wall-clock cost of one recorded query in nanoseconds.
///
/// Criterion owns the statistical comparison; this single number is what goes
/// into review notes and the acceptance gate.
pub fn measure_single_query_nanos() -> f64 {
    let stats = StatsManager::new();
    let metrics = query_metrics(10);
    let profile = profile(1, "MATCH (n) RETURN n", 2_280);
    let iterations = 10_000u32;
    let start = Instant::now();
    for _ in 0..iterations {
        stats.record_query_metrics(&metrics);
        stats.record_query_profile(profile.clone());
    }
    start.elapsed().as_nanos() as f64 / f64::from(iterations)
}

criterion_group!(benches, bench_record_query, bench_render);
criterion_main!(benches);
