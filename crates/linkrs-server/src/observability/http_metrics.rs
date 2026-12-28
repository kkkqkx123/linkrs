//! Transport-level RED metrics.
//!
//! The statistics inside `StatsManager` describe queries; they say nothing
//! about requests that never reached the engine (auth failures, bad JSON,
//! unknown routes) or about the queueing time before a query starts. This
//! module records the transport view: request counts by route/method/status,
//! one latency histogram per route and the number of in-flight requests.
//!
//! Labels come from `MatchedPath`, so a route is the template (`/v1/spaces/{name}`)
//! and not the URL: per-URL labels would make the series count a function of
//! user data.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use dashmap::DashMap;

use linkrs_metrics::LatencyHistogram;

/// Route/method combinations kept with their own histogram.
///
/// 128 covers every documented route of this server with room for feature
/// gated ones; anything past it is counted but not tracked.
const MAX_TRACKED_ROUTES: usize = 128;

/// Latency histogram family name.
const DURATION_FAMILY: &str = "linkrs_http_request_duration_seconds";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RouteKey {
    route: String,
    method: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SampleKey {
    route: String,
    method: String,
    status: u16,
}

/// Process-wide transport counters.
#[derive(Debug, Default)]
pub struct HttpMetrics {
    requests: DashMap<SampleKey, Arc<AtomicU64>>,
    durations: DashMap<RouteKey, Arc<LatencyHistogram>>,
    in_flight: AtomicU64,
    dropped: AtomicU64,
}

static GLOBAL: OnceLock<HttpMetrics> = OnceLock::new();

/// The process-wide transport counters.
pub fn global() -> &'static HttpMetrics {
    GLOBAL.get_or_init(HttpMetrics::default)
}

impl HttpMetrics {
    fn record_request(&self, route: &str, method: &str, status: u16) {
        let key = SampleKey {
            route: route.to_string(),
            method: method.to_string(),
            status,
        };
        if let Some(counter) = self.requests.get(&key) {
            counter.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.requests.len() >= MAX_TRACKED_ROUTES * 8 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.requests
            .entry(key)
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .fetch_add(1, Ordering::Relaxed);
    }

    fn duration_histogram(&self, route: &str, method: &str) -> Option<Arc<LatencyHistogram>> {
        let key = RouteKey {
            route: route.to_string(),
            method: method.to_string(),
        };
        if let Some(histogram) = self.durations.get(&key) {
            return Some(histogram.clone());
        }
        if self.durations.len() >= MAX_TRACKED_ROUTES {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(
            self.durations
                .entry(key)
                .or_insert_with(|| Arc::new(LatencyHistogram::default()))
                .clone(),
        )
    }

    /// Append the transport families to a Prometheus text body.
    pub fn render(&self, out: &mut String) {
        let mut samples: Vec<(String, String, u16, u64)> = self
            .requests
            .iter()
            .map(|entry| {
                (
                    entry.key().route.clone(),
                    entry.key().method.clone(),
                    entry.key().status,
                    entry.value().load(Ordering::Relaxed),
                )
            })
            .collect();
        samples.sort();

        out.push_str(
            "# HELP linkrs_http_requests_total HTTP requests by route, method and status.\n",
        );
        out.push_str("# TYPE linkrs_http_requests_total counter\n");
        for (route, method, status, count) in &samples {
            out.push_str(&format!(
                "linkrs_http_requests_total{{route=\"{}\",method=\"{}\",status=\"{}\"}} {}\n",
                escape_label(route),
                escape_label(method),
                status,
                count
            ));
        }

        let mut routes: Vec<(String, String, Arc<LatencyHistogram>)> = self
            .durations
            .iter()
            .map(|entry| {
                (
                    entry.key().route.clone(),
                    entry.key().method.clone(),
                    entry.value().clone(),
                )
            })
            .collect();
        routes.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));

        out.push_str("# HELP ");
        out.push_str(DURATION_FAMILY);
        out.push_str(" HTTP request wall clock in seconds.\n");
        out.push_str("# TYPE ");
        out.push_str(DURATION_FAMILY);
        out.push_str(" histogram\n");
        for (route, method, histogram) in &routes {
            for (le, cumulative) in histogram.buckets() {
                let label = if le.is_infinite() {
                    "+Inf".to_string()
                } else {
                    format!("{le}")
                };
                out.push_str(&format!(
                    "{DURATION_FAMILY}_bucket{{route=\"{}\",method=\"{}\",le=\"{}\"}} {}\n",
                    escape_label(route),
                    escape_label(method),
                    label,
                    cumulative
                ));
            }
            out.push_str(&format!(
                "{DURATION_FAMILY}_sum{{route=\"{}\",method=\"{}\"}} {}\n",
                escape_label(route),
                escape_label(method),
                histogram.sum_us() as f64 / 1_000_000.0
            ));
            out.push_str(&format!(
                "{DURATION_FAMILY}_count{{route=\"{}\",method=\"{}\"}} {}\n",
                escape_label(route),
                escape_label(method),
                histogram.count()
            ));
        }

        out.push_str("# HELP linkrs_http_inflight_requests Requests currently being served.\n");
        out.push_str("# TYPE linkrs_http_inflight_requests gauge\n");
        out.push_str(&format!(
            "linkrs_http_inflight_requests {}\n",
            self.in_flight.load(Ordering::Relaxed)
        ));

        out.push_str(
            "# HELP linkrs_http_route_samples_dropped_total Route samples refused past the tracked limit.\n",
        );
        out.push_str("# TYPE linkrs_http_route_samples_dropped_total counter\n");
        out.push_str(&format!(
            "linkrs_http_route_samples_dropped_total {}\n",
            self.dropped.load(Ordering::Relaxed)
        ));
    }

    /// Clear every counter and histogram, keeping the tracked route set.
    pub fn clear(&self) {
        for entry in self.requests.iter() {
            entry.value().store(0, Ordering::Relaxed);
        }
        for entry in self.durations.iter() {
            entry.value().clear();
        }
        self.dropped.store(0, Ordering::Relaxed);
    }
}

/// Middleware: time the request, then record route, method, status and latency.
pub async fn track(request: Request, next: Next) -> Response {
    let metrics = global();
    // The matched path is the route template; unmatched requests all share one
    // label so a scanner cannot create a series per bogus URL.
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    let method = request.method().as_str().to_string();

    metrics.in_flight.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let response = next.run(request).await;
    let elapsed_us = started.elapsed().as_micros() as u64;
    metrics.in_flight.fetch_sub(1, Ordering::Relaxed);

    metrics.record_request(&route, &method, response.status().as_u16());
    if let Some(histogram) = metrics.duration_histogram(&route, &method) {
        histogram.record_micros(elapsed_us);
    }
    response
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_emits_sorted_families_with_labels() {
        let metrics = HttpMetrics::default();
        metrics.record_request("/v1/query", "POST", 200);
        metrics.record_request("/v1/health", "GET", 200);
        if let Some(histogram) = metrics.duration_histogram("/v1/query", "POST") {
            histogram.record_micros(2_000);
        }
        let mut body = String::new();
        metrics.render(&mut body);

        let query_pos = body.find("route=\"/v1/query\"").expect("query sample");
        let health_pos = body.find("route=\"/v1/health\"").expect("health sample");
        assert!(health_pos < query_pos, "samples must be sorted by route");
        assert!(body.contains("# TYPE linkrs_http_requests_total counter"));
        assert!(body.contains(&format!("# TYPE {DURATION_FAMILY} histogram")));
        assert!(body.contains("linkrs_http_inflight_requests 0"));
        assert!(!body.contains("quantile="));
    }

    #[test]
    fn route_limit_counts_drops_instead_of_growing() {
        let metrics = HttpMetrics::default();
        for index in 0..MAX_TRACKED_ROUTES + 5 {
            if let Some(histogram) = metrics.duration_histogram(&format!("/route/{index}"), "GET") {
                histogram.record_micros(1);
            }
        }
        assert_eq!(metrics.durations.len(), MAX_TRACKED_ROUTES);
        assert!(metrics.dropped.load(Ordering::Relaxed) > 0);
    }
}
