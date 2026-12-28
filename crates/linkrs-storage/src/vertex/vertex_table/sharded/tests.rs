//! Tests for the sharded vertex table: routing, CRUD, concurrency,
//! persistence manifests, compaction, GC and reshard fences.

use super::routing::{decode_id, encode_id, ShardLayout};
use super::*;
use linkrs_core::types::MAX_TIMESTAMP;

const TEST_TS: Timestamp = MAX_TIMESTAMP - 1;
use crate::types::{PropertyRow, PropertyRowList, StoragePropertyDef};
use linkrs_core::types::Timestamp;
use linkrs_core::{DataType, Value};
use std::sync::Arc;

fn test_schema() -> crate::vertex::VertexSchema {
    crate::vertex::VertexSchema {
        label_id: 1,
        label_name: "person".into(),
        properties: vec![
            StoragePropertyDef::new("name".into(), DataType::String),
            StoragePropertyDef {
                name: "age".into(),
                data_type: DataType::Int,
                nullable: true,
                default_value: None,
            },
        ],
        primary_key_index: 0,
        schema_version: 1,
    }
}

#[test]
fn test_encode_decode_id() {
    for num_shards in [1usize, 2, 4, 8, 16, 32, 64, 128, 256] {
        let layout = ShardLayout::for_new_table(num_shards);
        let slots = layout.segment_slots();
        for shard in 0..num_shards {
            for local in [
                0,
                1,
                42,
                slots - 1,
                slots,
                slots * num_shards as u32,
                u32::MAX / num_shards as u32,
            ] {
                let e = encode_id(shard, local, layout);
                let (s, l) = decode_id(e, layout);
                assert_eq!(s, shard, "shard mismatch: {e:#x}");
                assert_eq!(l, local, "local mismatch: {e:#x}");
            }
        }
    }
}

#[test]
fn test_segment_allocation_spans_boundaries() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts = TEST_TS;
    let mut ids = Vec::new();
    let n = table.layout().segment_slots() as usize + 32;
    for i in 0..n {
        let id = insert_with_name(&table, &format!("s_{}", i), ts);
        ids.push(id);
    }
    for (i, &id) in ids.iter().enumerate() {
        let record = table.get_by_internal_id_offline(id, ts).unwrap();
        assert_eq!(
            record
                .properties
                .iter()
                .find(|(k, _)| &**k == "name")
                .unwrap()
                .1,
            Value::from(format!("s_{}", i))
        );
    }
    assert_eq!(table.approximate_total_count(), n);
}

#[test]
fn test_load_resumes_allocation() {
    let dir = std::env::temp_dir().join(format!("sharded_load_{}", std::process::id()));
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts = TEST_TS;
    let slots = table.layout().segment_slots();
    for i in 0..slots + 100 {
        insert_with_name(&table, &format!("v_{}", i), ts);
    }
    table
        .flush(&dir, crate::compression::CompressionType::Zstd { level: 0 })
        .unwrap();

    let reloaded = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    reloaded.load(&dir).unwrap();

    for i in 0..slots + 100 {
        assert!(reloaded.get_internal_id(&format!("v_{}", i), ts).is_some());
    }

    let new_id = insert_with_name(&reloaded, "v_new_after_load", ts);
    let new_id2 = insert_with_name(&reloaded, "v_new_after_load2", ts);
    assert_ne!(new_id, new_id2);
    assert!(reloaded.get_by_internal_id_offline(new_id, ts).is_some());
    assert!(reloaded.get_internal_id("v_new_after_load", ts).is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_insert_and_read() {
    let table = ShardedVertexTable::with_config(1, "person".into(), test_schema(), 4);
    let ts = TEST_TS;
    let id = table
        .insert(
            "Alice",
            &[
                ("name".into(), Value::from("Alice")),
                ("age".into(), Value::from(30i64)),
            ],
            ts,
        )
        .unwrap();
    let record = table.get_by_internal_id_offline(id, ts).unwrap();
    assert_eq!(record.properties.len(), 2);
}

fn insert_with_name(table: &ShardedVertexTable, name: &str, ts: Timestamp) -> u32 {
    table
        .insert(name, &[("name".into(), Value::from(name))], ts)
        .unwrap()
}

/// Guard over a version manager with no write in flight: every stamp is a
/// slot the manager never owned, so the plain timestamp predicate applies.
fn scan_guard<'a>(
    ts: Timestamp,
    manager: &'a linkrs_transaction::VersionManager,
) -> crate::mvcc_visibility::VisibilityGuard<'a> {
    crate::mvcc_visibility::VisibilityGuard::new(
        ts,
        crate::mvcc_visibility::PendingGate::new(manager, None),
    )
}

#[test]
fn test_delete() {
    let table = ShardedVertexTable::with_config(1, "person".into(), test_schema(), 4);
    let ts = TEST_TS;
    let id = insert_with_name(&table, "bob", ts);
    assert!(table.get_by_internal_id_offline(id, ts).is_some());
    let gid = table.get_internal_id("bob", ts).unwrap();
    table.delete_by_internal_id(gid, ts).unwrap();
    assert!(table.get_by_internal_id_offline(id, ts).is_none());
}

#[test]
fn test_get_internal_id_roundtrip() {
    let table = ShardedVertexTable::with_config(1, "test".into(), test_schema(), 8);
    let ts = TEST_TS;
    let id = insert_with_name(&table, "charlie", ts);
    let found = table.get_internal_id("charlie", ts).unwrap();
    assert_eq!(id, found);
}

#[test]
fn test_concurrent_inserts() {
    let table = Arc::new(ShardedVertexTable::with_config(
        1,
        "person".into(),
        test_schema(),
        8,
    ));
    let ts = TEST_TS;
    let t1 = Arc::clone(&table);
    let t2 = Arc::clone(&table);
    let h1 = std::thread::spawn(move || {
        for i in 0..100 {
            t1.insert(
                &format!("user_{}", i),
                &[("name".into(), Value::from(format!("user_{}", i)))],
                ts,
            )
            .unwrap();
        }
    });
    let h2 = std::thread::spawn(move || {
        for i in 100..200 {
            t2.insert(
                &format!("user_{}", i),
                &[("name".into(), Value::from(format!("user_{}", i)))],
                ts,
            )
            .unwrap();
        }
    });
    h1.join().unwrap();
    h2.join().unwrap();
    assert_eq!(table.approximate_total_count(), 200);
}

#[test]
fn test_scan() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts = TEST_TS;
    for i in 0..50 {
        insert_with_name(&table, &format!("k{}", i), ts);
    }
    let manager = linkrs_transaction::VersionManager::new();
    let results = table.scan(&scan_guard(ts, &manager));
    assert_eq!(results.len(), 50);
}

#[test]
fn test_sharded_eviction_pressure_scan_matches_resident() {
    fn populated() -> ShardedVertexTable {
        let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
        for i in 0..200 {
            insert_with_name(&table, &format!("p_{}", i), TEST_TS);
        }
        table
    }
    let ts = TEST_TS;
    let manager = linkrs_transaction::VersionManager::new();
    // Fresh overlay chunks stay resident by design; materialized raw
    // chunks encode-evict under pressure. The quota-segmented pass
    // must release the same totals as the full pass on identical
    // input and leave scans intact. Each pass runs on its own
    // populated table: eviction is destructive, so running both on
    // one table would compare the second pass against an empty set.
    let full_table = populated();
    let (full_evicted, full_freed) = full_table.evict_cold_chunks(u64::MAX);
    let table = populated();
    let expected = table.scan(&scan_guard(ts, &manager));
    assert_eq!(expected.len(), 200);
    let (seg_evicted, seg_freed, _) = table.evict_cold_chunks_with_quota(u64::MAX, 1);
    assert_eq!((seg_evicted, seg_freed), (full_evicted, full_freed));
    let after = table.scan(&scan_guard(ts, &manager));
    assert_eq!(after.len(), expected.len());
    let mut before_ids: Vec<u32> = expected.iter().map(|r| r.internal_id).collect();
    let mut after_ids: Vec<u32> = after.iter().map(|r| r.internal_id).collect();
    before_ids.sort_unstable();
    after_ids.sort_unstable();
    assert_eq!(before_ids, after_ids);
}

#[test]
fn test_sharded_eviction_concurrent_write_keeps_new_rows() {
    use std::sync::Arc;
    let table = Arc::new(ShardedVertexTable::with_config(
        1,
        "t".into(),
        test_schema(),
        4,
    ));
    let ts = TEST_TS;
    for i in 0..100 {
        insert_with_name(&table, &format!("c_{}", i), ts);
    }
    let writer = Arc::clone(&table);
    let handle = std::thread::spawn(move || {
        for i in 100..150 {
            insert_with_name(&writer, &format!("c_{}", i), ts);
        }
    });
    let _ = table.evict_cold_chunks(u64::MAX);
    handle.join().expect("writer thread failed");
    assert_eq!(table.approximate_total_count(), 150);
    let manager = linkrs_transaction::VersionManager::new();
    let results = table.scan(&scan_guard(ts, &manager));
    assert_eq!(results.len(), 150);
}

#[test]
fn test_gc() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts_insert = 100;
    let ts_delete = 200;
    insert_with_name(&table, "gc_test", ts_insert);
    let gid = table.get_internal_id("gc_test", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let (gc_vertices, gc_versions, _) = table.gc_detailed(250).unwrap();

    let count = gc_vertices + gc_versions;
    assert!(count > 0);
}

#[test]
fn test_id_uniqueness_across_shards() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 16);
    let ts = TEST_TS;
    let mut ids = std::collections::HashSet::new();
    for i in 0..200 {
        let id = insert_with_name(&table, &format!("unique_{}", i), ts);
        assert!(ids.insert(id), "duplicate internal_id: {}", id);
    }
    assert_eq!(ids.len(), 200);
}

#[test]
fn test_internal_external_id_bijection_across_shards() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 16);
    let ts = TEST_TS;
    let mut external = Vec::new();
    for i in 0..200 {
        let name = format!("v_{i:03}");
        insert_with_name(&table, &name, ts);
        external.push(name);
    }

    let manager = linkrs_transaction::VersionManager::new();
    let records = table.scan(&scan_guard(ts, &manager));
    let mut by_internal = std::collections::HashMap::new();
    for record in records {
        let name = record.vid.as_str().expect("text vertex id").to_string();
        assert!(
            by_internal.insert(record.internal_id, name).is_none(),
            "global internal id must identify one visible vertex"
        );
    }
    assert_eq!(by_internal.len(), external.len());
    for name in &external {
        let internal = table.get_internal_id(name, ts).unwrap();
        assert_eq!(
            by_internal.get(&internal).map(String::as_str),
            Some(name.as_str())
        );
    }
}

#[test]
fn test_id_hole_stats_tracks_allocated_and_live() {
    // Single shard: shard selection is hash-driven, so a multi-shard
    // table may skip low-fragmentation shards and remove only a subset.
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts_insert = 100;
    let ts_delete = 200;
    for i in 0..100 {
        insert_with_name(&table, &format!("v_{}", i), ts_insert);
    }
    let (live, allocated) = table.approximate_id_hole_stats(150);
    assert_eq!((live, allocated), (100, 100));

    for i in 0..30 {
        let gid = table
            .get_internal_id(&format!("v_{}", i), ts_delete)
            .unwrap();
        table.delete_by_internal_id(gid, ts_delete).unwrap();
    }
    // Deleted vertices leave holes: allocated stays at the high-water
    // mark, live only counts vertices not deleted at the cutoff.
    let (live, allocated) = table.approximate_id_hole_stats(250);
    assert_eq!((live, allocated), (70, 100));
    // A cutoff before the deletes sees no holes.
    let (live, allocated) = table.approximate_id_hole_stats(150);
    assert_eq!((live, allocated), (100, 100));

    // Physical removal + compaction re-densifies local IDs and resets
    // the allocation counters (same path as compact_vertex_remap).
    let (removed, mapping, _) = table
        .compact_with_cutoff_collect_mapping(ts_delete)
        .unwrap();
    assert_eq!(removed.len(), 30);
    assert!(!mapping.is_empty());

    let (live, allocated) = table.approximate_id_hole_stats(250);
    assert_eq!((live, allocated), (70, 70));
}

#[test]
fn test_internal_id_upper_bound_across_shard_counts() {
    for num_shards in [1usize, 2, 4, 8, 32, 128, 256] {
        let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), num_shards);
        let ts = TEST_TS;
        let n = 20_000;
        for i in 0..n {
            insert_with_name(&table, &format!("v_{}_{}", num_shards, i), ts);
        }
        let max_id = (0..n)
            .filter_map(|i| table.get_internal_id(&format!("v_{}_{}", num_shards, i), ts))
            .max()
            .unwrap();
        assert!(
            (max_id as usize) <= num_shards * n,
            "num_shards={}: max_id {max_id} exceeds upper bound {}",
            num_shards,
            num_shards * n
        );
    }
}

#[test]
fn test_table_manifest_rejects_shard_count_mismatch() {
    let dir = std::env::temp_dir().join(format!("sharded_manifest_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts = TEST_TS;
    insert_with_name(&table, "v_manifest", ts);
    table
        .flush(&dir, crate::compression::CompressionType::Zstd { level: 0 })
        .unwrap();

    assert!(dir.join("table_manifest.json").exists());

    let same = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    same.load(&dir).unwrap();
    assert!(same.get_internal_id("v_manifest", ts).is_some());

    let other = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 8);
    let err = other.load(&dir).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("num_shards"),
        "mismatch error must name the shard count: {msg}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_table_manifest_missing_refuses_open() {
    let dir = std::env::temp_dir().join(format!("sharded_manifest_missing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    insert_with_name(&table, "v_missing", TEST_TS);
    table
        .flush(&dir, crate::compression::CompressionType::Zstd { level: 0 })
        .unwrap();
    // Missing manifests refuse: global IDs embed the shard layout and
    // the commit manifest pins the file set.
    std::fs::remove_file(dir.join("table_manifest.json")).unwrap();
    std::fs::remove_file(dir.join("commit_manifest.json")).unwrap();

    let reloaded = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    let err = reloaded.load(&dir).unwrap_err().to_string();
    assert!(
        err.contains("manifest"),
        "missing manifest must refuse: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_low_fragmentation_keeps_row_ids_stable() {
    // Single shard, 5 rows, 1 delete: hole rate 0.2 stays below the
    // watermark, so compaction must not move any live row and the
    // edge cascade sees an empty mapping (zero edge writes).
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts_insert = 100;
    let ts_delete = 200;
    let mut before = std::collections::HashMap::new();
    for i in 0..5 {
        let name = format!("stable_{}", i);
        let id = insert_with_name(&table, &name, ts_insert);
        before.insert(name, id);
    }
    let gid = table.get_internal_id("stable_0", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let (removed, mapping, _) = table
        .compact_with_cutoff_collect_mapping(ts_delete)
        .unwrap();
    assert!(
        removed.is_empty() && mapping.is_empty(),
        "below-watermark compaction must skip the shard without remapping live rows"
    );
    for i in 1..5 {
        let name = format!("stable_{}", i);
        assert_eq!(
            table.get_internal_id(&name, ts_delete),
            before.get(&name).copied()
        );
    }
    assert_eq!(table.get_internal_id("stable_0", ts_delete), None);
}

#[test]
fn test_stable_collect_moves_no_live_rows_above_watermark() {
    // 10 rows, 4 deletes: hole rate 0.4 exceeds the watermark, so the
    // offline remap path would re-densify. The stable path absorbs holes
    // through the free stack and returns an empty mapping (zero edge
    // rewrites) with survivors pinned to their ids.
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts_insert = 100;
    let ts_delete = 200;
    let mut before = std::collections::HashMap::new();
    for i in 0..10 {
        let name = format!("row_{}", i);
        let id = insert_with_name(&table, &name, ts_insert);
        before.insert(name, id);
    }
    for i in 0..4 {
        let gid = table
            .get_internal_id(&format!("row_{}", i), ts_delete)
            .unwrap();
        table.delete_by_internal_id(gid, ts_delete).unwrap();
    }
    let (removed, mapping, _) = table.compact_with_cutoff_stable_collect(ts_delete).unwrap();
    assert_eq!(removed.len(), 4);
    assert!(
        mapping.is_empty(),
        "stable collection must produce zero edge rewrites"
    );
    for i in 4..10 {
        let name = format!("row_{}", i);
        assert_eq!(
            table.get_internal_id(&name, ts_delete),
            before.get(&name).copied(),
            "survivors never move under stable row ids"
        );
    }
}

#[test]
fn test_stable_holes_are_reused_by_new_inserts() {
    // Identifier monotonicity plus hole reuse: new inserts fill free
    // slots without shifting survivors.
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts_insert = 100;
    let ts_delete = 200;
    let ts_reinsert = 300;
    let mut survivor_ids = std::collections::HashMap::new();
    for i in 0..5 {
        let name = format!("hole_{}", i);
        insert_with_name(&table, &name, ts_insert);
    }
    let gid = table.get_internal_id("hole_1", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let gid = table.get_internal_id("hole_3", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let (removed, mapping, _) = table.compact_with_cutoff_stable_collect(ts_delete).unwrap();
    assert_eq!(removed.len(), 2);
    assert!(mapping.is_empty());
    for name in ["hole_0", "hole_2", "hole_4"] {
        survivor_ids.insert(
            name.to_string(),
            table.get_internal_id(name, ts_delete).unwrap(),
        );
    }
    insert_with_name(&table, "hole_new_a", ts_reinsert);
    insert_with_name(&table, "hole_new_b", ts_reinsert);
    for (name, id) in &survivor_ids {
        assert_eq!(
            table.get_internal_id(name, ts_reinsert),
            Some(*id),
            "reused holes must not shift survivors"
        );
    }
    assert_eq!(table.approximate_id_hole_stats(ts_reinsert).0, 5);
}

#[test]
fn test_offline_and_stable_agree_on_removed_set_above_watermark() {
    let build = || {
        let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
        for i in 0..10 {
            insert_with_name(&table, &format!("row_{}", i), 100);
        }
        for i in 0..4 {
            let gid = table.get_internal_id(&format!("row_{}", i), 200).unwrap();
            table.delete_by_internal_id(gid, 200).unwrap();
        }
        table
    };
    let offline = build();
    let (offline_removed, offline_mapping, _) =
        offline.compact_with_cutoff_collect_mapping(200).unwrap();
    let stable = build();
    let (stable_removed, stable_mapping, _) =
        stable.compact_with_cutoff_stable_collect(200).unwrap();
    let mut offline_sorted = offline_removed
        .iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>();
    offline_sorted.sort();
    let mut stable_sorted = stable_removed
        .iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>();
    stable_sorted.sort();
    assert_eq!(offline_sorted, stable_sorted);
    assert!(!offline_mapping.is_empty());
    assert!(stable_mapping.is_empty());
    for i in 4..10 {
        let name = format!("row_{}", i);
        let offline_id = offline
            .get_internal_id(&name, 200)
            .expect("offline survivor");
        let stable_before = build().get_internal_id(&name, 200).expect("pre compact id");
        let stable_id = stable.get_internal_id(&name, 200).expect("stable survivor");
        assert_eq!(stable_id, stable_before);
        assert!(stable.get_by_internal_id_offline(stable_id, 200).is_some());
        assert!(offline
            .get_by_internal_id_offline(offline_id, 200)
            .is_some());
    }
}

#[test]
fn test_gc_detailed_keeps_row_ids_stable() {
    // Background GC must absorb deletes without moving survivors: no
    // edge cascade is involved on this path by design.
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 1);
    let ts_insert = 100;
    let ts_delete = 200;
    let mut before = std::collections::HashMap::new();
    for i in 0..5 {
        let name = format!("gc_{}", i);
        let id = insert_with_name(&table, &name, ts_insert);
        before.insert(name, id);
    }
    let gid = table.get_internal_id("gc_1", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let gid = table.get_internal_id("gc_3", ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let (reclaimed, _, _) = table.gc_detailed(ts_delete).unwrap();
    assert_eq!(reclaimed, 2);
    for i in [0, 2, 4] {
        let name = format!("gc_{}", i);
        assert_eq!(
            table.get_internal_id(&name, ts_delete),
            before.get(&name).copied(),
            "background GC must not move survivors"
        );
    }
    assert_eq!(table.get_internal_id("gc_1", ts_delete), None);
    table.verify_invariants().unwrap();
}

#[test]
fn test_concurrent_same_key_insert_allocates_once() {
    use std::sync::Arc;
    let table = Arc::new(ShardedVertexTable::with_config(
        1,
        "person".into(),
        test_schema(),
        8,
    ));
    let ts = TEST_TS;
    let mut handles = Vec::new();
    for _ in 0..8 {
        let t = Arc::clone(&table);
        handles.push(std::thread::spawn(move || {
            t.insert("hot_key", &[("name".into(), Value::from("hot_key"))], ts)
                .map(|_| ())
        }));
    }
    let mut oks = 0usize;
    for h in handles {
        if h.join().unwrap().is_ok() {
            oks += 1;
        }
    }
    assert_eq!(oks, 1, "same-key concurrent inserts allocate exactly once");
    assert_eq!(table.approximate_total_count(), 1);
}

#[test]
fn test_pk_delta_baseline_plus_incremental_reload() {
    use crate::vertex::vertex_table::sharded::persistence::commit_manifest::COMMIT_MANIFEST_FILE_NAME;
    let base = std::env::temp_dir().join(format!("pk_base_{}", std::process::id()));
    let incr = std::env::temp_dir().join(format!("pk_incr_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&incr);
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts = TEST_TS;
    for i in 0..4 {
        insert_with_name(&table, &format!("base_{}", i), ts);
    }
    table
        .flush(
            &base,
            crate::compression::CompressionType::Zstd { level: 0 },
        )
        .unwrap();

    for i in 0..3 {
        insert_with_name(&table, &format!("incr_{}", i), ts);
    }
    let gid = table.get_internal_id("base_0", ts).unwrap();
    table.delete_by_internal_id(gid, ts).unwrap();
    table
        .flush_incremental_with_epoch(
            &incr,
            crate::compression::CompressionType::Zstd { level: 0 },
            2,
            Some(1),
        )
        .unwrap();
    // Incremental shards carry the pk delta instead of a rewritten full
    // index for shards whose ids did not move.
    let mut saw_delta = false;
    for entry in std::fs::read_dir(&incr).unwrap().flatten() {
        let shard = entry.path();
        if shard.is_dir()
            && (shard.join("id_indexer.delta").exists() || shard.join("id_indexer.bin").exists())
        {
            saw_delta = true;
        }
    }
    assert!(saw_delta, "incremental must persist pk changes");

    let reloaded = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    reloaded.load(&base).unwrap();
    reloaded.apply_delta_pages(&incr).unwrap();
    for i in 0..4 {
        let visible = reloaded
            .get_internal_id(&format!("base_{}", i), ts)
            .is_some();
        assert_eq!(visible, i != 0, "baseline delete must survive the overlay");
    }
    for i in 0..3 {
        assert!(reloaded
            .get_internal_id(&format!("incr_{}", i), ts)
            .is_some());
    }

    // A corrupt manifest-listed delta refuses the open with epoch info...
    for entry in std::fs::read_dir(&incr).unwrap().flatten() {
        let delta = entry.path().join("id_indexer.delta");
        if delta.exists() {
            std::fs::write(&delta, b"corrupt").unwrap();
            let err = reloaded.apply_delta_pages(&incr).unwrap_err().to_string();
            assert!(
                err.contains('2'),
                "strict delta error must carry the epoch: {err}"
            );
            break;
        }
    }
    // ...and the repair entry enforces the same strict semantics.
    let _ = std::fs::remove_file(incr.join(COMMIT_MANIFEST_FILE_NAME));
    let reloaded_missing = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    reloaded_missing.load(&base).unwrap();
    assert!(reloaded_missing.apply_delta_pages(&incr).is_err());

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&incr);
}

#[test]
fn test_insert_batch_str_groups_shards_and_aligns_results() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 8);
    let ts = TEST_TS;
    let names: Vec<String> = (0..100).map(|i| format!("b_{}", i)).collect();
    let props: Vec<PropertyRowList> = names
        .iter()
        .map(|n| vec![("name".into(), Value::from(n.as_str()))])
        .collect();
    let rows: Vec<(&str, &[PropertyRow])> = names
        .iter()
        .zip(props.iter())
        .map(|(n, p)| (n.as_str(), p.as_slice()))
        .collect();
    let results = table.insert_batch_str(&rows, ts);
    assert_eq!(results.len(), rows.len());
    let mut ids = std::collections::HashSet::new();
    for result in &results {
        assert!(ids.insert(result.as_ref().unwrap()), "duplicate global id");
    }
    for name in &names {
        assert!(table.get_internal_id(name, ts).is_some());
    }
    assert_eq!(table.approximate_total_count(), 100);
}

#[test]
fn test_insert_batch_reports_per_row_errors() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    let ts = TEST_TS;
    insert_with_name(&table, "dup", ts);
    let pa = vec![("name".into(), Value::from("dup"))];
    let pb = vec![("name".into(), Value::from("fresh"))];
    let rows: Vec<(&str, &[PropertyRow])> = vec![("fresh", pb.as_slice()), ("dup", pa.as_slice())];
    let results = table.insert_batch_str(&rows, ts);
    assert_eq!(results.len(), 2);
    assert!(results[0].is_ok());
    assert!(results[1].is_err());
    assert!(table.get_internal_id("fresh", ts).is_some());
}

#[test]
fn test_reshard_rebuilds_all_rows_under_new_count() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    let ts = TEST_TS;
    for i in 0..20 {
        insert_with_name(&table, &format!("r_{}", i), ts);
    }
    let (rebuilt, mapping) = table.reshard_to(8).expect("reshard succeeds");
    assert_eq!(rebuilt.num_shards(), 8);
    assert_eq!(table.generation(), 0);
    assert_eq!(
        rebuilt.generation(),
        1,
        "redistribution must bump the lineage generation"
    );
    assert_eq!(rebuilt.approximate_total_count(), 20);
    assert_eq!(mapping.len(), 20);
    for i in 0..20 {
        let name = format!("r_{}", i);
        let old_id = table.get_internal_id(&name, ts).expect("old row");
        let new_id = rebuilt.get_internal_id(&name, ts).expect("rebuilt row");
        assert_eq!(mapping.get(&old_id), Some(&new_id));
        let old_record = table
            .get_by_internal_id_offline(old_id, ts)
            .expect("old record");
        let new_record = rebuilt
            .get_by_internal_id_offline(new_id, ts)
            .expect("new record");
        assert_eq!(old_record.properties, new_record.properties);
    }
    assert!(table.reshard_to(2).is_err());
}

#[test]
fn test_storage_snapshot_combines_holes_and_buffers() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    for i in 0..6 {
        insert_with_name(&table, &format!("snap_{}", i), 100);
    }
    let gid = table.get_internal_id("snap_0", 200).unwrap();
    table.delete_by_internal_id(gid, 200).unwrap();
    let snapshot = table.storage_snapshot(250);
    assert_eq!(snapshot.live, 5);
    assert_eq!(snapshot.allocated, 6);
    assert_eq!(snapshot.holes, 1);
    assert_eq!(snapshot.pk_free_depth, 0);
}

#[test]
fn test_table_cardinality_matches_hole_stats() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
    for i in 0..10 {
        insert_with_name(&table, &format!("card_{}", i), 100);
    }
    for i in 0..3 {
        let gid = table.get_internal_id(&format!("card_{}", i), 200).unwrap();
        table.delete_by_internal_id(gid, 200).unwrap();
    }
    let snapshot = table.table_cardinality_at(250);
    assert_eq!((snapshot.live_rows, snapshot.allocated_slots), (7, 10));
    assert_eq!(snapshot.shard_count, 4);
    assert_eq!(snapshot.hole_count(), 3);
    assert!((snapshot.hole_rate() - 0.3).abs() < 1e-9);
}

#[test]
fn test_reshard_refuses_pending_schema_change() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    insert_with_name(&table, "r_0", TEST_TS);
    table
        .prepare_add_property_staged(StoragePropertyDef {
            name: "nick".into(),
            data_type: DataType::String,
            nullable: true,
            default_value: None,
        })
        .unwrap();
    let err = match table.reshard_to(4) {
        Ok(_) => panic!("reshard must refuse with pending schema change"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("pending schema change"),
        "fence must name the pending schema change: {err}"
    );
    table.abort_pending_schema_change();
    let (rebuilt, _) = table.reshard_to(4).expect("reshard succeeds after abort");
    assert_eq!(rebuilt.num_shards(), 4);
    assert!(rebuilt.get_internal_id("r_0", TEST_TS).is_some());
}

#[test]
fn test_reshard_preserves_creation_stamps() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    for i in 0..10 {
        insert_with_name(&table, &format!("aged_{}", i), 100 + i);
    }
    let (rebuilt, _) = table.reshard_to(8).expect("reshard succeeds");
    for i in 0..10 {
        let name = format!("aged_{}", i);
        let new_id = rebuilt
            .get_internal_id(&name, TEST_TS)
            .expect("rebuilt row");
        let (create, _) = rebuilt.row_timestamps(new_id).expect("stamps");
        assert_eq!(create, 100 + i as u64);
        if 100 + i <= 105 {
            let record = rebuilt
                .get_by_internal_id_offline(new_id, 105)
                .expect("readable below the rebuild stamp");
            assert!(record.properties.iter().any(|(k, _)| &**k == "name"));
        } else {
            assert!(rebuilt.get_by_internal_id_offline(new_id, 105).is_none());
        }
    }
}

#[test]
fn test_remap_only_rebuilds_over_watermark_shards() {
    use super::routing::fxhash;
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    let ts_insert = 100;
    let ts_delete = 200;
    let mut shard_names: Vec<Vec<String>> = vec![Vec::new(), Vec::new()];
    let mut seq = 0usize;
    while shard_names[0].len() < 10 || shard_names[1].len() < 5 {
        let name = format!("sel_{}", seq);
        seq += 1;
        let shard = (fxhash(&name) as usize) & 1;
        let want = if shard == 0 { 10 } else { 5 };
        if shard_names[shard].len() < want {
            shard_names[shard].push(name);
        }
    }
    for names in &shard_names {
        for name in names {
            insert_with_name(&table, name, ts_insert);
        }
    }
    let mut before = std::collections::HashMap::new();
    for names in &shard_names {
        for name in names {
            before.insert(
                name.clone(),
                table.get_internal_id(name, ts_delete).unwrap(),
            );
        }
    }
    for name in shard_names[0][3..7].iter() {
        let gid = table.get_internal_id(name, ts_delete).unwrap();
        table.delete_by_internal_id(gid, ts_delete).unwrap();
    }
    let victim = shard_names[1][2].clone();
    let gid = table.get_internal_id(&victim, ts_delete).unwrap();
    table.delete_by_internal_id(gid, ts_delete).unwrap();
    let (removed, mapping, _) = table
        .compact_with_cutoff_collect_mapping(ts_delete)
        .unwrap();
    assert_eq!(
        removed.len(),
        4,
        "only the over-watermark shard is reclaimed; the dense shard keeps its tombstone for lazy reuse"
    );
    assert!(!mapping.is_empty());
    assert_eq!(table.get_internal_id(&victim, ts_delete), None);
    for name in [
        &shard_names[1][0],
        &shard_names[1][1],
        &shard_names[1][3],
        &shard_names[1][4],
    ] {
        assert_eq!(
            table.get_internal_id(name, ts_delete),
            before.get(name).copied(),
            "dense shard survivors must not move"
        );
    }
    for old in mapping.keys() {
        let (shard, _) = table.decode_id(*old);
        assert_eq!(
            shard, 0,
            "mapping must only contain over-watermark shard ids"
        );
    }
    table.verify_invariants().unwrap();
}

#[test]
fn test_estimate_driven_shard_counts() {
    use super::routing::{shards_for_estimate, SINGLE_SHARD_MAX_ESTIMATE};
    assert_eq!(shards_for_estimate(None, 8), 1);
    assert_eq!(shards_for_estimate(Some(0), 8), 1);
    assert_eq!(shards_for_estimate(Some(SINGLE_SHARD_MAX_ESTIMATE), 8), 1);
    assert_eq!(
        shards_for_estimate(Some(SINGLE_SHARD_MAX_ESTIMATE + 1), 8),
        8
    );
    assert_eq!(shards_for_estimate(Some(1_000_000), 12), 16);
    assert_eq!(shards_for_estimate(Some(1_000_000), 300), 256);
}

#[test]
fn test_new_table_defaults_to_single_shard() {
    let table = ShardedVertexTable::new(1, "t".into(), test_schema());
    assert_eq!(table.num_shards(), 1);
    let small = ShardedVertexTable::with_estimate(1, "t".into(), test_schema(), 8, Some(10));
    assert_eq!(small.num_shards(), 1);
    let large = ShardedVertexTable::with_estimate(1, "t".into(), test_schema(), 8, Some(500_000));
    assert_eq!(large.num_shards(), 8);
}

#[test]
fn test_single_shard_id_tail_bound() {
    let table = ShardedVertexTable::with_estimate(1, "t".into(), test_schema(), 8, None);
    assert_eq!(table.num_shards(), 1);
    let ts = TEST_TS;
    let n = 200usize;
    let mut max_id = 0u32;
    for i in 0..n {
        let id = insert_with_name(&table, &format!("tail_{}", i), ts);
        max_id = max_id.max(id);
    }
    assert!(
        (max_id as usize) < n + table.layout().segment_slots() as usize,
        "single-shard tail must not inflate by the shard count: max {max_id} for {n} rows",
    );
}

#[test]
fn test_dry_run_reports_distribution_and_refuses_noop() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    let ts = TEST_TS;
    for i in 0..20 {
        insert_with_name(&table, &format!("d_{}", i), ts);
    }
    let preview = table.dry_run_reshard_to(4).expect("dry run succeeds");
    assert_eq!(preview.new_num_shards, 4);
    assert_eq!(preview.live_rows, 20);
    assert_eq!(preview.per_shard_rows.len(), 4);
    assert_eq!(preview.per_shard_rows.iter().sum::<usize>(), 20);
    let err = table.dry_run_reshard_to(2).unwrap_err().to_string();
    assert!(
        err.contains("no-op"),
        "same-count dry run must refuse: {err}"
    );
    let (rebuilt, mapping) = table.reshard_to(4).expect("rebuild succeeds");
    assert_eq!(mapping.len(), preview.live_rows);
    assert_eq!(rebuilt.approximate_total_count(), preview.live_rows);
}

#[test]
fn test_dry_run_refuses_pending_schema_change() {
    let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 2);
    insert_with_name(&table, "d_0", TEST_TS);
    table
        .prepare_add_property_staged(StoragePropertyDef {
            name: "nick".into(),
            data_type: DataType::String,
            nullable: true,
            default_value: None,
        })
        .unwrap();
    let err = table.dry_run_reshard_to(4).unwrap_err().to_string();
    assert!(
        err.contains("pending schema change"),
        "dry run must fence pending schema: {err}"
    );
    table.abort_pending_schema_change();
    let preview = table
        .dry_run_reshard_to(4)
        .expect("dry run succeeds after abort");
    assert_eq!(preview.live_rows, 1);
}

#[test]
fn merge_sorted_pairs_matches_global_sort() {
    use linkrs_core::types::VertexId;
    // Ascending per-shard runs with interleaved global ids, plus empties.
    let mut runs: Vec<Vec<(u32, VertexId)>> = vec![
        vec![],
        (0..100u32)
            .step_by(3)
            .map(|id| (id, VertexId::try_from_int64(id as i64).unwrap()))
            .collect(),
        (0..100u32)
            .filter(|id| id % 3 != 0)
            .map(|id| (id, VertexId::try_from_int64(id as i64).unwrap()))
            .collect(),
        vec![],
    ];
    let mut sorted: Vec<(u32, VertexId)> = runs.iter().flatten().copied().collect();
    sorted.sort_unstable_by_key(|&(id, _)| id);
    let mut timings = crate::cursor::ScanTimings::default();
    let mut ids = Vec::new();
    let mut vids = Vec::new();
    ShardedVertexTable::merge_sorted_pairs_into(&mut runs, &mut ids, &mut vids, &mut timings);
    assert_eq!(ids.into_iter().zip(vids).collect::<Vec<_>>(), sorted);
    assert_eq!(timings.scan_merge_us, timings.scan_enumerate_us);

    ids = Vec::new();
    vids = Vec::new();
    ShardedVertexTable::merge_sorted_pairs_into(&mut [], &mut ids, &mut vids, &mut timings);
    assert!(ids.is_empty());
    assert!(vids.is_empty());
}

#[test]
fn fused_identity_enumeration_matches_key_conversion() {
    use crate::cursor::{ScanScratch, ScanTimings, ShardSlice};
    use crate::vertex::{ExternalKeyKind, IdKey};
    use linkrs_core::types::VertexId;

    let ts = TEST_TS;
    for key_kind in [ExternalKeyKind::Int, ExternalKeyKind::Text] {
        let mut schema = test_schema();
        if key_kind == ExternalKeyKind::Int {
            schema.properties[0].data_type = DataType::BigInt;
        }
        let table = ShardedVertexTable::with_config(1, "t".into(), schema, 4);
        for i in 0..64i64 {
            match key_kind {
                ExternalKeyKind::Int => table
                    .insert_by_i64(i, &[("name".into(), Value::BigInt(i))], ts)
                    .unwrap(),
                ExternalKeyKind::Text => insert_with_name(&table, &format!("k{i}"), ts),
            };
        }
        let manager = linkrs_transaction::VersionManager::new();
        let guard = scan_guard(ts, &manager);
        let slice = ShardSlice::new(0, 1);
        let universes = table.shard_universes();
        let mut live = Vec::new();
        table.live_ids(&guard, &mut live);
        let expected: Vec<(u32, VertexId)> = live
            .into_iter()
            .filter(|id| table.slice_owns_id(*id, &slice, &universes))
            .map(|id| {
                let vid = match (key_kind, table.get_external_id_raw(id)) {
                    (ExternalKeyKind::Int, Some(IdKey::Int(value))) => {
                        VertexId::try_from_int64(value).unwrap()
                    }
                    (ExternalKeyKind::Text, Some(IdKey::Text(text))) => {
                        VertexId::try_from_string(text).unwrap()
                    }
                    _ => panic!("unexpected external key"),
                };
                (id, vid)
            })
            .collect();

        let mut scratch = ScanScratch::default();
        let mut ids = Vec::new();
        let mut vids = Vec::new();
        let mut timings = ScanTimings::default();
        table.live_ids_in_slice_with_vids(
            &guard,
            &slice,
            &universes,
            key_kind,
            &mut scratch,
            &mut ids,
            &mut vids,
            &mut timings,
        );
        assert_eq!(ids.into_iter().zip(vids).collect::<Vec<_>>(), expected);
        assert!(timings.scan_merge_us > 0);
        assert_eq!(timings.scan_merge_us, timings.scan_enumerate_us);
    }
}

/// Offline reshard verification probe: small-set baseline of the offline
/// rebuild path. Online dual-layout routing does not exist, so every number below is the single-layout
/// baseline a future dual-generation comparison measures against.
/// Prints `RESHARD_VERIFY` lines; run with `-- --nocapture` and collect.
#[test]
fn test_reshard_verify_probe_offline_baseline() {
    use std::time::Instant;

    fn dir_bytes(root: &std::path::Path) -> u64 {
        let mut total = 0u64;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(meta) = entry.metadata() {
                    total += meta.len();
                }
            }
        }
        total
    }

    fn unique_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "reshard_verify_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    for &n in &[2000usize, 10_000usize] {
        let table = ShardedVertexTable::with_config(1, "t".into(), test_schema(), 4);
        let timer = Instant::now();
        for i in 0..n {
            insert_with_name(&table, &format!("probe_{i:06}"), TEST_TS);
        }
        let build_ms = timer.elapsed().as_secs_f64() * 1e3;

        let timer = Instant::now();
        let preview = table.dry_run_reshard_to(8).expect("dry run precheck");
        let dry_ms = timer.elapsed().as_secs_f64() * 1e3;
        assert_eq!(preview.live_rows, n);
        assert_eq!(preview.per_shard_rows.iter().sum::<usize>(), n);

        let timer = Instant::now();
        let (rebuilt, mapping) = table.reshard_to(8).expect("offline rebuild");
        let rebuild_ms = timer.elapsed().as_secs_f64() * 1e3;
        assert_eq!(mapping.len(), n, "mapping must cover every live row");
        assert_eq!(rebuilt.approximate_total_count(), n);
        assert_eq!(rebuilt.num_shards(), 8);
        assert_eq!(rebuilt.generation(), table.generation() + 1);

        let timer = Instant::now();
        let mut checked_props = 0usize;
        for i in 0..n {
            let name = format!("probe_{i:06}");
            let old_id = table
                .get_internal_id(&name, TEST_TS)
                .expect("old row present");
            let new_id = *mapping.get(&old_id).expect("mapping covers every live row");
            assert_eq!(rebuilt.get_internal_id(&name, TEST_TS), Some(new_id));
            let old_record = table
                .get_by_internal_id_offline(old_id, TEST_TS)
                .expect("old record");
            let new_record = rebuilt
                .get_by_internal_id_offline(new_id, TEST_TS)
                .expect("new record");
            assert_eq!(old_record.properties, new_record.properties);
            checked_props += new_record.properties.len();
        }
        let verify_ms = timer.elapsed().as_secs_f64() * 1e3;
        assert!(checked_props > 0);

        // Single-generation point-read baseline for the future dual-gen comparison.
        let new_ids: Vec<u32> = mapping.values().copied().collect();
        let timer = Instant::now();
        let mut probe_hits = 0usize;
        let probes = 20_000usize;
        for i in 0..probes {
            let record = rebuilt
                .get_by_internal_id_offline(new_ids[i % new_ids.len()], TEST_TS)
                .expect("rebuilt row readable");
            probe_hits += record.properties.len();
        }
        let probe_ms = timer.elapsed().as_secs_f64() * 1e3;
        assert!(probe_hits > 0);

        // Dual-baseline coexistence proxy: checkpoint both lineages and weigh them.
        let old_dir = unique_dir(&format!("old_{n}"));
        let new_dir = unique_dir(&format!("new_{n}"));
        let compression = crate::compression::CompressionType::Zstd { level: 3 };
        let timer = Instant::now();
        table
            .flush(&old_dir, compression)
            .expect("flush old lineage");
        let old_flush_ms = timer.elapsed().as_secs_f64() * 1e3;
        let old_bytes = dir_bytes(&old_dir);
        let timer = Instant::now();
        rebuilt
            .flush(&new_dir, compression)
            .expect("flush new lineage");
        let new_flush_ms = timer.elapsed().as_secs_f64() * 1e3;
        let new_bytes = dir_bytes(&new_dir);
        let table_manifest = ShardedVertexTable::read_table_manifest(&new_dir)
            .expect("manifest readable")
            .expect("table manifest present");
        assert_eq!(table_manifest.generation, rebuilt.generation());
        let health = ShardedVertexTable::inspect_commit_health(&new_dir).expect("health readable");
        assert!(health.is_healthy());

        // Crash-recovery proxy: reopen the new lineage from disk and recheck.
        let reopened = ShardedVertexTable::open_at(1, "t".into(), test_schema(), &new_dir)
            .expect("reopen new lineage");
        assert_eq!(reopened.generation(), rebuilt.generation());
        assert_eq!(reopened.approximate_total_count(), n);
        let sample = reopened
            .get_internal_id("probe_000000", TEST_TS)
            .expect("reopened row");
        assert!(
            reopened
                .get_by_internal_id_offline(sample, TEST_TS)
                .is_some(),
            "reopened lineage must serve point reads"
        );

        println!(
            "RESHARD_VERIFY vertex rows={n} build_ms={build_ms:.1} dry_ms={dry_ms:.1} \
             rebuild_ms={rebuild_ms:.1} rows_per_s={:.0} verify_ms={verify_ms:.1} \
             probe_ns_per_op={:.0} old_bytes={old_bytes} new_bytes={new_bytes} \
             old_flush_ms={old_flush_ms:.1} new_flush_ms={new_flush_ms:.1} \
             per_shard={:?} generation={}",
            n as f64 / (rebuild_ms / 1e3),
            probe_ms * 1e6 / probes as f64,
            preview.per_shard_rows,
            rebuilt.generation(),
        );
        let _ = std::fs::remove_dir_all(&old_dir);
        let _ = std::fs::remove_dir_all(&new_dir);
    }
}
