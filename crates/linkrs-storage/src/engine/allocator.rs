//! Allocator retention controls and process residency reading.
//!
//! Glibc keeps freed heap pages in its arenas by default; idle maintenance
//! can make the engine look resident long after it dropped its buffers.
//! These helpers tune the trim thresholds once at startup, hand freed pages
//! back after heavy passes, and expose the current RSS for retention
//! accounting.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::sync::Once;

/// Apply conservative glibc trim thresholds once per process. This is a
/// best-effort aid; explicit `malloc_trim` calls remain the primary release
/// path.
pub(crate) fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        static TUNE: Once = Once::new();
        TUNE.call_once(|| unsafe {
            // glibc C ABI calls with fixed integer options and no pointers;
            // see docs/archive/unsafe.md for the safety analysis.
            libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
            libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
        });
    }
}

/// Return free heap pages to the operating system. No-op on platforms
/// without glibc `malloc_trim`.
pub(crate) fn release_free_pages() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        // glibc C ABI call with a zero trim argument and no pointers;
        // see docs/archive/unsafe.md for the safety analysis.
        libc::malloc_trim(0);
    }
}

/// Resident set size in bytes from `/proc/self/status`, or zero when the
/// platform does not expose it.
pub(crate) fn process_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return 0;
        };
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("VmRSS:") {
                let kb = value
                    .split_whitespace()
                    .next()
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .unwrap_or(0);
                return kb.saturating_mul(1024);
            }
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}
