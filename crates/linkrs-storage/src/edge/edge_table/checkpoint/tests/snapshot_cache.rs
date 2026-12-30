use super::common::make_table;
use crate::edge::edge_table::checkpoint::out_group_file;
use crate::edge::edge_table::checkpoint::snapshot::snapshot_path_for;
use crate::edge::edge_table::config::EdgeTableConfig;
use crate::edge::edge_table::core::EdgeStore;
use crate::edge::{CsrVariant, EdgeSchema, EdgeStrategy, RecordForm};
use crate::types::StoragePropertyDef;
use linkrs_core::Value;

#[test]
fn frozen_flush_writes_snapshot_and_load_serves_mapped() {
    use linkrs_core::types::Timestamp;
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    assert!(
        snapshot.exists(),
        "flush writes the snapshot sidecar for frozen groups"
    );

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        matches!(loaded.out_csr.group_variant(0), Some(CsrVariant::Frozen(_))),
        "load keeps the authoritative heap frozen form"
    );
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "load attaches the validated mapping as group residency"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);

    // A mapped group unfreezes back to the same logical content.
    loaded.unfreeze_group(true, 0).unwrap();
    let unfrozen: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(unfrozen, before);
}

#[test]
fn missing_snapshot_falls_back_to_authoritative() {
    use linkrs_core::types::Timestamp;
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    std::fs::remove_file(&snapshot).unwrap();

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        matches!(loaded.out_csr.group_variant(0), Some(CsrVariant::Frozen(_))),
        "missing sidecar falls back to the heap frozen form"
    );
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "rebuilt sidecar attaches as serving cache in the same load"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
}

#[test]
fn corrupt_snapshot_falls_back_to_authoritative() {
    use linkrs_core::types::Timestamp;
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    let mut bytes = std::fs::read(&snapshot).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&snapshot, &bytes).unwrap();

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        matches!(loaded.out_csr.group_variant(0), Some(CsrVariant::Frozen(_))),
        "corrupt sidecar falls back to the heap frozen form"
    );
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "rebuilt sidecar attaches as serving cache in the same load"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
}

#[test]
fn mutable_flush_refreshes_stale_snapshot() {
    use linkrs_core::types::Timestamp;
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    assert!(snapshot.exists());

    // Unfreezing makes the group mutable again; the next flush rewrites
    // the base and refreshes the snapshot sidecar from the mutable
    // rows, so the sidecar never describes the pre-unfreeze frozen form.
    table.unfreeze_group(true, 0).unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 250)
        .unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert!(
        snapshot.exists(),
        "mutable bases carry a snapshot refreshed from their own rows"
    );
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.out_csr.group_has_mapped(0));
    assert!(loaded.has_edge(0, 2, 0, 300));
    assert_eq!(loaded.edge_count(), 2);
}

#[test]
fn snapshot_state_machine_full_cycle() {
    use linkrs_core::types::Timestamp;
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    let flush = |table: &mut EdgeStore| {
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush should succeed")
    };
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));

    // Generate: frozen flush writes a valid sidecar; loads attach it.
    flush(&mut table);
    assert!(snapshot.exists());
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(matches!(
        loaded.out_csr.group_variant(0),
        Some(CsrVariant::Frozen(_))
    ));
    assert!(loaded.out_csr.group_has_mapped(0));
    assert_eq!(loaded.out_edges(0, 200).len(), 2);

    // Expire: corrupt the sidecar; the next load falls back to the authority
    // base and regenerates the cache on flush. Drop the reader before writing:
    // Windows refuses writes to a file that still has a user-mapped section.
    // Patch one byte in place rather than recreating the file, so no truncation
    // is involved on platforms that keep the mapping alive longer.
    drop(loaded);
    let original = std::fs::read(&snapshot).expect("read snapshot cache");
    let corrupted = original[8] ^ 0xff;
    {
        use std::io::{Seek, SeekFrom, Write};

        let mut sidecar = std::fs::OpenOptions::new()
            .write(true)
            .open(&snapshot)
            .expect("open snapshot cache");
        sidecar
            .seek(SeekFrom::Start(8))
            .expect("seek to cache byte");
        sidecar
            .write_all(&[corrupted])
            .expect("corrupt snapshot cache byte");
    }
    let mut expired = make_table();
    expired.load(dir.path()).expect("load should succeed");
    assert!(matches!(
        expired.out_csr.group_variant(0),
        Some(CsrVariant::Frozen(_))
    ));
    assert!(expired.out_csr.group_has_mapped(0));
    assert_eq!(expired.out_edges(0, 200).len(), 2);
    expired
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush regenerates the cache");
    assert!(snapshot.exists());
    let mut remapped = make_table();
    remapped.load(dir.path()).expect("load should succeed");
    assert!(matches!(
        remapped.out_csr.group_variant(0),
        Some(CsrVariant::Frozen(_))
    ));
    assert!(remapped.out_csr.group_has_mapped(0));

    // Refresh: unfreezing plus flush rewrites the sidecar from the
    // mutable base rows, keeping base and sidecar in sync.
    table.unfreeze_group(true, 0).unwrap();
    flush(&mut table);
    assert!(snapshot.exists());
    assert!(table.audit_copy_drift().is_empty());
}

#[test]
fn memory_intent_snapshot_load_stays_correct() {
    use crate::edge::edge_table::config::MemoryIntent;
    use linkrs_core::types::Timestamp;
    for intent in [
        MemoryIntent::HeapDefault,
        MemoryIntent::ReadSnapshot,
        MemoryIntent::BulkLoad,
    ] {
        let config = EdgeTableConfig {
            memory_intent: intent,
            ..Default::default()
        };
        let schema = EdgeSchema {
            label_id: 0,
            label_name: "knows".into(),
            src_label: 0,
            dst_label: 0,
            properties: vec![StoragePropertyDef {
                name: "weight".into(),
                data_type: linkrs_core::types::DataType::Double,
                nullable: false,
                default_value: Some(Value::Double(0.0)),
            }],
            oe_strategy: EdgeStrategy::Multiple,
            ie_strategy: EdgeStrategy::Multiple,
            schema_version: 1,
            record_form: RecordForm::default(),
        };
        let mut table = EdgeStore::with_config(schema.clone(), config).unwrap();
        table
            .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
            .unwrap();
        table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
        let dir = tempfile::tempdir().expect("temporary edge table directory");
        table
            .flush(
                dir.path(),
                crate::compression::CompressionType::Zstd { level: 3 },
            )
            .expect("flush should succeed");
        let mut loaded = EdgeStore::with_config(schema, EdgeTableConfig::default()).unwrap();
        loaded.load(dir.path()).expect("load should succeed");
        assert_eq!(
            loaded.out_edges(0, 200).len(),
            1,
            "{:?} serves reads",
            intent
        );
        assert!(loaded.audit_copy_drift().is_empty());
    }
}

#[test]
fn reshard_drill_syncs_routes_manifest_and_snapshot() {
    use linkrs_core::types::Timestamp;
    // Width-change drill: frozen snapshot exists before the switch, point
    // lookups stay correct immediately after (fresh route cache rides with
    // the rebuilt sets, no reload), the next flush drops the stale snapshot
    // sidecar, and the rebuilt manifest reloads at the new width.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table.insert_edge(5000, 6000, 0, &[], 100).unwrap();
    table.freeze_group(true, 0, Timestamp::MAX, 0.0).unwrap();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("baseline flush should succeed");
    assert!(snapshot_path_for(&dir.path().join(out_group_file(0))).exists());

    let stats = table.reshard(9).expect("reshard should succeed");
    assert_eq!(stats.old_bits, 12);
    assert_eq!(stats.new_bits, 9);
    assert_eq!(stats.edges, 2);
    assert_eq!(table.out_csr.group_bits(), 9);
    assert!(table.has_edge(0, 1, 0, 200));
    assert!(table.has_edge(5000, 6000, 0, 200));
    assert_eq!(table.live_authority_orphans(), 0);
    assert!(table.audit_copy_drift().is_empty());

    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("post-reshard flush should succeed");
    assert!(
        snapshot_path_for(&dir.path().join(out_group_file(0))).exists(),
        "post-reshard flush refreshes the snapshot sidecar for the rebuilt group"
    );

    let mut loaded = EdgeStore::with_config(
        crate::edge::EdgeSchema {
            label_id: 0,
            label_name: "knows".into(),
            src_label: 0,
            dst_label: 0,
            properties: vec![crate::types::StoragePropertyDef {
                name: "weight".into(),
                data_type: linkrs_core::types::DataType::Double,
                nullable: false,
                default_value: Some(Value::Double(0.0)),
            }],
            oe_strategy: crate::edge::EdgeStrategy::Multiple,
            ie_strategy: crate::edge::EdgeStrategy::Multiple,
            schema_version: 1,
            record_form: RecordForm::default(),
        },
        EdgeTableConfig {
            node_group_bits: 9,
            ..EdgeTableConfig::default()
        },
    )
    .expect("table builds");
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.has_edge(0, 1, 0, 200));
    assert!(loaded.has_edge(5000, 6000, 0, 200));
    assert_eq!(loaded.edge_count(), 2);
    assert!(loaded.audit_copy_drift().is_empty());
}

#[test]
fn mutable_groups_open_as_shells_and_materialize_on_write() {
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    // Mutable groups open as shells: no heap decode at open.
    assert!(loaded.out_csr.group_is_shell(0), "out group 0 is a shell");
    assert!(loaded.in_csr.group_is_shell(0), "in group 0 is a shell");
    // Reads decode through the shell cache and serve persisted rows.
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
    assert_eq!(loaded.edge_count(), 2);
    // A write touch materializes the group, then persists on flush.
    loaded
        .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 300)
        .unwrap();
    assert!(!loaded.out_csr.group_is_shell(0), "write materialized");
    let dir2 = tempfile::tempdir().expect("second directory");
    loaded
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("second flush should succeed");
    let mut reloaded = make_table();
    reloaded.load(dir2.path()).expect("reload should succeed");
    let final_edges: Vec<_> = reloaded
        .out_edges(0, 400)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(&final_edges[..2], &before[..]);
    assert_eq!(final_edges.len(), 3);
    assert!(reloaded.has_edge(0, 3, 0, 400));
    assert_eq!(reloaded.edge_count(), 3);
}

#[test]
fn flush_demotes_rewritten_groups_to_shells() {
    // A group whose base was just rewritten by flush releases its heap
    // variant into a shell locator in the flushing checkpoint
    // directory: reads still serve the flushed rows, and a later write
    // materializes the group again through the shell path.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert!(!table.out_csr.group_is_shell(0));
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    assert!(
        table.out_csr.group_is_shell(0),
        "out group demoted to shell after flush rewrite"
    );
    assert!(
        table.in_csr.group_is_shell(0),
        "in group demoted to shell after flush rewrite"
    );
    let after: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
    assert_eq!(table.edge_count(), 2);
    table
        .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 300)
        .unwrap();
    assert!(!table.out_csr.group_is_shell(0), "write rematerializes");
    let dir2 = tempfile::tempdir().expect("second directory");
    table
        .flush(
            dir2.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("second flush should succeed");
    let mut reloaded = make_table();
    reloaded.load(dir2.path()).expect("reload should succeed");
    assert_eq!(reloaded.edge_count(), 3);
    assert!(reloaded.has_edge(0, 3, 0, 400));
}

#[test]
fn incremental_generation_opens_as_shell_with_append_delta() {
    // A second flush into the same directory persists new writes as an
    // append sidecar over the existing base. Reopening must still
    // build a shell (the locator carries the append delta and replays
    // it on touch), not decode the group into the heap at open.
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
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 200)
        .unwrap();
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("incremental flush should succeed");
    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        loaded.out_csr.group_is_shell(0),
        "append-carrying group opens as shell"
    );
    assert!(
        !loaded.out_csr.group_has_mapped(0),
        "append-carrying group never attaches the mapped read form"
    );
    assert_eq!(loaded.edge_count(), 2);
    assert!(loaded.has_edge(0, 1, 0, 300));
    assert!(loaded.has_edge(0, 2, 0, 300));
}

#[test]
fn mutable_flush_writes_snapshot_and_load_attaches_mapped() {
    // A mutable group flushes its base together with the mapped snapshot
    // sidecar. Reopening installs a mutable shell (form stays mutable)
    // serving reads from the mapping; a write touch materializes the
    // group and drops the mapping so later reads see the write.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    assert!(
        snapshot.exists(),
        "flush writes the snapshot sidecar for mutable groups"
    );

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(loaded.out_csr.group_is_shell(0), "out group 0 is a shell");
    assert!(
        !matches!(loaded.out_csr.group_variant(0), Some(CsrVariant::Frozen(_))),
        "mutable shell placeholder keeps the mutable form"
    );
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "mutable shell without append delta attaches the mapping"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);

    loaded
        .insert_edge(0, 3, 0, &[("weight".into(), Value::Double(3.0))], 300)
        .unwrap();
    assert!(
        !loaded.out_csr.group_has_mapped(0),
        "write materialization drops the mapping"
    );
    assert!(!loaded.out_csr.group_is_shell(0), "write materialized");
    assert!(loaded.has_edge(0, 3, 0, 400));
    assert!(loaded.delete_edge(0, 1, 0, 400).unwrap());
    assert!(!loaded.has_edge(0, 1, 0, 500));
    assert!(loaded.has_edge(0, 2, 0, 500));
}

#[test]
fn mutable_snapshot_missing_transcodes_on_load() {
    // A mutable group whose sidecar is missing (older checkpoint) is
    // transcoded once at open: the base decodes, the sidecar rewrites,
    // and the mapping attaches for this and later opens.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    std::fs::remove_file(&snapshot).unwrap();

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        snapshot.exists(),
        "open transcode rewrites the missing sidecar"
    );
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "transcoded mutable shell attaches the mapping"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
}

#[test]
fn mutable_snapshot_corrupt_transcodes_on_load() {
    // A corrupt sidecar fails header validation at open; the load
    // transcodes from the authoritative base and serves correct rows
    // from the rewritten mapping.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    let before: Vec<_> = table
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");
    let snapshot = snapshot_path_for(&dir.path().join(out_group_file(0)));
    let mut bytes = std::fs::read(&snapshot).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    std::fs::write(&snapshot, &bytes).unwrap();

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "corrupt sidecar is rewritten by transcode and attaches"
    );
    let after: Vec<_> = loaded
        .out_edges(0, 200)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(after, before);
}

#[test]
fn mutable_mapped_reads_respect_tombstone_timestamps() {
    // Tombstones pack verbatim into the mutable snapshot: the mapped
    // form serves the deleted edge before its delete stamp and hides
    // it after, exactly like the heap form.
    let mut table = make_table();
    table
        .insert_edge(0, 1, 0, &[("weight".into(), Value::Double(1.0))], 100)
        .unwrap();
    table
        .insert_edge(0, 2, 0, &[("weight".into(), Value::Double(2.0))], 100)
        .unwrap();
    assert!(table.delete_edge(0, 1, 0, 200).unwrap());
    let dir = tempfile::tempdir().expect("temporary edge table directory");
    table
        .flush(
            dir.path(),
            crate::compression::CompressionType::Zstd { level: 3 },
        )
        .expect("flush should succeed");

    let mut loaded = make_table();
    loaded.load(dir.path()).expect("load should succeed");
    assert!(
        loaded.out_csr.group_has_mapped(0),
        "mutable shell with tombstone attaches the mapping"
    );
    let stamps_150: Vec<_> = loaded
        .out_edges(0, 150)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(stamps_150.len(), 2, "both edges visible before the delete");
    let stamps_250: Vec<_> = loaded
        .out_edges(0, 250)
        .into_iter()
        .map(|e| e.dst_vid)
        .collect();
    assert_eq!(stamps_250.len(), 1, "deleted edge hidden after its stamp");
    assert_eq!(loaded.edge_count(), 1);
}
