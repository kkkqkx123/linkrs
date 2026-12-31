//! Tests for persistence bootstrap, WAL recovery and checkpoint metadata.

use std::path::Path;

use super::recovery::{needs_recovery, read_checkpoint_metadata, recover_from_wal};
use crate::engine::PersistenceConfig;
use crate::types::StoragePropertyDef;
use linkrs_core::types::CommitLsn;
use linkrs_core::types::VertexId;
use linkrs_core::{DataType, StorageError, StorageResult, Value};
use linkrs_sync::checkpoint_manifest::CheckpointManifest;
use linkrs_sync::checkpoint_manifest::CheckpointManifestManager;
use linkrs_transaction::wal::recovery::RecoveryStats;
use linkrs_transaction::wal::writer::WalWriter;
use linkrs_transaction::wal::{InsertVertexRedo, LocalWalWriter, Lsn, WalOpType};
use postcard::to_allocvec;
use std::fs;
use std::io::Write;
use tempfile::TempDir;

use crate::engine::graph_storage::context::GraphStorageContext;
use crate::engine::persistence_coordinator::CHECKPOINT_FORMAT_VERSION;

fn write_insert_vertex_wal(
    wal_dir: &Path,
    timestamp: u64,
    label: u32,
    vid: i64,
    name: &str,
) -> StorageResult<Lsn> {
    let wal_uri = wal_dir.to_string_lossy().to_string();
    let mut writer = LocalWalWriter::new(&wal_uri, 0);
    writer
        .open()
        .map_err(|e| StorageError::wal_error(format!("Failed to open WAL: {:?}", e)))?;

    let redo = InsertVertexRedo {
        label,
        vid: VertexId::try_from_int64(vid).expect("test vertex id"),
        properties: vec![("name".into(), Value::string(name))],
    };
    let payload = to_allocvec(&redo).map_err(|e| StorageError::serialize_error(e.to_string()))?;

    writer
        .append_entry(WalOpType::InsertVertex, timestamp, &payload)
        .map_err(|e| StorageError::wal_error(format!("Failed to append WAL: {:?}", e)))?;

    let lsn = writer.current_lsn();
    writer
        .sync()
        .map_err(|e| StorageError::wal_error(format!("Failed to sync WAL: {:?}", e)))?;
    writer.close();

    Ok(lsn)
}

fn write_checkpoint_metadata(
    checkpoint_dir: &Path,
    checkpoint_id: u64,
    wal_lsn: Lsn,
) -> StorageResult<()> {
    let checkpoint_path = checkpoint_dir.join(format!("checkpoint_{}", checkpoint_id));
    fs::create_dir_all(&checkpoint_path)?;

    let metadata_path = checkpoint_path.join("checkpoint.meta");
    let mut file = fs::File::create(metadata_path)?;
    writeln!(file, "format_version={}", CHECKPOINT_FORMAT_VERSION)?;
    writeln!(file, "checkpoint_id={}", checkpoint_id)?;
    writeln!(file, "wal_lsn={}", wal_lsn.as_u64())?;

    let storage_ref =
        CheckpointManifest::storage_snapshot_from_directory(&checkpoint_path, checkpoint_id, 0, 0)
            .map_err(StorageError::db_error)?;
    let manifest = CheckpointManifest::new(
        checkpoint_id,
        CommitLsn::new(wal_lsn.as_u64()),
        storage_ref,
        None,
        Vec::new(),
    )
    .map_err(StorageError::db_error)?;
    let manager = CheckpointManifestManager::new(checkpoint_dir.join("manifests"));
    manager.init().map_err(StorageError::db_error)?;
    manager.publish(&manifest).map_err(StorageError::db_error)?;

    Ok(())
}

fn create_context(temp_dir: &TempDir) -> StorageResult<GraphStorageContext> {
    let config = PersistenceConfig::for_work_dir(temp_dir.path());
    GraphStorageContext::new_with_persistence(temp_dir.path().to_path_buf(), config)
}

#[test]
fn test_needs_recovery_false_after_checkpoint() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");

    let (wal_dir, checkpoint_dir) = {
        let persistence = ctx
            .persistence()
            .as_ref()
            .expect("Persistence should exist");
        let coordinator = persistence.read();
        (coordinator.wal_dir(), coordinator.checkpoint_dir())
    };

    let wal_lsn =
        write_insert_vertex_wal(&wal_dir, 1, 1, 1001, "Alice").expect("Failed to write WAL");
    write_checkpoint_metadata(&checkpoint_dir, 1, wal_lsn)
        .expect("Failed to write checkpoint metadata");

    assert!(!needs_recovery(&ctx));
}

#[test]
fn test_needs_recovery_true_when_wal_is_ahead_of_checkpoint() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");

    let (wal_dir, checkpoint_dir) = {
        let persistence = ctx
            .persistence()
            .as_ref()
            .expect("Persistence should exist");
        let coordinator = persistence.read();
        (coordinator.wal_dir(), coordinator.checkpoint_dir())
    };

    let wal_uri = wal_dir.to_string_lossy().to_string();
    let mut writer = LocalWalWriter::new(&wal_uri, 0);
    writer.open().expect("Failed to open WAL");

    let first_redo = InsertVertexRedo {
        label: 1,
        vid: VertexId::try_from_int64(1001).expect("test vertex id"),
        properties: vec![("name".into(), Value::string("Alice"))],
    };
    let first_payload = to_allocvec(&first_redo).expect("Failed to serialize first redo");
    writer
        .append_entry(WalOpType::InsertVertex, 1, &first_payload)
        .expect("Failed to append first WAL entry");
    let checkpoint_lsn = writer.current_lsn();

    let second_redo = InsertVertexRedo {
        label: 1,
        vid: VertexId::try_from_int64(1002).expect("test vertex id"),
        properties: vec![("name".into(), Value::string("Bob"))],
    };
    let second_payload = to_allocvec(&second_redo).expect("Failed to serialize second redo");
    writer
        .append_entry(WalOpType::InsertVertex, 2, &second_payload)
        .expect("Failed to append second WAL entry");
    writer.close();

    write_checkpoint_metadata(&checkpoint_dir, 1, checkpoint_lsn)
        .expect("Failed to write checkpoint metadata");

    assert!(needs_recovery(&ctx));
}

#[test]
fn test_recover_from_wal_persists_checkpoint_baseline() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");

    let (wal_dir, checkpoint_dir) = {
        let persistence = ctx
            .persistence()
            .as_ref()
            .expect("Persistence should exist");
        let coordinator = persistence.read();
        (coordinator.wal_dir(), coordinator.checkpoint_dir())
    };

    ctx.create_vertex_type_with_id(
        "space_1:tag:person",
        "person",
        1,
        vec![
            StoragePropertyDef::new("id".into(), DataType::BigInt),
            StoragePropertyDef::new("name".into(), DataType::String),
        ],
        "id",
    )
    .expect("Failed to create vertex type");

    let _wal_lsn =
        write_insert_vertex_wal(&wal_dir, 1, 1, 1001, "Alice").expect("Failed to write WAL");
    write_checkpoint_metadata(&checkpoint_dir, 1, Lsn::ZERO)
        .expect("Failed to write checkpoint metadata");

    let stats: RecoveryStats = recover_from_wal(&ctx).expect("Recovery should succeed");
    assert_eq!(stats.wal_entries_replayed, 1);
    assert!(!needs_recovery(&ctx));
}

#[test]
fn auto_commit_ddl_and_insert_survive_reopen_without_checkpoint() {
    // Regression: single-statement auto-commit finalize used to discard
    // staged WAL redo instead of flushing it, so a kill before the first
    // checkpoint left a WAL whose inserts referenced labels that were
    // never replayed and the database failed to open. DDL and insert go
    // through bound auto-commit statements exactly like the query layer.
    use crate::engine::graph_storage::schema_writer::{create_space, create_tag};
    use crate::engine::transaction::TransactionOps;
    use linkrs_core::types::{PropertyDef, SpaceInfo, TagInfo};

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx1 = create_context(&temp_dir).expect("Failed to create storage context");
    let window = ctx1
        .begin_auto_commit_batch()
        .expect("auto-commit window should bind");

    let bound = window.bind_statement().expect("statement should bind");
    let mut space = SpaceInfo::new("test_space".to_string()).with_vid_type(DataType::BigInt);
    create_space(&bound, &mut space).expect("create space should succeed");
    bound.finalize_operation(true).expect("space commit");

    let bound = window.bind_statement().expect("statement should bind");
    let tag = TagInfo::new("Person".to_string())
        .with_properties(vec![PropertyDef::new("id".into(), DataType::BigInt)]);
    let tag_id = create_tag(&bound, "test_space", &tag).expect("create tag should succeed");
    bound.finalize_operation(true).expect("tag commit");

    let bound = window.bind_statement().expect("statement should bind");
    let vid = VertexId::try_from_int64(1001).expect("test vertex id");
    let properties: Vec<(std::sync::Arc<str>, Value)> = vec![("id".into(), Value::BigInt(1001))];
    bound
        .data_store()
        .with_vertex_tables_mut(|tables| {
            TransactionOps::add_vertex(tables, tag_id, vid, &properties, 10)
                .map(|_| ())
                .map_err(|e| StorageError::db_error(e.to_string()))
        })
        .expect("stage insert should succeed");
    bound
        .append_wal_redo(
            WalOpType::InsertVertex,
            10,
            &InsertVertexRedo {
                label: tag_id,
                vid,
                properties: properties.clone(),
            },
        )
        .expect("insert redo should stage");
    bound.finalize_operation(true).expect("insert commit");
    drop(window);
    drop(ctx1);

    // Reopen with no checkpoint ever taken: schema and row must come
    // back from WAL replay alone.
    let ctx2 = create_context(&temp_dir).expect("reopen should succeed");
    super::initialize_with_recovery(&ctx2).expect("recovery initialization should succeed");
    let tag = ctx2
        .schema_manager()
        .get_tag("test_space", "Person")
        .expect("schema lookup should succeed")
        .expect("tag should survive reopen via WAL replay");
    assert_eq!(tag.tag_id, tag_id);
    let vertex = ctx2
        .get_vertex_by_i64(tag_id, 1001, 100)
        .expect("inserted vertex should survive reopen via WAL replay");
    assert_eq!(vertex.vid, vid);
}

#[test]
fn test_read_checkpoint_metadata_rejects_malformed_fields() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let checkpoint_dir = temp_dir.path().join("checkpoint");
    let checkpoint_path = checkpoint_dir.join("checkpoint_1");
    fs::create_dir_all(&checkpoint_path).expect("Failed to create checkpoint dir");

    let metadata_path = checkpoint_path.join("checkpoint.meta");
    let mut file = fs::File::create(&metadata_path).expect("Failed to create metadata file");
    writeln!(file, "checkpoint_id=1").expect("Failed to write checkpoint id");
    writeln!(file, "wal_lsn=not-a-number").expect("Failed to write wal lsn");

    let result = read_checkpoint_metadata(&checkpoint_path);
    assert!(result.is_err());
}

#[test]
fn test_migration_history_survives_restart() {
    use crate::migration_history::{MigrationHistoryRecord, MigrationStatus};
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    let record = MigrationHistoryRecord::new(
        "test_space".to_string(),
        "person".to_string(),
        false,
        1,
        2,
        "hash123".to_string(),
        "safe".to_string(),
        1,
        100,
        MigrationStatus::Applied,
    );
    ctx.record_migration_history(record.clone())
        .expect("Failed to record migration history");
    let before = ctx.list_all_migration_history();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].space, "test_space");
    // Simulate restart with same work_dir
    let ctx2 = create_context(&temp_dir).expect("Failed to create second context");
    ctx2.load_migration_history()
        .expect("Failed to load migration history");
    let after = ctx2.list_all_migration_history();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].space, "test_space");
    assert_eq!(after[0].label, "person");
    assert_eq!(after[0].from_version, 1);
    assert_eq!(after[0].to_version, 2);
}

#[test]
fn test_checkpoint_quiesce_drains_older_pending_writes() {
    use std::time::Duration;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    let version_manager = ctx.version_manager().clone();
    let older = version_manager
        .try_next_write_timestamp()
        .expect("older write timestamp");
    let settler_vm = version_manager.clone();
    let settler = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        settler_vm
            .commit_ordered(older)
            .expect("older writer settles");
    });
    let checkpoint_ts = version_manager
        .try_next_write_timestamp()
        .expect("checkpoint timestamp");
    let started = std::time::Instant::now();
    let guard = ctx
        .quiesce_for_checkpoint(checkpoint_ts)
        .expect("quiesce must drain the older pending writer");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "quiesce returned before the older writer settled"
    );
    drop(guard);
    ctx.abort_write_timestamp(checkpoint_ts);
    settler.join().expect("settler thread");
}

#[test]
fn test_checkpoint_early_release_resumes_txn_gate() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    let gate = std::sync::Arc::new(linkrs_transaction::CheckpointGate::new());
    ctx.set_txn_checkpoint_gate(gate.clone());
    let (ts, mut guard) = ctx
        .quiesce_for_checkpoint_allocating()
        .expect("allocating quiesce");
    assert!(gate.is_paused(), "freeze must hold the txn gate");
    guard.release_early();
    assert!(!gate.is_paused(), "early release resumes new transactions");
    assert!(gate.is_checkpoint_active());
    assert!(gate.is_in_storage_phase());
    assert!(gate.acquire_write().is_ok());
    gate.release_write();
    guard.complete();
    assert!(!gate.is_checkpoint_active());
    ctx.abort_write_timestamp(ts);
}

#[test]
fn test_second_allocating_quiesce_aborts_its_slot_on_timeout() {
    use std::time::Duration;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let mut config = PersistenceConfig::for_work_dir(temp_dir.path());
    config.property_graph_config.resources.operation_timeout = Duration::from_secs(1);
    let ctx = GraphStorageContext::new_with_persistence(temp_dir.path().to_path_buf(), config)
        .expect("Failed to create storage context");
    let (ts, mut guard) = ctx
        .quiesce_for_checkpoint_allocating()
        .expect("first quiesce");
    guard.release_early();
    let pending_before = ctx.version_manager().pending_write_ages().len();
    let second = ctx.quiesce_for_checkpoint_allocating();
    assert!(
        second.is_err(),
        "second quiesce must wait out the first storage phase"
    );
    assert_eq!(
        ctx.version_manager().pending_write_ages().len(),
        pending_before,
        "timed-out allocating quiesce must abort its own timestamp"
    );
    guard.complete();
    ctx.abort_write_timestamp(ts);
}

#[test]
fn test_checkpoint_fence_parks_writer_until_table_flush() {
    use crate::engine::graph_storage::schema_writer::{create_space, create_tag};
    use crate::engine::transaction::TransactionOps;
    use linkrs_core::types::{PropertyDef, SpaceInfo, TagInfo};
    use std::time::Duration;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    let window = ctx
        .begin_auto_commit_batch()
        .expect("auto-commit window should bind");
    let bound = window.bind_statement().expect("statement should bind");
    let mut space = SpaceInfo::new("test_space".to_string()).with_vid_type(DataType::BigInt);
    create_space(&bound, &mut space).expect("create space should succeed");
    bound.finalize_operation(true).expect("space commit");
    let bound = window.bind_statement().expect("statement should bind");
    let tag = TagInfo::new("Person".to_string())
        .with_properties(vec![PropertyDef::new("id".into(), DataType::BigInt)]);
    let tag_id = create_tag(&bound, "test_space", &tag).expect("create tag should succeed");
    bound.finalize_operation(true).expect("tag commit");
    drop(window);
    super::create_checkpoint(&ctx).expect("baseline checkpoint");

    // Freeze + fence + early release: the writer below must park at
    // the vertex fence until the flush serializes the frozen state.
    let (ts, mut guard) = ctx
        .quiesce_for_checkpoint_allocating()
        .expect("allocating quiesce");
    let lists = ctx.checkpoint_table_lists();
    ctx.install_checkpoint_fences(&lists);
    guard.release_early();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<StorageResult<()>>();
    let writer_ctx = ctx.clone();
    let writer = std::thread::spawn(move || {
        let result = (|| -> StorageResult<()> {
            let window = writer_ctx
                .begin_auto_commit_batch()
                .expect("writer window should bind");
            let bound = window
                .bind_statement()
                .expect("writer statement should bind");
            let vid = VertexId::try_from_int64(1001).expect("test vertex id");
            let properties: Vec<(std::sync::Arc<str>, Value)> =
                vec![("id".into(), Value::BigInt(1001))];
            bound.data_store().with_vertex_tables_mut(|tables| {
                TransactionOps::add_vertex(tables, tag_id, vid, &properties, 10)
                    .map(|_| ())
                    .map_err(|e| StorageError::db_error(e.to_string()))
            })?;
            bound.append_wal_redo(
                WalOpType::InsertVertex,
                10,
                &InsertVertexRedo {
                    label: tag_id,
                    vid,
                    properties: properties.clone(),
                },
            )?;
            bound.finalize_operation(true)
        })();
        let _ = done_tx.send(result);
    });
    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "writer must park at the checkpoint fence"
    );
    let flush_dir = temp_dir.path().join("fence_flush");
    ctx.flush_tables_to_checkpoint(&flush_dir, &lists)
        .expect("fenced flush should serialize the frozen state");
    let writer_result = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("writer must complete after the flush clears the fence");
    writer_result.expect("writer insert should succeed");
    writer.join().expect("writer thread");
    guard.complete();
    ctx.abort_write_timestamp(ts);

    // The parked write lands in the next checkpoint and survives reopen.
    super::create_checkpoint(&ctx).expect("post-fence checkpoint");
    drop(ctx);
    let ctx2 = create_context(&temp_dir).expect("reopen should succeed");
    super::initialize_with_recovery(&ctx2).expect("recovery initialization should succeed");
    let vertex = ctx2
        .get_vertex_by_i64(tag_id, 1001, 100)
        .expect("fenced writer row must survive reopen");
    assert_eq!(vertex.vid.as_int64(), Some(1001));
}

#[test]
fn test_zero_dirty_checkpoint_skips_publish() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    ctx.create_vertex_type_with_id(
        "space_1:tag:person",
        "person",
        1,
        vec![
            StoragePropertyDef::new("id".into(), DataType::BigInt),
            StoragePropertyDef::new("name".into(), DataType::String),
        ],
        "id",
    )
    .expect("Failed to create vertex type");
    let first = super::create_checkpoint(&ctx)
        .expect("first checkpoint")
        .expect("first checkpoint stats");
    assert!(first.snapshot_created, "first checkpoint must publish");
    // No writes between checkpoints: the second must short-circuit
    // without publishing a new snapshot tree.
    let second = super::create_checkpoint(&ctx)
        .expect("second checkpoint")
        .expect("second checkpoint stats");
    assert!(
        !second.snapshot_created,
        "zero-dirty checkpoint must skip publishing"
    );
    assert_eq!(second.checkpoint_seq, first.checkpoint_seq);
    assert!(
        !temp_dir
            .path()
            .join("checkpoint")
            .join("checkpoint_2")
            .exists(),
        "zero-dirty checkpoint must not create a new checkpoint directory"
    );
}

#[test]
fn test_checkpoint_quiesce_pauses_wired_txn_gate() {
    use std::time::Duration;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    let gate = std::sync::Arc::new(linkrs_transaction::CheckpointGate::new());
    ctx.set_txn_checkpoint_gate(gate.clone());
    gate.acquire_write().expect("explicit write lease");
    let releaser_gate = gate.clone();
    let settler = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        releaser_gate.release_write();
    });
    let checkpoint_ts = ctx
        .version_manager()
        .try_next_write_timestamp()
        .expect("checkpoint timestamp");
    let guard = ctx
        .quiesce_for_checkpoint(checkpoint_ts)
        .expect("quiesce must drain the wired transaction gate");
    assert!(gate.is_paused(), "quiesce guard must hold the txn gate");
    assert!(gate.acquire_write().is_err());
    drop(guard);
    assert!(!gate.is_paused());
    assert!(gate.acquire_write().is_ok());
    gate.release_write();
    ctx.abort_write_timestamp(checkpoint_ts);
    settler.join().expect("settler thread");
}

#[test]
fn test_incremental_chain_cap_forces_full_baseline() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ctx = create_context(&temp_dir).expect("Failed to create storage context");
    ctx.create_vertex_type_with_id(
        "space_1:tag:person",
        "person",
        1,
        vec![
            StoragePropertyDef::new("id".into(), DataType::BigInt),
            StoragePropertyDef::new("name".into(), DataType::String),
        ],
        "id",
    )
    .expect("Failed to create vertex type");
    for _ in 0..10 {
        super::create_checkpoint(&ctx).expect("checkpoint");
    }
    let meta = fs::read_to_string(
        temp_dir
            .path()
            .join("checkpoint")
            .join("checkpoint_10")
            .join("checkpoint.meta"),
    )
    .expect("tenth checkpoint meta");
    assert!(
        meta.contains("format_version=1"),
        "chain-capped checkpoint must be a full baseline: {meta}"
    );
    assert!(
        !meta.contains("base_checkpoint_id="),
        "full baseline must not reference a base: {meta}"
    );
}

#[test]
fn test_persistence_config_checkpoint_on_close_defaults_on() {
    assert!(PersistenceConfig::default().checkpoint_on_close);
    assert!(PersistenceConfig::for_work_dir("/tmp/linkrs_probe").checkpoint_on_close);
}

#[test]
fn test_close_with_checkpoint_on_close_writes_baseline() {
    use std::sync::atomic::Ordering;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let mut config = PersistenceConfig::for_work_dir(temp_dir.path());
    config.checkpoint_on_close = true;
    let ctx = GraphStorageContext::new_with_persistence(temp_dir.path().to_path_buf(), config)
        .expect("Failed to create storage context");
    ctx.create_vertex_type_with_id(
        "space_1:tag:person",
        "person",
        1,
        vec![
            StoragePropertyDef::new("id".into(), DataType::BigInt),
            StoragePropertyDef::new("name".into(), DataType::String),
        ],
        "id",
    )
    .expect("Failed to create vertex type");
    assert!(ctx.is_open_flag().load(Ordering::Acquire));

    ctx.close();
    assert!(!ctx.is_open_flag().load(Ordering::Acquire));
    // Idempotent: a second close checkpoints nothing and fails nothing.
    ctx.close();

    let checkpoint_one = temp_dir.path().join("checkpoint").join("checkpoint_1");
    assert!(
        checkpoint_one.is_dir(),
        "close must persist one final checkpoint at {}",
        checkpoint_one.display()
    );
    assert!(checkpoint_one.join("checkpoint.meta").is_file());
}

#[test]
fn test_close_without_checkpoint_on_close_skips_checkpoint() {
    use std::sync::atomic::Ordering;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let mut config = PersistenceConfig::for_work_dir(temp_dir.path());
    config.checkpoint_on_close = false;
    let ctx = GraphStorageContext::new_with_persistence(temp_dir.path().to_path_buf(), config)
        .expect("Failed to create storage context");
    assert!(!ctx.checkpoint_on_close_enabled());
    ctx.close();
    assert!(!ctx.is_open_flag().load(Ordering::Acquire));
    assert!(
        !temp_dir
            .path()
            .join("checkpoint")
            .join("checkpoint_1")
            .exists(),
        "close without the flag must not write a checkpoint"
    );
}

#[test]
fn test_storage_close_delegate_marks_context_closed() {
    use std::sync::atomic::Ordering;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let storage = crate::engine::graph_storage::GraphStorage::open(temp_dir.path().to_path_buf())
        .expect("Failed to open storage");
    storage.close();
    assert!(!storage.ctx.is_open_flag().load(Ordering::Acquire));
    storage.close();
}
