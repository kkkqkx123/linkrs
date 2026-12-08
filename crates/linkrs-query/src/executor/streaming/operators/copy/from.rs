use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::RwLock;
use rayon::prelude::*;

use crate::executor::streaming::operators::spec::CopyTarget;
use crate::executor::streaming::runtime::ExecutionRuntime;
use crate::storage::{QueryStorage, StorageWriter};
use linkrs_core::error::QueryError;
use linkrs_core::types::storage_ids::VertexId;
use linkrs_core::vertex_edge_path::{Edge, Tag, Vertex};
use linkrs_core::Value;

use super::source::MergedCsvSource;

/// Default batch size when the statement does not specify one.
///
/// Sized to the storage engine's recommended per-commit edge chunk: bigger
/// batches amortize the per-batch setup (writer binding, partition staging)
/// while the vertex path still auto-splits past its scope limit and the edge
/// path commits one chunk atomically.
const DEFAULT_BATCH_SIZE: usize = 10_000;

/// Rows committed per group window before rotating to a fresh window.
///
/// A whole COPY statement used to share one window, so staging grew with
/// the file and an 8M-row statement blew the memory budget after 49
/// minutes. Rotating bounds in-flight staging to this many rows no matter
/// how large the file is. Committed chunks stay committed: a later chunk
/// failure rolls back only its own window. This bounds memory, not total
/// flush work; making flush incremental is separate work.
const DEFAULT_COMMIT_ROWS: u64 = 500_000;

/// Smallest chunk that still amortizes one group commit.
const MIN_COMMIT_ROWS: u64 = 10_000;

/// Commit-chunk rows from observed staging: one quarter of the hard
/// limit divided by the observed per-row bytes, clamped to
/// `[MIN_COMMIT_ROWS, DEFAULT_COMMIT_ROWS]`. Unknown staging or an
/// empty chunk keeps the fixed cap; the 64-byte floor keeps degenerate
/// averages from exploding the chunk.
pub(crate) fn adaptive_commit_threshold(
    staged_bytes: u64,
    chunk_rows: u64,
    hard_limit: u64,
) -> u64 {
    if chunk_rows == 0 {
        return DEFAULT_COMMIT_ROWS;
    }
    let avg_row = (staged_bytes / chunk_rows).max(64);
    (hard_limit / 4 / avg_row).clamp(MIN_COMMIT_ROWS, DEFAULT_COMMIT_ROWS)
}

/// Execute a COPY FROM statement and return the number of rows inserted.
#[allow(clippy::too_many_arguments)]
pub fn execute_copy_from(
    storage_lock: &Arc<RwLock<dyn QueryStorage>>,
    space_name: &str,
    target: &CopyTarget,
    file_paths: &[String],
    by_column: bool,
    header: bool,
    delimiter: u8,
    batch_size: usize,
    runtime: Option<Arc<ExecutionRuntime>>,
) -> Result<u64, QueryError> {
    if file_paths.is_empty() {
        return Err(QueryError::execution(
            "COPY FROM requires at least one file".to_string(),
        ));
    }
    let batch_sz = if batch_size == 0 {
        DEFAULT_BATCH_SIZE
    } else {
        batch_size
    };

    match target {
        CopyTarget::Vertex(tag) => {
            let schema_props = schema_property_names_vertex(storage_lock, space_name, tag, header)?;
            run_import(
                storage_lock,
                space_name,
                file_paths,
                by_column,
                header,
                delimiter,
                batch_sz,
                runtime,
                &ImportPlan::Vertices {
                    tag: tag.clone(),
                    schema_props,
                },
            )
        }
        CopyTarget::Edge(edge_type) => {
            let schema_props =
                schema_property_names_edge(storage_lock, space_name, edge_type, header)?;
            run_import(
                storage_lock,
                space_name,
                file_paths,
                by_column,
                header,
                delimiter,
                batch_sz,
                runtime,
                &ImportPlan::Edges {
                    edge_type: edge_type.clone(),
                    schema_props,
                },
            )
        }
    }
}

/// Property names to assign when the CSV has no header row: taken from the
/// tag / edge-type schema in declaration order.
fn schema_property_names_vertex(
    storage_lock: &Arc<RwLock<dyn QueryStorage>>,
    space_name: &str,
    tag: &str,
    header: bool,
) -> Result<Option<Vec<String>>, QueryError> {
    if header {
        return Ok(None);
    }
    let read = storage_lock.read();
    match read.get_tag(space_name, tag) {
        Ok(Some(info)) => Ok(Some(
            info.properties.iter().map(|p| p.name.clone()).collect(),
        )),
        Ok(None) => Err(QueryError::execution(format!("Tag '{tag}' not found"))),
        Err(e) => Err(QueryError::execution(e.to_string())),
    }
}

fn schema_property_names_edge(
    storage_lock: &Arc<RwLock<dyn QueryStorage>>,
    space_name: &str,
    edge_type: &str,
    header: bool,
) -> Result<Option<Vec<String>>, QueryError> {
    if header {
        return Ok(None);
    }
    let read = storage_lock.read();
    match read.get_edge_type(space_name, edge_type) {
        Ok(Some(info)) => Ok(Some(
            info.properties.iter().map(|p| p.name.clone()).collect(),
        )),
        Ok(None) => Err(QueryError::execution(format!(
            "Edge type '{edge_type}' not found"
        ))),
        Err(e) => Err(QueryError::execution(e.to_string())),
    }
}

/// Fully resolved import plan: how to turn each CSV record into an entity.
enum ImportPlan {
    Vertices {
        tag: String,
        /// Schema property names for the no-header case.
        schema_props: Option<Vec<String>>,
    },
    Edges {
        edge_type: String,
        schema_props: Option<Vec<String>>,
    },
}

#[allow(clippy::too_many_arguments)]
fn run_import(
    storage_lock: &Arc<RwLock<dyn QueryStorage>>,
    space_name: &str,
    file_paths: &[String],
    by_column: bool,
    header: bool,
    delimiter: u8,
    batch_size: usize,
    runtime: Option<Arc<ExecutionRuntime>>,
    plan: &ImportPlan,
) -> Result<u64, QueryError> {
    let mut merged = MergedCsvSource::open(file_paths, by_column, header, delimiter)?;

    // Resolve the column layout once: key column(s) plus (record index,
    // property name) pairs for every property column.
    let mapping = match plan {
        ImportPlan::Vertices { schema_props, .. } => build_column_mapping(
            merged.headers(),
            header,
            schema_props.as_deref(),
            KeyLayout::Vertex,
        )?,
        ImportPlan::Edges { schema_props, .. } => build_column_mapping(
            merged.headers(),
            header,
            schema_props.as_deref(),
            KeyLayout::Edge,
        )?,
    };

    // Batches share rotating auto-commit group windows: one write gate at
    // a time, and a commit point every DEFAULT_COMMIT_ROWS rows. A failure
    // rolls back only the open chunk; earlier chunks stay committed, so
    // staging stays bounded no matter how large the import is.
    // The group window and bound writers use interior locking, so a read
    // guard is sufficient for the whole import.
    let guard = storage_lock.read();
    let storage: &dyn QueryStorage = &*guard;
    let open_window = || -> Result<_, QueryError> {
        let window = storage.begin_auto_commit_group().map_err(|e| {
            QueryError::execution(format!("COPY FROM failed to open write window: {e}"))
        })?;
        let writer = storage.bind_auto_commit_writer(&window).map_err(|e| {
            QueryError::execution(format!("COPY FROM failed to bind writer: {e}"))
        })?;
        Ok((window, writer))
    };
    let (mut window, mut writer) = open_window()?;
    // Bulk-load session around the group window: threshold/time-based
    // checkpoints and flushes stay suspended for the import's duration
    // (the hard max-WAL-size valve stays active), and one final checkpoint
    // anchors the ingest after the group commit. Engines without a
    // persistence layer report no session and keep current behavior.
    let bulk_session = storage.begin_bulk_load_session().map_err(|e| {
        QueryError::execution(format!("COPY FROM failed to open bulk-load session: {e}"))
    })?;
    log::debug!(
        "COPY FROM '{}': bulk-load session engaged: {}",
        file_paths.join(", "),
        bulk_session
            .as_ref()
            .is_some_and(|session| session.active()),
    );

    // Phase timing for import diagnosis is gated by the debug log level
    // (or LINKRS_COPY_PHASES=1, which prints to stderr because the bench
    // binaries do not install a logger), so default runs stay
    // byte-identical on output and pay no clock reads.
    let phases_on = log::log_enabled!(log::Level::Debug);
    let phases_stderr = std::env::var("LINKRS_COPY_PHASES").is_ok();
    let phases_report = phases_on || phases_stderr;
    let result = (|| -> Result<(u64, u128, u128, u128), QueryError> {
        let mut total: u64 = 0;
        let mut chunk_rows: u64 = 0;
        let mut skipped = 0u64;
        let mut read_us: u128 = 0;
        let mut write_us: u128 = 0;
        let mut commit_us: u128 = 0;

        while !merged.is_eof() {
            if let Some(rt) = &runtime {
                rt.ensure_not_cancelled()
                    .map_err(|e| QueryError::execution(e.to_string()))?;
            }
            let read_start = phases_report.then(Instant::now);
            let records = merged.next_batch(batch_size, &mapping, &mut skipped)?;
            if let Some(start) = read_start {
                read_us += start.elapsed().as_micros();
            }
            if records.is_empty() {
                continue;
            }

            let write_start = phases_report.then(Instant::now);
            let inserted = match plan {
                ImportPlan::Vertices { tag, .. } => {
                    flush_vertices(&mut *writer, space_name, tag, &mapping, &records)?
                }
                ImportPlan::Edges { edge_type, .. } => {
                    flush_edges(&mut *writer, space_name, edge_type, &mapping, &records)?
                }
            };
            if let Some(start) = write_start {
                write_us += start.elapsed().as_micros();
            }
            total += inserted;
            chunk_rows += inserted;
            // Rotate the commit point so staging never holds more than
            // one chunk: without this, staging grows with the file and a
            // large single-file import exhausts the memory budget. The
            // chunk size is adaptive: one quarter of the hard limit
            // divided by the observed per-row bytes, so wide rows and a
            // growing database shrink chunks instead of dying on a fixed
            // threshold. The fixed constant stays as the upper cap.
            let commit_threshold = match storage.staging_memory_usage(&window) {
                Some((staged_bytes, hard_limit)) => {
                    adaptive_commit_threshold(staged_bytes, chunk_rows, hard_limit)
                }
                _ => DEFAULT_COMMIT_ROWS,
            };
            if chunk_rows >= commit_threshold {
                let commit_start = phases_report.then(Instant::now);
                storage
                    .finalize_auto_commit_group(
                        &window,
                        linkrs_core::types::DurabilityLevel::Sync,
                    )
                    .map_err(|e| {
                        QueryError::execution(format!("COPY FROM chunk commit failed: {e}"))
                    })?;
                if let Some(start) = commit_start {
                    commit_us += start.elapsed().as_micros();
                }
                let (next_window, next_writer) = open_window()?;
                window = next_window;
                writer = next_writer;
                chunk_rows = 0;
            }
        }

        if skipped > 0 {
            log::warn!(
                "COPY FROM '{}': skipped {skipped} malformed record(s) \
                 (wrong field count)",
                file_paths.join(", ")
            );
        }
        Ok((total, read_us, write_us, commit_us))
    })();

    match result {
        Ok((total, read_us, write_us, mut commit_us)) => {
            let commit_start = phases_report.then(Instant::now);
            storage
                .finalize_auto_commit_group(&window, linkrs_core::types::DurabilityLevel::Sync)
                .map_err(|e| QueryError::execution(format!("COPY FROM commit failed: {e}")))?;
            if let Some(start) = commit_start {
                commit_us += start.elapsed().as_micros();
            }
            let checkpoint_start = phases_report.then(Instant::now);
            if let Some(session) = bulk_session {
                session.finish().map_err(|e| {
                    QueryError::execution(format!("COPY FROM final checkpoint failed: {e}"))
                })?;
            }
            if phases_report {
                let line = format!(
                    "COPY phases '{}': read={:.1}ms write={:.1}ms commit={:.1}ms checkpoint={:.1}ms rows={total}",
                    file_paths.join(", "),
                    read_us as f64 / 1000.0,
                    write_us as f64 / 1000.0,
                    commit_us as f64 / 1000.0,
                    checkpoint_start.map(|s| s.elapsed().as_micros()).unwrap_or(0) as f64
                        / 1000.0,
                );
                log::debug!("{line}");
                if phases_stderr {
                    eprintln!("{line}");
                }
            }
            Ok(total)
        }
        Err(error) => {
            // Only the open chunk rolls back; earlier chunks already
            // committed stay in the database.
            if let Err(rollback_error) = storage.rollback_auto_commit_group(&window) {
                log::error!("COPY FROM rollback failed: {rollback_error}");
            }
            // Dropping the session without finishing lifts the suspension
            // without a final checkpoint; staged data stays recoverable
            // through WAL replay.
            drop(bulk_session);
            Err(error)
        }
    }
}

/// Which key column(s) the record carries before its property columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyLayout {
    /// `vid` plus property columns.
    Vertex,
    /// `src` + `dst` plus property columns.
    Edge,
}

fn flush_vertices(
    writer: &mut dyn StorageWriter,
    space_name: &str,
    tag: &str,
    mapping: &ColumnMapping,
    records: &[Vec<String>],
) -> Result<u64, QueryError> {
    let vertices: Vec<Vertex> = records
        .par_iter()
        .map(|rec| {
            let vid_str = rec[mapping.vid_index].trim();
            let vid = parse_vid_cached(vid_str)?;
            let props = collect_properties(mapping, rec);
            Ok(Vertex::new(vid, Tag::new(tag.to_string(), props)))
        })
        .collect::<Result<Vec<_>, QueryError>>()?;
    let count = vertices.len() as u64;
    StorageWriter::batch_insert_vertices(writer, space_name, vertices)
        .map_err(|e| QueryError::execution(e.to_string()))?;
    Ok(count)
}

fn flush_edges(
    writer: &mut dyn StorageWriter,
    space_name: &str,
    edge_type: &str,
    mapping: &ColumnMapping,
    records: &[Vec<String>],
) -> Result<u64, QueryError> {
    // TEMP-DIAG: flush sub-phase timing; remove after the slope is fixed.
    let fdiag = std::env::var("LINKRS_COPY_PHASES").is_ok();
    let ft0 = fdiag.then(std::time::Instant::now);
    let edges: Vec<Edge> = records
        .par_iter()
        .map(|rec| {
            let src = parse_vid_cached(rec[mapping.src_index].trim())?;
            let dst = parse_vid_cached(rec[mapping.dst_index].trim())?;
            let props = collect_properties(mapping, rec);
            Ok(Edge {
                src,
                dst,
                edge_type: edge_type.to_string(),
                ranking: 0,
                props,
            })
        })
        .collect::<Result<Vec<_>, QueryError>>()?;
    if fdiag {
        eprintln!(
            "FLUSH-DIAG parse_collect={}us rows={}",
            ft0.map(|t| t.elapsed().as_micros()).unwrap_or(0),
            edges.len(),
        );
    }
    let count = edges.len() as u64;
    StorageWriter::batch_insert_edges(writer, space_name, edges)
        .map_err(|e| QueryError::execution(e.to_string()))?;
    Ok(count)
}

fn collect_properties(mapping: &ColumnMapping, rec: &[String]) -> HashMap<Arc<str>, Value> {
    let mut props = HashMap::with_capacity(mapping.property_indices.len());
    for &(idx, ref name) in &mapping.property_indices {
        props.insert(name.as_str().into(), parse_copy_value(rec[idx].trim()));
    }
    props
}

// Thread-local memoization of endpoint string parsing. Parsing is a pure
// function of the cell text, so cached values never go stale; the bound
// keeps long-lived import processes from accumulating distinct ids without
// limit. Thread-local rather than shared so the parallel record build below
// pays no locking.
thread_local! {
    static VID_PARSE_CACHE: RefCell<HashMap<String, VertexId>> =
        RefCell::new(HashMap::new());
}

fn parse_vid_cached(s: &str) -> Result<VertexId, QueryError> {
    VID_PARSE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 65_536 {
            cache.clear();
        }
        if let Some(vid) = cache.get(s) {
            return Ok(*vid);
        }
        let vid = parse_vid(s)?;
        cache.insert(s.to_string(), vid);
        Ok(vid)
    })
}

/// Parse a vertex id from a COPY cell. Numeric cells map to the integer id
/// domain; anything else becomes a string id. Empty cells are an error.
fn parse_vid(s: &str) -> Result<VertexId, QueryError> {
    if s.is_empty() {
        return Err(QueryError::execution(
            "COPY FROM: empty vertex id cell".to_string(),
        ));
    }
    if let Ok(i) = s.parse::<i64>() {
        VertexId::try_from_int64(i).map_err(|e| QueryError::execution(e.to_string()))
    } else {
        VertexId::try_from_string(s).map_err(|e| QueryError::execution(e.to_string()))
    }
}

// ---------------------------------------------------------------------------
// CSV source and column mapping
// ---------------------------------------------------------------------------

/// Column layout resolved once per import: where the key column(s) live and
/// which record indices map to which property names.
#[derive(Debug, Clone)]
pub(crate) struct ColumnMapping {
    /// Record index of the vertex id (vertex imports).
    vid_index: usize,
    /// Record index of the source vertex id (edge imports).
    src_index: usize,
    /// Record index of the destination vertex id (edge imports).
    dst_index: usize,
    /// `(record index, property name)` for every property column, in order.
    /// This is the full interpretation: every schema property (including
    /// `id`) consumes its own column, mirroring the header branch.
    property_indices: Vec<(usize, String)>,
    /// Field count a well-formed full-form record must have.
    pub(crate) expected_width: usize,
    /// Compact NO HEADER vertex layout, present only when the schema
    /// declares `id`: the `id` column may be omitted (it aliases the key).
    /// Compact records are expanded to the full width at ingestion by
    /// duplicating the key cell into the `id` position, so downstream only
    /// ever sees the full interpretation and both spellings store the
    /// same vertex shape.
    compact_alias: Option<CompactAlias>,
}

/// Compact NO HEADER vertex spelling: field count and `id` position.
#[derive(Debug, Clone)]
pub(crate) struct CompactAlias {
    expected_width: usize,
    id_pos: usize,
}

impl ColumnMapping {
    /// Normalize a record to the full interpretation: compact records gain
    /// the key cell duplicated at the `id` position; full records pass
    /// through untouched. Returns `None` for widths no spelling accepts.
    pub(crate) fn normalize_record(&self, record: Vec<String>) -> Option<Vec<String>> {
        if record.len() == self.expected_width {
            return Some(record);
        }
        let alias = self.compact_alias.as_ref()?;
        if record.len() != alias.expected_width {
            return None;
        }
        let vid_cell = record.get(self.vid_index)?.clone();
        let mut full = Vec::with_capacity(self.expected_width);
        let mut src = record.into_iter();
        for pos in 0..self.expected_width {
            if pos == alias.id_pos {
                full.push(vid_cell.clone());
            } else if let Some(cell) = src.next() {
                full.push(cell);
            } else {
                return None;
            }
        }
        Some(full)
    }
}

/// Resolve the column mapping for one import.
///
/// Header imports locate keys by name (`vid`/`id`/`_id`/`vertex_id`,
/// `src`/`_src`/`source`, `dst`/`_dst`/`destination`/`dest`) and treat every
/// remaining column as a property named after its header. Positional imports
/// (no header) use the first column(s) as keys and assign schema property
/// names in declaration order.
fn build_column_mapping(
    headers: &[String],
    has_header: bool,
    schema_props: Option<&[String]>,
    layout: KeyLayout,
) -> Result<ColumnMapping, QueryError> {
    if !has_header {
        // Positional layout: key column(s) first, then every property in
        // schema order (the full interpretation, mirroring the header
        // branch). Vertex imports whose schema declares `id` additionally
        // accept the compact spelling that omits the `id` column; those
        // records are expanded at ingestion (key duplicated into `id`), so
        // both spellings store the same vertex shape.
        let schema_props = schema_props.ok_or_else(|| {
            QueryError::execution(
                "COPY FROM without HEADER requires the target tag / edge type to \
                 declare properties"
                    .to_string(),
            )
        })?;
        let key_count = match layout {
            KeyLayout::Vertex => 1usize,
            KeyLayout::Edge => 2,
        };
        let mut property_indices: Vec<(usize, String)> =
            Vec::with_capacity(schema_props.len());
        let mut next_index = key_count;
        let mut id_pos = None;
        for name in schema_props {
            if layout == KeyLayout::Vertex && name.eq_ignore_ascii_case("id") {
                id_pos = Some(next_index);
            }
            property_indices.push((next_index, name.clone()));
            next_index += 1;
        }
        let compact_alias = match (layout, id_pos) {
            (KeyLayout::Vertex, Some(pos)) => Some(CompactAlias {
                expected_width: next_index - 1,
                id_pos: pos,
            }),
            _ => None,
        };
        return Ok(ColumnMapping {
            vid_index: 0,
            src_index: 0,
            dst_index: 1,
            property_indices,
            expected_width: next_index,
            compact_alias,
        });
    }

    match layout {
        KeyLayout::Vertex => {
            let vid_index = linkrs_core::column_names::find_alias_index(
                headers,
                &["vid", "id", "_id", "vertex_id"],
            )
            .ok_or_else(|| {
                QueryError::execution(
                    "COPY FROM: header row has no vertex id column \
                         (expected one of: vid, id, _id, vertex_id)"
                        .to_string(),
                )
            })?;
            let property_indices = excluded_pairs(headers, &[vid_index]);
            Ok(ColumnMapping {
                vid_index,
                src_index: vid_index,
                dst_index: vid_index,
                property_indices,
                expected_width: headers.len(),
                compact_alias: None,
            })
        }
        KeyLayout::Edge => {
            let src_hit =
                linkrs_core::column_names::find_alias_index(headers, &["src", "_src", "source"]);
            let dst_hit = linkrs_core::column_names::find_alias_index(
                headers,
                &["dst", "_dst", "destination", "dest"],
            );
            let (src_index, dst_index) = match (src_hit, dst_hit) {
                (Some(s), Some(d)) => {
                    if s == d {
                        return Err(QueryError::execution(
                            "COPY FROM: src and dst resolve to the same column".to_string(),
                        ));
                    }
                    (s, d)
                }
                // Neither named: fall back to the conventional leading pair.
                (None, None) => (0, 1),
                // Exactly one named: refusing to guess prevents silently
                // binding an endpoint to an unrelated property column.
                (Some(_), None) => {
                    return Err(QueryError::execution(
                        "COPY FROM: header row names a source column but no destination \
                         column (expected one of: dst, _dst, destination, dest)"
                            .to_string(),
                    ))
                }
                (None, Some(_)) => {
                    return Err(QueryError::execution(
                        "COPY FROM: header row names a destination column but no source \
                         column (expected one of: src, _src, source)"
                            .to_string(),
                    ))
                }
            };
            let property_indices = excluded_pairs(headers, &[src_index, dst_index]);
            Ok(ColumnMapping {
                vid_index: src_index,
                src_index,
                dst_index,
                property_indices,
                expected_width: headers.len(),
                compact_alias: None,
            })
        }
    }
}

/// `(index, name)` pairs for every column except the excluded key columns.
fn excluded_pairs(headers: &[String], exclude: &[usize]) -> Vec<(usize, String)> {
    headers
        .iter()
        .enumerate()
        .filter(|(i, _)| !exclude.contains(i))
        .map(|(i, h)| (i, h.clone()))
        .collect()
}

/// Buffered CSV record source with batch reads.

/// Parse a raw CSV cell into a typed value.
///
/// Inference order: empty → NULL, boolean literals, integers, floats, then
/// string. The storage layer normalizes values against the tag / edge-type
/// schema on insert.
fn parse_copy_value(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null(linkrs_core::value::NullType::Null);
    }
    if s.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if s.eq_ignore_ascii_case("null") {
        return Value::Null(linkrs_core::value::NullType::Null);
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::BigInt(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        return Value::Double(f);
    }
    Value::string(s)
}

// ── COPY TO: CSV export ──────────────────────────────────────────────────────

/// Execute a COPY TO statement and return the number of rows exported.
///
/// Vertices are written as `vid` followed by the tag's schema property
/// columns; edges as `src`, `dst` followed by the edge-type property columns.
/// NULL values become empty cells.

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn vertex_header_mapping_locates_vid_and_properties() {
        let h = headers(&["name", "vid", "age"]);
        let m = build_column_mapping(&h, true, None, KeyLayout::Vertex).expect("mapping");
        assert_eq!(m.vid_index, 1);
        assert_eq!(
            m.property_indices,
            vec![(0, "name".to_string()), (2, "age".to_string())]
        );
        assert_eq!(m.expected_width, 3);
    }

    #[test]
    fn vertex_header_without_id_column_errors() {
        let h = headers(&["name", "age"]);
        assert!(build_column_mapping(&h, true, None, KeyLayout::Vertex).is_err());
    }

    #[test]
    fn edge_header_named_endpoints() {
        let h = headers(&["since", "dst", "src"]);
        let m = build_column_mapping(&h, true, None, KeyLayout::Edge).expect("mapping");
        assert_eq!(m.src_index, 2);
        assert_eq!(m.dst_index, 1);
        assert_eq!(m.property_indices, vec![(0, "since".to_string())]);
    }

    #[test]
    fn edge_header_only_src_named_errors() {
        let h = headers(&["src", "since"]);
        assert!(build_column_mapping(&h, true, None, KeyLayout::Edge).is_err());
    }

    #[test]
    fn edge_header_no_named_endpoints_falls_back_positional() {
        let h = headers(&["a", "b", "since"]);
        let m = build_column_mapping(&h, true, None, KeyLayout::Edge).expect("mapping");
        assert_eq!(m.src_index, 0);
        assert_eq!(m.dst_index, 1);
        assert_eq!(m.property_indices, vec![(2, "since".to_string())]);
    }

    #[test]
    fn positional_layout_uses_schema_order() {
        let schema = vec!["name".to_string(), "age".to_string()];
        let m =
            build_column_mapping(&[], false, Some(&schema), KeyLayout::Vertex).expect("mapping");
        assert_eq!(m.vid_index, 0);
        assert_eq!(
            m.property_indices,
            vec![(1, "name".to_string()), (2, "age".to_string())]
        );
        assert_eq!(m.expected_width, 3);
    }

    #[test]
    fn positional_layout_key_only_schema_consumes_no_extra_column() {
        let schema = vec!["id".to_string()];
        let m =
            build_column_mapping(&[], false, Some(&schema), KeyLayout::Vertex).expect("mapping");
        assert_eq!(m.vid_index, 0);
        assert_eq!(
            m.property_indices,
            vec![(1, "id".to_string())]
        );
        assert_eq!(m.expected_width, 2);
        let alias = m.compact_alias.expect("key-only schema keeps compact form");
        assert_eq!(alias.expected_width, 1);
        assert_eq!(alias.id_pos, 1);
    }

    #[test]
    fn positional_layout_with_id_accepts_both_spellings() {
        let schema = vec!["id".to_string(), "name".to_string(), "age".to_string()];
        let m =
            build_column_mapping(&[], false, Some(&schema), KeyLayout::Vertex).expect("mapping");
        assert_eq!(m.expected_width, 4);
        // Full spelling passes through untouched.
        let full = vec!["10", "10", "Frank", "40"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(m.normalize_record(full.clone()), Some(full));
        // Compact spelling gains the key duplicated at the `id` position.
        let compact = vec!["10", "Frank", "40"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            m.normalize_record(compact),
            Some(
                vec!["10", "10", "Frank", "40"]
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            )
        );
        // Any other width is rejected.
        let bad = vec!["10", "Frank"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(m.normalize_record(bad), None);
    }

    #[test]
    fn positional_layout_without_id_has_no_compact_form() {
        let schema = vec!["name".to_string(), "age".to_string()];
        let m =
            build_column_mapping(&[], false, Some(&schema), KeyLayout::Vertex).expect("mapping");
        assert_eq!(m.expected_width, 3);
        assert!(m.compact_alias.is_none());
    }

    #[test]
    fn parse_value_inference() {
        assert_eq!(
            parse_copy_value(""),
            Value::Null(linkrs_core::value::NullType::Null)
        );
        assert_eq!(parse_copy_value("true"), Value::Bool(true));
        assert_eq!(parse_copy_value("42"), Value::BigInt(42));
        assert_eq!(parse_copy_value("4.5"), Value::Double(4.5));
        assert_eq!(parse_copy_value("hello"), Value::string("hello"));
    }

    #[test]
    fn adaptive_threshold_clamps_and_scales() {
        // Empty chunk keeps the fixed cap.
        assert_eq!(adaptive_commit_threshold(0, 0, 1 << 30), DEFAULT_COMMIT_ROWS);
        // 1KB rows under a 1GB hard limit: quarter/1KB = 262144 rows.
        assert_eq!(
            adaptive_commit_threshold(500_000 * 1024, 500_000, 1 << 30),
            262_144
        );
        // Tiny rows clamp to the fixed cap, never above it.
        assert_eq!(
            adaptive_commit_threshold(500_000 * 8, 500_000, 1 << 40),
            DEFAULT_COMMIT_ROWS
        );
        // Huge rows clamp to the floor, never below it.
        assert_eq!(
            adaptive_commit_threshold(500_000 * (1 << 30), 500_000, 1 << 30),
            MIN_COMMIT_ROWS
        );
    }
}
