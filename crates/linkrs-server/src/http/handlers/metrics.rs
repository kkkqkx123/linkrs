//! Prometheus metrics endpoint.
//!
//! Renders the live `StatsManager` state in the Prometheus text exposition
//! format so generic monitoring stacks can scrape this instance next to the
//! JSON statistics API.
//!
//! Rules the renderer follows:
//!
//! * every family carries `# HELP` and `# TYPE` and is emitted once, grouped by
//!   series name, so global / space / index samples of one family share a
//!   header;
//! * values are converted to base units by [`MetricType::export_value`]
//!   (seconds, bytes, ratio), so dashboards never rescale;
//! * the latency distribution is exported as a real histogram
//!   (`_bucket{le}`, `_sum`, `_count`), which is the only shape that can be
//!   aggregated across instances with `histogram_quantile`.

use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
};
use std::collections::BTreeMap;

use crate::http::{error::HttpError, state::AppState};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};
use linkrs_metrics::{LatencyHistogram, MetricKind, MetricType, StatsManager};

const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Name of the query latency histogram family.
const QUERY_LATENCY_HISTOGRAM: &str = "linkrs_query_duration_seconds";
/// Query latency split by statement class.
const STATEMENT_LATENCY_HISTOGRAM: &str = "linkrs_query_duration_by_statement_seconds";

/// Histogram families rendered from the manager's registry.
///
/// The first element must match a key returned by `StatsManager::histograms`;
/// `histogram_registry_is_fully_exported` asserts the two lists stay aligned, so
/// a histogram added to the manager cannot silently miss the export.
const HISTOGRAM_FAMILIES: &[(&str, &str, &str)] = &[
    (
        "query_latency",
        QUERY_LATENCY_HISTOGRAM,
        "Query wall-clock duration in seconds.",
    ),
    (
        "search_latency",
        "linkrs_search_duration_seconds",
        "Full-text search duration in seconds.",
    ),
    (
        "wal_fsync",
        "linkrs_wal_fsync_duration_seconds",
        "WAL fsync duration in seconds.",
    ),
    (
        "txn_commit",
        "linkrs_txn_commit_duration_seconds",
        "Transaction commit duration in seconds, including its fsync.",
    ),
    (
        "lock_wait",
        "linkrs_lock_wait_duration_seconds",
        "Time a statement waited for a lock or snapshot, in seconds.",
    ),
    (
        "storage_read",
        "linkrs_storage_read_duration_seconds",
        "Storage read duration in seconds.",
    ),
    (
        "storage_write",
        "linkrs_storage_write_duration_seconds",
        "Storage write duration in seconds.",
    ),
    (
        "checkpoint",
        "linkrs_checkpoint_duration_seconds",
        "Checkpoint wall clock in seconds.",
    ),
];

#[utoipa::path(
    get,
    path = "/v1/metrics",
    operation_id = "get_v1_metrics",
    tag = "Statistics",
    responses(
        (status = 200, description = "Prometheus metrics in the text exposition format"),
        (status = 401, description = "Metrics token or session missing"),
        (status = 403, description = "Metrics token invalid or session not admin"),
        (status = 500, description = "Internal error")
    )
)]
/// Serve all collected metrics in the Prometheus text format.
pub async fn metrics<
    S: StorageClient
        + StorageSchemaContextOps
        + StorageSyncContextOps
        + StorageOperationContextOps
        + Clone
        + Send
        + Sync
        + 'static,
>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    authorize(&state, &headers)?;
    let stats = state.server.get_stats_manager().clone();
    // Live session count lives in the session manager, not the metric store:
    // reading it here keeps the async call out of the render path.
    let active_sessions = state
        .server
        .get_session_manager()
        .active_session_count()
        .await;
    let body = render_prometheus_with_sessions(&stats, Some(active_sessions as u64));
    Ok(([(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body).into_response())
}

/// Enforce the configured scrape policy.
///
/// Space names appear as label values, so an instance on a shared network
/// needs a way to keep the endpoint private; a scraper can only send a bearer
/// token, hence the three modes rather than "admin only".
fn authorize<S>(state: &AppState<S>, headers: &HeaderMap) -> Result<(), HttpError>
where
    S: StorageClient
        + StorageSchemaContextOps
        + StorageSyncContextOps
        + StorageOperationContextOps
        + Clone
        + Send
        + Sync
        + 'static,
{
    use linkrs_config::MetricsAccess;

    let (access, expected) = {
        let config = state.server.get_config();
        (
            config.monitoring.metrics_access,
            config.monitoring.metrics_token.clone(),
        )
    };

    match access {
        MetricsAccess::Public => Ok(()),
        MetricsAccess::Token => {
            let presented = headers
                .get("x-metrics-token")
                .and_then(|value| value.to_str().ok())
                .map(|value| value.to_string())
                .or_else(|| {
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.strip_prefix("Bearer "))
                        .map(|value| value.to_string())
                });
            match presented {
                Some(token) if token == expected => Ok(()),
                Some(_) => Err(HttpError::forbidden("Invalid metrics token")),
                None => Err(HttpError::unauthorized("Metrics token required")),
            }
        }
        MetricsAccess::Admin => {
            let session_id = headers
                .get("x-session-id")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<i64>().ok())
                .ok_or_else(|| HttpError::unauthorized("Session required"))?;
            super::authz::require_admin_session(state, session_id)?;
            Ok(())
        }
    }
}

/// One family of samples sharing a name, help text and type.
struct Family {
    help: &'static str,
    kind: MetricKind,
    samples: Vec<(String, f64)>,
}

impl Family {
    fn new(help: &'static str, kind: MetricKind) -> Self {
        Self {
            help,
            kind,
            samples: Vec::new(),
        }
    }
}

/// Render the Prometheus exposition body for one `StatsManager`.
///
/// Families are emitted in name order so scrapers and tests see identical
/// output for identical counter values.
pub(crate) fn render_prometheus(stats: &StatsManager) -> String {
    render_prometheus_with_sessions(stats, None)
}

/// Render the exposition body, optionally with a live session count.
///
/// The count comes from the session manager because `StatsManager` cannot see
/// it (the session registry lives above the metrics crate in the DAG).
pub(crate) fn render_prometheus_with_sessions(
    stats: &StatsManager,
    active_sessions: Option<u64>,
) -> String {
    stats.refresh_derived_metrics();

    let mut families: BTreeMap<&'static str, Family> = BTreeMap::new();

    for (metric_type, value) in stats.get_all_metrics() {
        // Rendered from the session manager below with a live value; exporting
        // the stored gauge here as well would emit the family twice.
        if metric_type == MetricType::ActiveSessions {
            continue;
        }
        let family = families
            .entry(metric_type.prometheus_name())
            .or_insert_with(|| Family::new(metric_type.help(), metric_type.kind()));
        family
            .samples
            .push((String::new(), metric_type.export_value(value)));
    }

    let mut spaces: Vec<(String, Vec<(MetricType, u64)>)> = stats
        .all_space_metrics()
        .into_iter()
        .map(|(space, metrics)| {
            let mut entries: Vec<(MetricType, u64)> = metrics.into_iter().collect();
            entries.sort_by_key(|(metric, _)| metric.prometheus_name());
            (space, entries)
        })
        .collect();
    spaces.sort_by(|left, right| left.0.cmp(&right.0));
    for (space, metrics) in spaces {
        for (metric_type, value) in metrics {
            let family = families
                .entry(metric_type.prometheus_name())
                .or_insert_with(|| Family::new(metric_type.help(), metric_type.kind()));
            family.samples.push((
                format!("space=\"{}\"", escape_label(&space)),
                metric_type.export_value(value),
            ));
        }
    }

    // Per-index series were only visible through the JSON API before; without
    // them a dashboard cannot tell two indexes' scan rates apart.
    let mut indexes: Vec<(String, Vec<(MetricType, u64)>)> = stats
        .all_index_metrics()
        .into_iter()
        .map(|(index, metrics)| {
            let mut entries: Vec<(MetricType, u64)> = metrics.into_iter().collect();
            entries.sort_by_key(|(metric, _)| metric.prometheus_name());
            (index, entries)
        })
        .collect();
    indexes.sort_by(|left, right| left.0.cmp(&right.0));
    for (index, metrics) in indexes {
        for (metric_type, value) in metrics {
            let family = families
                .entry(metric_type.prometheus_name())
                .or_insert_with(|| Family::new(metric_type.help(), metric_type.kind()));
            family.samples.push((
                format!("index=\"{}\"", escape_label(&index)),
                metric_type.export_value(value),
            ));
        }
    }

    let mut out = String::with_capacity(16 * 1024);
    for (name, family) in &families {
        push_family(&mut out, name, family);
    }

    push_histogram_families(&mut out, stats);
    push_statement_histogram(&mut out, stats);
    // Transport view: requests that never reached the engine have no counter
    // inside `StatsManager`, so the middleware keeps its own registry.
    crate::observability::http_metrics::global().render(&mut out);
    crate::observability::process_metrics::render(&mut out);
    push_process_families(&mut out, stats, active_sessions);
    push_error_families(&mut out, stats);
    push_aggregated_families(&mut out, stats);

    out
}

/// Append every histogram the manager exposes.
fn push_histogram_families(out: &mut String, stats: &StatsManager) {
    let histograms = stats.histograms();
    for (key, family, help) in HISTOGRAM_FAMILIES {
        if let Some((_, histogram)) = histograms.iter().find(|(name, _)| name == key) {
            push_histogram(
                out,
                family,
                help,
                "",
                histogram.buckets(),
                histogram.sum_us(),
                histogram.count(),
            );
        }
    }
}

/// Append the per-statement latency family.
///
/// One family with a `statement_type` label rather than twelve families: the
/// label is a closed enum, so cardinality is bounded and `sum by (le)` still
/// works across classes.
fn push_statement_histogram(out: &mut String, stats: &StatsManager) {
    let mut series: Vec<(&'static str, &LatencyHistogram)> = stats
        .statement_histograms()
        .into_iter()
        .filter(|(_, histogram)| histogram.count() > 0)
        .collect();
    if series.is_empty() {
        return;
    }
    series.sort_by_key(|(key, _)| *key);

    push_histogram_header(
        out,
        STATEMENT_LATENCY_HISTOGRAM,
        "Query wall-clock duration in seconds, by statement class.",
    );
    for (key, histogram) in series {
        let label = key.strip_prefix("statement:").unwrap_or(key);
        push_histogram_series(
            out,
            STATEMENT_LATENCY_HISTOGRAM,
            &format!("statement_type=\"{}\",", escape_label(label)),
            histogram.buckets(),
            histogram.sum_us(),
            histogram.count(),
        );
    }
}

/// Process metadata: build version, restart boundary and the live session count.
fn push_process_families(out: &mut String, stats: &StatsManager, active_sessions: Option<u64>) {
    out.push_str("# HELP linkrs_build_info Build information of this server.\n");
    out.push_str("# TYPE linkrs_build_info gauge\n");
    push_sample(
        out,
        "linkrs_build_info",
        &format!("version=\"{}\"", escape_label(env!("CARGO_PKG_VERSION"))),
        1,
    );

    out.push_str(
        "# HELP process_start_time_seconds Start time of this process since the Unix epoch, in seconds.\n",
    );
    out.push_str("# TYPE process_start_time_seconds gauge\n");
    push_sample(
        out,
        "process_start_time_seconds",
        "",
        stats.started_at_secs(),
    );

    if let Some(active) = active_sessions {
        out.push_str("# HELP linkrs_active_sessions Sessions currently signed in.\n");
        out.push_str("# TYPE linkrs_active_sessions gauge\n");
        push_sample(out, "linkrs_active_sessions", "", active);
    }
}

fn push_family(out: &mut String, name: &str, family: &Family) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(family.help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(match family.kind {
        MetricKind::Counter => "counter",
        MetricKind::Gauge => "gauge",
    });
    out.push('\n');
    for (labels, value) in &family.samples {
        push_sample(out, name, labels, *value);
    }
}

/// Append one histogram family: `_bucket{le}`, `_sum` and `_count`.
///
/// Bucket bounds arrive as seconds and the sum as microseconds, so the unit
/// conversion lives here instead of at each call site. `extra_labels` carries
/// the dimension labels that precede `le` (empty for the global families).
fn push_histogram(
    out: &mut String,
    name: &str,
    help: &str,
    extra_labels: &str,
    buckets: Vec<(f64, u64)>,
    sum_us: u64,
    count: usize,
) {
    push_histogram_header(out, name, help);
    push_histogram_series(out, name, extra_labels, buckets, sum_us, count);
}

/// Emit `# HELP`/`# TYPE` once for a family that may carry many series.
fn push_histogram_header(out: &mut String, name: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" histogram\n");
}

/// Emit the series of one histogram sample set.
fn push_histogram_series(
    out: &mut String,
    name: &str,
    extra_labels: &str,
    buckets: Vec<(f64, u64)>,
    sum_us: u64,
    count: usize,
) {
    let dimension = extra_labels.trim_end_matches(',');
    for (le, cumulative) in buckets {
        let label = format_bucket_bound(le);
        let labels = if extra_labels.is_empty() {
            format!("le=\"{label}\"")
        } else {
            format!("{extra_labels}le=\"{label}\"")
        };
        push_sample(out, &format!("{name}_bucket"), &labels, cumulative);
    }
    push_sample(
        out,
        &format!("{name}_sum"),
        dimension,
        sum_us as f64 / 1_000_000.0,
    );
    push_sample(out, &format!("{name}_count"), dimension, count);
}

/// Format a bucket bound for the `le` label.
///
/// The bounds are computed as `10^(i/k)`, so the raw `f64` formatting produced
/// values like `0.0000011547819846894582`. Six significant digits keep the
/// bound readable and stable while staying within a nanosecond of the real edge.
fn format_bucket_bound(le: f64) -> String {
    if le.is_infinite() {
        return "+Inf".to_string();
    }
    if le == 0.0 {
        return "0".to_string();
    }
    if le < 1e-3 {
        format!("{le:.3e}")
    } else {
        let formatted = format!("{le:.6}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_string()
    }
}

fn push_error_families(out: &mut String, stats: &StatsManager) {
    let errors = stats.error_snapshot();
    out.push_str("# HELP linkrs_query_errors_total Failed queries by error class.\n");
    out.push_str("# TYPE linkrs_query_errors_total counter\n");
    push_sample(out, "linkrs_query_errors_total", "", errors.total_errors);

    let mut by_type: Vec<(String, u64)> = errors.errors_by_type.into_iter().collect();
    by_type.sort_by(|left, right| left.0.cmp(&right.0));
    if !by_type.is_empty() {
        out.push_str("# HELP linkrs_query_errors_by_type_total Failed queries per error type.\n");
        out.push_str("# TYPE linkrs_query_errors_by_type_total counter\n");
        for (error_type, count) in by_type {
            push_sample(
                out,
                "linkrs_query_errors_by_type_total",
                &format!("type=\"{}\"", escape_label(&error_type)),
                count,
            );
        }
    }

    let mut by_phase: Vec<(String, u64)> = errors.errors_by_phase.into_iter().collect();
    by_phase.sort_by(|left, right| left.0.cmp(&right.0));
    if !by_phase.is_empty() {
        out.push_str("# HELP linkrs_query_errors_by_phase_total Failed queries per phase.\n");
        out.push_str("# TYPE linkrs_query_errors_by_phase_total counter\n");
        for (phase, count) in by_phase {
            push_sample(
                out,
                "linkrs_query_errors_by_phase_total",
                &format!("phase=\"{}\"", escape_label(&phase)),
                count,
            );
        }
    }
}

fn push_aggregated_families(out: &mut String, stats: &StatsManager) {
    out.push_str(
        "# HELP linkrs_aggregated_queries_total Queries folded into the pattern aggregator.\n",
    );
    out.push_str("# TYPE linkrs_aggregated_queries_total counter\n");
    push_sample(
        out,
        "linkrs_aggregated_queries_total",
        "",
        stats.get_total_aggregated_queries(),
    );

    out.push_str(
        "# HELP linkrs_aggregated_slow_queries_total Slow queries folded into the pattern aggregator.\n",
    );
    out.push_str("# TYPE linkrs_aggregated_slow_queries_total counter\n");
    push_sample(
        out,
        "linkrs_aggregated_slow_queries_total",
        "",
        stats.get_total_aggregated_slow_queries(),
    );
}

/// Append one `name{labels} value` line.
fn push_sample(out: &mut String, name: &str, labels: &str, value: impl std::fmt::Display) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        out.push_str(labels);
        out.push('}');
    }
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

/// Escape a label value for the Prometheus text format.
fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_metrics::{ErrorType, QueryMetrics, QueryPhase, QueryProfile};

    fn populated() -> StatsManager {
        let stats = StatsManager::new();
        stats.add_value_with_amount(MetricType::NumMatchQueries, 3);
        stats.add_space_metric("default", MetricType::NumQueries);
        stats.add_index_metric("space_1.idx", MetricType::NumSearchQueries);
        stats.record_error(ErrorType::ParseError, QueryPhase::Parse);

        for i in 1..=10u64 {
            let mut profile = QueryProfile::new(i as i64, format!("MATCH (n) RETURN {i}"));
            profile.total_duration_us = i * 1000;
            stats.record_query_profile(profile);

            let mut metrics = QueryMetrics::new();
            metrics.total_time_us = i * 1000;
            stats.record_query_metrics(&metrics);
        }
        stats
    }

    #[test]
    fn every_family_declares_help_and_type_once() {
        let body = render_prometheus(&populated());
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        for line in body.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let name = rest.split_whitespace().next().unwrap_or_default();
                *seen.entry(name).or_insert(0) += 1;
            }
        }
        assert!(!seen.is_empty());
        for (name, count) in seen {
            assert_eq!(count, 1, "duplicate # TYPE for {name}");
            assert!(
                body.contains(&format!("# HELP {name} ")),
                "missing # HELP for {name}"
            );
        }
    }

    #[test]
    fn counters_export_in_base_units() {
        let stats = StatsManager::new();
        stats.add_value_with_amount(MetricType::QueryTotalTimeUs, 2_500_000);
        stats.add_value(MetricType::NumQueries);
        let body = render_prometheus(&stats);
        assert!(
            body.contains("# TYPE linkrs_query_total_time_seconds_total counter"),
            "{body}"
        );
        assert!(
            body.contains("linkrs_query_total_time_seconds_total 2.5"),
            "{body}"
        );
    }

    #[test]
    fn latency_is_a_real_histogram() {
        let body = render_prometheus(&populated());
        assert!(body.contains(&format!("# TYPE {QUERY_LATENCY_HISTOGRAM} histogram")));
        assert!(body.contains(&format!("{QUERY_LATENCY_HISTOGRAM}_bucket{{le=\"")));
        assert!(body.contains(&format!(
            "{QUERY_LATENCY_HISTOGRAM}_bucket{{le=\"+Inf\"}} 10"
        )));
        assert!(body.contains(&format!("{QUERY_LATENCY_HISTOGRAM}_sum ")));
        assert!(body.contains(&format!("{QUERY_LATENCY_HISTOGRAM}_count 10")));
        // The pseudo-summary shape is gone.
        assert!(!body.contains("quantile="));
    }

    #[test]
    fn space_and_index_dimensions_are_exported() {
        let body = render_prometheus(&populated());
        assert!(body.contains("space=\"default\""), "{body}");
        assert!(body.contains("index=\"space_1.idx\""), "{body}");
    }

    #[test]
    fn derived_gauges_are_not_exported() {
        let body = render_prometheus(&populated());
        assert!(!body.contains("aggregated_qps"));
        assert!(!body.contains("_permille"));
    }

    #[test]
    fn render_prometheus_is_deterministic() {
        let build = || {
            let stats = StatsManager::new();
            stats.add_value_with_amount(MetricType::NumQueries, 1);
            stats.add_space_metric("b_space", MetricType::NumQueries);
            stats.add_space_metric("a_space", MetricType::NumQueries);
            render_prometheus(&stats)
        };
        assert_eq!(build(), build(), "rendering must be stable");
    }

    #[test]
    fn histogram_registry_is_fully_exported() {
        let stats = StatsManager::new();
        let exported: Vec<&str> = HISTOGRAM_FAMILIES.iter().map(|(key, _, _)| *key).collect();
        for (key, _) in stats.histograms() {
            if key.starts_with("statement:") {
                continue;
            }
            assert!(
                exported.contains(&key),
                "histogram '{key}' is recorded but never exported"
            );
        }
        // Every configured family must resolve to a real histogram.
        for (key, _, _) in HISTOGRAM_FAMILIES {
            assert!(
                stats.histogram(key).is_some(),
                "unknown histogram key '{key}'"
            );
        }
    }

    #[test]
    fn statement_latency_uses_one_family_with_a_label() {
        let stats = StatsManager::new();
        let mut profile = QueryProfile::new(1, "MATCH (n:Person) RETURN n".to_string());
        profile.total_duration_us = 2_500;
        stats.record_query_profile(profile);

        let body = render_prometheus(&stats);
        let family = STATEMENT_LATENCY_HISTOGRAM;
        assert!(
            body.contains(&format!("# TYPE {family} histogram")),
            "{body}"
        );
        assert_eq!(
            body.matches(&format!("# TYPE {family} ")).count(),
            1,
            "the family header must be emitted once, not per statement class"
        );
        assert!(
            body.contains(&format!("{family}_count{{statement_type=\"match\"}} 1")),
            "{body}"
        );
    }

    #[test]
    fn bucket_bounds_are_readable() {
        assert_eq!(format_bucket_bound(f64::INFINITY), "+Inf");
        assert_eq!(format_bucket_bound(0.0), "0");
        assert_eq!(format_bucket_bound(1.0), "1");
        assert_eq!(format_bucket_bound(0.001), "0.001");
        // Sub-millisecond bounds switch to scientific notation instead of
        // printing seventeen digits.
        let tiny = format_bucket_bound(0.0000011547819846894582);
        assert_eq!(tiny, "1.155e-6", "{tiny}");
    }

    #[test]
    fn build_info_and_process_start_time_are_exported() {
        let body = render_prometheus(&StatsManager::new());
        assert!(body.contains("# TYPE linkrs_build_info gauge"), "{body}");
        assert!(
            body.contains(&format!(
                "linkrs_build_info{{version=\"{}\"}} 1",
                env!("CARGO_PKG_VERSION")
            )),
            "{body}"
        );
        assert!(
            body.contains("# TYPE process_start_time_seconds gauge"),
            "{body}"
        );
    }

    #[test]
    fn session_gauge_only_appears_with_a_live_count() {
        let stats = StatsManager::new();
        assert!(!render_prometheus(&stats).contains("linkrs_active_sessions"));

        let body = render_prometheus_with_sessions(&stats, Some(3));
        assert!(
            body.contains("# TYPE linkrs_active_sessions gauge"),
            "{body}"
        );
        assert!(body.contains("linkrs_active_sessions 3"), "{body}");
        // The stored gauge is skipped so the family is never emitted twice.
        assert_eq!(
            body.matches("# TYPE linkrs_active_sessions ").count(),
            1,
            "{body}"
        );
        assert_eq!(
            body.matches("linkrs_active_sessions 3").count(),
            1,
            "{body}"
        );
    }

    #[test]
    fn escape_label_handles_quotes_and_backslashes() {
        assert_eq!(escape_label("plain"), "plain");
        assert_eq!(escape_label("a\"b"), "a\\\"b");
        assert_eq!(escape_label("a\\b"), "a\\\\b");
        assert_eq!(escape_label("a\nb"), "a\\nb");
    }
}
