use super::common::{make_bounded_table, make_spill_table, make_table};
use crate::edge::edge_table::checkpoint::{
    out_append_file, out_group_file, props_group_file, ts_group_file,
};
use linkrs_core::Value;

#[test]
fn persistence_live_markers_are_current() {
    // Guards the documented layout in `edge_table::persistence`: the single
    // mutable dump marker is the only version-like negotiation left. It
    // selects the live write mode, not history.
    assert_eq!(
        crate::edge::mutable_csr::serialization::MUTABLE_CSR_FORMAT_VERSION,
        10
    );
}

#[test]
fn clean_groups_are_skipped_on_flush() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let group_zero = dir.path().join(out_group_file(0));
    assert!(group_zero.exists());
    let stamp = group_zero.metadata().unwrap().modified().unwrap();

    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("second flush should succeed");
    assert_eq!(group_zero.metadata().unwrap().modified().unwrap(), stamp);
}

#[test]
fn flush_records_incremental_checkpoint_metrics() {
    use linkrs_metrics::{MetricType, StatsManager};

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let stats = std::sync::Arc::new(StatsManager::new());
    table.set_stats_manager(stats.clone());
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let bytes = stats
        .get_value(MetricType::CheckpointIncrementalBytesFlushed)
        .unwrap_or(0);
    assert!(bytes > 0, "flushed bytes should be recorded");
    assert_eq!(
        stats.get_value(MetricType::CheckpointStrategyIncremental),
        Some(1)
    );
}

#[test]
fn flush_without_metrics_registry_behaves_the_same() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush without a registry should succeed");
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.has_edge(0, 1, 0, 200));
}

#[test]
fn insert_only_flush_reports_append_only() {
    use crate::edge::EdgeCheckpointKind;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::AppendOnly);
}

#[test]
fn delete_flush_reports_rebalance() {
    use crate::edge::EdgeCheckpointKind;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    table.delete_edge(0, 1, 0, 200).unwrap();
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::Rebalance);
}

#[test]
fn property_only_update_skips_topology_rewrite() {
    use crate::edge::EdgeCheckpointKind;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let group_zero = dir.path().join(out_group_file(0));
    let stamp = group_zero.metadata().unwrap().modified().unwrap();

    table
        .update_edge_property(0, 1, 0, "weight", &Value::Double(9.0), 200)
        .expect("property update should succeed");
    assert!(!table.out_csr.column_dirty_group_ids().is_empty());
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::AppendOnly);
    assert_eq!(group_zero.metadata().unwrap().modified().unwrap(), stamp);
}

#[test]
fn remap_forces_rebalance_checkpoint() {
    use crate::edge::EdgeCheckpointKind;
    use std::collections::HashMap;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table.insert_edge(5000, 6000, 0, &[], 100).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert!(table.out_csr.dirty_group_ids().is_empty());

    let src_mapping: HashMap<u32, u32> = [(5000u32, 2u32)].into_iter().collect();
    let dst_mapping: HashMap<u32, u32> = [(6000u32, 3u32)].into_iter().collect();
    table
        .remap_vertex_ids(Some(&src_mapping), Some(&dst_mapping))
        .expect("remap should succeed");
    assert!(!table.out_csr.dirty_group_ids().is_empty());
    assert!(table.has_edge(2, 3, 0, 200));
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::Rebalance);
}

#[test]
fn flush_reports_tombstone_totals_to_registry() {
    use linkrs_metrics::{MetricType, StatsManager};

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    table.delete_edge(0, 1, 0, 200).unwrap();
    let stats = std::sync::Arc::new(StatsManager::new());
    table.set_stats_manager(stats.clone());
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert_eq!(stats.get_value(MetricType::TombstoneCount), Some(1));
    assert!(
        stats
            .get_value(MetricType::TombstoneMemoryBytes)
            .unwrap_or(0)
            > 0
    );
}

#[test]
fn append_only_flush_skips_base_rewrite() {
    use crate::edge::EdgeCheckpointKind;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("first flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::AppendOnly);
    // First flush of a new group writes the base; no sidecar exists yet.
    let base_path = dir.path().join(out_group_file(0));
    assert!(base_path.exists());
    assert!(!dir.path().join(out_append_file(0)).exists());
    let stamp = base_path.metadata().unwrap().modified().unwrap();

    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 110)
        .unwrap();
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("second flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::AppendOnly);
    // Insert-only groups persist the sidecar alone: the base is untouched.
    assert_eq!(base_path.metadata().unwrap().modified().unwrap(), stamp);
    assert!(dir.path().join(out_append_file(0)).exists());

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(0, 2, 0, 200));
    assert_eq!(loaded.edge_count(), 2);
}

#[test]
fn cumulative_sidecars_survive_two_append_flushes() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("first flush should succeed");
    // Two insert-only batches with a flush each: the second sidecar must
    // accumulate the first, never overwrite it.
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 110)
        .unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("second flush should succeed");
    table
        .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 120)
        .unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("third flush should succeed");

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(0, 2, 0, 200));
    assert!(loaded.has_edge(0, 3, 0, 200));
    assert_eq!(loaded.edge_count(), 3);
}

#[test]
fn delete_flush_rewrites_base_and_drops_sidecar() {
    use crate::edge::EdgeCheckpointKind;

    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("first flush should succeed");
    table
        .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 110)
        .unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("append flush should succeed");
    assert!(dir.path().join(out_append_file(0)).exists());

    table.delete_edge(0, 1, 0, 200).unwrap();
    let kind = table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("delete flush should succeed");
    assert_eq!(kind, EdgeCheckpointKind::Rebalance);
    // The base merge absorbs the sidecar: no append file remains.
    assert!(!dir.path().join(out_append_file(0)).exists());

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(!loaded.has_edge(0, 1, 0, 250));
    assert!(loaded.has_edge(0, 2, 0, 250));
    assert!(loaded.has_edge(0, 3, 0, 250));
    assert_eq!(loaded.edge_count(), 2);
}

#[test]
fn small_write_sidecar_stays_proportional_to_dirty_scale() {
    let mut table = make_table();
    for i in 0..200u32 {
        table.insert_edge(i, i + 1000, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let base_len = std::fs::metadata(dir.path().join(out_group_file(0)))
        .expect("base readable")
        .len();

    table.insert_edge(0, 2001, 0, &[], 110).unwrap();
    table.insert_edge(1, 2002, 0, &[], 110).unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("small flush should succeed");
    let sidecar_len = std::fs::metadata(dir.path().join(out_append_file(0)))
        .expect("sidecar readable")
        .len();
    // Two fresh edges persist as a small delta, not a group rewrite.
    assert!(
        (sidecar_len as f64) < (base_len as f64) / 4.0,
        "sidecar {} must stay far below base {}",
        sidecar_len,
        base_len
    );
    // Region dirt is cleared by the flush that persists it.
    assert!(table.out_csr.dirty_region_ids(0).is_empty());
}

#[test]
fn small_timestamp_write_stays_proportional_to_dirty_owners() {
    let mut table = make_table();
    for i in 0..100u32 {
        table.insert_edge(i, i + 1000, 0, &[], 100).unwrap();
    }
    for i in 5000..5100u32 {
        table.insert_edge(i, i + 1000, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let baseline_ts: u64 = dir
        .path()
        .read_dir()
        .expect("read dir")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("ts_g"))
        .map(|entry| entry.metadata().map(|meta| meta.len()).unwrap_or(0))
        .sum();
    assert!(baseline_ts > 0);

    table.insert_edge(0, 2001, 0, &[], 110).unwrap();
    table.insert_edge(1, 2002, 0, &[], 110).unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("small flush should succeed");
    let small_ts = std::fs::metadata(dir.path().join(ts_group_file(0)))
        .expect("dirty ts shard readable")
        .len();
    assert!(
        (small_ts as f64) < (baseline_ts as f64),
        "dirty ts shard {} must stay below baseline total {}",
        small_ts,
        baseline_ts
    );
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.has_edge(0, 2001, 0, 200));
    assert_eq!(
        loaded.mvcc.creation_ts_of(linkrs_core::types::EdgeId(200)),
        Some(110)
    );
}

#[test]
fn small_property_write_stays_proportional_to_dirty_owners() {
    let mut table = make_table();
    for i in 0..100u32 {
        table
            .insert_edge(
                i,
                i + 1000,
                0,
                &[("weight".into(), Value::Double(1.0))],
                100,
            )
            .unwrap();
    }
    for i in 5000..5100u32 {
        table
            .insert_edge(
                i,
                i + 1000,
                0,
                &[("weight".into(), Value::Double(2.0))],
                100,
            )
            .unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let baseline_props: u64 = dir
        .path()
        .read_dir()
        .expect("read dir")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("props_g"))
        .map(|entry| entry.metadata().map(|meta| meta.len()).unwrap_or(0))
        .sum();
    assert!(baseline_props > 0);

    table
        .update_edge_property(0, 1000, 0, "weight", &Value::Double(9.0), 200)
        .expect("property update should succeed");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("small flush should succeed");
    let small_props = std::fs::metadata(dir.path().join(props_group_file(0)))
        .expect("dirty props shard readable")
        .len();
    assert!(
        (small_props as f64) < (baseline_props as f64),
        "dirty props shard {} must stay below baseline total {}",
        small_props,
        baseline_props
    );
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    let record = loaded.get_edge(0, 1000, 0, 200).expect("edge survives");
    assert!(record
        .properties
        .iter()
        .any(|(k, v)| &**k == "weight" && *v == Value::Double(9.0)));
}

#[test]
fn append_bound_forces_base_merge() {
    let mut table = make_bounded_table(4);
    table.insert_edge(0, 1, 0, &[], 100).unwrap();
    table.insert_edge(0, 2, 0, &[], 100).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    for i in 3..8u32 {
        table.insert_edge(0, i, 0, &[], 110).unwrap();
    }
    let before = table.edge_count();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("bound flush should succeed");
    assert!(dir.path().join(out_group_file(0)).exists());
    assert!(!dir.path().join(out_append_file(0)).exists());
    assert_eq!(table.edge_count(), before);
    let mut loaded = make_bounded_table(4);
    loaded.load(dir.path()).expect("load should succeed");
    assert_eq!(loaded.edge_count(), before);
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(0, 7, 0, 200));
}

#[test]
fn under_bound_stays_sidecar() {
    let mut table = make_bounded_table(16);
    table.insert_edge(0, 1, 0, &[], 100).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let base_path = dir.path().join(out_group_file(0));
    assert!(base_path.exists());
    let stamp = base_path.metadata().unwrap().modified().unwrap();
    table.insert_edge(0, 2, 0, &[], 110).unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("small flush should succeed");
    assert!(dir.path().join(out_append_file(0)).exists());
    assert_eq!(base_path.metadata().unwrap().modified().unwrap(), stamp);
    let mut loaded = make_bounded_table(16);
    loaded.load(dir.path()).expect("load should succeed");
    assert_eq!(loaded.edge_count(), 2);
}

#[test]
fn carryover_reuses_previous_files_for_clean_table() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(2, 3, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    table
        .flush(
            prev.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    assert!(
        table.checkpoint_carryover_eligible(),
        "flushed table with no new writes must be carryover eligible"
    );
    let next = tempfile::tempdir().expect("next checkpoint dir");
    assert!(
        table
            .carryover_checkpoint_from(prev.path(), next.path())
            .expect("carryover should succeed"),
        "previous manifest exists so carryover must engage"
    );
    assert!(
        !next.path().join("edge_wal.bin").exists(),
        "the live redo log never travels with carried files"
    );
    let mut loaded = make_table();
    loaded.load(next.path()).expect("carried directory loads");
    assert!(loaded.audit_copy_drift().is_empty());
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(2, 3, 0, 200));
    assert_eq!(loaded.edge_count(), 2);
}

#[test]
fn carryover_links_instead_of_copying() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    table
        .flush(
            prev.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let next = tempfile::tempdir().expect("next checkpoint dir");
    assert!(table
        .carryover_checkpoint_from(prev.path(), next.path())
        .expect("carryover should succeed"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let carried = next.path().join(out_group_file(0));
        assert!(carried.exists());
        let before = std::fs::metadata(prev.path().join(out_group_file(0))).unwrap();
        let after = std::fs::metadata(&carried).unwrap();
        assert_eq!(before.ino(), after.ino(), "carryover must link, not copy");
        assert!(after.nlink() >= 2);
    }
}

#[test]
fn dirty_table_is_not_carryover_eligible() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    table
        .flush(
            prev.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    assert!(table.checkpoint_carryover_eligible());
    table
        .insert_edge(4, 5, 0, &[("weight".into(), Value::Double(3.0))], 110)
        .unwrap();
    assert!(
        !table.checkpoint_carryover_eligible(),
        "a new insert must force a real flush"
    );
}

#[test]
fn carryover_refuses_without_previous_manifest() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    let next = tempfile::tempdir().expect("next checkpoint dir");
    assert!(
        !table
            .carryover_checkpoint_from(prev.path(), next.path())
            .expect("missing manifest must not error"),
        "no previous manifest means a full flush"
    );
}

#[test]
fn flush_after_carryover_never_mutates_published_tree() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    table
        .flush(
            prev.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let prev_owners_at_flush =
        std::fs::read(prev.path().join("owners.dense")).expect("baseline dense owners");
    assert!(
        !prev_owners_at_flush.is_empty(),
        "the baseline flush must publish the owner sidecar"
    );

    let mut loaded = make_table();
    loaded.load(prev.path()).expect("previous tree loads");
    // The load rebuild materializes the timestamp sidecar into the
    // previous tree; snapshot both sidecars from that point so the
    // carryover-plus-flush below is what must leave them untouched.
    let prev_timestamps =
        std::fs::read(prev.path().join("timestamps.dense")).expect("loaded dense timestamps");
    let prev_owners = std::fs::read(prev.path().join("owners.dense")).expect("loaded dense owners");
    let next = tempfile::tempdir().expect("next checkpoint dir");
    assert!(loaded
        .carryover_checkpoint_from(prev.path(), next.path())
        .expect("carryover should succeed"));
    loaded
        .insert_edge(2, 3, 0, &[("weight".into(), Value::Double(2.0))], 110)
        .unwrap();
    loaded
        .flush(
            next.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("post-carryover flush should succeed");

    assert_eq!(
        std::fs::read(prev.path().join("timestamps.dense")).expect("reread prev timestamps"),
        prev_timestamps,
        "published timestamp sidecar bytes must survive a later flush untouched"
    );
    assert_eq!(
        std::fs::read(prev.path().join("owners.dense")).expect("reread prev owners"),
        prev_owners,
        "published owner sidecar bytes must survive a later flush untouched"
    );

    let mut from_next = make_table();
    from_next.load(next.path()).expect("next tree loads");
    assert_eq!(from_next.edge_count(), 2);
    assert!(from_next.has_edge(2, 3, 0, 200));
    let mut from_prev = make_table();
    from_prev
        .load(prev.path())
        .expect("previous tree still loads");
    assert_eq!(from_prev.edge_count(), 1);
    assert!(!from_prev.has_edge(2, 3, 0, 200));
}

#[test]
fn carryover_skips_live_log_and_scratch_files() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let prev = tempfile::tempdir().expect("previous checkpoint dir");
    table
        .flush(
            prev.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    std::fs::write(prev.path().join("edge_wal.bin"), b"live redo").unwrap();
    std::fs::write(prev.path().join("stale.tmp"), b"scratch").unwrap();
    let next = tempfile::tempdir().expect("next checkpoint dir");
    assert!(table
        .carryover_checkpoint_from(prev.path(), next.path())
        .expect("carryover should succeed"));
    assert!(!next.path().join("edge_wal.bin").exists());
    assert!(!next.path().join("stale.tmp").exists());
    assert!(next.path().join(out_group_file(0)).exists());
}

#[test]
fn recovery_spill_bounds_dirty_residency_and_flush_absorbs() {
    let threshold = 8 * 1024usize;
    let mut table = make_spill_table(threshold);
    for i in 0..8000u32 {
        table.insert_edge(i, i + 1, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");

    // Reopen as shells, then replay a tail under the spill window.
    let mut loaded = make_spill_table(threshold);
    loaded.load(dir.path()).expect("load should succeed");
    loaded.set_recovery_spill_active(true);
    for i in 0..4000u32 {
        loaded.insert_edge(i, 500_000 + i, 0, &[], 110).unwrap();
    }
    loaded.set_recovery_spill_active(false);

    let dirty = loaded.dirty_heap_bytes();
    assert!(
        dirty <= threshold + 1024 * 1024,
        "dirty residency {dirty} must stay near the {threshold} spill threshold"
    );
    let spill_files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("spill_"))
        .collect();
    assert!(
        !spill_files.is_empty(),
        "tail replay must spill some groups"
    );
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(3999, 503_999, 0, 200));

    // The checkpoint flush absorbs spill images and sweeps them.
    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        assert!(
            !entry.file_name().to_string_lossy().starts_with("spill_"),
            "spill file {} must be swept after flush",
            entry.path().display()
        );
    }
    let mut reloaded = make_spill_table(threshold);
    reloaded.load(dir2.path()).expect("reload should succeed");
    {
        use crate::edge::CsrBase;
        assert_eq!(reloaded.out_csr.edge_count(), 12_000);
    }
    assert!(reloaded.has_edge(0, 1, 0, 200));
    assert!(reloaded.has_edge(3999, 503_999, 0, 200));
}

#[test]
fn frozen_heap_counts_in_spill_share_and_spills_to_frozen_shell() {
    let mut table = make_spill_table(0);
    for i in 0..2000u32 {
        table.insert_edge(i, i + 1, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");

    let mut loaded = make_spill_table(0);
    loaded.load(dir.path()).expect("load should succeed");
    loaded
        .freeze_group(true, 0, linkrs_core::types::Timestamp::MAX, 0.0)
        .unwrap();
    loaded
        .freeze_group(false, 0, linkrs_core::types::Timestamp::MAX, 0.0)
        .unwrap();
    assert!(loaded.out_csr.is_frozen(0), "group must be heap frozen");

    // Retained frozen heap is inside the spill share measure.
    let before = loaded.dirty_heap_bytes();
    assert!(
        before > 0,
        "retained frozen heap must count in the spill share"
    );

    let freed = loaded.spill_frozen_group(true, 0).unwrap();
    assert!(freed > 0, "frozen spill must free heap bytes");
    assert!(loaded.out_csr.group_is_shell(0));
    assert!(loaded.out_csr.group_shell_frozen(0));
    let after = loaded.dirty_heap_bytes();
    assert!(
        after < before,
        "spilling one frozen group must shrink the shared measure: {before} -> {after}"
    );
    let snapshot_spills = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".snapshot.spill")
        })
        .count();
    assert_eq!(snapshot_spills, 1, "one frozen snapshot spill must exist");

    // Reads serve from the mapped spill snapshot; writes stay rejected.
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(1999, 2000, 0, 200));
    assert!(
        loaded.insert_edge(1, 900_000, 0, &[], 300).is_err(),
        "frozen shelled group must reject writes"
    );

    // The absorbing flush persists the frozen group and sweeps spills.
    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        assert!(
            !entry.file_name().to_string_lossy().starts_with("spill_"),
            "spill file {} must be swept after flush",
            entry.path().display()
        );
    }
    let mut reloaded = make_spill_table(0);
    reloaded.load(dir2.path()).expect("reload should succeed");
    {
        use crate::edge::CsrBase;
        assert_eq!(reloaded.out_csr.edge_count(), 2000);
    }
    assert!(reloaded.has_edge(0, 1, 0, 200));
    assert!(reloaded.has_edge(1999, 2000, 0, 200));
    reloaded.unfreeze_group(true, 0).unwrap();
    reloaded.insert_edge(1, 900_000, 0, &[], 300).unwrap();
    assert!(reloaded.has_edge(1, 900_000, 0, 400));
}

#[test]
fn clean_frozen_heap_after_flush_converges_to_frozen_shell() {
    let mut table = make_spill_table(0);
    for i in 0..2000u32 {
        table.insert_edge(i, i + 1, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");

    let mut loaded = make_spill_table(0);
    loaded.load(dir.path()).expect("load should succeed");
    loaded
        .freeze_group(true, 0, linkrs_core::types::Timestamp::MAX, 0.0)
        .unwrap();
    loaded
        .freeze_group(false, 0, linkrs_core::types::Timestamp::MAX, 0.0)
        .unwrap();

    // Flushing clears dirt while the packed frozen group stays in heap;
    // this is the retained shape maintenance must be able to evict.
    loaded
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should clear frozen dirt");
    assert!(loaded.out_csr.is_frozen(0));
    assert!(!loaded.out_csr.group_is_shell(0));
    assert!(!loaded.out_csr.needs_checkpoint(0));
    let before = loaded.dirty_heap_bytes();
    assert!(
        before > 0,
        "clean frozen heap must count in the spill share"
    );

    loaded
        .converge_maintenance_residency(1)
        .expect("convergence should succeed");
    assert!(loaded.out_csr.group_is_shell(0));
    assert!(loaded.out_csr.group_shell_frozen(0));
    assert!(loaded.in_csr.group_is_shell(0));
    assert!(loaded.in_csr.group_shell_frozen(0));
    assert!(
        loaded.dirty_heap_bytes() < before,
        "clean frozen convergence must release heap bytes"
    );
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(
        loaded.insert_edge(1, 900_000, 0, &[], 300).is_err(),
        "converged frozen shell must still reject writes"
    );

    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        assert!(
            !entry.file_name().to_string_lossy().starts_with("spill_"),
            "spill file {} must be swept after flush",
            entry.path().display()
        );
    }
    let mut reloaded = make_spill_table(0);
    reloaded.load(dir2.path()).expect("reload should succeed");
    {
        use crate::edge::CsrBase;
        assert_eq!(reloaded.out_csr.edge_count(), 2000);
    }
    assert!(reloaded.has_edge(0, 1, 0, 200));
}

#[test]
fn dirty_property_groups_converge_under_spill_share() {
    let mut table = make_table();
    for group in 0..8u32 {
        let base = group << 12;
        for offset in 0..4u32 {
            let src = base + offset;
            table
                .insert_edge(
                    src,
                    src + 500_000,
                    0,
                    &[("weight".into(), Value::Double(1.0))],
                    100,
                )
                .unwrap();
        }
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    for group in 0..8u32 {
        let src = group << 12;
        loaded
            .update_edge_property(src, src + 500_000, 0, "weight", &Value::Double(2.0), 200)
            .expect("property update should succeed");
    }
    let dirty_before = loaded.properties.clean_dirty_inline_bytes().1;
    assert!(
        dirty_before > 0,
        "property updates must materialize dirty property residency"
    );

    loaded
        .converge_maintenance_residency(1)
        .expect("property convergence should succeed");
    let dirty_after = loaded.properties.clean_dirty_inline_bytes().1;
    assert_eq!(
        dirty_after, 0,
        "maintenance convergence must spill every dirty property group"
    );
    let edge = loaded
        .get_edge(0, 500_000, 0, 200)
        .expect("updated edge should be readable");
    assert!(edge
        .properties
        .iter()
        .any(|(name, value)| &**name == "weight" && *value == Value::Double(2.0)));

    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    let mut reloaded = make_table();
    reloaded.load(dir2.path()).expect("reload should succeed");
    let edge = reloaded
        .get_edge(0, 500_000, 0, 200)
        .expect("reloaded edge should be readable");
    assert!(edge
        .properties
        .iter()
        .any(|(name, value)| &**name == "weight" && *value == Value::Double(2.0)));
}

#[test]
fn compacted_dirty_groups_converge_under_spill_share() {
    let threshold = 8 * 1024usize;
    let mut table = make_spill_table(threshold);
    for i in 0..8000u32 {
        table.insert_edge(i, i + 1, 0, &[], 100).unwrap();
    }
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let mut loaded = make_spill_table(threshold);
    loaded.load(dir.path()).expect("load should succeed");

    // Dirty a spread of groups, then run the maintenance compaction
    // outcome: groups materialize and stay heap-resident dirty.
    for i in (0..4000u32).step_by(500) {
        assert!(loaded.delete_edge(i, i + 1, 0, 150).unwrap());
    }
    let watermarks = linkrs_transaction::MvccWatermarks::from_parts(
        200,
        200,
        None,
        linkrs_core::types::CommitLsn::ZERO,
    );
    loaded
        .compact_csr_only_with_watermarks(&watermarks, 0, 0.0)
        .unwrap();
    loaded.compact_properties_with_watermarks(&watermarks, 0);
    assert!(
        loaded.dirty_heap_bytes() > threshold,
        "compaction must leave dirty residency above the share before convergence"
    );

    // Maintenance convergence (the exact entry background passes call)
    // spills the compacted set back under the share immediately.
    loaded
        .converge_maintenance_residency(threshold)
        .expect("convergence should succeed");
    let converged = loaded.dirty_heap_bytes();
    assert!(
        converged <= threshold + 1024 * 1024,
        "converged dirty residency {converged} must stay near the {threshold} share"
    );

    // The shared spill gate (the same body maintenance convergence
    // runs) driven by staging commits under the recovery window.
    loaded.set_recovery_spill_active(true);
    for i in 0..16u32 {
        loaded
            .insert_edge(600_000 + i, 700_000 + i, 0, &[], 160)
            .unwrap();
    }
    loaded.set_recovery_spill_active(false);
    let dirty = loaded.dirty_heap_bytes();
    assert!(
        dirty <= threshold + 1024 * 1024,
        "converged dirty residency {dirty} must stay near the {threshold} share"
    );
    // Deleted edges stay deleted; survivors stay readable.
    assert!(!loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(4001, 4002, 0, 200));

    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    let mut reloaded = make_spill_table(threshold);
    reloaded.load(dir2.path()).expect("reload should succeed");
    {
        use crate::edge::CsrBase;
        assert_eq!(reloaded.out_csr.edge_count(), 8000 - 8 + 16);
    }
    assert!(!reloaded.has_edge(0, 1, 0, 200));
    assert!(reloaded.has_edge(600_000, 700_000, 0, 200));
}

fn shelled_table_with_edges() -> (crate::edge::edge_table::core::EdgeStore, tempfile::TempDir) {
    let mut table = make_spill_table(0);
    table.insert_edge(0, 500_000, 0, &[], 100).unwrap();
    table.insert_edge(300, 500_001, 0, &[], 100).unwrap();
    table.insert_edge(600, 2, 0, &[], 100).unwrap();
    table.insert_edge(0, 3, 0, &[], 100).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    let mut loaded = make_spill_table(0);
    loaded.load(dir.path()).expect("load should succeed");
    (loaded, dir)
}

#[test]
fn deferred_delete_delta_merges_into_shelled_groups() {
    let (mut table, _dir) = shelled_table_with_edges();
    let applied = table
        .delete_edges_batch(
            &[(0, 500_000, 0), (300, 500_001, 0), (600, 2, 0)],
            150,
            true,
        )
        .unwrap();
    assert_eq!(applied, 3);
    assert_eq!(
        table.pending_delete_deltas.len(),
        3,
        "shelled deletes must defer instead of materializing"
    );
    assert_eq!(table.merge_pending_delete_deltas().unwrap(), 3);
    assert!(table.pending_delete_deltas.is_empty());
    assert!(!table.has_edge(0, 500_000, 0, 200));
    assert!(!table.has_edge(300, 500_001, 0, 200));
    assert!(!table.has_edge(600, 2, 0, 200));
    assert!(table.has_edge(0, 3, 0, 200));
    assert_eq!(table.live_authority_orphans(), 0);
    assert_eq!(table.loaded_copy_mismatches(), (0, 0));

    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    table
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("absorbing flush should succeed");
    let mut reloaded = make_spill_table(0);
    reloaded.load(dir2.path()).expect("reload should succeed");
    assert!(!reloaded.has_edge(0, 500_000, 0, 200));
    assert!(!reloaded.has_edge(600, 2, 0, 200));
    assert!(reloaded.has_edge(0, 3, 0, 200));
}

#[test]
fn deferred_delete_delta_rollback_drops_without_stamps() {
    let (mut table, _dir) = shelled_table_with_edges();
    let applied = table
        .delete_edges_batch(&[(0, 500_000, 0)], 150, true)
        .unwrap();
    assert_eq!(applied, 1);
    assert_eq!(table.pending_delete_deltas.len(), 1);
    assert!(table.revert_delete_edge(0, 500_000, 0, 150).unwrap());
    assert!(table.pending_delete_deltas.is_empty());
    assert!(table.has_edge(0, 500_000, 0, 200));
    assert!(table.has_edge(0, 3, 0, 200));
    assert_eq!(table.live_authority_orphans(), 0);
    assert_eq!(table.loaded_copy_mismatches(), (0, 0));
}

#[test]
fn flush_merges_deferred_delete_deltas() {
    let (mut table, _dir) = shelled_table_with_edges();
    let applied = table
        .delete_edges_batch(&[(300, 500_001, 0)], 150, true)
        .unwrap();
    assert_eq!(applied, 1);
    assert_eq!(table.pending_delete_deltas.len(), 1);
    let dir2 = tempfile::tempdir().expect("second checkpoint dir");
    table
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should merge deferred deltas");
    assert!(table.pending_delete_deltas.is_empty());
    let mut reloaded = make_spill_table(0);
    reloaded.load(dir2.path()).expect("reload should succeed");
    assert!(!reloaded.has_edge(300, 500_001, 0, 200));
    assert!(reloaded.has_edge(0, 500_000, 0, 200));
    assert!(reloaded.has_edge(600, 2, 0, 200));
}

#[test]
fn load_replay_merges_deferred_deletes() {
    // A delete written to the table log after the flush replays as a
    // deferred delta on load; the load itself merges it so reads
    // right after open already see it gone, checkpoint or not.
    let mut table = make_spill_table(0);
    table.insert_edge(0, 1, 0, &[], 100).unwrap();
    table.insert_edge(0, 2, 0, &[], 100).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    table.delete_edge(0, 1, 0, 150).unwrap();
    let mut loaded = make_spill_table(0);
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.pending_delete_deltas.is_empty());
    assert!(!loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(0, 2, 0, 200));
}
