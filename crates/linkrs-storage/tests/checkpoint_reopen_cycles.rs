//! Regression probe: repeated (open -> checkpoint -> drop) cycles must
//! keep the database openable, with the latest cycle's data visible.

mod common;

use linkrs_core::types::VertexId;
use linkrs_core::Value;
use linkrs_storage::{StorageAdmin, StoragePersistenceOps, StorageReader, StorageWriter};

#[test]
fn repeated_checkpoint_reopen_cycles_keep_latest_data() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();

    // Cycle 0: build schema + data, save, checkpoint, drop.
    {
        let mut storage = common::create_persistent_storage(dir);
        common::setup_basic_schema(&mut storage);
        common::insert_test_data(&mut storage, "test_space");
        storage.save_to_disk().unwrap();
        storage.create_checkpoint().unwrap();
    }

    // Cycles 1..=3: reopen, insert one vertex, mid-session checkpoint,
    // drop without a close checkpoint. Every reopen takes the manifest
    // path; any published tree mutated after publish shows up here.
    for cycle in 0..3 {
        let marker = 1000 + cycle;
        {
            let mut storage = common::open_persistent_storage(dir);
            let v = common::create_person_vertex(marker, &format!("Cycle{cycle}"), 30);
            storage
                .insert_vertex("test_space", v)
                .expect("insert cycle vertex");
            storage.create_checkpoint().expect("mid-session checkpoint");
        }
        let storage = common::open_persistent_storage(dir);
        let found = storage
            .get_vertex(
                "test_space",
                "Person",
                &VertexId::try_from_int64(marker).expect("vertex id"),
            )
            .expect("read cycle vertex");
        assert!(
            found.is_some(),
            "cycle {cycle} marker vertex must survive reopen"
        );
    }

    // Two consecutive open-only sessions (no checkpoint in between):
    // the first open rebuilds derived sidecars (timestamp dense, id
    // tier) inside the published checkpoint tree. The second open must
    // still succeed and see the latest checkpointed data.
    for round in 0..2 {
        let storage = common::open_persistent_storage(dir);
        let found = storage
            .get_vertex(
                "test_space",
                "Person",
                &VertexId::try_from_int64(1002).expect("vertex id"),
            )
            .expect("read after open-only session");
        assert!(
            found.is_some(),
            "open-only round {round} must see the last checkpointed vertex"
        );
    }
}

/// Minimal form of the brick: checkpoint once, then open twice with no
/// checkpoint in between. The first open rebuilds derived sidecars
/// (timestamp dense, id tier) inside the published checkpoint tree;
/// the second open must not fail manifest validation or lose the
/// checkpoint directory. Derived files are planted here directly to
/// simulate that first-open rebuild deterministically.
#[test]
fn open_only_sessions_after_first_checkpoint_keep_db_openable() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();
    {
        let mut storage = common::create_persistent_storage(dir);
        common_setup_with_edges(&mut storage);
        storage.save_to_disk().unwrap();
        storage.create_checkpoint().unwrap();
    }
    plant_derived_sidecars(dir);
    for round in 0..2 {
        let storage = common::open_persistent_storage(dir);
        let all = storage.scan_vertices("test_space").expect("scan vertices");
        assert!(
            !all.is_empty(),
            "open-only round {round} must see checkpointed data"
        );
    }
}

/// Write the derived sidecars a first open after this checkpoint
/// would rebuild (timestamp dense next to the ts shards, id tier next
/// to the id indexer baseline) into the published checkpoint tree.
fn plant_derived_sidecars(root: &std::path::Path) {
    fn walk(path: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut planted_dense = false;
    let mut planted_tier = false;
    for file in &files {
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Only inside the published checkpoint tree (not the live
        // serialized tree or snapshots).
        let in_checkpoint = file
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with("checkpoint_"));
        if !in_checkpoint {
            continue;
        }
        if name.starts_with("ts_") && name.ends_with(".bin") {
            std::fs::write(file.with_file_name("timestamps.dense"), b"derived")
                .expect("plant dense sidecar");
            planted_dense = true;
        }
        if name == "id_indexer.bin" {
            std::fs::write(file.with_file_name("id_indexer.disk"), b"derived")
                .expect("plant id tier sidecar");
            planted_tier = true;
        }
    }
    assert!(
        planted_dense,
        "test setup must find a timestamp shard in the checkpoint tree"
    );
    assert!(
        planted_tier,
        "test setup must find the id indexer baseline in the checkpoint tree"
    );
}

/// With every published manifest corrupt, opening must fall back to
/// the newest checkpoint directory (metadata-verified) plus WAL
/// instead of failing — and startup cleanup must not delete the
/// checkpoint trees before that fallback runs.
#[test]
fn corrupt_manifest_falls_back_to_checkpoint_dir() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();
    {
        let mut storage = common::create_persistent_storage(dir);
        common_setup_with_edges(&mut storage);
        storage.save_to_disk().unwrap();
        storage.create_checkpoint().unwrap();
    }
    // Corrupt every published manifest file.
    let manifests = dir.join("checkpoint").join("manifests");
    let mut corrupted = 0usize;
    fn walk(path: &std::path::Path, corrupted: &mut usize) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_manifest = path.extension().is_some_and(|ext| ext == "postcard");
            if is_manifest {
                std::fs::write(&path, b"corrupt").expect("corrupt manifest");
                *corrupted += 1;
            }
        }
    }
    walk(&manifests, &mut corrupted);
    assert!(
        corrupted > 0,
        "test setup must find a published manifest to corrupt"
    );
    let storage = common::open_persistent_storage(dir);
    let all = storage.scan_vertices("test_space").expect("scan vertices");
    assert!(
        !all.is_empty(),
        "fallback recovery must restore checkpointed vertices"
    );
}

/// Retention removes checkpoint trees after the successor manifest
/// publishes; a crash inside that window leaves the newest manifest
/// dangling over a missing tree. Opening must fall back to the
/// newest surviving checkpoint (not fail), and the dangling
/// manifest must be swept during load.
#[test]
fn dangling_newest_manifest_falls_back_to_surviving_checkpoint() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();
    {
        let mut storage = common::create_persistent_storage(dir);
        common_setup_with_edges(&mut storage);
        storage.save_to_disk().unwrap();
        storage.create_checkpoint().unwrap();
        let marker = common::create_person_vertex(2001, "Survivor", 40);
        storage
            .insert_vertex("test_space", marker)
            .expect("insert survivor marker");
        storage.create_checkpoint().unwrap();
        let marker = common::create_person_vertex(2002, "LostWithTree", 40);
        storage
            .insert_vertex("test_space", marker)
            .expect("insert newest marker");
        storage.create_checkpoint().unwrap();
    }
    // Remove only the newest checkpoint tree: its manifest dangles.
    let checkpoints_dir = dir.join("checkpoint");
    let mut trees: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(&checkpoints_dir)
        .expect("checkpoint dir readable")
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let seq: u64 = name.strip_prefix("checkpoint_")?.parse().ok()?;
            Some((seq, entry.path()))
        })
        .collect();
    trees.sort();
    assert!(
        trees.len() >= 2,
        "setup must publish at least two checkpoint trees"
    );
    let (newest_seq, newest_path) = trees.last().expect("newest tree").clone();
    std::fs::remove_dir_all(&newest_path).expect("newest tree removed");

    let storage = common::open_persistent_storage(dir);
    let survivor = storage
        .get_vertex(
            "test_space",
            "Person",
            &VertexId::try_from_int64(2001).expect("vertex id"),
        )
        .expect("read survivor marker");
    assert!(
        survivor.is_some(),
        "fallback checkpoint data must survive reopen"
    );
    let manifests_dir = checkpoints_dir.join("manifests");
    let dangling = manifests_dir.join(format!("manifest_{newest_seq:020}.postcard"));
    assert!(
        !dangling.exists(),
        "dangling manifest must be swept at load"
    );
}

/// Replay-window shape: checkpoint, then a transaction-WAL tail
/// (insert plus delete) with no further checkpoint, then reopen.
/// Replay applies the tail without appending to the table log;
/// the counts after reopen must match the tail exactly, including
/// when the first reopen performs the recovery checkpoint and a
/// second reopen loads it.
#[test]
fn wal_tail_edge_replay_restores_exact_counts() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();
    {
        let mut storage = common::create_persistent_storage(dir);
        common_setup_with_edges(&mut storage);
        storage.save_to_disk().unwrap();
        storage.create_checkpoint().unwrap();
        // Tail: one new reverse edge, one delete of the
        // checkpointed edge. No checkpoint after the tail.
        let tail = common::create_knows_edge(2, 1, 2021);
        storage
            .insert_edge("test_space", tail)
            .expect("insert tail edge");
        storage
            .delete_edge(
                "test_space",
                &VertexId::try_from_int64(1).expect("vertex id"),
                &VertexId::try_from_int64(2).expect("vertex id"),
                "KNOWS",
                0,
            )
            .expect("delete checkpointed edge in tail");
    }
    for round in 0..2 {
        let storage = common::open_persistent_storage(dir);
        let src = VertexId::try_from_int64(1).expect("vertex id");
        let dst = VertexId::try_from_int64(2).expect("vertex id");
        let tail_edge = storage
            .get_edge("test_space", &dst, &src, "KNOWS", 0)
            .expect("read tail edge");
        assert!(
            tail_edge.is_some(),
            "round {round}: tail insert must replay"
        );
        let checkpointed = storage
            .get_edge("test_space", &src, &dst, "KNOWS", 0)
            .expect("read checkpointed edge");
        assert!(
            checkpointed.is_none(),
            "round {round}: tail delete must replay over the checkpoint"
        );
    }
}

/// Secondary index entries written in separate statements (published delta
/// generations plus a pending window) must survive checkpoint + reopen
/// without an explicit index rebuild: checkpoint index flush publishes
/// pending deltas and materializes a self-contained generation.
#[test]
fn checkpoint_reopen_preserves_index_entries_without_rebuild() {
    let temp_dir = common::create_test_workdir();
    let dir = temp_dir.path();
    {
        let mut storage = common::create_persistent_storage(dir);
        common::create_space(&mut storage, "test_space");
        common::create_person_tag(&mut storage, "test_space");
        common::create_person_name_index(&mut storage, "test_space");
        storage
            .insert_vertex("test_space", common::create_person_vertex(1, "Alice", 30))
            .expect("insert Alice");
        storage
            .insert_vertex("test_space", common::create_person_vertex(2, "Bob", 31))
            .expect("insert Bob");
        storage.create_checkpoint().expect("checkpoint");
    }

    let storage = common::open_persistent_storage(dir);
    let alice = storage
        .lookup_index("test_space", "person_name_idx", &Value::string("Alice"))
        .expect("lookup Alice after reopen");
    assert_eq!(
        alice,
        vec![Value::from(VertexId::try_from_int64(1).expect("vertex id"))],
        "first-generation index entry must survive checkpoint reopen"
    );
    let bob = storage
        .lookup_index("test_space", "person_name_idx", &Value::string("Bob"))
        .expect("lookup Bob after reopen");
    assert_eq!(
        bob,
        vec![Value::from(VertexId::try_from_int64(2).expect("vertex id"))],
        "pending-window index entry must survive checkpoint reopen"
    );
}

fn common_setup_with_edges(storage: &mut linkrs_storage::GraphStorage) {
    common::setup_basic_schema(storage);
    common::insert_test_data(storage, "test_space");
}
