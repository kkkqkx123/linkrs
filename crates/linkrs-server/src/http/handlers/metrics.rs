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
use linkrs_metrics::{MetricKind, MetricType, StatsManager};

const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Name of the query latency histogram family.
const QUERY_LATENCY_HISTOGRAM: &str = "linkrs_query_duration_seconds";
/// Duration of one WAL fsync.
const WAL_FSYNC_HISTOGRAM: &str = "linkrs_wal_fsync_duration_seconds";
/// Duration of one transaction commit, including its fsync.
const TXN_COMMIT_HISTOGRAM: &str = "linkrs_txn_commit_duration_seconds";
/// Time a statement waited for a lock or snapshot.
const LOCK_WAIT_HISTOGRAM: &str = "linkrs_lock_wait_duration_seconds";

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
    let body = render_prometheus(&stats);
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
    stats.refresh_derived_metrics();

    let mut families: BTreeMap<&'static str, Family> = BTreeMap::new();

    for (metric_type, value) in stats.get_all_metrics() {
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

    push_query_latency_histogram(&mut out, stats);
    push_histogram(
        &mut out,
        WAL_FSYNC_HISTOGRAM,
        "WAL fsync duration in seconds.",
        stats.wal_fsync_buckets(),
        stats.wal_fsync_sum_us(),
        stats.wal_fsync_count(),
    );
    push_histogram(
        &mut out,
        TXN_COMMIT_HISTOGRAM,
        "Transaction commit duration in seconds, including its fsync.",
        stats.txn_commit_buckets(),
        stats.txn_commit_sum_us(),
        stats.txn_commit_count(),
    );
    push_histogram(
        &mut out,
        LOCK_WAIT_HISTOGRAM,
        "Time a statement waited for a lock or snapshot, in seconds.",
        stats.lock_wait_buckets(),
        stats.lock_wait_sum_us(),
        stats.lock_wait_count(),
    );
    // Transport view: requests that never reached the engine have no counter
    // inside `StatsManager`, so the middleware keeps its own registry.
    crate::observability::http_metrics::global().render(&mut out);
    push_error_families(&mut out, stats);
    push_aggregated_families(&mut out, stats);

    out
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

fn push_query_latency_histogram(out: &mut String, stats: &StatsManager) {
    push_histogram(
        out,
        QUERY_LATENCY_HISTOGRAM,
        "Query wall-clock duration in seconds.",
        stats.query_latency_buckets(),
        stats.query_latency_sum_us(),
        stats.query_latency_snapshot().count,
    );
}

/// Append one histogram family: `_bucket{le}`, `_sum` and `_count`.
///
/// Bucket bounds arrive as seconds and the sum as microseconds, so the unit
/// conversion lives here instead of at each call site.
fn push_histogram(
    out: &mut String,
    name: &str,
    help: &str,
    buckets: Vec<(f64, u64)>,
    sum_us: u64,
    count: usize,
) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" histogram\n");
    for (le, cumulative) in buckets {
        let label = if le.is_infinite() {
            "+Inf".to_string()
        } else {
            format!("{le}")
        };
        push_sample(
            out,
            &format!("{name}_bucket"),
            &format!("le=\"{label}\""),
            cumulative,
        );
    }
    push_sample(
        out,
        &format!("{name}_sum"),
        "",
        sum_us as f64 / 1_000_000.0,
    );
    push_sample(out, &format!("{name}_count"), "", count);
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
        assert!(body.contains(&format!("{QUERY_LATENCY_HISTOGRAM}_bucket{{le=\"+Inf\"}} 10")));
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
    fn escape_label_handles_quotes_and_backslashes() {
        assert_eq!(escape_label("plain"), "plain");
        assert_eq!(escape_label("a\"b"), "a\\\"b");
        assert_eq!(escape_label("a\\b"), "a\\\\b");
        assert_eq!(escape_label("a\nb"), "a\\nb");
    }
}
