//! Batch-delete timing: open a fixture DB under a memory budget,
//! collect the first DEL_COUNT edges of one type through a streaming
//! paginated scan, shuffle them deterministically (caller-random
//! order, like a query-returned delete set), then time one
//! `batch_delete_edges` call and verify a sample is gone.
//! Env: WATCH_DB, DEL_SPACE (algo), DEL_EDGE_TYPE (knows),
//! DEL_COUNT (20000), DEL_BUDGET_MB (64), DEL_SEED (424242).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use linkrs::api::embedded::DatabaseConfig;
use linkrs::api::embedded::GraphDatabase;
use linkrs::storage::GraphStorage;
use linkrs_core::EdgeDeleteKey;
use linkrs_storage::{StorageReader, StorageWriter};

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn vm_kb(key: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse().ok())
        .unwrap_or(0)
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn main() {
    let db = std::env::var("WATCH_DB").expect("WATCH_DB required");
    let space = std::env::var("DEL_SPACE").unwrap_or_else(|_| "algo".to_string());
    let edge_type = std::env::var("DEL_EDGE_TYPE").unwrap_or_else(|_| "knows".to_string());
    let count = env_u64("DEL_COUNT", 20_000) as usize;
    let budget_mb = env_u64("DEL_BUDGET_MB", 64) as usize;
    let seed = env_u64("DEL_SEED", 424_242);

    let config = DatabaseConfig::file(&db)
        .with_snapshots(false)
        .with_memory_budget_mb(budget_mb)
        .with_auto_checkpoint_interval(Duration::from_secs(24 * 3600))
        .with_checkpoint_on_close(false);
    let t0 = Instant::now();
    let mut database = GraphDatabase::<GraphStorage>::open_with_config(config)
        .unwrap_or_else(|e| panic!("open {db}: {e}"));
    eprintln!(
        "[batch-delete] opened in {:?} VmRSS={}kB VmHWM={}kB",
        t0.elapsed(),
        vm_kb("VmRSS:"),
        vm_kb("VmHWM:")
    );
    let snapshot_open = database.storage().resource_snapshot();
    eprintln!(
        "[batch-delete] after-open {}",
        snapshot_open.category_summary()
    );
    let rss_stop = Arc::new(AtomicBool::new(false));
    let rss_peak = Arc::new(AtomicU64::new(vm_kb("VmRSS:")));
    let rss_sampler = {
        let stop = Arc::clone(&rss_stop);
        let peak = Arc::clone(&rss_peak);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let cur = vm_kb("VmRSS:");
                peak.fetch_max(cur, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };

    let t_scan = Instant::now();
    // Collect the whole type, then shuffle and truncate: the first
    // DEL_COUNT scan rows cluster in the first node groups and would
    // measure nothing about cross-group probe cost.
    let mut keys: Vec<EdgeDeleteKey> = Vec::new();
    {
        let storage = database.storage();
        let mut offset = 0usize;
        loop {
            let page = storage
                .scan_edges_by_type_paginated(&space, &edge_type, offset, 250_000)
                .unwrap_or_else(|e| panic!("scan edges at offset {offset}: {e}"));
            let fetched = page.len();
            for edge in page {
                keys.push(EdgeDeleteKey {
                    src: edge.src,
                    dst: edge.dst,
                    edge_type: edge_type.clone(),
                    ranking: edge.ranking,
                });
            }
            offset += fetched;
            if fetched == 0 {
                break;
            }
        }
    }
    let mut rng = SplitMix64 { state: seed };
    for i in (1..keys.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        keys.swap(i, j);
    }
    if count > 0 {
        keys.truncate(count);
    }
    eprintln!(
        "[batch-delete] collected {} keys by scan in {:?}",
        keys.len(),
        t_scan.elapsed()
    );
    let snapshot_scan = database.storage().resource_snapshot();
    eprintln!(
        "[batch-delete] after-scan {} sampled_peak_rss={}kB",
        snapshot_scan.category_summary(),
        rss_peak.load(Ordering::Relaxed)
    );
    let peak_before_delete = snapshot_scan.total_peak_bytes;
    if count == 0 {
        // Count-only mode: DEL_COUNT=0 collects nothing above (cap
        // breaks the loop immediately), so recount the full type.
        let storage = database.storage();
        let mut total = 0usize;
        let mut offset = 0usize;
        loop {
            let page = storage
                .scan_edges_by_type_paginated(&space, &edge_type, offset, 250_000)
                .unwrap_or_else(|e| panic!("count scan at offset {offset}: {e}"));
            let fetched = page.len();
            total += fetched;
            offset += fetched;
            if fetched == 0 {
                break;
            }
        }
        eprintln!("[batch-delete] count-only total edges={total}");
        return;
    }
    assert_eq!(keys.len(), count, "fixture holds fewer edges than DEL_COUNT");

    let t_delete = Instant::now();
    let deleted = database
        .storage_mut()
        .batch_delete_edges(&space, &keys)
        .unwrap_or_else(|e| panic!("batch_delete_edges: {e}"));
    let delete_elapsed = t_delete.elapsed();
    eprintln!(
        "[batch-delete] deleted={deleted} in {delete_elapsed:?} VmRSS={}kB VmHWM={}kB",
        vm_kb("VmRSS:"),
        vm_kb("VmHWM:")
    );
    assert_eq!(deleted, count, "every collected key must delete exactly once");

    let storage = database.storage();
    for key in keys.iter().take(100) {
        let found = storage
            .get_edge(&space, &key.src, &key.dst, &key.edge_type, key.ranking)
            .unwrap_or_else(|e| panic!("verify get_edge: {e}"));
        assert!(found.is_none(), "deleted edge {} -> {} still visible", key.src, key.dst);
    }
    eprintln!("[batch-delete] verified first 100 deleted keys absent");
    rss_stop.store(true, Ordering::Relaxed);
    let _ = rss_sampler.join();
    eprintln!(
        "[batch-delete] sampled peak VmRSS={}kB during scan+delete+verify",
        rss_peak.load(Ordering::Relaxed)
    );
    let snapshot_delete = database.storage().resource_snapshot();
    eprintln!(
        "[batch-delete] after-delete peak_before_delete={}B {}",
        peak_before_delete,
        snapshot_delete.category_summary()
    );
    eprintln!(
        "[batch-delete] after-delete-structural {}",
        database.storage().residency_breakdown().summary_line()
    );
    if let Ok(mb) = std::env::var("DEL_PEAK_LIMIT_MB") {
        if let Ok(limit_mb) = mb.parse::<u64>() {
            let limit_bytes = limit_mb.saturating_mul(1024 * 1024);
            let pass = snapshot_delete.total_peak_bytes <= limit_bytes;
            eprintln!(
                "[batch-delete] gate peak total_peak={}B limit={}B {}",
                snapshot_delete.total_peak_bytes,
                limit_bytes,
                if pass { "PASS" } else { "FAIL" }
            );
            if !pass {
                std::process::exit(1);
            }
        }
    }
}
