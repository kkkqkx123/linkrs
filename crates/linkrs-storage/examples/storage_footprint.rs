//! Storage footprint probe: measures on-disk size at each lifecycle stage.
//! Run: cargo run --release --example storage_footprint -p linkrs-storage
//! Environment: LINKRS_FP_DIR (default: temp_dir/linkrs-footprint),
//! LINKRS_V (vertex count, default 1000), LINKRS_EPV (edges per vertex, default 20).
//! The report prints per-file bytes and per-area subtotals so the cost of an
//! empty database versus a loaded one can be compared directly.

use linkrs_core::types::{EdgeTypeInfo, PropertyDef, SpaceInfo, TagInfo, VertexId};
use linkrs_core::vertex_edge_path::Tag;
use linkrs_core::{DataType, Edge, Value, Vertex};
use linkrs_storage::{GraphStorage, PersistenceConfig, StorageAdmin, StoragePersistenceOps, StorageSchemaOps, StorageWriter};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn work_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("LINKRS_FP_DIR") {
        return PathBuf::from(dir);
    }
    std::env::temp_dir().join("linkrs-footprint")
}

fn collect_files(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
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
                out.push((path, meta.len()));
            }
        }
    }
    out
}

fn area_of(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_else(|| "<root>".to_string()),
        Err(_) => "<outside>".to_string(),
    }
}

fn report(stage: &str, root: &Path) -> u64 {
    let mut files = collect_files(root);
    files.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    let total: u64 = files.iter().map(|(_, bytes)| bytes).sum();
    let mut areas: HashMap<String, (usize, u64)> = HashMap::new();
    for (path, bytes) in &files {
        let area = area_of(root, path);
        let slot = areas.entry(area).or_insert((0, 0));
        slot.0 += 1;
        slot.1 += bytes;
    }
    let mut areas: Vec<(String, usize, u64)> =
        areas.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
    areas.sort_by_key(|(_, _, bytes)| std::cmp::Reverse(*bytes));
    let delta_dirs = files
        .iter()
        .filter(|(p, _)| {
            p.components().any(|c| c.as_os_str() == "columns_pages")
        })
        .count();

    println!("=== {stage} ===");
    println!("root: {}", root.display());
    println!("files: {}  total_bytes: {total}", files.len());
    for (area, count, bytes) in &areas {
        println!("  area={area:<12} files={count:<6} bytes={bytes}");
    }
    println!("  columns_pages files: {delta_dirs}");
    for (path, bytes) in files.iter().take(15) {
        let rel = path.strip_prefix(root).unwrap_or(path);
        println!("  {bytes:>10}  {}", rel.display());
    }
    total
}

fn schema_mtime(root: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(root.join("schema").join("schema.json"))
        .and_then(|m| m.modified())
        .ok()
}

fn main() {
    let root = work_dir();
    if root.exists() {
        std::fs::remove_dir_all(&root).expect("clear previous probe directory");
    }
    let vertex_count = env_usize("LINKRS_V", 1000);
    let edges_per_vertex = env_usize("LINKRS_EPV", 20);

    let mut persist_config = PersistenceConfig::for_work_dir(&root);
    persist_config.async_checkpoint_enabled = false;
    let mut storage =
        GraphStorage::open_with_persistence_config(root.clone(), persist_config)
            .expect("open storage");
    let empty_open = report("empty open, before save", &root);

    let mut space = SpaceInfo::new("bench".into()).with_vid_type(DataType::BigInt);
    storage.create_space(&mut space).expect("space");
    storage
        .create_tag(
            "bench",
            &TagInfo::new("Node".to_string()).with_properties(vec![PropertyDef::new(
                "value".to_string(),
                DataType::BigInt,
            )]),
        )
        .expect("tag");
    storage
        .create_edge_type(
            "bench",
            &EdgeTypeInfo::new("Link".to_string())
                .with_src_tag("Node".to_string())
                .with_dst_tag("Node".to_string()),
        )
        .expect("edge type");
    storage.save_to_disk().expect("save schema");
    let schema_saved = report("schema created, after save", &root);

    let before = schema_mtime(&root);
    storage.save_to_disk().expect("repeat save");
    let after = schema_mtime(&root);
    println!(
        "metadata rewrite skipped on unchanged save: {}",
        before.is_some() && before == after
    );

    // Bulk-load session suspends threshold/time checkpoint triggers so the
    // insert window cannot start a background checkpoint storm; explicit
    // save and checkpoint calls below still run.
    let bulk_session = storage.begin_bulk_load().expect("bulk session");
    for id in 0..vertex_count as i64 {
        storage
            .insert_vertex(
                "bench",
                Vertex::new(
                    VertexId::try_from_int64(id).expect("vid"),
                    Tag::new(
                        "Node".to_string(),
                        [("value".into(), Value::BigInt(id))].into_iter().collect(),
                    ),
                ),
            )
            .expect("vertex");
    }
    let max_edges = edges_per_vertex.min(vertex_count.saturating_sub(1));
    let mut edge_count = 0usize;
    for src in 0..vertex_count as i64 {
        for k in 1..=max_edges as i64 {
            let dst = (src + k) % vertex_count as i64;
            storage
                .insert_edge(
                    "bench",
                    Edge {
                        src: VertexId::try_from_int64(src).expect("v"),
                        dst: VertexId::try_from_int64(dst).expect("v"),
                        edge_type: "Link".to_string(),
                        ranking: 0,
                        props: HashMap::new(),
                    },
                )
                .expect("edge");
            edge_count += 1;
        }
    }
    bulk_session.finish().expect("bulk finish");
    storage.save_to_disk().expect("save data");
    let with_data = report("with data, after save", &root);

    storage.create_checkpoint().expect("checkpoint");
    let checkpointed = report("with data, after checkpoint", &root);

    println!("=== summary ===");
    println!("vertices={vertex_count} edges={edge_count}");
    println!("empty_open_bytes={empty_open}");
    println!("schema_saved_bytes={schema_saved}");
    println!("with_data_bytes={with_data}");
    println!("checkpointed_bytes={checkpointed}");
}
