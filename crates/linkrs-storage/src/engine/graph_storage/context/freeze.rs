use crate::engine::background_freeze::{FreezeGuard, FreezeReason, FreezeStats};
use crate::thread_pool::{BackgroundTaskHandle, StorageThreadPool};
use linkrs_core::types::{AutoCompactConfig, CompactConfig};
use linkrs_core::StorageResult;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::GraphStorageContext;

/// Per-instance state for batch-write maintenance deferral. Batch
/// bucket admission spills committed dirty groups to shells at
/// bucket boundaries; a concurrent freeze/compaction pass would
/// rematerialize every group inside that same window and defeat
/// the spill. A cooldown after the outermost guard release keeps
/// catch-up from reshaping those groups in the same accounting
/// window; the idle driver re-dispatches after the window.
pub(crate) struct BatchWriteDeferState {
    active: std::sync::atomic::AtomicU64,
    end_ms: std::sync::atomic::AtomicU64,
}

impl BatchWriteDeferState {
    pub(crate) fn new() -> Self {
        Self {
            active: std::sync::atomic::AtomicU64::new(0),
            end_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub(crate) fn deferral_active(&self) -> bool {
        if self.active.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            return true;
        }
        let ended = self.end_ms.load(std::sync::atomic::Ordering::Relaxed);
        if ended == 0 {
            return false;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        now_ms.saturating_sub(ended) < BATCH_WRITE_COOLDOWN_MS
    }
}

const BATCH_WRITE_COOLDOWN_MS: u64 = 30_000;

/// Soft memory limit derived from this context's configuration; the
/// maintenance convergence gate bounds retained dirty residency by it.
fn maintenance_convergence_threshold(config: &crate::engine::config::PropertyGraphConfig) -> usize {
    let resources = &config.resources;
    (resources.max_memory_bytes as f64 * resources.memory_soft_ratio).round() as usize
}

/// RAII counter for batch-write maintenance deferral. Nesting-safe:
/// only the outermost batch guard's release starts the cooldown.
pub(crate) struct BatchWriteDeferGuard {
    state: Arc<BatchWriteDeferState>,
}

impl BatchWriteDeferGuard {
    pub(crate) fn new(state: Arc<BatchWriteDeferState>) -> Self {
        state
            .active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { state }
    }
}

impl Drop for BatchWriteDeferGuard {
    fn drop(&mut self) {
        if self
            .state
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            == 1
        {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            self.state
                .end_ms
                .store(now_ms, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Idle gap suppression as a multiple of the idle driver period.
/// After a bulk-load session exits, the idle driver skips dispatches for
/// this many periods, so statement gaps inside a multi-statement import
/// script (COPY, DDL, next COPY) do not trigger full-table maintenance.
/// Each COPY exit refreshes the clock, so a script stays suppressed no
/// matter how many statements it holds as long as every gap is shorter
/// than the window. Write-path scheduling is unaffected and resumes on
/// the first post-bulk write.
pub(crate) const BULK_GAP_SUPPRESSION_MULTIPLIER: u32 = 4;

/// Idle fallback driver for CSR background maintenance.
///
/// The write path already schedules maintenance on pressure; this loop
/// covers writes that paused before crossing a threshold. Each wake only
/// dispatches through the shared `MaintenanceTask` single-flight and
/// completion-cooldown gate (`schedule_background_maintenance`), so an idle
/// pass is a no-op and never adds scheduling state of its own.
///
/// The driver wakes on a short quantum (capped at one second) but only
/// dispatches once the configured idle interval has elapsed since the
/// previous dispatch. The short quantum bounds shutdown lingering after
/// `stop` without an interruptible sleep primitive, while dispatches stay
/// low-frequency.
pub(crate) struct IdleMaintenanceDriver {
    handle: Option<BackgroundTaskHandle>,
}

impl IdleMaintenanceDriver {
    pub(crate) fn new() -> Self {
        Self { handle: None }
    }

    pub(crate) fn start(
        &mut self,
        interval: Duration,
        thread_pool: Arc<StorageThreadPool>,
        ctx: &GraphStorageContext,
    ) {
        if self.handle.is_some() || interval.is_zero() {
            return;
        }
        // The driver thread must not retain the handle registry it runs
        // from: the dispatch clone carries no idle handle, so dropping the
        // last storage handle drops this driver, which signals the loop to
        // exit instead of leaking the thread.
        let dispatch = ctx.clone_for_idle_maintenance();
        let quantum = interval.min(Duration::from_secs(1));
        let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut last_dispatch = Instant::now();
        let handle =
            thread_pool.spawn_periodic(running, quantum, Duration::from_millis(10), move || {
                if last_dispatch.elapsed() >= interval {
                    last_dispatch = Instant::now();
                    dispatch.schedule_idle_maintenance();
                }
            });
        self.handle = Some(handle);
    }

    pub(crate) fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.stop();
            handle.join();
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| h.is_running())
    }
}

impl Drop for IdleMaintenanceDriver {
    fn drop(&mut self) {
        // Signal only, never join: teardown must not block on the sleep
        // quantum. The loop observes the flag within one quantum and exits
        // on its own, releasing the dispatch clone.
        if let Some(handle) = self.handle.take() {
            handle.stop();
        }
    }
}

impl GraphStorageContext {
    /// Pure decision predicate for automatic vertex compaction: enabled,
    /// absolute hole count above `min_holes`, and hole ratio at or above
    /// `min_hole_ratio` (holes / allocated IDs).
    pub(crate) fn should_auto_compact(
        live: usize,
        allocated: usize,
        cfg: &AutoCompactConfig,
    ) -> bool {
        if !cfg.enable_vertex_compaction {
            return false;
        }
        let holes = allocated.saturating_sub(live);
        if holes < cfg.min_holes as usize {
            return false;
        }
        if allocated > 0 && (holes as f32) / (allocated as f32) < cfg.min_hole_ratio {
            return false;
        }
        true
    }

    /// Idle-only maintenance entry for the periodic fallback driver.
    /// Statement gaps inside a multi-statement import script suppress
    /// dispatches for a multiple of the idle period after the last
    /// bulk-load session exits. The write path keeps calling
    /// `schedule_background_maintenance` directly, so catch-up resumes on
    /// the first post-bulk write while idle gaps stay quiet.
    pub(crate) fn schedule_idle_maintenance(&self) {
        if self.should_suppress_idle_maintenance() {
            log::debug!("Idle maintenance suppressed in bulk-load statement gap");
            return;
        }
        // Read-only growth has no write admission to trigger relief; shed
        // evictable memory here so the soft band still converges.
        self.idle_soft_relief();
        self.schedule_background_maintenance();
    }

    /// Suppression window after a bulk-load session exits, derived from the
    /// idle driver period. `None` disables gap suppression (no persistence
    /// layer or idle loop disabled).
    pub(crate) fn idle_gap_window(&self) -> Option<Duration> {
        let interval = self
            .persistent
            .config
            .resources
            .background_idle_maintenance_interval;
        if interval.is_zero() {
            return None;
        }
        if self.persistent.persistence.is_none() {
            return None;
        }
        interval.checked_mul(BULK_GAP_SUPPRESSION_MULTIPLIER)
    }

    /// Whether the idle driver must skip this dispatch because a bulk-load
    /// session exited within the gap window. Pure predicate for tests; the
    /// write path never consults it.
    pub(crate) fn should_suppress_idle_maintenance(&self) -> bool {
        let Some(window) = self.idle_gap_window() else {
            return false;
        };
        self.persistent
            .persistence
            .as_ref()
            .is_some_and(|coordinator| {
                let guard = coordinator.read();
                guard.bulk_load_active()
                    || guard
                        .last_bulk_exit_elapsed()
                        .is_some_and(|elapsed| elapsed < window)
            })
    }

    /// Schedule the background maintenance task on the shared thread pool:
    /// automatic vertex compaction (if ID holes exceed thresholds) followed
    /// by delta freeze. Goes through the unified maintenance scheduler:
    /// single-flight, completion-time cooldown refreshed from
    /// `background_freeze_min_interval`, exponential no-progress backoff,
    /// panic-safe execution, and timeout observation. No-op while a previous
    /// maintenance run is in flight or the cooldown has not elapsed.
    pub(crate) fn schedule_background_maintenance(&self) {
        // Bulk-load suspension: a bulk session already defers threshold/time
        // checkpoint and flush triggers to the final close checkpoint, and
        // lock-holding background maintenance joins that suspension. Firing
        // full-table compaction/reclaim mid-import stalls every foreground
        // batch on the partition-table locks while reclaiming nothing (an
        // insert-heavy bulk has no tombstones or old versions yet). Catch-up
        // runs resume on the first post-bulk write through the normal budget
        // gate, so deferral only shifts the work, never drops it.
        if self
            .persistent
            .persistence
            .as_ref()
            .is_some_and(|coordinator| coordinator.read().bulk_load_active())
        {
            return;
        }
        // Batch-write deferral: bucket admission owns residency
        // shaping while a batch loop runs; background freeze and
        // compaction stay out of the way until it finishes. The
        // cooldown window after the batch ends keeps the resuming
        // pass from rematerializing the groups the batch parked
        // inside the same accounting window; the idle driver
        // re-dispatches after the window.
        if self.runtime.batch_write_defer.deferral_active() {
            return;
        }
        // Throttle re-scheduling from the write path. Once the mutable-CSR
        // budget is crossed, `needs_background_maintenance()` stays true and the
        // per-edge insert hot path calls this on *every* edge. Without a
        // cooldown each completed run re-arms immediately and the foreground
        // writer blocks on the very partition-table lock the background freeze
        // is holding — a feedback loop that inflates a ~10µs insert to
        // milliseconds. A single run already makes progress; only re-arm after
        // `background_freeze_min_interval`, measured from the previous run's
        // completion. Consecutive no-progress runs back off exponentially.
        let task = self.runtime.background_maintenance_task.clone();
        task.set_min_cooldown(
            self.persistent
                .config
                .resources
                .background_freeze_min_interval,
        );
        task.set_timeout(self.persistent.config.resources.operation_timeout);
        let context = self.clone();
        let scheduled = task.try_spawn(move || {
            let progressed = match context.trigger_background_maintenance() {
                Ok(progress) => progress,
                Err(error) => {
                    log::warn!("Background maintenance failed: {}", error);
                    false
                }
            };
            if progressed {
                log::debug!("Background maintenance made progress");
            }
            progressed
        });
        if !scheduled && log::log_enabled!(log::Level::Debug) {
            log::debug!(
                "Background maintenance throttled: {}",
                task.diagnostics().summary(),
            );
        }
    }

    /// Run background maintenance synchronously: automatic vertex compaction
    /// followed by single-segment edge compaction, then per-table automatic
    /// maintenance (tombstone GC, property compaction).
    /// Captures watermarks once and shares across all sub-passes. Progress
    /// covers every sub-pass so useful edge maintenance never counts as
    /// no-progress backoff input.
    pub(crate) fn trigger_background_maintenance(&self) -> StorageResult<bool> {
        // A checkpoint storage phase is serializing fenced tables;
        // maintenance mutations must not interleave with its flush.
        // The idle driver re-dispatches next round.
        if self
            .persistent
            .auto_commit_write_gate
            .is_checkpoint_storage_active()
        {
            return Ok(false);
        }
        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        let vertex_progress = self
            .maybe_auto_compact_vertices_with_watermarks(&wm)
            .unwrap_or_else(|e| {
                log::warn!("Automatic vertex compaction failed: {}", e);
                false
            });
        let freeze_progress = self.trigger_background_freeze_with_watermarks(&wm)?;
        let edge_progress = self.trigger_auto_edge_maintenance_with_watermarks(&wm)?;
        crate::engine::allocator::release_free_pages();
        Ok(vertex_progress || freeze_progress || edge_progress)
    }

    fn trigger_auto_edge_maintenance_with_watermarks(
        &self,
        wm: &linkrs_transaction::MvccWatermarks,
    ) -> StorageResult<bool> {
        let margin = self.persistent.config.gc_safety_margin;
        // Soft limit from this context's live configuration; zero
        // disables convergence.
        let converge_threshold = maintenance_convergence_threshold(&self.persistent.config);
        let progressed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progressed_clone = progressed.clone();
        self.persistent
            .data_store
            .for_all_edge_partitions_mut(|_key, table| {
                let ran = table.maybe_run_auto_maintenance_with_watermarks(wm, margin);
                // Only tables whose pass actually ran (and may have
                // materialized groups wholesale) pay residency convergence;
                // healthy tables keep serving without the spill estimate.
                // Failure keeps the groups resident and logs, never aborts
                // the pass.
                if ran > 0 {
                    if let Err(error) = table.converge_maintenance_residency(converge_threshold) {
                        log::warn!(
                            "post-maintenance residency convergence failed on {}: {}",
                            table.label(),
                            error
                        );
                    }
                }
                if ran > 0 {
                    progressed_clone.store(true, std::sync::atomic::Ordering::Release);
                    if log::log_enabled!(log::Level::Debug) {
                        log::debug!(
                            "Auto edge maintenance (watermark) ran {} passes on {} (tombstones={})",
                            ran,
                            table.label(),
                            table.mvcc.total_tombstone_count()
                        );
                    }
                }
                Ok(())
            })?;
        Ok(progressed.load(std::sync::atomic::Ordering::Acquire))
    }

    fn maybe_auto_compact_vertices_with_watermarks(
        &self,
        wm: &linkrs_transaction::MvccWatermarks,
    ) -> StorageResult<bool> {
        let cfg = &self.persistent.config.auto_compact;
        if !cfg.enable_vertex_compaction {
            return Ok(false);
        }

        let now = std::time::Instant::now();
        {
            let last = self.runtime.last_auto_compact.lock();
            if let Some(prev) = *last {
                if now.duration_since(prev).as_secs() < cfg.min_interval_secs {
                    return Ok(false);
                }
            }
        }

        // Per-partition scheduling: hole stats are measured per label under
        // the catalog read lock, and only labels above the watermark are
        // compacted. Untouched labels are never locked.
        let per_label: Vec<(linkrs_core::types::LabelId, usize, usize)> = {
            let safe_ts = wm.safe_gc_timestamp();
            self.persistent.data_store.with_vertex_tables(|tables| {
                let mut out = Vec::with_capacity(tables.len());
                for (label, table) in tables.iter() {
                    let (l, a) = table.approximate_id_hole_stats(safe_ts);
                    out.push((*label, l, a));
                }
                out
            })
        };
        let live: usize = per_label.iter().map(|(_, l, _)| *l).sum();
        let allocated: usize = per_label.iter().map(|(_, _, a)| *a).sum();

        let targets: Vec<linkrs_core::types::LabelId> = per_label
            .iter()
            .filter(|(_, l, a)| Self::should_auto_compact(*l, *a, cfg))
            .map(|(label, _, _)| *label)
            .collect();
        if targets.is_empty() {
            return Ok(false);
        }

        let margin = self.persistent.config.gc_safety_margin;
        let cleanup_ts = wm.safe_gc_timestamp_with_margin(margin);
        let removed = self.compact_vertex_labels_stable(&targets, cleanup_ts)?;
        *self.runtime.last_auto_compact.lock() = Some(std::time::Instant::now());
        log::info!(
            "Automatic vertex compaction removed {} vertices (holes={}, live={})",
            removed,
            allocated.saturating_sub(live),
            live
        );
        Ok(removed > 0)
    }

    pub(crate) fn get_freeze_stats(&self) -> Option<FreezeStats> {
        self.runtime
            .background_freeze_manager
            .as_ref()
            .map(|m| m.get_stats())
    }

    pub fn trigger_background_freeze(&self) -> StorageResult<()> {
        let gc = self.gc_coordinator();
        let wm = gc.capture_watermarks();
        self.trigger_background_freeze_with_watermarks(&wm)
            .map(|_| ())
    }

    fn trigger_background_freeze_with_watermarks(
        &self,
        wm: &linkrs_transaction::MvccWatermarks,
    ) -> StorageResult<bool> {
        // Reserve ratio 0.5 doubles the compacted capacity (matches the
        // original 2.0 growth intent; 2.0 clamps to 1.0 inside
        // `with_fixed_ratio` and would divide by zero in the CSR rebuild).
        let config = CompactConfig::with_fixed_ratio(true, 0.5);
        // One watermark capture shared by every table in this pass, margin
        // applied to absorb the capture-execute race.
        let margin = self.persistent.config.gc_safety_margin;
        let converge_threshold = maintenance_convergence_threshold(&self.persistent.config);

        // Use FreezeGuard to manage freeze statistics
        let mut freeze_guard = self
            .runtime
            .background_freeze_manager
            .as_ref()
            .map(|m| FreezeGuard::new(m.clone()));

        // Read-only pre-scan under per-table shared locks: healthy tables
        // keep serving foreground writes while we decide which partitions
        // actually need a CSR rebuild.
        let total_delta_edges = std::sync::atomic::AtomicU64::new(0);
        let targets: Vec<(crate::engine::data_store::EdgeTableKey, FreezeReason)> = self
            .persistent
            .data_store
            .for_all_edge_partitions(|key, table| {
                let delta_edges = table.delta_edge_count();
                total_delta_edges.fetch_add(delta_edges, std::sync::atomic::Ordering::Relaxed);
                let deletion_stats = table.deletion_stats();
                let needs_reclaim = deletion_stats.total_deleted_edges > 0
                    || table.has_fragmented_group(crate::edge::GROUP_FRAGMENTATION_THRESHOLD);
                if !needs_reclaim {
                    return Ok(None);
                }
                let reason = if let Some(ref manager) = self.runtime.background_freeze_manager {
                    let input = crate::engine::config::FreezeDecisionInput {
                        delta_edge_count: delta_edges,
                        delta_memory_bytes: table.mutable_delta_memory_bytes(),
                        deletion_ratio: deletion_stats.deletion_ratio(),
                    };
                    if manager.should_freeze_with_stats(&input) {
                        let decision = manager.get_freeze_decision_with_stats(&input);
                        log::debug!("Freeze triggered: {}", decision.summary());
                        Some(decision.freeze_reason)
                    } else {
                        if log::log_enabled!(log::Level::Debug) {
                            log::debug!("Skip freeze: {}", manager.get_reason(&input));
                        }
                        None
                    }
                } else if delta_edges >= self.persistent.config.freeze.delta_edge_threshold {
                    Some(FreezeReason::EdgeCountExceeded)
                } else {
                    None
                };
                Ok(reason.map(|reason| (key, reason)))
            })?
            .into_iter()
            .flatten()
            .collect();

        if let Some(ref manager) = self.runtime.background_freeze_manager {
            manager.record_delta_size(total_delta_edges.load(std::sync::atomic::Ordering::Relaxed));
        }

        let keys: Vec<crate::engine::data_store::EdgeTableKey> =
            targets.iter().map(|(key, _)| *key).collect();
        let frozen_by_table =
            self.persistent
                .data_store
                .for_edge_partitions_mut_by_keys(&keys, |_key, table| {
                    let reserve_ratio =
                        config.compute_reserve_ratio(table.edge_count() as usize, 0);
                    // Background freeze skips the full drift audit (load,
                    // explicit compaction and authority reclaim keep it)
                    // and a single failing table must not abort the pass.
                    let frozen_here = match table.compact_csr_only_with_watermarks_audited(
                        wm,
                        margin,
                        reserve_ratio,
                        false,
                    ) {
                        Ok(removed) => removed as u64,
                        Err(error) => {
                            log::warn!(
                                "background freeze skipped table {}: {}",
                                table.label(),
                                error
                            );
                            return Ok(0);
                        }
                    };
                    table.compact_properties_with_watermarks(wm, margin);
                    // The compaction materialized shelled groups to reclaim
                    // them; spill the retained set back under the shared
                    // budget share instead of leaving it resident for the
                    // rest of an idle session.
                    if let Err(error) = table.converge_maintenance_residency(converge_threshold) {
                        log::warn!(
                            "post-freeze residency convergence failed on {}: {}",
                            table.label(),
                            error
                        );
                    }
                    Ok(frozen_here)
                })?;

        let total_frozen: u64 = frozen_by_table.into_iter().sum();
        let any_frozen = !targets.is_empty();
        let freeze_reasons: std::collections::HashSet<FreezeReason> =
            targets.into_iter().map(|(_, reason)| reason).collect();

        if any_frozen {
            // Record freeze via guard (automatically logged on drop)
            if let Some(ref mut guard) = freeze_guard {
                guard.record_edges(total_frozen);
            }

            if self.runtime.background_freeze_manager.is_some() {
                let reason_str = if freeze_reasons.is_empty() {
                    "none".to_string()
                } else {
                    freeze_reasons
                        .iter()
                        .map(|r| match r {
                            crate::engine::background_freeze::FreezeReason::EdgeCountExceeded => {
                                "edges"
                            }
                            crate::engine::background_freeze::FreezeReason::MemoryExceeded => {
                                "memory"
                            }
                            crate::engine::background_freeze::FreezeReason::DeletionExceeded => {
                                "deletions"
                            }
                            crate::engine::background_freeze::FreezeReason::Both => "edges+memory",
                            crate::engine::background_freeze::FreezeReason::None => "none",
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                };

                log::info!(
                    "Background freeze: {} edges frozen (reason: {})",
                    total_frozen,
                    reason_str
                );
            }
        }

        Ok(any_frozen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::config::PropertyGraphConfig;
    use std::time::Duration;

    fn cfg() -> AutoCompactConfig {
        AutoCompactConfig {
            enable_vertex_compaction: true,
            min_holes: 100,
            min_hole_ratio: 0.25,
            min_interval_secs: 3600,
        }
    }

    #[test]
    fn test_should_auto_compact_below_absolute_threshold() {
        assert!(!GraphStorageContext::should_auto_compact(
            1000,
            1050,
            &cfg()
        ));
    }

    #[test]
    fn test_should_auto_compact_below_ratio_threshold() {
        assert!(!GraphStorageContext::should_auto_compact(
            9000,
            10_000,
            &cfg()
        ));
    }

    #[test]
    fn test_should_auto_compact_above_both_thresholds() {
        assert!(GraphStorageContext::should_auto_compact(
            7000,
            10_000,
            &cfg()
        ));
    }

    #[test]
    fn test_should_auto_compact_disabled() {
        let mut c = cfg();
        c.enable_vertex_compaction = false;
        assert!(!GraphStorageContext::should_auto_compact(0, 10_000, &c));
    }

    #[test]
    fn test_should_auto_compact_empty_table() {
        assert!(!GraphStorageContext::should_auto_compact(0, 0, &cfg()));
    }

    #[test]
    fn test_background_freeze_manager_basics() {
        use crate::engine::background_freeze::BackgroundFreezeManager;
        use crate::engine::config::{FreezeConfig, FreezeDecisionInput};

        let config = FreezeConfig {
            delta_edge_threshold: 1000,
            delta_memory_threshold_bytes: 256 * 1024 * 1024,
            deletion_threshold: 0.5,
        };
        let manager = BackgroundFreezeManager::from_config(config);

        // Test should_freeze decision (only edge count threshold)
        let input1 = FreezeDecisionInput {
            delta_edge_count: 500,
            delta_memory_bytes: 100 * 1024 * 1024,
            deletion_ratio: 0.1,
        };
        assert!(!manager.should_freeze_with_stats(&input1));

        let input2 = FreezeDecisionInput {
            delta_edge_count: 1000,
            ..input1
        };
        assert!(manager.should_freeze_with_stats(&input2));

        let input3 = FreezeDecisionInput {
            delta_edge_count: 1500,
            ..input1
        };
        assert!(manager.should_freeze_with_stats(&input3));

        // Test should_freeze with memory threshold exceeded
        let input4 = FreezeDecisionInput {
            delta_edge_count: 500,
            delta_memory_bytes: 300 * 1024 * 1024,
            deletion_ratio: 0.1,
        };
        assert!(manager.should_freeze_with_stats(&input4));

        // Test should_freeze with deletion threshold exceeded
        let input5 = FreezeDecisionInput {
            deletion_ratio: 0.6,
            ..input1
        };
        assert!(manager.should_freeze_with_stats(&input5));

        // Test record_freeze
        manager.record_freeze(100, 50);
        let stats = manager.get_stats();
        assert_eq!(stats.freeze_count, 1);
        assert_eq!(stats.total_frozen_edges, 100);
        assert_eq!(stats.last_freeze_duration_ms, 50);

        // Test record_delta_size
        manager.record_delta_size(750);
        let stats = manager.get_stats();
        assert_eq!(stats.current_delta_edges, 750);
    }

    #[test]
    fn batch_write_deferral_is_instance_local() {
        let first = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("first context");
        let second = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("second context");
        let guard = BatchWriteDeferGuard::new(first.runtime.batch_write_defer.clone());
        assert!(first.runtime.batch_write_defer.deferral_active());
        assert!(!second.runtime.batch_write_defer.deferral_active());
        drop(guard);
        // Outermost release starts a per-instance cooldown; the other
        // instance is unaffected throughout.
        assert!(first.runtime.batch_write_defer.deferral_active());
        assert!(!second.runtime.batch_write_defer.deferral_active());
    }

    #[test]
    fn test_idle_maintenance_auto_starts_from_config() {
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::default())
            .expect("storage context");
        assert!(ctx.is_idle_maintenance_running());
        assert!(ctx.maintenance_overview().idle_maintenance_running);
        ctx.stop_idle_maintenance();
        assert!(!ctx.is_idle_maintenance_running());
        assert!(!ctx.maintenance_overview().idle_maintenance_running);
    }

    #[test]
    fn test_idle_maintenance_zero_interval_stays_stopped() {
        let ctx = GraphStorageContext::new_with_config(PropertyGraphConfig::test())
            .expect("storage context");
        assert!(!ctx.is_idle_maintenance_running());
        ctx.start_idle_maintenance();
        assert!(!ctx.is_idle_maintenance_running());
    }

    #[test]
    fn test_idle_maintenance_dispatches_background_passes() {
        let mut property_config = PropertyGraphConfig::test();
        property_config
            .resources
            .background_idle_maintenance_interval = Duration::from_millis(50);
        let ctx = GraphStorageContext::new_with_config(property_config).expect("storage context");
        assert!(ctx.is_idle_maintenance_running());
        for _ in 0..200 {
            if ctx.background_maintenance_diagnostics().total_runs >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            ctx.background_maintenance_diagnostics().total_runs >= 1,
            "idle driver must dispatch at least one background pass"
        );
        ctx.stop_idle_maintenance();
        assert!(!ctx.is_idle_maintenance_running());
    }

    #[test]
    fn test_idle_gap_window_derives_from_interval() {
        let ctx = GraphStorageContext::new();
        assert!(
            ctx.idle_gap_window().is_none(),
            "in-memory storage has no persistence gap clock"
        );
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut persistence_config = crate::engine::PersistenceConfig::for_work_dir(dir.path());
        persistence_config
            .property_graph_config
            .resources
            .background_idle_maintenance_interval = Duration::from_millis(100);
        let ctx =
            GraphStorageContext::new_with_persistence(dir.path().to_path_buf(), persistence_config)
                .expect("file-backed context");
        assert_eq!(
            ctx.idle_gap_window(),
            Some(Duration::from_millis(100) * BULK_GAP_SUPPRESSION_MULTIPLIER),
        );
        ctx.stop_idle_maintenance();
    }

    #[test]
    fn test_idle_gap_suppresses_statement_gaps_then_recovers() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut persistence_config = crate::engine::PersistenceConfig::for_work_dir(dir.path());
        persistence_config
            .property_graph_config
            .resources
            .background_idle_maintenance_interval = Duration::from_millis(50);
        let ctx =
            GraphStorageContext::new_with_persistence(dir.path().to_path_buf(), persistence_config)
                .expect("file-backed context");
        let persistence = ctx
            .persistent
            .persistence
            .clone()
            .expect("file-backed persistence");
        assert!(!ctx.should_suppress_idle_maintenance());
        persistence.read().enter_bulk_load();
        assert!(ctx.should_suppress_idle_maintenance());
        persistence.read().exit_bulk_load();
        assert!(
            ctx.should_suppress_idle_maintenance(),
            "statement gap right after COPY must stay suppressed"
        );
        std::thread::sleep(
            Duration::from_millis(50) * BULK_GAP_SUPPRESSION_MULTIPLIER
                + Duration::from_millis(100),
        );
        assert!(
            !ctx.should_suppress_idle_maintenance(),
            "suppression must lift after the window so catch-up resumes"
        );
        ctx.stop_idle_maintenance();
    }

    #[test]
    fn test_idle_gap_clock_starts_on_last_bulk_exit() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut persistence_config = crate::engine::PersistenceConfig::for_work_dir(dir.path());
        persistence_config
            .property_graph_config
            .resources
            .background_idle_maintenance_interval = Duration::from_millis(50);
        let ctx =
            GraphStorageContext::new_with_persistence(dir.path().to_path_buf(), persistence_config)
                .expect("file-backed context");
        let persistence = ctx
            .persistent
            .persistence
            .clone()
            .expect("file-backed persistence");
        persistence.read().enter_bulk_load();
        persistence.read().enter_bulk_load();
        persistence.read().exit_bulk_load();
        assert!(
            persistence.read().last_bulk_exit_elapsed().is_none(),
            "overlapping session exit must not start the gap clock"
        );
        assert!(ctx.should_suppress_idle_maintenance());
        persistence.read().exit_bulk_load();
        assert!(
            persistence.read().last_bulk_exit_elapsed().is_some(),
            "last exit starts the gap clock"
        );
        assert!(ctx.should_suppress_idle_maintenance());
        ctx.stop_idle_maintenance();
    }
}
