//! Bulk-memory regression tests: staging spill, piecewise commit and
//! tight-budget COPY at small scale.
//!
//! These tests run the production COPY path (group window, staging,
//! commit pieces) against a tiny storage budget so spill and adaptive
//! chunking trigger on kilobytes instead of gigabytes. They guard the
//! machinery; the gigabyte-scale merge spike is a separate concern.

use crate::common::{assert_count_eq, TestDb};
use linkrs::core::Value;

fn write_csv(dir: &std::path::Path, name: &str, rows: &[String]) -> String {
    let path = dir.join(name);
    std::fs::write(&path, rows.join("\n")).expect("write csv");
    path.to_string_lossy().into_owned()
}

fn walkdir_size(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Wide vertex rows force the staging byte threshold at small scale:
/// 30K rows of ten 50-char properties overestimate past the 16MB spill
/// threshold of a 32MB budget, so the import must spill labels to disk
/// and replay them without losing or duplicating a row.
#[test]
fn vertex_wide_row_spill_recovers_exact_data() {
    let mut db = TestDb::new_with_memory_budget_mb(32);
    db.execute_query("CREATE SPACE IF NOT EXISTS bulk (vid_type=INT64)")
        .unwrap();
    db.execute_query("USE bulk").unwrap();
    let mut props = vec!["id: INT64".to_string()];
    for i in 0..10 {
        props.push(format!("c{i}: STRING"));
    }
    db.execute_query(&format!("CREATE TAG IF NOT EXISTS w({})", props.join(", ")))
        .unwrap();

    let csv_dir = tempfile::tempdir().expect("csv dir");
    let pad = "x".repeat(50);
    let rows: Vec<String> = (0..30_000)
        .map(|id| {
            let mut cells = vec![id.to_string()];
            cells.extend(std::iter::repeat(pad.clone()).take(10));
            cells.join(",")
        })
        .collect();
    let path = write_csv(csv_dir.path(), "wide.csv", &rows);
    db.execute_query(&format!(
        "COPY TAG w FROM '{path}' WITH (HEADER false, DELIMITER ',')"
    ))
    .expect("wide-row copy under tight budget");

    assert_count_eq(&mut db, "MATCH (n:w) RETURN COUNT(*)", 30_000, "wide rows");
    // Spot-check first, middle and last rows byte-exact.
    for id in [0, 15_000, 29_999] {
        let result = db
            .execute_query(&format!("MATCH (n:w) WHERE n.id = {id} RETURN n.c0"))
            .expect("point lookup");
        let rows = result.rows();
        assert_eq!(rows.len(), 1);
        match &rows[0][0] {
            Value::String(s) => assert_eq!(s.as_str(), pad),
            other => panic!("c0 must be a string, got {other:?}"),
        }
    }
}

/// Bulk import outgrows the budget and still succeeds: 1M narrow rows
/// commit more table bytes than the 32MB budget's hard limit, which used
/// to fail write admission once the database crossed the cap. Bulk
/// windows are admitted on the non-table categories (heap stays bounded
/// by chunk rotation, spill and commit pieces), so the import must land
/// whole and the directory must end up larger than the hard limit.
#[test]
fn bulk_import_outgrows_budget_succeeds() {
    let mut db = TestDb::new_with_memory_budget_mb(32);
    db.execute_query("CREATE SPACE IF NOT EXISTS bulk (vid_type=INT64)")
        .unwrap();
    db.execute_query("USE bulk").unwrap();
    db.execute_query("CREATE TAG IF NOT EXISTS n(id: INT64, code: STRING)")
        .unwrap();

    let csv_dir = tempfile::tempdir().expect("csv dir");
    let rows: Vec<String> = (0..1_000_000).map(|id| format!("{id},c{id:07}")).collect();
    let path = write_csv(csv_dir.path(), "narrow.csv", &rows);
    drop(rows);
    db.execute_query(&format!(
        "COPY TAG n FROM '{path}' WITH (HEADER false, DELIMITER ',')"
    ))
    .expect("narrow bulk copy outgrows budget");

    assert_count_eq(
        &mut db,
        "MATCH (n:n) RETURN COUNT(*)",
        1_000_000,
        "all rows",
    );
    let dir_size: u64 = walkdir_size(db.db_dir());
    let hard_limit = 32 * 1024 * 1024 * 95 / 100;
    assert!(
        dir_size > hard_limit,
        "database ({dir_size} bytes) must outgrow the hard limit ({hard_limit}) \
         to prove the admission exemption did the work"
    );
}

/// Edge bulk load under a tight budget: vertices first, then one edge
/// statement. Counts must match exactly and endpoints must resolve.
#[test]
fn edge_bulk_tight_budget_matches_count() {
    let mut db = TestDb::new_with_memory_budget_mb(64);
    db.execute_query("CREATE SPACE IF NOT EXISTS bulk (vid_type=INT64)")
        .unwrap();
    db.execute_query("USE bulk").unwrap();
    db.execute_query("CREATE TAG IF NOT EXISTS n(id: INT64)")
        .unwrap();
    db.execute_query("CREATE EDGE IF NOT EXISTS e() FROM n TO n")
        .unwrap();

    let csv_dir = tempfile::tempdir().expect("csv dir");
    let vrows: Vec<String> = (0..30_000).map(|id| id.to_string()).collect();
    let vpath = write_csv(csv_dir.path(), "v.csv", &vrows);
    db.execute_query(&format!(
        "COPY TAG n FROM '{vpath}' WITH (HEADER false, DELIMITER ',')"
    ))
    .expect("vertex copy");

    // One Hamiltonian chain: every endpoint exists, every key unique.
    // Parallel edges are rejected by the engine, so the data must not
    // contain any.
    let mut erows = Vec::new();
    for id in 0..30_000 {
        erows.push(format!("{},{}", id, (id + 1) % 30_000));
    }
    let epath = write_csv(csv_dir.path(), "e.csv", &erows);
    db.execute_query(&format!(
        "COPY EDGE e FROM '{epath}' WITH (HEADER false, DELIMITER ',')"
    ))
    .expect("edge copy under tight budget");

    assert_count_eq(
        &mut db,
        "MATCH ()-[e:e]->() RETURN COUNT(*)",
        30_000,
        "all edges",
    );
    assert_count_eq(
        &mut db,
        "MATCH (a:n)-[e:e]->(b:n) RETURN COUNT(*)",
        30_000,
        "typed endpoints",
    );
}
