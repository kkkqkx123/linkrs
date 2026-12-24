//! Open-watch: open a fixture DB and observe RSS + per-thread CPU
//! under idle / dangling-repair / query-loop / checkpoint-on-close
//! modes. Discriminates background-thread churn from query churn
//! at small scale. Env: WATCH_DB, WATCH_MODE, WATCH_SECS,
//! WATCH_BUDGET_MB, WATCH_SPACE. Optional gates:
//! WATCH_STEADY_LIMIT_MB (post-open steady registered bytes,
//! mapped-samples plus heap ledger) and WATCH_PEAK_LIMIT_MB
//! (process-lifetime registered peak) are acceptance gates;
//! WATCH_HWM_LIMIT_MB (VmHWM ceiling), WATCH_RSS_GROWTH_LIMIT_MB
//! (VmRSS ceiling relative to the open reading) and
//! WATCH_UNACCOUNTED_LIMIT_MB (registered-versus-resident diff)
//! remain recorded diagnostics; a failed gate prints a FAIL line
//! and exits nonzero. The steady reading also prints the category
//! split and the structural residency breakdown, and
//! WATCH_COUNT_EDGES=1 adds a streaming exact count of one edge
//! type after the steady snapshot.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use linkrs::api::embedded::{DatabaseConfig, GraphDatabase};
use linkrs::storage::{GraphStorage, StorageAdmin, StorageReader};

fn vm_kb(status: &str, key: &str) -> u64 {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse().ok())
        .unwrap_or(0)
}

fn sample_tasks() -> HashMap<u32, (String, u64)> {
    let mut out = HashMap::new();
    if let Ok(rd) = std::fs::read_dir("/proc/self/task") {
        for entry in rd.flatten() {
            let tid: u32 = entry.file_name().to_string_lossy().parse().unwrap_or(0);
            if tid == 0 {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(close) = stat.rfind(')') else { continue };
            let comm = stat[stat.find('(').unwrap_or(0) + 1..close].to_string();
            let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
            // rest[0]=state(field3); utime=field14 -> rest[11], stime=15 -> rest[12]
            let utime: u64 = rest.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
            let stime: u64 = rest.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
            out.insert(tid, (comm, utime + stime));
        }
    }
    out
}

static SAMPLES: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());

fn spawn_sampler(stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let mut prev = sample_tasks();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(5));
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let cur = sample_tasks();
            let mut deltas: Vec<(u64, u32, String)> = cur
                .iter()
                .map(|(tid, (comm, cpu))| {
                    let d = cpu.saturating_sub(prev.get(tid).map(|p| p.1).unwrap_or(0));
                    (d, *tid, comm.clone())
                })
                .collect();
            deltas.sort_by(|a, b| b.0.cmp(&a.0));
            let top: Vec<String> = deltas
                .iter()
                .take(3)
                .map(|(d, tid, comm)| format!("{comm}#{tid}:{d}"))
                .collect();
            eprintln!(
                "[watch] t={}s VmRSS={}kB VmHWM={}kB topcpuTicks5s=[{}]",
                t0.elapsed().as_secs(),
                vm_kb(&status, "VmRSS:"),
                vm_kb(&status, "VmHWM:"),
                top.join(" ")
            );
            SAMPLES
                .lock()
                .expect("watch samples poisoned")
                .push((t0.elapsed().as_secs(), vm_kb(&status, "VmRSS:")));
            prev = cur;
        }
    })
}

fn main() {
    let db = std::env::var("WATCH_DB").expect("WATCH_DB required");
    let mode = std::env::var("WATCH_MODE").unwrap_or_else(|_| "idle".into());
    let secs: u64 = std::env::var("WATCH_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(180);
    let t_start = Instant::now();

    let mut config = DatabaseConfig::file(&db).with_snapshots(false);
    // Keep the checkpoint scheduler out of measurement windows by
    // default (a mid-run checkpoint plus retention rewrites the
    // fixture and pollutes RSS attribution); override with
    // WATCH_AUTO_CHECKPOINT_SECS to observe scheduler behavior.
    let auto_checkpoint_secs: u64 = std::env::var("WATCH_AUTO_CHECKPOINT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24 * 3600);
    config = config.with_auto_checkpoint_interval(Duration::from_secs(auto_checkpoint_secs));
    if mode == "checkpoint" {
        config = config.with_checkpoint_on_close(true);
    }
    if let Ok(mb) = std::env::var("WATCH_BUDGET_MB") {
        if let Ok(v) = mb.parse::<usize>() {
            config = config.with_memory_budget_mb(v);
        }
    }
    let mut database = Some(
        GraphDatabase::<GraphStorage>::open_with_config(config)
            .unwrap_or_else(|e| panic!("open {db}: {e}")),
    );
    let opened_rss_kb =
        vm_kb(&std::fs::read_to_string("/proc/self/status").unwrap_or_default(), "VmRSS:");
    eprintln!(
        "[watch] opened mode={mode} in {:?} VmRSS={}kB",
        t_start.elapsed(),
        opened_rss_kb
    );

    let stop = Arc::new(AtomicBool::new(false));
    let sampler = spawn_sampler(stop.clone());
    let deadline = Instant::now() + Duration::from_secs(secs);

    match mode.as_str() {
        "dangling" => {
            let space = std::env::var("WATCH_SPACE").unwrap_or_else(|_| "algo".into());
            let t0 = Instant::now();
            match database
                .as_ref()
                .expect("db present")
                .storage_mut()
                .repair_dangling_edges(&space)
            {
                Ok(repaired) => eprintln!("[watch] dangling repaired={repaired} in {:?}", t0.elapsed()),
                Err(e) => eprintln!("[watch] dangling error: {e}"),
            }
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        "query" => {
            let session = database
                .as_ref()
                .expect("db present")
                .session()
                .expect("session");
            let space = std::env::var("WATCH_SPACE").unwrap_or_else(|_| "algo".into());
            let _ = session.execute(&format!("USE {space}"));
            let queries = [
                "MATCH (n:person) RETURN count(n)",
                "MATCH (:person)-[k:knows]->(:person) RETURN count(k)",
                "MATCH (n:person)-[r:knows]->(:person) WHERE n.id = 0 RETURN count(r)",
            ];
            let mut round = 0u64;
            while Instant::now() < deadline {
                for q in queries {
                    match session.execute(q) {
                        Ok(res) => {
                            if round == 0 {
                                eprintln!("[watch] query ok: {q} -> {res:?}");
                            }
                        }
                        Err(e) => {
                            eprintln!("[watch] query error: {q}: {e}");
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    }
                }
                round += 1;
                if round % 10 == 0 {
                    eprintln!("[watch] query rounds={round} t={}s", t_start.elapsed().as_secs());
                }
            }
            eprintln!("[watch] query rounds total={round}");
        }
        "checkpoint" => {
            std::thread::sleep(Duration::from_secs(10));
            eprintln!("[watch] dropping db (checkpoint on close) at t={}s", t_start.elapsed().as_secs());
            drop(database.take());
            // Let sampler observe close-phase for a few seconds.
            std::thread::sleep(Duration::from_secs(6));
        }
        _ => {
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    // Steady-state reading for the acceptance gate: median VmRSS over
    // samples at least 50s after open (the post-open idle window),
    // against the registered-byte snapshot. VmHWM stays a recorded
    // value only; it never gates, because a historical peak cannot
    // be reclaimed by later steady behavior.
    let steady_snapshot = database
        .as_ref()
        .map(|db| db.storage().resource_snapshot());
    let registered_kb = steady_snapshot.map_or(0, |snapshot| {
        snapshot
            .total_current_bytes
            .max(snapshot.mapped_sampled_bytes)
            / 1024
    });
    let samples = SAMPLES.lock().expect("watch samples poisoned");
    let mut steady_window: Vec<u64> = samples
        .iter()
        .filter(|(secs, _)| *secs >= 50)
        .map(|(_, rss_kb)| *rss_kb)
        .collect();
    if steady_window.is_empty() {
        if let Some((_, rss_kb)) = samples.last() {
            steady_window.push(*rss_kb);
        }
    }
    steady_window.sort_unstable();
    let steady_rss_kb = steady_window
        .get(steady_window.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(0);
    let (mapped_kb, page_frame_kb, total_current_kb, unaccounted_kb) = steady_snapshot.map_or(
        (0, 0, 0, 0),
        |snapshot| {
            (
                snapshot.mapped_sampled_bytes / 1024,
                snapshot.page_frame_resident_bytes / 1024,
                snapshot.total_current_bytes / 1024,
                snapshot.unaccounted_resident_bytes / 1024,
            )
        },
    );
    eprintln!(
        "[watch] steady VmRSS={}kB registered={}kB mapped_sampled={}kB page_frame_resident={}kB total_current={}kB unaccounted={}kB",
        steady_rss_kb,
        registered_kb,
        mapped_kb,
        page_frame_kb,
        total_current_kb,
        unaccounted_kb,
    );
    if let Some(snapshot) = steady_snapshot {
        eprintln!("[watch] steady-categories {}", snapshot.category_summary());
    }
    if let Some(db) = database.as_ref() {
        eprintln!(
            "[watch] steady-structural {}",
            db.storage().residency_breakdown().summary_line()
        );
    }
    let hwm_at_steady_kb =
        vm_kb(&std::fs::read_to_string("/proc/self/status").unwrap_or_default(), "VmHWM:");
    eprintln!("[watch] hwm_at_steady={}kB", hwm_at_steady_kb);
    drop(samples);
    let mut gate_failed = false;
    if let Ok(mb) = std::env::var("WATCH_STEADY_LIMIT_MB") {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_kb = limit_mb.saturating_mul(1024);
            let pass = registered_kb <= limit_kb;
            eprintln!(
                "[watch] gate steady registered={}kB limit={}kB {}",
                registered_kb,
                limit_kb,
                if pass { "PASS" } else { "FAIL" }
            );
            gate_failed |= !pass;
        }
    }
    if let (Ok(mb), Some(snapshot)) = (std::env::var("WATCH_PEAK_LIMIT_MB"), steady_snapshot) {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_bytes = limit_mb.saturating_mul(1024 * 1024);
            let pass = snapshot.total_peak_bytes <= limit_bytes;
            eprintln!(
                "[watch] gate peak total_peak={}B limit={}B {}",
                snapshot.total_peak_bytes,
                limit_bytes,
                if pass { "PASS" } else { "FAIL" }
            );
            gate_failed |= !pass;
        }
    }
    if let Ok(mb) = std::env::var("WATCH_UNACCOUNTED_LIMIT_MB") {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_kb = limit_mb.saturating_mul(1024);
            let pass = unaccounted_kb <= limit_kb;
            eprintln!(
                "[watch] record unaccounted-diff unaccounted={}kB limit={}kB {} (record only)",
                unaccounted_kb,
                limit_kb,
                if pass { "PASS" } else { "FAIL" }
            );
        }
    }
    if std::env::var("WATCH_COUNT_EDGES").is_ok_and(|v| v == "1") {
        if let Some(db) = database.as_ref() {
            let space = std::env::var("WATCH_SPACE").unwrap_or_else(|_| "algo".into());
            let edge_type = std::env::var("WATCH_EDGE_TYPE").unwrap_or_else(|_| "knows".into());
            let t_count = Instant::now();
            let storage = db.storage();
            let mut total = 0u64;
            let mut offset = 0usize;
            loop {
                let page = storage
                    .scan_edges_by_type_paginated(&space, &edge_type, offset, 250_000)
                    .unwrap_or_else(|e| panic!("count scan at offset {offset}: {e}"));
                let fetched = page.len();
                total += fetched as u64;
                offset += fetched;
                if fetched == 0 {
                    break;
                }
            }
            eprintln!(
                "[watch] edge-count space={space} type={edge_type} count={total} in {:?}",
                t_count.elapsed()
            );
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let final_rss_kb = vm_kb(&status, "VmRSS:");
    let final_hwm_kb = vm_kb(&status, "VmHWM:");
    eprintln!(
        "[watch] done mode={mode} total={:?} VmRSS={}kB VmHWM={}kB",
        t_start.elapsed(),
        final_rss_kb,
        final_hwm_kb
    );
    if let Ok(mb) = std::env::var("WATCH_HWM_LIMIT_MB") {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_kb = limit_mb.saturating_mul(1024);
            let pass = final_hwm_kb <= limit_kb;
            eprintln!(
                "[watch] gate hwm VmHWM={}kB limit={}kB {}",
                final_hwm_kb,
                limit_kb,
                if pass { "PASS" } else { "FAIL" }
            );
            gate_failed |= !pass;
        }
    }
    if let Ok(mb) = std::env::var("WATCH_RSS_GROWTH_LIMIT_MB") {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_kb = limit_mb.saturating_mul(1024);
            let growth_kb = final_rss_kb.saturating_sub(opened_rss_kb);
            let pass = growth_kb <= limit_kb;
            eprintln!(
                "[watch] gate rss-growth growth={}kB limit={}kB {}",
                growth_kb,
                limit_kb,
                if pass { "PASS" } else { "FAIL" }
            );
            gate_failed |= !pass;
        }
    }
    if gate_failed {
        std::process::exit(1);
    }
}
