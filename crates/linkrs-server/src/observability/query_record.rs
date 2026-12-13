//! One recorder for query paths the engine cannot profile itself.
//!
//! Materialized executions are recorded inside `QueryApi`, so HTTP unary, batch
//! and gRPC unary all inherit one portrait each. Streamed executions are
//! consumed after the engine returns, which means the transport is the only
//! place that knows the end-to-end wall clock and the delivered row count.
//! Every streaming transport funnels through [`record_query_outcome`] so the
//! numbers stay comparable across protocols.

use linkrs_metrics::{ErrorInfo, ErrorType, QueryMetrics, QueryPhase, QueryProfile, StatsManager};

/// What a transport knows about one completed stream.
#[derive(Debug, Clone, Copy)]
pub struct QueryOutcome<'a> {
    pub session_id: i64,
    pub query_text: &'a str,
    /// Trace id already returned to the client.
    pub trace_id: &'a str,
    /// Wall clock from request start to last delivered chunk.
    pub elapsed_us: u64,
    /// Rows delivered to the client.
    pub rows: usize,
    /// Failure message when the stream aborted mid-flight.
    pub error: Option<&'a str>,
}

/// Record one streamed query: metrics, portrait and (on failure) the error.
pub fn record_query_outcome(stats: &StatsManager, outcome: QueryOutcome<'_>) {
    let mut metrics = QueryMetrics::new();
    metrics.execute_time_us = outcome.elapsed_us;
    metrics.total_time_us = outcome.elapsed_us;
    metrics.set_result_row_count(outcome.rows);
    stats.record_query_metrics(&metrics);

    let mut profile = QueryProfile::new(outcome.session_id, outcome.query_text.to_string());
    profile.trace_id = outcome.trace_id.to_string();
    profile.total_duration_us = outcome.elapsed_us;
    profile.stages.execute_us = outcome.elapsed_us;
    profile.result_count = outcome.rows;

    match outcome.error {
        Some(message) => {
            let error_info = ErrorInfo::new(
                ErrorType::ExecutionError,
                QueryPhase::Execute,
                message.to_string(),
            );
            stats.record_failed_query(profile, error_info);
        }
        None => stats.record_query_profile(profile),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_metrics::MetricType;

    #[test]
    fn successful_stream_records_one_query() {
        let stats = StatsManager::new();
        record_query_outcome(
            &stats,
            QueryOutcome {
                session_id: 7,
                query_text: "MATCH (n) RETURN n",
                trace_id: "trace-1",
                elapsed_us: 1_500,
                rows: 3,
                error: None,
            },
        );
        assert_eq!(stats.get_value(MetricType::NumQueries), Some(1));
        assert_eq!(stats.query_cache_size(), 1);
        let profile = stats.get_query_profile("trace-1").expect("portrait");
        assert_eq!(profile.result_count, 3);
        assert_eq!(profile.total_duration_us, 1_500);
    }

    #[test]
    fn failed_stream_records_one_error() {
        let stats = StatsManager::new();
        record_query_outcome(
            &stats,
            QueryOutcome {
                session_id: 8,
                query_text: "MATCH (n) RETURN n",
                trace_id: "trace-2",
                elapsed_us: 900,
                rows: 0,
                error: Some("cancelled"),
            },
        );
        assert_eq!(stats.get_value(MetricType::NumQueries), Some(1));
        let snapshot = stats.error_snapshot();
        assert_eq!(snapshot.total_errors, 1);
        let profile = stats.get_query_profile("trace-2").expect("portrait");
        assert_eq!(
            profile.status,
            linkrs_metrics::QueryStatus::Failed,
            "stream failures must be marked failed"
        );
    }
}
