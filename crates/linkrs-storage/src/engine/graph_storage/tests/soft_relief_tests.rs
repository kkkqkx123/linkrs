use super::*;
use std::time::Duration;

/// End-to-end proof that the soft band relieves instead of rejecting.
///
/// Budget shape (2MiB total): soft ~1.6MiB, hard ~1.9MiB, cache slice
/// 900KiB. Tables grow to ~1.1MiB (below soft on their own), then the
/// record cache is warmed toward its cap so the combined total lands
/// between soft and hard. Admission must succeed, the relief pass must
/// pull the total back below soft, and the hard-rejection counter must
/// stay at zero. Throttle disabled so the test never depends on
/// wall-clock time.
#[test]
fn soft_band_relieves_cache_and_admits_without_hard_rejection() {
    use crate::engine::resource_budget::MemoryPressureLevel;

    let mut config = PropertyGraphConfig::test();
    config.resources.max_memory_bytes = 2 * 1024 * 1024;
    config.resources.index_memory_bytes = 512 * 1024;
    config.cache_memory = 900 * 1024;
    config.freeze.delta_memory_threshold_bytes = 400 * 1024;
    config.resources.soft_relief_min_interval = Duration::ZERO;
    assert!(config.validate().is_ok());

    let mut storage = GraphStorage::new_with_config(config).expect("storage with small budget");
    setup_space(&mut storage);
    setup_person_tag(&mut storage);

    let soft = storage.ctx.resource_snapshot().budget.soft_limit_bytes;
    let hard = storage.ctx.resource_snapshot().budget.hard_limit_bytes;

    let mut rows = 0u32;
    loop {
        let id = 1000 + rows as i64;
        let vertex = Vertex::new(
            VertexId::try_from_int64(id).expect("test vertex id"),
            Tag::new(
                "Person".to_string(),
                vec![
                    ("id".into(), Value::BigInt(id)),
                    ("name".into(), Value::string(format!("person_{id:0>1024}"))),
                    ("age".into(), Value::BigInt(id)),
                ]
                .into_iter()
                .collect(),
            ),
        );
        storage.insert_vertex("test_space", vertex).unwrap();
        rows += 1;
        if rows % 50 == 0 && storage.ctx.used_storage_size() as u64 >= 1100 * 1024 {
            break;
        }
        assert!(
            rows < 3000,
            "table bytes did not reach the soft band after {rows} rows"
        );
    }

    for id in 1000..1000 + rows as i64 {
        let _ = storage
            .get_vertex(
                "test_space",
                "Person",
                &VertexId::try_from_int64(id).expect("test vertex id"),
            )
            .unwrap();
    }

    let pressured = storage.ctx.resource_snapshot();
    assert!(
        pressured.soft_limit_exceeded(),
        "combined tables plus warmed cache must exceed soft: total={} soft={}",
        pressured.total_current_bytes,
        soft,
    );
    assert!(
        !pressured.hard_limit_exceeded(),
        "fixture must stay below hard: total={} hard={}",
        pressured.total_current_bytes,
        hard,
    );
    assert_eq!(pressured.pressure_level, MemoryPressureLevel::Elevated);

    let relief_before = pressured.spill_relief_triggers
        + pressured.cache_relief_triggers
        + pressured.index_relief_triggers;

    for _ in 0..8 {
        storage
            .ctx
            .check_write_admission()
            .expect("soft band must admit");
    }

    let relieved = storage.ctx.resource_snapshot();
    assert!(
        relieved.total_current_bytes < soft,
        "relief must pull the total back below soft: total={} soft={}",
        relieved.total_current_bytes,
        soft,
    );
    assert_eq!(relieved.pressure_level, MemoryPressureLevel::Normal);
    assert_eq!(relieved.hard_limit_rejections, 0);
    let relief_after = relieved.spill_relief_triggers
        + relieved.cache_relief_triggers
        + relieved.index_relief_triggers;
    assert!(
        relief_after > relief_before,
        "soft admission must record a relief pass"
    );
}

/// The idle driver is the only relief trigger for read-only growth; it must
/// shed the same evictable band the write path would.
#[test]
fn idle_relief_sheds_soft_pressure_without_write_admission() {
    let mut storage =
        GraphStorage::new_with_config(small_soft_budget_config()).expect("small storage");
    setup_space(&mut storage);
    setup_person_tag(&mut storage);

    let soft = storage.ctx.resource_snapshot().budget.soft_limit_bytes;
    let mut rows = 0u32;
    loop {
        insert_padded_rows(&mut storage, 1000 + rows as i64, 50);
        rows += 50;
        if storage.ctx.used_storage_size() as u64 >= 1100 * 1024 {
            break;
        }
        assert!(
            rows < 3000,
            "table bytes did not reach the soft band after {rows} rows"
        );
    }
    for id in 1000..1000 + rows as i64 {
        let _ = storage
            .get_vertex(
                "test_space",
                "Person",
                &VertexId::try_from_int64(id).expect("test vertex id"),
            )
            .unwrap();
    }

    let pressured = storage.ctx.resource_snapshot();
    assert!(
        pressured.soft_limit_exceeded(),
        "fixture must reach the soft band: total={} soft={}",
        pressured.total_current_bytes,
        soft,
    );
    let before = pressured.spill_relief_triggers
        + pressured.cache_relief_triggers
        + pressured.index_relief_triggers;

    storage.ctx.idle_soft_relief();

    let relieved = storage.ctx.resource_snapshot();
    assert!(
        relieved.total_current_bytes < soft,
        "idle relief must pull usage back below soft: total={} soft={}",
        relieved.total_current_bytes,
        soft,
    );
    let after = relieved.spill_relief_triggers
        + relieved.cache_relief_triggers
        + relieved.index_relief_triggers;
    assert!(after > before, "idle relief must record a relief pass");
}

fn small_soft_budget_config() -> PropertyGraphConfig {
    let mut config = PropertyGraphConfig::test();
    config.resources.max_memory_bytes = 2 * 1024 * 1024;
    config.resources.index_memory_bytes = 512 * 1024;
    config.cache_memory = 900 * 1024;
    config.freeze.delta_memory_threshold_bytes = 400 * 1024;
    config.resources.soft_relief_min_interval = Duration::ZERO;
    assert!(config.validate().is_ok());
    config
}

fn insert_padded_rows(storage: &mut GraphStorage, start: i64, count: u32) {
    for n in 0..count {
        let id = start + n as i64;
        let vertex = Vertex::new(
            VertexId::try_from_int64(id).expect("test vertex id"),
            Tag::new(
                "Person".to_string(),
                vec![
                    ("id".into(), Value::BigInt(id)),
                    ("name".into(), Value::string(format!("person_{id:0>1024}"))),
                    ("age".into(), Value::BigInt(id)),
                ]
                .into_iter()
                .collect(),
            ),
        );
        storage.insert_vertex("test_space", vertex).unwrap();
    }
}

/// Production-shaped soft pressure: tables alone exceed soft while the
/// cache stays small, so relief has almost nothing evictable to free.
/// Admission must still succeed without a hard rejection, and the
/// pressure level must stay Elevated instead of being masked.
#[test]
fn soft_band_with_mostly_nonevictable_data_still_admits() {
    use crate::engine::resource_budget::MemoryPressureLevel;

    let mut storage =
        GraphStorage::new_with_config(small_soft_budget_config()).expect("small storage");
    setup_space(&mut storage);
    setup_person_tag(&mut storage);

    let soft = storage.ctx.resource_snapshot().budget.soft_limit_bytes;
    let mut rows = 0u32;
    loop {
        insert_padded_rows(&mut storage, 1000 + rows as i64, 50);
        rows += 50;
        if storage.ctx.used_storage_size() as u64 >= 1750 * 1024 {
            break;
        }
        assert!(
            rows < 4000,
            "table bytes did not reach the soft band after {rows} rows"
        );
    }

    let pressured = storage.ctx.resource_snapshot();
    assert!(
        pressured.soft_limit_exceeded(),
        "tables alone must exceed soft: total={} soft={}",
        pressured.total_current_bytes,
        soft,
    );
    assert!(!pressured.hard_limit_exceeded());
    assert_eq!(pressured.pressure_level, MemoryPressureLevel::Elevated);

    storage
        .ctx
        .check_write_admission_weighted(1_000_000)
        .expect("data-dominated soft band must admit");

    let after = storage.ctx.resource_snapshot();
    assert_eq!(after.hard_limit_rejections, 0);
    assert_eq!(
        after.pressure_level,
        MemoryPressureLevel::Elevated,
        "nothing evictable covers tables-only overage: total={} soft={}",
        after.total_current_bytes,
        soft,
    );
}

/// Complementary contract: once committed tables exceed hard (here by
/// reopening grown data under a smaller budget), admission must reject
/// with a capacity error even though soft relief runs first.
#[test]
fn hard_band_still_rejects_after_budget_shrink() {
    use linkrs_core::error::storage::StorageErrorKind;

    let work_dir = tempfile::TempDir::new().expect("test work dir");
    let mut storage =
        GraphStorage::open_with_config(work_dir.path().to_path_buf(), PropertyGraphConfig::test())
            .expect("persistent storage");
    setup_space(&mut storage);
    setup_person_tag(&mut storage);
    insert_padded_rows(&mut storage, 1000, 1200);
    assert!(storage.ctx.used_storage_size() as u64 >= 1100 * 1024);
    drop(storage);

    let mut small = PropertyGraphConfig::test();
    small.resources.max_memory_bytes = 1024 * 1024;
    small.resources.index_memory_bytes = 256 * 1024;
    small.cache_memory = 256 * 1024;
    small.freeze.delta_memory_threshold_bytes = 256 * 1024;
    small.resources.soft_relief_min_interval = Duration::ZERO;
    assert!(small.validate().is_ok());
    let storage = GraphStorage::open_with_config(work_dir.path().to_path_buf(), small)
        .expect("reopen under smaller budget");

    let pressured = storage.ctx.resource_snapshot();
    assert!(
        pressured.hard_limit_exceeded(),
        "reopened tables must exceed the smaller hard limit: total={} hard={}",
        pressured.total_current_bytes,
        pressured.budget.hard_limit_bytes,
    );

    let err = storage
        .ctx
        .check_write_admission_weighted(1_000_000)
        .expect_err("tables past hard must reject");
    assert_eq!(err.kind(), StorageErrorKind::CapacityExceeded);
    assert!(storage.ctx.resource_snapshot().hard_limit_rejections >= 1);
}
