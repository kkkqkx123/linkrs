//! Controlled diagnosis for post-bootstrap WAL probe RSS growth.
//!
//! Generates a synthetic WAL, optionally fragments the heap with
//! varied-size alloc/free churn (simulating post-bootstrap heap
//! state), then runs the streaming probes (retain=false header-only
//! and retain=true payload) while sampling live heap bytes via
//! mallinfo2. Discriminates real retention (uordblks grows) from
//! allocator fragmentation (uordblks flat, RSS grows).

use std::path::PathBuf;
use std::time::Instant;

use std::io::{BufWriter, Write};

use linkrs_core::wal::types::{Lsn, WalFileHeader, WalHeader, WalOpType};
use linkrs_transaction::wal::parser::ParallelWalParser;

fn vmrss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse().ok())
        .unwrap_or(0)
}

fn measure(label: &str) {
    // devs glibc predates mallinfo2 (2.33); mallinfo int fields are
    // wide enough at this experiment's scale (live well under 2GB).
    let info = unsafe { libc::mallinfo() };
    eprintln!(
        "[measure] {label}: VmRSS={} kB live={:.1} MB free={:.1} MB",
        vmrss_kb(),
        info.uordblks as f64 / 1e6,
        info.fordblks as f64 / 1e6
    );
}

fn fragment_heap(seed: u64) -> Vec<Vec<u8>> {
    // Simulate post-bootstrap heap: a large live set with varied-size
    // holes punched by freeing every other chunk. Returned Vec must
    // stay alive across the probe (the live set is the point).
    // black_box + a real read sum defeat dead-allocation elimination.
    let mut keep: Vec<Vec<u8>> = Vec::new();
    let mut state = seed;
    let mut next_size = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        1_000_000 + ((state >> 33) % 11_000_000) as usize
    };
    for _ in 0..400 {
        let size = next_size();
        let mut chunk = vec![7u8; size];
        chunk[0] = 1;
        chunk[size - 1] = 2;
        std::hint::black_box(chunk.iter().map(|b| *b as u64).sum::<u64>());
        keep.push(chunk);
    }
    let mut i = 0;
    while i < keep.len() {
        keep.remove(i);
        i += 1;
    }
    keep
}

fn gen_wal(dir: &PathBuf, records: u64) {
    // Manual file generation: LocalWalWriter direct append blocks on
    // group-commit waits at this scale, which is beside the point.
    // Format: 64B file header, then 40B record headers + payload with
    // a strict prev_lsn chain from start_lsn 0 (what the probe checks).
    std::fs::create_dir_all(dir).expect("wal dir");
    let path = dir.join("thread_0_wal_00000001");
    let mut out = BufWriter::with_capacity(1 << 20, std::fs::File::create(&path).expect("wal file"));
    let file_header = WalFileHeader::new(0, 0, Lsn::ZERO);
    out.write_all(&file_header.as_bytes()).expect("file header");
    let payload = [42u8; 64];
    let mut prev: u64 = 0;
    let t0 = Instant::now();
    for i in 1..=records {
        let lsn = prev + 40 + payload.len() as u64;
        let header = WalHeader::new(WalOpType::InsertEdge, i, payload.len() as u32)
            .with_lsn(Lsn::new(lsn), Lsn::new(prev));
        out.write_all(&header.as_bytes()).expect("record header");
        out.write_all(&payload).expect("payload");
        prev = lsn;
        if i % 250_000 == 0 {
            eprintln!("[gen] {i}/{records} in {:?}", t0.elapsed());
        }
    }
    out.flush().expect("flush");
    eprintln!("[gen] done {records} records in {:?}", t0.elapsed());
}

fn probe(dir: &PathBuf, retain: bool, label: &str) {
    let parser = ParallelWalParser::new().with_verify_checksum(false);
    let mut seen: u64 = 0;
    let t0 = Instant::now();
    let stats = parser
        .for_each_entry(dir, retain, &mut |_entry| {
            seen += 1;
            if seen % 250_000 == 0 {
                measure(&format!("{label} mid@{seen}"));
            }
            true
        })
        .expect("probe");
    eprintln!(
        "[probe] {label}: entries={} last_lsn={} corrupted={} in {:?}",
        stats.entries_seen, stats.last_lsn, stats.corrupted_count, t0.elapsed()
    );
    measure(&format!("{label} end"));
}

fn main() {
    let root = PathBuf::from(std::env::var("RSSPROBE_DIR").unwrap_or_else(|_| "/tmp/rssprobe".into()));
    let wal_dir = root.join("wal");
    let records: u64 = std::env::var("RSSPROBE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);

    measure("start");
    if !wal_dir.exists() {
        gen_wal(&wal_dir, records);
    } else {
        eprintln!("[gen] reusing existing {}", wal_dir.display());
    }
    measure("after-gen");

    // Control: probe on a fresh (unfragmented) heap.
    probe(&wal_dir, false, "retain=false fresh");

    // Fragmented heap (live set held across probes), header-only probe.
    let frag = fragment_heap(0x1234_5678_9abc_def0);
    measure("after-fragment");
    probe(&wal_dir, false, "retain=false churned");
    measure("between-probes");

    // Concurrent churn threads (scheduler/GC stand-ins) during probe:
    // the LJ difference is minutes of multi-threaded arena churn.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for t in 0..4u64 {
        let stop = stop.clone();
        handles.push(std::thread::spawn(move || {
            let mut state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(t + 1);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let size = 4_000 + ((state >> 33) % 4_000_000) as usize;
                let mut chunk = vec![5u8; size];
                chunk[size - 1] = 9;
                std::hint::black_box(chunk.iter().map(|b| *b as u64).sum::<u64>());
            }
        }));
    }
    probe(&wal_dir, false, "retain=false churned+threads");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in handles { let _ = h.join(); }
    measure("after-thread-probe");

    // Payload-retaining probe (recovery pass 1 shape) on same heap.
    probe(&wal_dir, true, "retain=true churned");
    drop(frag);
    measure("after-release");

    measure("all-done");
    let _ = std::fs::remove_dir_all(&root);
}
