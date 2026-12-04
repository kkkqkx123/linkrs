//! Auto-commit batch window operations.
//!
//! Storage engines that support a shared [`AutoCommitBatchWindow`] implement
//! this trait so batch loaders can acquire the auto-commit write gate and
//! register MVCC snapshots once for a run of statements.

use crate::engine::graph_storage::{AutoCommitBatchWindow, BulkLoadSession};
use linkrs_core::{StorageError, StorageResult};
use std::sync::Arc;

/// Operations for running a run of auto-commit DML statements inside a shared
/// batch window.
pub trait AutoCommitBatchOps: Send + Sync {
    fn begin_auto_commit_batch(&self) -> StorageResult<Arc<AutoCommitBatchWindow>>;

    fn bind_auto_commit_statement(
        &self,
        window: &Arc<AutoCommitBatchWindow>,
    ) -> StorageResult<Self>
    where
        Self: Sized;

    fn finalize_auto_commit_batch(&self, window: &AutoCommitBatchWindow) -> StorageResult<()>;

    /// Object-safe variant of [`Self::bind_auto_commit_statement`]: returns
    /// the bound statement storage as a boxed [`crate::StorageWriter`]
    /// carrying the window's operation context (shared undo log in group
    /// mode), so writers behind a `dyn QueryStorage` handle can join the
    /// window. The default implementation is `not_supported`.
    fn bind_auto_commit_writer(
        &self,
        _window: &Arc<AutoCommitBatchWindow>,
    ) -> StorageResult<Box<dyn crate::StorageWriter + '_>> {
        Err(StorageError::not_supported(
            "bind_auto_commit_writer is not supported by this storage implementation",
        ))
    }
}

/// Group-commit operations on top of an [`AutoCommitBatchWindow`].
/// The window is shared with `AutoCommitBatchOps`; `bind_auto_commit_statement`
/// is mode-aware: bound inside a group window it reuses the shared write
/// timestamp and undo log, so no separate bind method is needed.
///
/// The group commit point takes an explicit durability level. Sync keeps
/// one fsync covering the whole group; sub-Sync levels skip the fsyncs and
/// trade crash durability for ingest speed. Callers pass Sync by default.
pub trait AutoCommitGroupOps: Send + Sync {
    /// Open a group window (gate + shared snapshots + shared write timestamp).
    fn begin_auto_commit_group(&self) -> StorageResult<Arc<AutoCommitBatchWindow>>;
    /// Single group commit point with explicit durability.
    fn finalize_auto_commit_group(
        &self,
        window: &AutoCommitBatchWindow,
        durability: linkrs_core::types::DurabilityLevel,
    ) -> StorageResult<()>;
    /// Roll back every statement bound to this group via its shared undo log,
    /// then release the window's snapshots and gate. Default: not supported.
    fn rollback_auto_commit_group(&self, _window: &AutoCommitBatchWindow) -> StorageResult<()> {
        Err(StorageError::not_supported(
            "rollback_auto_commit_group is not supported by this storage implementation",
        ))
    }
    /// Open a bulk-load session suspending threshold/time-based checkpoint
    /// and flush triggers for the group's duration. The caller finishes the
    /// session after the group commit so the ingest anchors in one final
    /// checkpoint instead of O(n²) mid-load full rewrites. Default: no
    /// session (engines without a persistence layer keep current behavior).
    fn begin_bulk_load_session(&self) -> StorageResult<Option<BulkLoadSession>> {
        Ok(None)
    }
    /// Staged bytes held by one group window plus the hard-limit budget
    /// they count against. Loaders sample this per batch to size commit
    /// chunks adaptively; `None` means the engine does not account group
    /// staging (old fixed chunk sizes apply).
    fn staging_memory_usage(&self, _window: &Arc<AutoCommitBatchWindow>) -> Option<(u64, u64)> {
        None
    }
}
