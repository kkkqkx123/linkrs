//! Process and host metrics for the Prometheus endpoint.
//!
//! The resource sampler already walks `/proc`-level data on its own thread, but
//! its snapshot only reached the JSON statistics API. A Prometheus-only
//! deployment therefore could not see a growing resident set or a filling WAL
//! directory — the two failure shapes a single-node database actually has.
//!
//! Rendering happens here rather than in `linkrs-metrics` because that crate
//! sits at the bottom of the dependency DAG and must not depend on `sysinfo`.
//! The values are read from the sampler's last snapshot; nothing is sampled on
//! the scrape path.

use crate::observability::resource_sampler::ResourceSampler;

/// Append the process/host families to a Prometheus text body.
///
/// Every family is skipped entirely when no sample exists yet, so a scrape
/// right after startup does not report zeros that look like "0 bytes".
pub(crate) fn render(out: &mut String) {
    let Some(sampler) = ResourceSampler::global() else {
        return;
    };
    let Some(snapshot) = sampler.snapshot() else {
        return;
    };

    if let Some(resident) = snapshot.process_memory_bytes {
        push_gauge(
            out,
            "process_resident_memory_bytes",
            "Resident memory size of this process in bytes.",
            resident,
        );
    }
    if let Some(uptime) = snapshot.uptime_secs {
        push_gauge(
            out,
            "process_uptime_seconds",
            "Seconds since this process started.",
            uptime,
        );
    }

    push_gauge(
        out,
        "linkrs_host_memory_used_bytes",
        "Host memory in use, in bytes.",
        snapshot.memory_used_bytes,
    );
    push_gauge(
        out,
        "linkrs_host_memory_total_bytes",
        "Host memory installed, in bytes.",
        snapshot.memory_total_bytes,
    );
    push_gauge_f64(
        out,
        "linkrs_host_cpu_usage_ratio",
        "Host CPU utilisation over the last sample interval, as a 0..1 ratio.",
        snapshot.cpu_usage_percent / 100.0,
    );

    // One family, two series: the header is emitted once because both kinds
    // share the metric name.
    if snapshot.data_dir_size_bytes.is_some() || snapshot.wal_dir_size_bytes.is_some() {
        push_header(
            out,
            "linkrs_storage_dir_bytes",
            "Bytes occupied by a storage directory.",
        );
        if let Some(bytes) = snapshot.data_dir_size_bytes {
            push_series(out, "linkrs_storage_dir_bytes", "kind=\"data\"", bytes);
        }
        if let Some(bytes) = snapshot.wal_dir_size_bytes {
            push_series(out, "linkrs_storage_dir_bytes", "kind=\"wal\"", bytes);
        }
    }

    // A sampler that stopped ticking makes every number above stale; exposing
    // its age is what turns "flat line" into "collector is broken".
    push_gauge(
        out,
        "linkrs_resource_sample_age_seconds",
        "Seconds since the last host/process sample.",
        snapshot.age_secs(),
    );
}

fn push_gauge(out: &mut String, name: &str, help: &str, value: u64) {
    push_header(out, name, help);
    push_series(out, name, "", value);
}

fn push_gauge_f64(out: &mut String, name: &str, help: &str, value: f64) {
    push_header(out, name, help);
    out.push_str(name);
    out.push(' ');
    out.push_str(&format!("{value:.4}"));
    out.push('\n');
}

/// Append one `name{labels} value` line.
fn push_series(out: &mut String, name: &str, labels: &str, value: u64) {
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

/// `# HELP`/`# TYPE` are emitted on every call because each family is appended
/// exactly once per scrape; the exporter's own test asserts no duplication.
fn push_header(out: &mut String, name: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push_str(" gauge\n");
}
