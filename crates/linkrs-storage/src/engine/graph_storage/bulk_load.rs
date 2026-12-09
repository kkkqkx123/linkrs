//! Bulk-load session: suspend mid-load checkpoint/flush triggers, then run
//! exactly one final checkpoint.
//!
//! Without this, a large auto-commit ingest fires a checkpoint every
//! `checkpoint_threshold` WAL bytes. Each of those checkpoints flushes the
//! **full** dataset (the incremental/shadow-page path is defeated during a
//! bulk load: the first checkpoint has no baseline, and a slow checkpoint
//! ages the baseline past `MAX_BASELINE_AGE_MS`, cascading further full
//! rewrites). The k-th checkpoint therefore rewrites ~k·threshold records
//! and the total flush cost is amortized **O(n²)** in the number of loaded
//! statements. A 20100-statement load measured ~194s this way, versus ~28s
//! with checkpoints suspended (linear, ~1.4 ms/statement).
//!
//! A session suppresses threshold/time-based checkpoint and flush triggers
//! (see `PersistenceCoordinator::should_checkpoint` / `should_flush`) while
//! keeping the hard `max_wal_size` safety valve active, and running a final
//! checkpoint in [`BulkLoadSession::finish`] whenever one is due: back-to-back
//! sessions inside a multi-statement script share the amortization instead
//! of flushing the whole dataset once per statement.

use std::sync::Arc;
use std::time::Duration;

use linkrs_core::StorageResult;

use crate::engine::graph_storage::context::GraphStorageContext;
use crate::engine::persistence_coordinator::{CheckpointStats, PersistenceCoordinator};

/// Guard for one bulk-load session, created by
/// [`crate::GraphStorage::begin_bulk_load`].
///
/// While the session is alive, threshold/time-based checkpoint and flush
/// triggers are suspended. Call [`BulkLoadSession::finish`] to lift the
/// suspension and run the single final checkpoint; dropping the session
/// without finishing still lifts the suspension (no checkpoint), so an
/// aborted load never leaves the storage muted.
pub struct BulkLoadSession {
    coordinator: Option<Arc<parking_lot::RwLock<PersistenceCoordinator>>>,
    ctx: Arc<GraphStorageContext>,
    finished: bool,
}

impl BulkLoadSession {
    pub(crate) fn new(
        coordinator: Option<Arc<parking_lot::RwLock<PersistenceCoordinator>>>,
        ctx: Arc<GraphStorageContext>,
    ) -> Self {
        if let Some(persistence) = &coordinator {
            persistence.read().enter_bulk_load();
        }
        Self {
            coordinator,
            ctx,
            finished: false,
        }
    }

    /// Whether checkpoint/flush suspension is currently engaged.
    pub fn active(&self) -> bool {
        self.coordinator
            .as_ref()
            .is_some_and(|persistence| persistence.read().bulk_load_active())
    }

    /// Lift this session's suspension reference and run the final checkpoint
    /// when one is due, so back-to-back sessions in a multi-statement script
    /// share the amortization instead of flushing the whole dataset once
    /// per statement.
    ///
    /// The checkpoint is skipped when another bulk-load session is still
    /// active (an outer import-script guard): the outermost session's finish
    /// anchors the whole script, so inner per-statement finishes only drop
    /// their own reference. It is also skipped when the previous checkpoint
    /// landed recently, or when overlapping persistence work landed while
    /// waiting for the state to settle.
    /// Durability is unaffected: group commit already synced the WAL and
    /// replay recovers everything, while the hard `max_wal_size` valve stays
    /// active throughout and bounds the unanchored tail. A migration landing
    /// after the session's last write surfaces loudly instead: its pending
    /// flag survives the skip and the next write errors rather than
    /// silently proceeding.
    ///
    /// Suspension stays engaged for remaining sessions; only the outermost
    /// finish evaluates whether a checkpoint is due.
    ///
    /// In-memory storage has no persistence layer; the session is a no-op and
    /// `Ok(None)` is returned.
    pub fn finish(mut self) -> StorageResult<Option<CheckpointStats>> {
        let Some(persistence) = self.release() else {
            self.finished = true;
            return Ok(None);
        };
        self.finished = true;
        // Script scope: an outer import-script guard still holds suspension,
        // so this inner per-statement finish only drops its own reference.
        // The outermost finish (or the close path) anchors the whole script
        // with one checkpoint instead of one full rewrite per statement.
        if persistence.read().bulk_load_active() {
            return Ok(None);
        }
        // A bulk session's final checkpoint exists to bound crash-replay
        // work, and replay cost scales with WAL bytes, not wall-clock time.
        // A fixed time interval would fire after nearly every statement of a
        // long script (each COPY takes minutes at scale), turning the bulk
        // "one final checkpoint" design back into per-statement full
        // rewrites. Checkpoint only when the unanchored WAL tail is big
        // enough to justify a full rewrite; the close path always runs the
        // final checkpoint, so skipping here only extends the WAL tail,
        // which stays bounded by the max_wal_size valve.
        let checkpoint_due = || {
            let coordinator = persistence.read();
            let tail = coordinator.wal_bytes_since(*coordinator.last_checkpoint_lsn.read());
            tail >= coordinator.config.max_wal_size / 4
        };
        if !checkpoint_due() {
            return Ok(None);
        }
        // A background persistence operation (e.g. the max-WAL-size valve
        // firing mid-script) may still hold the state when a back-to-back
        // COPY finishes. Failing the import here would abort a long load over
        // a transient overlap, so wait for the operation to settle and re-run
        // the recency check: work that landed while waiting already anchors
        // the committed data. The wait is bounded; an operation that never
        // settles still surfaces loudly instead of hanging the load.
        const SETTLE_INTERVAL: Duration = Duration::from_millis(100);
        const SETTLE_TIMEOUT: Duration = Duration::from_secs(600);
        let deadline = std::time::Instant::now() + SETTLE_TIMEOUT;
        loop {
            match persistence.read().try_enter_checkpoint() {
                Ok(guard) => {
                    return crate::engine::graph_storage::persistence::create_checkpoint_with_guard(
                        &self.ctx,
                        guard,
                        linkrs_metrics::CheckpointTriggerReason::Explicit,
                    );
                }
                Err(e) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(e);
                    }
                    if !checkpoint_due() {
                        return Ok(None);
                    }
                    std::thread::sleep(SETTLE_INTERVAL);
                }
            }
        }
    }

    /// Lift this session's suspension reference without running the final
    /// checkpoint. Data loaded so far stays recoverable through WAL replay.
    pub fn abandon(mut self) {
        self.release();
        self.finished = true;
    }

    /// Release the suspension reference and consume the coordinator handle.
    /// Returns `None` when there is no persistence layer or the session was
    /// already released; each session releases exactly once because the
    /// handle is taken out of `self`.
    fn release(&mut self) -> Option<Arc<parking_lot::RwLock<PersistenceCoordinator>>> {
        let persistence = self.coordinator.take()?;
        persistence.read().exit_bulk_load();
        Some(persistence)
    }
}

impl Drop for BulkLoadSession {
    fn drop(&mut self) {
        if !self.finished {
            self.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::PersistenceConfig;
    use tempfile::TempDir;

    fn test_coordinator() -> Arc<parking_lot::RwLock<PersistenceCoordinator>> {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = PersistenceConfig::for_work_dir(temp_dir.path());
        Arc::new(parking_lot::RwLock::new(
            PersistenceCoordinator::new(config).expect("coordinator"),
        ))
    }

    /// In-memory context; the session only holds it for `finish`, which the
    /// release-behavior tests below never call (the final-checkpoint path is
    /// covered by the e2e perf tests on a full persistent storage).
    fn ctx() -> Arc<GraphStorageContext> {
        Arc::new(GraphStorageContext::new())
    }

    #[test]
    fn overlapping_sessions_keep_suspension_until_last_exits() {
        let persistence = test_coordinator();

        let session_a = BulkLoadSession::new(Some(persistence.clone()), ctx());
        let session_b = BulkLoadSession::new(Some(persistence.clone()), ctx());
        assert!(session_a.active());
        assert!(session_b.active());

        // The first session exiting must not un-suspend the other one.
        session_a.abandon();
        assert!(
            persistence.read().bulk_load_active(),
            "suspension must persist while another session is active"
        );

        drop(session_b);
        assert!(
            !persistence.read().bulk_load_active(),
            "suspension lifts only after the last session exits"
        );
    }

    #[test]
    fn session_count_is_reentrant_per_session() {
        let persistence = test_coordinator();

        for _ in 0..3 {
            let session = BulkLoadSession::new(Some(persistence.clone()), ctx());
            assert!(persistence.read().bulk_load_active());
            session.abandon();
            assert!(!persistence.read().bulk_load_active());
        }
    }

    #[test]
    fn unfinished_session_releases_on_drop() {
        let persistence = test_coordinator();

        {
            let _session = BulkLoadSession::new(Some(persistence.clone()), ctx());
            assert!(persistence.read().bulk_load_active());
        }
        assert!(
            !persistence.read().bulk_load_active(),
            "dropping without finish/abandon must still release the reference"
        );
    }

    #[test]
    fn session_without_persistence_is_noop() {
        let session = BulkLoadSession::new(None, ctx());
        assert!(!session.active());
        session.abandon();
    }

    #[test]
    fn nested_inner_finish_defers_final_checkpoint_to_outer_session() {
        let temp_dir = TempDir::new().expect("temp dir");
        let mut config = PersistenceConfig::for_work_dir(temp_dir.path());
        config.max_wal_size = 16;
        config.checkpoint_threshold = 8;
        let persistence = Arc::new(parking_lot::RwLock::new(
            PersistenceCoordinator::new(config).expect("coordinator"),
        ));
        // Grow the unanchored WAL tail past the quarter-max due line, so
        // an unguarded finish would attempt a checkpoint instead of
        // returning early.
        {
            let wal = persistence
                .read()
                .wal_manager()
                .expect("WAL should be enabled");
            for _ in 0..4 {
                wal.write()
                    .append_entry(
                        linkrs_core::wal::types::WalOpType::InsertVertex,
                        0 as linkrs_core::types::Timestamp,
                        &[],
                    )
                    .expect("test WAL append should succeed");
            }
        }
        let outer = BulkLoadSession::new(Some(persistence.clone()), ctx());
        let inner = BulkLoadSession::new(Some(persistence.clone()), ctx());
        let outcome = inner.finish().expect("inner finish must defer cleanly");
        assert!(
            outcome.is_none(),
            "inner finish must defer the final checkpoint while the outer import-script guard is held"
        );
        assert!(
            persistence.read().bulk_load_active(),
            "suspension stays engaged for the outer guard"
        );
        assert!(
            persistence.read().last_bulk_exit_elapsed().is_none(),
            "the statement-gap clock must not start until the outer guard exits"
        );
        outer.abandon();
        assert!(!persistence.read().bulk_load_active());
        assert!(
            persistence.read().last_bulk_exit_elapsed().is_some(),
            "the gap clock starts only on the outermost exit"
        );
    }

    #[test]
    fn file_backed_storage_opens_engaged_session_through_group_trait() {
        use crate::AutoCommitGroupOps;
        let dir = TempDir::new().expect("temp dir");
        let storage =
            crate::GraphStorage::open_with_persistence(dir.path().to_path_buf(), false, None)
                .expect("file-backed storage opens");
        // The COPY path reaches the session through the group trait on a
        // trait object; an engaged session here proves the wiring, while a
        // missing coordinator would silently keep the old behavior.
        let session = crate::AutoCommitGroupOps::begin_bulk_load_session(&storage)
            .expect("bulk-load session opens");
        let Some(session) = session else {
            panic!("file-backed storage must provide a bulk-load session");
        };
        assert!(
            session.active(),
            "file-backed session must suspend checkpoint triggers"
        );
        session.abandon();
    }
}
