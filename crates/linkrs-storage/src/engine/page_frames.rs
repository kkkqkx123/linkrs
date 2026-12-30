//! Process-wide page-frame ledger: the single accounting source for
//! file-backed resident frames (evicted column chunks, PK disk buckets,
//! mapped edge groups, version-chain sidecars).
//!
//! A frame registers its byte size when it becomes resident (evicted to a
//! snapshot file, installed as a mapping) and releases it when the last
//! holder drops. Eviction, writeback and pin-failure counters are
//! monotonic process counters. Frames are pinned while a live view holds
//! them; the pinned count is the leak signal — a frame that never drops
//! stays pinned forever and shows up in every resource snapshot.
//!
//! The ledger owns accounting only. Loading, locking order and writeback
//! remain with the structure that owns the frame; this module is the one
//! place that counts them so snapshots never double-count or miss a frame.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Independently activatable process-wide soft budgets. Each gate
/// rests at the unset sentinel so the first declaration wins through
/// fetch-min (a zero resting value would win every fetch-min and
/// silently disarm that gate); reads map the sentinel back to zero,
/// which callers treat as disabled. Multiple instances in one process
/// share the smallest budget any of them declared for each gate, so
/// the ledger stays conservative. Context construction declares only
/// the gates whose prerequisites have been verified; the remaining
/// gates stay disarmed until separately activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetGate {
    VertexDecodeEviction,
    RecoverySpill,
    WriteSpill,
    OpenConvergence,
    IndexHotCache,
}

impl BudgetGate {
    #[cfg(test)]
    const ALL: [Self; 5] = [
        Self::VertexDecodeEviction,
        Self::RecoverySpill,
        Self::WriteSpill,
        Self::OpenConvergence,
        Self::IndexHotCache,
    ];

    const fn index(self) -> usize {
        match self {
            Self::VertexDecodeEviction => 0,
            Self::RecoverySpill => 1,
            Self::WriteSpill => 2,
            Self::OpenConvergence => 3,
            Self::IndexHotCache => 4,
        }
    }
}

static GATE_BUDGETS: [AtomicU64; 5] = [
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
];

pub fn set_gate_budget(gate: BudgetGate, bytes: u64) {
    if bytes == 0 {
        return;
    }
    GATE_BUDGETS[gate.index()].fetch_min(bytes, Ordering::Relaxed);
}

pub fn gate_budget(gate: BudgetGate) -> u64 {
    let stored = GATE_BUDGETS[gate.index()].load(Ordering::Relaxed);
    if stored == u64::MAX {
        0
    } else {
        stored
    }
}

/// Structural kind of a tracked frame, for per-kind resident attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    ColumnChunk,
    PkDiskBucket,
    EdgeMappedGroup,
    VersionChain,
}

#[derive(Debug, Default)]
struct FrameState {
    kind: FrameKind,
    bytes: u64,
    pinned: bool,
    /// Mapping base address for residency sampling; zero when the frame
    /// owns no addressable mapping range.
    addr: usize,
    /// Length of the sampled address range (the full mapping, which may
    /// exceed the accounted `bytes` when one mapping backs several frames
    /// or compressed bytes account smaller than the file).
    sampled_len: u64,
}

#[derive(Debug, Default)]
struct Ledger {
    frames: HashMap<u64, FrameState>,
    next_handle: u64,
    evictions: u64,
    writebacks: u64,
    pin_failures: u64,
}

/// Point-in-time ledger reading for resource snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageFrameSnapshot {
    pub resident_bytes: u64,
    pub frame_count: usize,
    pub pinned_frames: usize,
    pub pinned_bytes: u64,
    pub evictions: u64,
    pub writebacks: u64,
    pub pin_failures: u64,
    /// Sampled resident bytes of registered mappings (Linux `/proc/self/pagemap`
    /// present bits, falling back to `mincore`; zero on other platforms and
    /// for address-less frames). Cold mapped pages cost nothing here; only
    /// pages actually faulted in count.
    pub sampled_resident_bytes: u64,
    /// Sampled resident bytes per frame kind, same reading.
    pub sampled_by_kind: [u64; 4],
}

fn ledger() -> &'static Mutex<Ledger> {
    static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();
    LEDGER.get_or_init(|| {
        Mutex::new(Ledger {
            frames: HashMap::new(),
            next_handle: 1,
            evictions: 0,
            writebacks: 0,
            pin_failures: 0,
        })
    })
}

impl Default for FrameKind {
    fn default() -> Self {
        FrameKind::ColumnChunk
    }
}

/// Register one resident frame and return its guard. The frame stays
/// counted until the last guard clone drops.
pub fn register_frame(kind: FrameKind, bytes: u64, pinned: bool) -> Arc<FrameGuard> {
    register_frame_at(kind, bytes, pinned, 0, 0)
}

/// Register one frame backed by an addressable mapping range.
/// `addr`/`sampled_len` describe the range residency sampling walks;
/// `bytes` stays the accounting size, which may legitimately differ
/// (compressed snapshot bytes vs the whole sidecar mapping, one segment
/// of a shared sidecar mapping).
pub fn register_frame_at(
    kind: FrameKind,
    bytes: u64,
    pinned: bool,
    addr: usize,
    sampled_len: u64,
) -> Arc<FrameGuard> {
    let mut ledger = ledger().lock().expect("page frame ledger poisoned");
    let handle = ledger.next_handle;
    ledger.next_handle += 1;
    ledger.frames.insert(
        handle,
        FrameState {
            kind,
            bytes,
            pinned,
            addr,
            sampled_len,
        },
    );
    Arc::new(FrameGuard { handle })
}

/// RAII frame registration: dropping the last clone releases the frame.
#[derive(Debug)]
pub struct FrameGuard {
    handle: u64,
}

impl FrameGuard {
    pub fn handle(&self) -> u64 {
        self.handle
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        if let Ok(mut ledger) = ledger().lock() {
            ledger.frames.remove(&self.handle);
        }
    }
}

/// Record one eviction event (a resident structure moved to its file form).
pub fn record_eviction() {
    ledger()
        .lock()
        .expect("page frame ledger poisoned")
        .evictions += 1;
}

/// Record one writeback event (dirty content flushed before release).
pub fn record_writeback() {
    ledger()
        .lock()
        .expect("page frame ledger poisoned")
        .writebacks += 1;
}

/// Record one pin failure (required frame could not be pinned within budget).
pub fn record_pin_failure() {
    ledger()
        .lock()
        .expect("page frame ledger poisoned")
        .pin_failures += 1;
}

/// Pin or unpin one registered frame.
pub fn set_pinned(handle: u64, pinned: bool) {
    let mut ledger = ledger().lock().expect("page frame ledger poisoned");
    if let Some(frame) = ledger.frames.get_mut(&handle) {
        frame.pinned = pinned;
    }
}

/// Cached sampled-resident reading and its refresh instant. Sampling
/// walks every registered mapping with `/proc/self/pagemap` (falling back
/// to `mincore`); the cache follows the memory-window cadence so admission
/// never pays a syscall walk per statement.
static SAMPLE_CACHE: std::sync::Mutex<(Option<std::time::Instant>, [u64; 4])> =
    std::sync::Mutex::new((None, [0; 4]));

const SAMPLE_TTL: std::time::Duration = std::time::Duration::from_millis(250);

fn kind_index(kind: FrameKind) -> usize {
    match kind {
        FrameKind::ColumnChunk => 0,
        FrameKind::PkDiskBucket => 1,
        FrameKind::EdgeMappedGroup => 2,
        FrameKind::VersionChain => 3,
    }
}

/// Reusable scratch buffers for one residency walking pass. Keeping them
/// across frames removes the per-frame page-table sized allocations that
/// otherwise spike the allocator on every sample.
#[derive(Debug, Default)]
struct SampleScratch {
    pagemap: Vec<u8>,
    mincore: Vec<u8>,
}

/// Sample resident pages of every addressable range right now, freshly
/// walks all ranges. Linux-only residency bits; other platforms read 0.
/// Runs on a snapshot of the frame ranges taken under the ledger lock,
/// so the pagemap walk itself holds no lock.
fn sample_all_ranges(frames: &[(FrameKind, usize, u64)]) -> [u64; 4] {
    let mut by_kind = [0u64; 4];
    let mut scratch = SampleScratch::default();
    for &(kind, addr, sampled_len) in frames {
        if addr != 0 && sampled_len > 0 {
            by_kind[kind_index(kind)] =
                by_kind[kind_index(kind)].saturating_add(sample_range(addr, sampled_len, &mut scratch));
        }
    }
    // Overlapping ranges (several segment frames over one sidecar
    // mapping) would double-count shared pages: clamp the total to the
    // largest single range only when ranges share an address base is
    // unknowable cheaply, so instead the registration discipline keeps
    // sampled ranges disjoint per mapping (whole-mapping frames) or
    // segment-sliced. Segment slices of one mapping can share pages at
    // slice boundaries; the over-count is bounded by one page per slice
    // boundary and stays an observability estimate.
    by_kind
}

/// Sampled resident bytes per kind, reusing the cached reading while it
/// is younger than the window cadence.
pub fn sampled_by_kind() -> [u64; 4] {
    sampled_by_kind_fresh(false)
}

/// Sampled total across kinds, cached reading.
pub fn sampled_resident_bytes() -> u64 {
    sampled_by_kind().iter().sum()
}

/// Fresh sampled resident bytes of one address range, bypassing the
/// window cache. Diagnostic counterpart of the ledger walk: callers
/// attribute a single mapping without double-counting the global
/// sampled total it also feeds.
pub fn sample_resident_range(addr: usize, len: u64) -> u64 {
    if addr == 0 || len == 0 {
        return 0;
    }
    let mut scratch = SampleScratch::default();
    sample_range(addr, len, &mut scratch)
}

/// Force a fresh residency sample now (post-discard verification and
/// tests); returns the sampled total.
pub fn refresh_sampled_resident_bytes() -> u64 {
    sampled_by_kind_fresh(true).iter().sum()
}

fn sampled_by_kind_fresh(force: bool) -> [u64; 4] {
    let now = std::time::Instant::now();
    {
        let cache = SAMPLE_CACHE.lock().expect("sample cache poisoned");
        if !force
            && cache
                .0
                .is_some_and(|at| now.duration_since(at) < SAMPLE_TTL)
        {
            return cache.1;
        }
    }
    // Snapshot the addressable ranges under the ledger lock, then walk
    // pagemap/mincore with no lock held: a large mapping makes the walk
    // long, and concurrent admission snapshots must not serialize
    // behind the sample cache for its duration.
    let frames: Vec<(FrameKind, usize, u64)> = {
        let ledger = ledger().lock().expect("page frame ledger poisoned");
        ledger
            .frames
            .values()
            .map(|frame| (frame.kind, frame.addr, frame.sampled_len))
            .collect()
    };
    let sampled = sample_all_ranges(&frames);
    let mut cache = SAMPLE_CACHE.lock().expect("sample cache poisoned");
    if !force
        && cache
            .0
            .is_some_and(|at| std::time::Instant::now().duration_since(at) < SAMPLE_TTL)
    {
        return cache.1;
    }
    cache.0 = Some(now);
    cache.1 = sampled;
    sampled
}

/// Advise the kernel to drop clean pages of every registered mapping
/// (`MADV_DONTNEED` on Linux). All registered ranges are read-only file
/// mappings, so dropped pages re-fault from their files on next touch.
/// Returns the window-cached sampled reading observed before the discard
/// so idle paths honor the sampling TTL instead of forcing a full walk.
/// Other platforms discard nothing and return the (zero) sample.
pub fn discard_clean_pages() -> u64 {
    let before: u64 = sampled_by_kind().iter().sum();
    discard_ranges();
    let mut cache = SAMPLE_CACHE.lock().expect("sample cache poisoned");
    cache.0 = None;
    cache.1 = [0; 4];
    before
}

#[cfg(target_os = "linux")]
fn page_size() -> usize {
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as usize
    } else {
        4096
    }
}

#[cfg(target_os = "linux")]
fn sample_range(addr: usize, len: u64, scratch: &mut SampleScratch) -> u64 {
    // Pagemap present bits measure this process's page-table residency:
    // untouched mappings and DontNeed-dropped pages read absent even
    // while their file pages linger in the shared page cache, which is
    // exactly the locked-residency quantity admission must price.
    // Mincore would report page-cache presence instead, so it serves
    // only as the fallback when pagemap is unreadable.
    if let Some(resident) = sample_range_pagemap(addr, len, scratch) {
        return resident;
    }
    sample_range_mincore(addr, len, scratch)
}

#[cfg(target_os = "linux")]
fn sample_range_pagemap(addr: usize, len: u64, scratch: &mut SampleScratch) -> Option<u64> {
    use std::os::unix::fs::FileExt;
    static PAGEMAP: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    let file = PAGEMAP
        .get_or_init(|| std::fs::File::open("/proc/self/pagemap").ok())
        .as_ref()?;
    let ps = page_size() as u64;
    let base = (addr as u64) & !(ps - 1);
    let span = (addr as u64 - base).saturating_add(len);
    let pages = span.div_ceil(ps) as usize;
    let entries = &mut scratch.pagemap;
    entries.resize(pages * 8, 0);
    file.read_exact_at(entries, (base / ps) * 8).ok()?;
    let present = entries
        .as_chunks::<8>()
        .0
        .iter()
        .filter(|entry| u64::from_le_bytes(**entry) >> 63 == 1)
        .count() as u64;
    Some(present.saturating_mul(ps))
}

#[cfg(target_os = "linux")]
fn sample_range_mincore(addr: usize, len: u64, scratch: &mut SampleScratch) -> u64 {
    let ps = page_size() as u64;
    let base = (addr as u64) & !(ps - 1);
    let span = (addr as u64 - base).saturating_add(len);
    let pages = span.div_ceil(ps) as usize;
    let resident = &mut scratch.mincore;
    resident.resize(pages, 0);
    let ret = unsafe {
        libc::mincore(
            base as *mut libc::c_void,
            (pages as u64 * ps) as usize,
            resident.as_mut_ptr(),
        )
    };
    if ret != 0 {
        return 0;
    }
    let resident_pages = resident.iter().filter(|&&bits| bits & 1 != 0).count() as u64;
    resident_pages.saturating_mul(ps).min(pages as u64 * ps)
}

#[cfg(target_os = "linux")]
fn discard_ranges() {
    let ps = page_size() as u64;
    let ledger = ledger().lock().expect("page frame ledger poisoned");
    for frame in ledger.frames.values() {
        if frame.addr == 0 || frame.sampled_len == 0 {
            continue;
        }
        let base = (frame.addr as u64) & !(ps - 1);
        let span = (frame.addr as u64 - base).saturating_add(frame.sampled_len);
        let aligned = span.div_ceil(ps) * ps;
        let _ = unsafe {
            libc::madvise(
                base as *mut libc::c_void,
                aligned as usize,
                libc::MADV_DONTNEED,
            )
        };
    }
}

#[cfg(not(target_os = "linux"))]
fn sample_range(_addr: usize, _len: u64, _scratch: &mut SampleScratch) -> u64 {
    0
}

#[cfg(not(target_os = "linux"))]
fn discard_ranges() {}

/// Current ledger reading. The sampled fields reuse the window-cached
/// residency reading so admission snapshots never walk mappings per call.
pub fn snapshot() -> PageFrameSnapshot {
    let ledger = ledger().lock().expect("page frame ledger poisoned");
    let mut snap = PageFrameSnapshot {
        evictions: ledger.evictions,
        writebacks: ledger.writebacks,
        pin_failures: ledger.pin_failures,
        frame_count: ledger.frames.len(),
        ..Default::default()
    };
    for frame in ledger.frames.values() {
        snap.resident_bytes = snap.resident_bytes.saturating_add(frame.bytes);
        if frame.pinned {
            snap.pinned_frames += 1;
            snap.pinned_bytes = snap.pinned_bytes.saturating_add(frame.bytes);
        }
    }
    drop(ledger);
    snap.sampled_by_kind = sampled_by_kind();
    snap.sampled_resident_bytes = snap.sampled_by_kind.iter().sum();
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_register_drop_counts_once() {
        let before = snapshot();
        let guard = register_frame(FrameKind::PkDiskBucket, 4096, true);
        let cloned = Arc::clone(&guard);
        let during = snapshot();
        assert_eq!(during.frame_count, before.frame_count + 1);
        assert_eq!(during.resident_bytes, before.resident_bytes + 4096);
        assert_eq!(during.pinned_frames, before.pinned_frames + 1);
        drop(cloned);
        // One clone remains: still counted exactly once.
        assert_eq!(snapshot().frame_count, during.frame_count);
        drop(guard);
        let after = snapshot();
        assert_eq!(after.frame_count, before.frame_count);
        assert_eq!(after.resident_bytes, before.resident_bytes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sampled_residency_tracks_touched_pages_and_discard() {
        // One mapped file: after a discard the touched span samples
        // absent, after faulting one page in it samples present, and a
        // second discard drops it again. Baselines are relative because
        // the ledger is process-wide and sibling tests sample too.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sampled.bin");
        std::fs::write(&path, vec![7u8; 64 * 1024]).expect("write");
        let file = std::fs::File::open(&path).expect("open");
        let map = unsafe { memmap2::Mmap::map(&file) }.expect("map");
        let guard = register_frame_at(
            FrameKind::EdgeMappedGroup,
            map.len() as u64,
            true,
            map.as_ptr() as usize,
            map.len() as u64,
        );
        let _ = discard_clean_pages();
        let cold = refresh_sampled_resident_bytes();
        // Touch exactly one page.
        let first = map[0];
        assert_eq!(first, 7);
        let hot = refresh_sampled_resident_bytes();
        assert!(
            hot >= cold + 4096,
            "touched page must sample resident: cold={cold} hot={hot}"
        );
        let _ = discard_clean_pages();
        let dropped = refresh_sampled_resident_bytes();
        assert!(
            dropped < hot,
            "discard must lower sampled residency: hot={hot} dropped={dropped}"
        );
        drop(guard);
        drop(map);
    }

    #[test]
    fn gate_budget_keeps_smallest_and_ignores_zero() {
        for gate in BudgetGate::ALL {
            let before = gate_budget(gate);
            set_gate_budget(gate, 0);
            assert_eq!(gate_budget(gate), before);
            set_gate_budget(gate, u64::MAX);
            assert_eq!(gate_budget(gate), before);
        }
    }

    #[test]
    fn frame_counters_are_monotonic() {
        let before = snapshot();
        record_eviction();
        record_writeback();
        record_pin_failure();
        let after = snapshot();
        assert_eq!(after.evictions, before.evictions + 1);
        assert_eq!(after.writebacks, before.writebacks + 1);
        assert_eq!(after.pin_failures, before.pin_failures + 1);
    }
}
