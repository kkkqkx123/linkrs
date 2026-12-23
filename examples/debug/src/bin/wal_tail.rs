//! Append an uncheckpointed WAL tail to a fixture database: open without
//! checkpoint-on-close and without checkpoint/flush triggers, generate
//! WAL_TAIL_COUNT deterministic new edges (deduplicated within the run
//! and filtered against edges already present), load them through one
//! COPY statement (the bulk batch path), then exit without a checkpoint.
//! The reopen path must replay exactly this tail.
//! Env: WATCH_DB, WAL_TAIL_COUNT (500000), WAL_TAIL_VERTICES (500000),
//! WAL_TAIL_SEED (424242), WAL_TAIL_BUDGET_MB (8192).

use std::collections::HashSet;
use std::io::Write as _;
use std::time::{Duration, Instant};

use linkrs::api::embedded::{DatabaseConfig, GraphDatabase, SyncMode};
use linkrs::storage::GraphStorage;
use linkrs_storage::StorageReader;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn main() {
    let db = std::env::var("WATCH_DB").expect("WATCH_DB required");
    let count = env_u64("WAL_TAIL_COUNT", 500_000);
    let nv = env_u64("WAL_TAIL_VERTICES", 500_000);
    let seed = env_u64("WAL_TAIL_SEED", 424_242);
    assert!(nv >= 2, "WAL_TAIL_VERTICES must be >= 2");

    let t0 = Instant::now();
    // Fixture generation is a bulk load, not a budgeted workload: open
    // with a generous explicit budget, no checkpoint scheduler (a
    // mid-generation checkpoint plus retention must never rewrite the
    // fixture under us), and no checkpoint on close.
    let budget_mb = env_u64("WAL_TAIL_BUDGET_MB", 8192) as usize;
    let config = DatabaseConfig::file(&db)
        .with_snapshots(false)
        .with_memory_budget_mb(budget_mb)
        .with_auto_checkpoint_interval(Duration::from_secs(24 * 3600))
        .with_auto_flush_interval(Duration::from_secs(24 * 3600))
        .with_checkpoint_threshold_bytes(u64::MAX / 4)
        .with_max_wal_bytes(u64::MAX / 4)
        // Fixture generation is regenerable: per-commit fsyncs would
        // otherwise dominate the whole run (each batched commit waits
        // on journal commit for both WAL streams).
        .with_sync_mode(SyncMode::Off)
        .with_checkpoint_on_close(false);
    let database = GraphDatabase::<GraphStorage>::open_with_config(config)
        .unwrap_or_else(|e| panic!("open {db}: {e}"));
    let space = std::env::var("WAL_TAIL_SPACE").unwrap_or_else(|_| "algo".to_string());
    let edge_type = std::env::var("WAL_TAIL_EDGE_TYPE").unwrap_or_else(|_| "knows".to_string());
    let session = database.session().expect("session");
    session.execute(&format!("USE {space}")).expect("USE space");
    assert!(nv <= i64::MAX as u64, "WAL_TAIL_VERTICES exceeds i64 range");
    assert!(nv <= (1u64 << 32), "WAL_TAIL_VERTICES exceeds dedupe key range");

    // Generate the full tail up front: dedupe within the run, then drop
    // pairs already present so the single COPY statement cannot reject
    // the batch on a single-strategy duplicate. Generation continues
    // past the requested count until enough fresh pairs exist.
    //
    // Existence filtering reads the whole edge type back through
    // sequential paginated scans into an in-memory set: random point
    // probes against shelled groups re-decode a group per probe and
    // measured ~100 probes/s on the M fixture, while the scan streams
    // each group once. The set holds one (src, dst) pair per existing
    // edge, sized for the fixture the tool targets.
    let mut existing: HashSet<(i64, i64)> = HashSet::new();
    {
        let storage = database.storage();
        const PAGE: usize = 250_000;
        let mut offset = 0usize;
        loop {
            let page = storage
                .scan_edges_by_type_paginated(&space, &edge_type, offset, PAGE)
                .unwrap_or_else(|e| panic!("scan existing edges at offset {offset}: {e}"));
            let fetched = page.len();
            for edge in &page {
                let src = edge.src.as_int64().unwrap_or_else(|| {
                    panic!("existing edge src {} is not an int64 vertex id", edge.src)
                });
                let dst = edge.dst.as_int64().unwrap_or_else(|| {
                    panic!("existing edge dst {} is not an int64 vertex id", edge.dst)
                });
                existing.insert((src, dst));
            }
            offset += fetched;
            eprintln!(
                "[wal-tail] scan progress offset={offset} existing={} elapsed={:?}",
                existing.len(),
                t0.elapsed()
            );
            if fetched < PAGE {
                break;
            }
        }
    }
    let mut rng = SplitMix64 { state: seed };
    let mut seen: HashSet<(i64, i64)> = HashSet::with_capacity(count as usize);
    let mut fresh: Vec<(u64, u64)> = Vec::with_capacity(count as usize);
    let mut skipped_existing: u64 = 0;
    let mut attempts: u64 = 0;
    let max_attempts = count.saturating_mul(20).max(1);
    while (fresh.len() as u64) < count {
        if attempts >= max_attempts {
            panic!(
                "generated {attempts} pairs but only {} fresh edges exist in range",
                fresh.len()
            );
        }
        attempts += 1;
        if attempts % 50_000 == 0 {
            eprintln!(
                "[wal-tail] filter progress attempts={attempts} fresh={} skipped_existing={skipped_existing} elapsed={:?}",
                fresh.len(),
                t0.elapsed()
            );
        }
        let src = rng.next_u64() % nv;
        let dst = (src + 1 + rng.next_u64() % (nv - 1)) % nv;
        if !seen.insert((src as i64, dst as i64)) {
            continue;
        }
        if existing.contains(&(src as i64, dst as i64)) {
            skipped_existing += 1;
        } else {
            fresh.push((src, dst));
        }
    }
    drop(existing);
    eprintln!(
        "[wal-tail] generated {} fresh edges ({} already present, {} attempts) in {:?}",
        fresh.len(),
        skipped_existing,
        attempts,
        t0.elapsed()
    );

    let csv_path = std::env::var("WAL_TAIL_CSV")
        .unwrap_or_else(|_| std::env::temp_dir().join("linkrs-wal-tail.csv").display().to_string());
    {
        let mut file = std::fs::File::create(&csv_path)
            .unwrap_or_else(|e| panic!("create {csv_path}: {e}"));
        let mut buf = std::io::BufWriter::new(&mut file);
        for (src, dst) in &fresh {
            writeln!(buf, "{src},{dst}").expect("write tail csv");
        }
        buf.flush().expect("flush tail csv");
    }

    // One COPY statement: the bulk batch path groups edges by shard and
    // commits each shard once for the whole tail. The open config holds
    // checkpoint/flush triggers and the WAL hard cap far above this
    // run, so the bulk session's final checkpoint is not due and the
    // tail survives only in WAL.
    let stmt = format!("COPY EDGE {edge_type} FROM '{csv_path}' WITH (HEADER false, DELIMITER ',')");
    match session.execute(&stmt) {
        Ok(_) => {
            eprintln!(
                "[wal-tail] copy landed {} edges in {:?}",
                fresh.len(),
                t0.elapsed()
            );
            let _ = std::fs::remove_file(&csv_path);
        }
        Err(e) => {
            eprintln!("[wal-tail] COPY failed ({e}); csv kept at {csv_path}");
            std::process::exit(1);
        }
    }
    let inserted = fresh.len() as u64;
    let skipped = skipped_existing;
    let fatal = false;
    // Deliberately no checkpoint: the tail must survive only in WAL and
    // be replayed by the next open.
    drop(session);
    drop(database);
    if fatal || inserted < count {
        std::process::exit(1);
    }
}
