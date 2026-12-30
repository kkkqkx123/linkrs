//! Snapshot-file sidecar cache for group base files.
//!
//! Every packable group base gains a snapshot sidecar holding the packed
//! immutable view of the same rows: frozen bases carry their own form,
//! mutable bases pack through the same freeze packing the explicit freeze
//! operation uses, so mapped reads observe the same logical entries
//! (tombstones verbatim, reserved gap slots dropped). The sidecar is a
//! derived read cache only — the base file stays authoritative, and the
//! load side attaches the mapping only when no append delta is pending
//! and the header validates against the directory entry.

use crate::edge::edge_table::checkpoint::snapshot::{snapshot_path_for, write_snapshot_file};
use crate::edge::{CsrVariant, ImmutableCsr};
use linkrs_core::StorageResult;
use std::path::Path;

/// Packed immutable view of one heap variant, or `None` when the variant
/// holds no packable rows. The single packing dispatch shared by flush
/// sidecar writes and open-time transcoding, so both derive the mapping
/// from exactly the same rows.
pub(crate) fn pack_variant_snapshot(variant: &CsrVariant) -> Option<ImmutableCsr> {
    match variant {
        CsrVariant::Frozen(csr) => Some((**csr).clone()),
        CsrVariant::Multiple(csr) => Some(ImmutableCsr::pack_from_mutable(csr)),
        CsrVariant::Single(csr) => Some(ImmutableCsr::pack_single_from(csr)),
        CsrVariant::Pure(csr) => Some(ImmutableCsr::pack_from_pure(csr)),
        CsrVariant::Bundled(csr) => Some(ImmutableCsr::pack_from_bundled(csr)),
        CsrVariant::None { .. } => None,
    }
}

/// Sync the snapshot-file sidecar with a freshly written group base file.
///
/// Packable bases gain (or refresh) a snapshot file from the same heap
/// variant the base was serialized from; unpackable bases remove any
/// stale sidecar, so after every flush the sidecar exists exactly when
/// the base holds packable bytes.
pub(crate) fn sync_snapshot_file(base_path: &Path, variant: &CsrVariant) -> StorageResult<()> {
    let snapshot = snapshot_path_for(base_path);
    match variant {
        // Frozen bases write their own packed columns directly, with no
        // intermediate copy.
        CsrVariant::Frozen(csr) => write_snapshot_file(csr, &snapshot),
        CsrVariant::None { .. } => {
            let _ = std::fs::remove_file(&snapshot);
            Ok(())
        }
        mutable => match pack_variant_snapshot(mutable) {
            Some(packed) => write_snapshot_file(&packed, &snapshot),
            None => {
                let _ = std::fs::remove_file(&snapshot);
                Ok(())
            }
        },
    }
}

/// Backfill a missing snapshot file for an otherwise clean packable
/// group. Missing files are the only trigger; existing ones are already
/// in sync. Callers pass heap variants only: a shell placeholder packs
/// to an empty view and must never reach this entry.
pub(crate) fn backfill_snapshot_file(base_path: &Path, variant: &CsrVariant) -> StorageResult<()> {
    if snapshot_path_for(base_path).exists() {
        return Ok(());
    }
    match pack_variant_snapshot(variant) {
        Some(packed) => write_snapshot_file(&packed, &snapshot_path_for(base_path)),
        None => Ok(()),
    }
}
