//! Open-watch: open a fixture DB and observe RSS + per-thread CPU
//! under idle / dangling-repair / query-loop / checkpoint-on-close
//! modes. Discriminates background-thread churn from query churn
//! at small scale. Env: WATCH_DB, WATCH_MODE, WATCH_SECS,
//! WATCH_BUDGET_MB, WATCH_SPACE.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use linkrs::api::embedded::{DatabaseConfig, GraphDatabase};
use linkrs::storage::{GraphStorage, StorageAdmin};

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
    if mode == "checkpoint" {
        config = config.with_checkpoint_on_close(true);
    }
    if let Ok(mb) = std::env::var("WATCH_BUDGET_MB") {
        if let Ok(v) = mb.parse::<usize>() {
            config = config.with_memory_budget_mb(v);
        }
    }
    let mut database = GraphDatabase::<GraphStorage>::open_with_config(config)
        .unwrap_or_else(|e| panic!("open {db}: {e}"));
    eprintln!(
        "[watch] opened mode={mode} in {:?} VmRSS={}kB",
        t_start.elapsed(),
        vm_kb(&std::fs::read_to_string("/proc/self/status").unwrap_or_default(), "VmRSS:")
    );

    let stop = Arc::new(AtomicBool::new(false));
    let sampler = spawn_sampler(stop.clone());
    let deadline = Instant::now() + Duration::from_secs(secs);

    match mode.as_str() {
        "dangling" => {
            let space = std::env::var("WATCH_SPACE").unwrap_or_else(|_| "algo".into());
            let t0 = Instant::now();
            match database.storage_mut().repair_dangling_edges(&space) {
                Ok(repaired) => eprintln!("[watch] dangling repaired={repaired} in {:?}", t0.elapsed()),
                Err(e) => eprintln!("[watch] dangling error: {e}"),
            }
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        "query" => {
            let session = database.session().expect("session");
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
            drop(database);
            // Let sampler observe close-phase for a few seconds.
            std::thread::sleep(Duration::from_secs(6));
        }
        _ => {
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    eprintln!(
        "[watch] done mode={mode} total={:?} VmRSS={}kB VmHWM={}kB",
        t_start.elapsed(),
        vm_kb(&status, "VmRSS:"),
        vm_kb(&status, "VmHWM:")
    );
}
