//! Append an uncheckpointed WAL tail to a fixture database: open without
//! checkpoint-on-close and without the checkpoint scheduler, insert
//! WAL_TAIL_COUNT deterministic edges (batched, with per-edge fallback
//! for batches that collide with existing edges), then exit. The
//! reopen path must replay exactly this tail.
//! Env: WATCH_DB, WAL_TAIL_COUNT (500000), WAL_TAIL_VERTICES (500000),
//! WAL_TAIL_SEED (424242), WAL_TAIL_BATCH (1000), WAL_TAIL_BUDGET_MB (8192).

use std::time::{Duration, Instant};

use linkrs::api::embedded::{DatabaseConfig, GraphDatabase};
use linkrs::storage::GraphStorage;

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
    let batch = env_u64("WAL_TAIL_BATCH", 1_000).max(1) as usize;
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
        .with_checkpoint_on_close(false);
    let database = GraphDatabase::<GraphStorage>::open_with_config(config)
        .unwrap_or_else(|e| panic!("open {db}: {e}"));
    let session = database.session().expect("session");
    session.execute("USE algo").expect("USE algo");

    let mut rng = SplitMix64 { state: seed };
    let mut inserted: u64 = 0;
    let mut skipped: u64 = 0;
    let mut fatal = false;
    while inserted < count && !fatal {
        let take = batch.min((count - inserted) as usize);
        let mut pairs: Vec<(u64, u64)> = Vec::with_capacity(take);
        for _ in 0..take {
            let src = rng.next_u64() % nv;
            let dst = (src + 1 + rng.next_u64() % (nv - 1)) % nv;
            pairs.push((src, dst));
        }
        let mut stmt = String::from("INSERT EDGE knows VALUES ");
        for (i, (src, dst)) in pairs.iter().enumerate() {
            if i > 0 {
                stmt.push_str(", ");
            }
            stmt.push_str(&format!("{src}->{dst}"));
        }
        match session.execute(&stmt) {
            Ok(_) => inserted += take as u64,
            Err(e) if e.to_string().contains("capacity_exceeded") => {
                eprintln!("[wal-tail] fatal capacity refusal at {inserted}: {e}");
                fatal = true;
            }
            Err(e) => {
                // One duplicate (or any per-edge refusal) fails the
                // whole statement; fall back to per-edge inserts for
                // this batch so progress is measured in landed rows.
                eprintln!("[wal-tail] batch at {inserted} rejected ({e}); per-edge fallback");
                for (src, dst) in &pairs {
                    match session.execute(&format!("INSERT EDGE knows VALUES {src}->{dst}")) {
                        Ok(_) => inserted += 1,
                        Err(e) if e.to_string().contains("capacity_exceeded") => {
                            eprintln!("[wal-tail] fatal capacity refusal: {e}");
                            fatal = true;
                            break;
                        }
                        Err(e) => {
                            skipped += 1;
                            if skipped <= 5 {
                                eprintln!("[wal-tail] skip {src}->{dst}: {e}");
                            }
                        }
                    }
                }
            }
        }
        if inserted % 50_000 < take as u64 {
            eprintln!(
                "[wal-tail] inserted={inserted}/{count} skipped={skipped} elapsed={:?}",
                t0.elapsed()
            );
        }
    }
    eprintln!(
        "[wal-tail] done inserted={inserted} skipped={skipped} fatal={fatal} in {:?}",
        t0.elapsed()
    );
    // Deliberately no checkpoint: the tail must survive only in WAL and
    // be replayed by the next open.
    drop(session);
    drop(database);
    if fatal || inserted < count {
        std::process::exit(1);
    }
}
