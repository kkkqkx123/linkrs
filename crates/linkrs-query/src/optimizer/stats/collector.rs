//! Statistics collection module
//!
//! Collects tag/edge statistics for a space from the storage layer and
//! writes them into the [`StatisticsManager`] with composite
//! `(schema_version, data_epoch)` provenance.
//!
//! When the storage engine exposes a [`ColumnStatsReader`] snapshot for a
//! property, the min/max envelope from the snapshot replaces the sampled
//! envelope (fixing head-bias in the sample window).  NDV is still derived
//! from sampling because the zone-map path does not track exact distinct
//! counts cheaply.
//!
//! Sampling uses a rotating offset window seeded by `data_epoch` so that
//! successive collection passes cover different regions of the table without
//! requiring a global random source.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use parking_lot::RwLock;

use crate::storage::{QueryStorage, ScanOptions};
use linkrs_core::types::EdgeDirection;
use linkrs_core::vertex_edge_path::Vertex;

use super::{
    EdgeEndpointCensus, EdgeTypeStatistics, PropertyStatistics, StatisticsManager, TagStatistics,
};

/// Result of a collection pass for one space.
#[derive(Debug, Clone, Default)]
pub struct CollectedSummary {
    /// Number of tags with statistics collected.
    pub tags: usize,
    /// Number of edge types with statistics collected.
    pub edge_types: usize,
    /// Number of properties with distinct-value statistics collected.
    pub properties: usize,
    /// Whether the result was served from the cached (version-matched) data.
    pub cached: bool,
    /// Wall time spent in this collection call in microseconds. Zero means
    /// no collection ran for this query (fresh stamp, lock-contention skip
    /// or cache hit before the freshness gate).
    pub elapsed_us: u64,
}

impl CollectedSummary {
    fn collected_with_props(tags: usize, edge_types: usize, properties: usize) -> Self {
        Self {
            tags,
            edge_types,
            properties,
            cached: false,
            elapsed_us: 0,
        }
    }

    fn cached() -> Self {
        Self::default().with_cached()
    }

    fn with_cached(mut self) -> Self {
        self.cached = true;
        self
    }
}

/// Collects statistical information from storage into the [`StatisticsManager`].
///
/// Scope: exact vertex/edge counts, sampled average degrees, per-property
/// NDV plus min/max envelopes.  When the storage engine provides a
/// [`ColumnStatsReader`] snapshot the envelope is taken from the snapshot
/// (exact, unbiased); otherwise the sampled envelope is used as a fallback.
pub struct StatisticsCollector;

/// Sampled edge-degree distribution with skew descriptors.
struct EdgeDegreeSample {
    avg_out: f64,
    avg_in: f64,
    max_out: u64,
    max_in: u64,
    distinct_out: u64,
    out_std: f64,
    in_std: f64,
    gini: f64,
    gini_in: f64,
    hot_vertices: Vec<super::edge::HotVertexInfo>,
}

impl StatisticsCollector {
    /// Deterministic rotation seed derived from `data_epoch` and a string key
    /// (tag/edge type name).  The seed is used to offset the sample window so
    /// that consecutive collection passes cover different rows.
    fn rotation_seed(data_epoch: u64, key: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        data_epoch.hash(&mut hasher);
        key.hash(&mut hasher);
        hasher.finish()
    }

    /// Upper bound on sampled cells (rows times columns) per tag or edge
    /// type. Wide tables sample fewer rows so collection cost stays flat
    /// in width; narrow tables keep the full row window. The floor keeps
    /// tiny but non-empty windows for very wide schemas.
    const MAX_SAMPLE_CELLS: usize = 100_000;
    const MIN_SAMPLE_ROWS: usize = 100;

    /// Cap the row window by column count so wide tables do not pay a
    /// width-proportional sampling tax. Narrow tables are unaffected.
    fn capped_sample_limit(sample_limit: usize, num_columns: usize) -> usize {
        if num_columns == 0 {
            return sample_limit;
        }
        Self::MIN_SAMPLE_ROWS.max(
            sample_limit.min(Self::MAX_SAMPLE_CELLS / num_columns.max(1)),
        )
    }

    /// Deterministic offset into a total of `n` rows, given `sample_size`
    /// and a rotation seed.
    fn rotating_offset(n: usize, sample_size: usize, seed: u64) -> usize {
        if n <= sample_size {
            return 0;
        }
        let span = n - sample_size;
        (seed as usize) % (span + 1)
    }

    /// Collect (or serve cached) statistics for one space and write them to
    /// the manager.
    ///
    /// `table_allowlist` scopes degree sampling, sketches, the endpoint
    /// census and property sampling to the query's referenced tables
    /// (`None` samples everything).
    /// Counts and snapshots always refresh for every table; unreferenced
    /// tables keep their previously sampled values instead of zeros so a
    /// pruned pass never clobbers shared state. Unknown shapes pass `None`.
    ///
    /// Cache hits require **both** `schema_version` (DDL generation) and
    /// `data_epoch` (MVCC write timestamp) to match the values recorded from
    /// the previous collection, so any committed write or DDL change triggers
    /// a refresh.
    #[allow(clippy::type_complexity)]
    pub fn collect_space(
        manager: &StatisticsManager,
        storage: &Arc<RwLock<dyn QueryStorage>>,
        space: &str,
        schema_version: u64,
        data_epoch: u64,
        sample_limit: usize,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<CollectedSummary, String> {
        let version_known = schema_version != 0 && data_epoch != 0;
        if version_known && manager.space_stamp(space) == Some((schema_version, data_epoch)) {
            return Ok(CollectedSummary::cached());
        }

        let storage = storage.read();

        // Env-gated phase timing for statistics-collection attribution.
        let sdiag = std::env::var("LINKRS_STATS_PHASES").is_ok();
        let t_tags = sdiag.then(std::time::Instant::now);
        let tags = Self::collect_tags(
            manager,
            &*storage,
            space,
            schema_version,
            data_epoch,
            sample_limit,
            table_allowlist,
        )?;
        let s_tags = t_tags.map(|t| t.elapsed().as_micros()).unwrap_or(0);
        let t_edges = sdiag.then(std::time::Instant::now);
        let edge_types = Self::collect_edge_types(
            manager,
            &*storage,
            space,
            schema_version,
            data_epoch,
            sample_limit,
            table_allowlist,
        )?;
        let s_edges = t_edges.map(|t| t.elapsed().as_micros()).unwrap_or(0);
        let t_props = sdiag.then(std::time::Instant::now);
        let properties = Self::collect_property_stats(
            manager,
            &*storage,
            space,
            data_epoch,
            sample_limit,
            property_allowlist,
            table_allowlist,
        )?;
        let s_props = t_props.map(|t| t.elapsed().as_micros()).unwrap_or(0);
        if sdiag {
            eprintln!(
                "STATS-DIAG tags={}us edges={}us props={}us",
                s_tags, s_edges, s_props
            );
        }

        manager.set_space_stamp(space, schema_version, data_epoch);
        // Counts are a subset of every collection, so a full collection
        // also satisfies the counts-only stamp.
        manager.set_counts_stamp(space, schema_version, data_epoch);
        // set_space_stamp drops unknown (zero) versions internally so a
        // zero-version space is always re-collected on the next call.
        Ok(CollectedSummary::collected_with_props(
            tags, edge_types, properties,
        ))
    }

    /// Counts-only collection for count-shaped plans over wide tables.
    ///
    /// Collects per-tag/per-edge counts, table snapshots and per-tag degree
    /// means for edge-touched tags, skipping the property phase (NDV,
    /// histograms, combinations), degree sketches and the endpoint census.
    /// The property phase dominates wide-table collection cost while count
    /// plans make no NDV-, degree- or census-driven optimization choice, so
    /// this keeps first-run planning cheap without changing plan quality.
    /// Sets only the counts stamp; detailed plans still run a full pass.
    ///
    /// `table_allowlist` scopes the per-tag degree means to the query's
    /// referenced tags (`None` samples everything). Counts always refresh;
    /// unreferenced tags keep their previously sampled means.
    pub fn collect_counts_only(
        manager: &StatisticsManager,
        storage: &Arc<RwLock<dyn QueryStorage>>,
        space: &str,
        schema_version: u64,
        data_epoch: u64,
        sample_limit: usize,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<CollectedSummary, String> {
        let version_known = schema_version != 0 && data_epoch != 0;
        if version_known && manager.counts_stamp(space) == Some((schema_version, data_epoch)) {
            return Ok(CollectedSummary::cached());
        }

        let storage = storage.read();
        // Env-gated timing for counts-only collection attribution.
        let cdiag = std::env::var("LINKRS_STATS_PHASES").is_ok();
        let t_counts = cdiag.then(std::time::Instant::now);
        let tag_infos = storage
            .list_tags(space)
            .map_err(|e| format!("Failed to list tags for space '{}': {}", space, e))?;
        for tag_info in &tag_infos {
            manager.register_tag_id(space, tag_info.tag_id as i32, tag_info.tag_name.clone());
        }
        let incident_tags = Self::incident_tags(&*storage, space);
        let tag_has_edges = |tag_name: &str| -> bool {
            incident_tags
                .as_ref()
                .is_none_or(|incident| incident.contains(tag_name))
        };
        let mut tags = 0usize;
        for tag_info in &tag_infos {
            let vertex_count = storage
                .count_vertices_by_tag(space, &tag_info.tag_name)
                .map_err(|e| {
                    format!(
                        "Failed to count vertices for tag '{}': {}",
                        tag_info.tag_name, e
                    )
                })?;
            let tag_sample_limit =
                Self::capped_sample_limit(sample_limit, tag_info.properties.len());
            let wanted = table_allowlist
                .as_ref()
                .is_none_or(|allow| allow.contains(&tag_info.tag_name));
            let (avg_out_degree, avg_in_degree) =
                if wanted && tag_has_edges(&tag_info.tag_name) {
                Self::sample_tag_degrees(
                    &*storage,
                    space,
                    &tag_info.tag_name,
                    tag_sample_limit,
                    Self::vertex_tag_offset(
                        vertex_count as usize,
                        tag_sample_limit,
                        data_epoch,
                        &tag_info.tag_name,
                    ),
                )?
            } else if let Some(existing) = manager.get_tag_stats(space, &tag_info.tag_name) {
                (existing.avg_out_degree, existing.avg_in_degree)
            } else {
                (0.0, 0.0)
            };
            let mut stats = TagStatistics::new(tag_info.tag_name.clone());
            stats.vertex_count = vertex_count;
            stats.avg_out_degree = avg_out_degree;
            stats.avg_in_degree = avg_in_degree;
            stats.apply_table_snapshot(
                storage
                    .vertex_table_stats(space, &tag_info.tag_name)
                    .as_deref(),
            );
            manager.update_tag_stats(space, stats.with_version(space.to_string(), schema_version));
            tags += 1;
        }
        let edge_type_infos = storage
            .list_edge_types(space)
            .map_err(|e| format!("Failed to list edge types for space '{}': {}", space, e))?;
        let mut edge_types = 0usize;
        for info in &edge_type_infos {
            let edge_count = storage
                .count_edges_by_type(space, &info.edge_type_name)
                .map_err(|e| {
                    format!(
                        "Failed to count edges for edge type '{}': {}",
                        info.edge_type_name, e
                    )
                })?;
            let mut stats = EdgeTypeStatistics::new(info.edge_type_name.clone());
            stats.edge_count = edge_count;
            stats.apply_table_snapshot(
                storage
                    .edge_table_stats(space, &info.edge_type_name)
                    .as_deref(),
            );
            manager.update_edge_stats(space, stats.with_version(space.to_string(), schema_version));
            edge_types += 1;
        }
        manager.set_counts_stamp(space, schema_version, data_epoch);
        if cdiag {
            eprintln!(
                "STATS-DIAG counts_only={}us tags={} edge_types={}",
                t_counts.map(|t| t.elapsed().as_micros()).unwrap_or(0),
                tags,
                edge_types,
            );
        }
        Ok(CollectedSummary::collected_with_props(tags, edge_types, 0))
    }

    /// Tags at least one edge type touches. `None` means unknown (listing
    /// failed or an untyped endpoint may touch any tag): callers keep
    /// degree sampling on rather than silently dropping join inputs.
    fn incident_tags(
        storage: &dyn QueryStorage,
        space: &str,
    ) -> Option<std::collections::HashSet<String>> {
        storage.list_edge_types(space).ok().and_then(|edge_infos| {
            if edge_infos
                .iter()
                .any(|info| info.src_tag_name.is_empty() || info.dst_tag_name.is_empty())
            {
                return None;
            }
            Some(
                edge_infos
                    .iter()
                    .flat_map(|info| [info.src_tag_name.clone(), info.dst_tag_name.clone()])
                    .collect(),
            )
        })
    }

    fn collect_tags(
        manager: &StatisticsManager,
        storage: &dyn QueryStorage,
        space: &str,
        schema_version: u64,
        data_epoch: u64,
        sample_limit: usize,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<usize, String> {
        let tag_infos = storage
            .list_tags(space)
            .map_err(|e| format!("Failed to list tags for space '{}': {}", space, e))?;
        for tag_info in &tag_infos {
            manager.register_tag_id(space, tag_info.tag_id as i32, tag_info.tag_name.clone());
        }
        // Tags no edge type touches carry no degrees: skip their degree
        // sampling and sketches, recording only counts and snapshots. A
        // failed edge-type listing leaves the incident set unknown, so
        // sampling stays on rather than silently dropping join inputs.
        let incident_tags = Self::incident_tags(storage, space);
        let tag_has_edges = |tag_name: &str| -> bool {
            incident_tags
                .as_ref()
                .is_none_or(|incident| incident.contains(tag_name))
        };

        let mut collected = 0usize;
        for tag_info in &tag_infos {
            let vertex_count = storage
                .count_vertices_by_tag(space, &tag_info.tag_name)
                .map_err(|e| {
                    format!(
                        "Failed to count vertices for tag '{}': {}",
                        tag_info.tag_name, e
                    )
                })?;

            let tag_sample_limit =
                Self::capped_sample_limit(sample_limit, tag_info.properties.len());
            // Query-scoped sampling: unreferenced tags keep counts and
            // snapshots fresh but reuse their previously sampled degree
            // means instead of paying a new sample.
            let wanted = table_allowlist
                .as_ref()
                .is_none_or(|allow| allow.contains(&tag_info.tag_name));
            let sampled = wanted && tag_has_edges(&tag_info.tag_name);
            let (avg_out_degree, avg_in_degree) = if sampled {
                Self::sample_tag_degrees(
                    storage,
                    space,
                    &tag_info.tag_name,
                    tag_sample_limit,
                    Self::vertex_tag_offset(
                        vertex_count as usize,
                        tag_sample_limit,
                        data_epoch,
                        &tag_info.tag_name,
                    ),
                )?
            } else if let Some(existing) = manager.get_tag_stats(space, &tag_info.tag_name) {
                (existing.avg_out_degree, existing.avg_in_degree)
            } else {
                (0.0, 0.0)
            };

            if sampled {
                let sketch =
                    Self::sample_degree_sketch(storage, space, &tag_info.tag_name, vertex_count);
                manager.update_degree_sketch(space, &tag_info.tag_name, sketch);
            }

            let mut stats = TagStatistics::new(tag_info.tag_name.clone());
            stats.vertex_count = vertex_count;
            stats.avg_out_degree = avg_out_degree;
            stats.avg_in_degree = avg_in_degree;
            // Table snapshot carries allocated slots (holes included);
            // missing snapshots leave the field unknown (zero holes).
            stats.apply_table_snapshot(
                storage
                    .vertex_table_stats(space, &tag_info.tag_name)
                    .as_deref(),
            );
            manager.update_tag_stats(space, stats.with_version(space.to_string(), schema_version));
            collected += 1;
        }
        Ok(collected)
    }

    /// Estimate average in/out degree from a sample of vertices.
    fn sample_tag_degrees(
        storage: &dyn QueryStorage,
        space: &str,
        tag_name: &str,
        sample_limit: usize,
        offset: usize,
    ) -> Result<(f64, f64), String> {
        let vertices = Self::sample_vertices_by_tag(storage, space, tag_name, sample_limit, offset, None);
        let sample_len = vertices.len();
        if sample_len == 0 {
            return Ok((0.0, 0.0));
        }

        let mut out_total: u64 = 0;
        let mut in_total: u64 = 0;
        for vertex in &vertices {
            let out = storage
                .get_node_edges(space, &vertex.vid, EdgeDirection::Out, &[])
                .map_err(|e| {
                    format!(
                        "Failed to read out edges for vertex '{}': {}",
                        vertex.vid, e
                    )
                })?
                .len() as u64;
            let incoming = storage
                .get_node_edges(space, &vertex.vid, EdgeDirection::In, &[])
                .map_err(|e| format!("Failed to read in edges for vertex '{}': {}", vertex.vid, e))?
                .len() as u64;
            out_total += out;
            in_total += incoming;
        }

        let sample_len_f = sample_len as f64;
        Ok((
            out_total as f64 / sample_len_f,
            in_total as f64 / sample_len_f,
        ))
    }

    /// Read at most `sample_limit` vertices of one tag, with an optional
    /// rotation offset for unbiased windowing across collection passes.
    ///
    /// Prefers the storage cursor path (tag restriction + limit give a true
    /// early-exit scan); engines without cursor support fall back to a full
    /// scan truncated to the window.
    fn sample_vertices_by_tag(
        storage: &dyn QueryStorage,
        space: &str,
        tag_name: &str,
        sample_limit: usize,
        offset: usize,
        projection: Option<&[String]>,
    ) -> Vec<Vertex> {
        if sample_limit == 0 {
            return Vec::new();
        }
        let mut options = ScanOptions::new();
        options.tag = Some(tag_name.to_string());
        options.limit = Some(sample_limit);
        options.offset = offset;
        // Column-pruned sampling: a wide projection only decodes the
        // referenced columns instead of the whole row. The cursor honors
        // the projection during the scan; the fallback path truncates to
        // the same window and filters below, so both paths observe the
        // same rows with fewer decoded columns.
        if let Some(columns) = projection {
            options.projection = Some(
                columns
                    .iter()
                    .map(|name| crate::storage::RequiredProperty::new(name.clone()))
                    .collect(),
            );
        }
        if let Ok(mut cursor) = storage.create_vertex_cursor(space, &options) {
            let mut out: Vec<Vertex> = Vec::new();
            while out.len() < sample_limit {
                match cursor.next_batch(sample_limit - out.len()) {
                    Ok(batch) if !batch.is_empty() => out.extend(batch),
                    _ => break,
                }
            }
            return out;
        }
        storage
            .scan_vertices_by_tag(space, tag_name)
            .map(|vertices| {
                vertices
                    .into_iter()
                    .skip(offset)
                    .take(sample_limit)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Compute the rotation offset for a vertex tag.  `total` is the row
    /// count for the tag.
    fn vertex_tag_offset(total: usize, sample_limit: usize, data_epoch: u64, tag: &str) -> usize {
        let seed = Self::rotation_seed(data_epoch, tag);
        Self::rotating_offset(total, sample_limit, seed)
    }

    /// Stride-sampled degree sketch for skew-aware partition splitting.
    ///
    /// Eight fixed stride windows spread up to 512 vertices across
    /// the tag's storage order; each sampled vertex contributes its total
    /// out/in degrees. The stride is fixed (no rotation seed) so boundaries
    /// derived from the sketch stay stable across collection passes. Only
    /// integer vertex ids enter the sketch; other domains keep the uniform
    /// split. Collection is amortized per data epoch; staleness is fenced
    /// by the space stamp that already guards every cached plan.
    fn sample_degree_sketch(
        storage: &dyn QueryStorage,
        space: &str,
        tag_name: &str,
        vertex_count: u64,
    ) -> Vec<super::DegreeSketchSample> {
        const WINDOWS: usize = 8;
        const PER_WINDOW: usize = 64;
        if vertex_count == 0 {
            return Vec::new();
        }
        let mut sketch = Vec::new();
        for window in 0..WINDOWS {
            let offset = (window as u64 * vertex_count / WINDOWS as u64) as usize;
            let vertices =
                Self::sample_vertices_by_tag(storage, space, tag_name, PER_WINDOW, offset, None);
            if vertices.is_empty() {
                break;
            }
            for vertex in &vertices {
                let Some(id) = vertex.vid.as_int64() else {
                    continue;
                };
                let out_degree = storage
                    .get_node_edges(space, &vertex.vid, EdgeDirection::Out, &[])
                    .map(|edges| edges.len() as u64)
                    .unwrap_or(0);
                let in_degree = storage
                    .get_node_edges(space, &vertex.vid, EdgeDirection::In, &[])
                    .map(|edges| edges.len() as u64)
                    .unwrap_or(0);
                sketch.push(super::DegreeSketchSample {
                    id,
                    out_degree,
                    in_degree,
                });
            }
        }
        sketch.sort_by_key(|sample| sample.id);
        sketch.dedup_by_key(|sample| sample.id);
        sketch
    }

    /// Compute the rotation offset for an edge type.  `total` is the edge
    /// count for the type.
    fn edge_type_offset(
        total: usize,
        sample_limit: usize,
        data_epoch: u64,
        edge_type: &str,
    ) -> usize {
        let seed = Self::rotation_seed(data_epoch, edge_type);
        Self::rotating_offset(total, sample_limit, seed)
    }

    fn collect_edge_types(
        manager: &StatisticsManager,
        storage: &dyn QueryStorage,
        space: &str,
        schema_version: u64,
        data_epoch: u64,
        sample_limit: usize,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<usize, String> {
        let edge_type_infos = storage
            .list_edge_types(space)
            .map_err(|e| format!("Failed to list edge types for space '{}': {}", space, e))?;

        let mut collected = 0usize;
        for info in &edge_type_infos {
            let edge_count = storage
                .count_edges_by_type(space, &info.edge_type_name)
                .map_err(|e| {
                    format!(
                        "Failed to count edges for edge type '{}': {}",
                        info.edge_type_name, e
                    )
                })?;

            let edge_sample_limit =
                Self::capped_sample_limit(sample_limit, info.properties.len());
            // Query-scoped sampling: unreferenced edge types keep counts
            // and snapshots fresh but reuse their previously sampled
            // degree fields and census instead of paying a new survey.
            let wanted = table_allowlist
                .as_ref()
                .is_none_or(|allow| allow.contains(&info.edge_type_name));
            let mut stats = EdgeTypeStatistics::new(info.edge_type_name.clone());
            stats.edge_count = edge_count;
            // Table snapshot carries allocated slots (holes included);
            // missing snapshots leave the field unknown (zero holes).
            stats.apply_table_snapshot(
                storage
                    .edge_table_stats(space, &info.edge_type_name)
                    .as_deref(),
            );
            if wanted {
                let sample = Self::sample_edge_degrees(
                    storage,
                    space,
                    &info.edge_type_name,
                    edge_sample_limit,
                    Self::edge_type_offset(
                        edge_count as usize,
                        edge_sample_limit,
                        data_epoch,
                        &info.edge_type_name,
                    ),
                )?;
                stats.avg_out_degree = sample.avg_out;
                stats.avg_in_degree = sample.avg_in;
                stats.max_out_degree = sample.max_out;
                stats.max_in_degree = sample.max_in;
                stats.unique_src_vertices = sample.distinct_out;
                stats.out_degree_std_dev = sample.out_std;
                stats.in_degree_std_dev = sample.in_std;
                stats.degree_gini_coefficient = sample.gini.max(sample.gini_in);
                stats.hot_vertices = sample.hot_vertices;
                stats.endpoint_census = Self::collect_endpoint_census(
                    storage,
                    space,
                    &info.edge_type_name,
                    &info.src_tag_name,
                    &info.dst_tag_name,
                    edge_count,
                );
            } else if let Some(existing) = manager.get_edge_stats(space, &info.edge_type_name)
            {
                stats.avg_out_degree = existing.avg_out_degree;
                stats.avg_in_degree = existing.avg_in_degree;
                stats.max_out_degree = existing.max_out_degree;
                stats.max_in_degree = existing.max_in_degree;
                stats.unique_src_vertices = existing.unique_src_vertices;
                stats.out_degree_std_dev = existing.out_degree_std_dev;
                stats.in_degree_std_dev = existing.in_degree_std_dev;
                stats.degree_gini_coefficient = existing.degree_gini_coefficient;
                stats.hot_vertices = existing.hot_vertices;
                stats.endpoint_census = existing.endpoint_census;
            }
            manager.update_edge_stats(space, stats.with_version(space.to_string(), schema_version));
            collected += 1;
        }
        Ok(collected)
    }

    /// Exact endpoint-label census for one edge type.
    ///
    /// Schema-labelled edge types resolve without touching data. Untyped
    /// edge types are surveyed exactly: every vertex is scanned once per
    /// tag, out- and in-neighbourhoods are expanded in chunks, and the
    /// far-end vertex ids are resolved back to labels with per-tag batched
    /// presence probes. Sampling is deliberately not used: a missed label
    /// would over-count a degree-based fast path, which is worse than
    /// slowness. Any failure degrades to `None` (unknown), which consumers
    /// must treat exactly like no census (fail-closed).
    fn collect_endpoint_census(
        storage: &dyn QueryStorage,
        space: &str,
        edge_type: &str,
        src_tag_name: &str,
        dst_tag_name: &str,
        edge_count: u64,
    ) -> Option<EdgeEndpointCensus> {
        use linkrs_core::types::storage_ids::VertexId;
        use std::collections::{BTreeSet, HashSet};
        if !src_tag_name.is_empty() && !dst_tag_name.is_empty() {
            return Some(EdgeEndpointCensus {
                src_tags: vec![src_tag_name.to_string()],
                dst_tags: vec![dst_tag_name.to_string()],
                schema_proven: true,
            });
        }
        if edge_count == 0 {
            return Some(EdgeEndpointCensus::default());
        }
        const CHUNK: usize = 10_000;
        let tag_infos = storage.list_tags(space).ok()?;
        // Scan every vertex once; the scan side's label is known by
        // construction, only the far end needs resolving.
        let mut tag_vids: Vec<(String, Vec<VertexId>)> =
            Vec::with_capacity(tag_infos.len());
        for tag_info in &tag_infos {
            let vids: Vec<VertexId> = storage
                .scan_vertices_by_tag(space, &tag_info.tag_name)
                .ok()?
                .into_iter()
                .map(|vertex| vertex.vid)
                .collect();
            tag_vids.push((tag_info.tag_name.clone(), vids));
        }
        let edge_types = vec![edge_type.to_string()];
        let mut src_tags: BTreeSet<String> = BTreeSet::new();
        let mut dst_tags: BTreeSet<String> = BTreeSet::new();
        let mut dst_candidates: HashSet<VertexId> = HashSet::new();
        let mut src_candidates: HashSet<VertexId> = HashSet::new();
        for (tag, vids) in &tag_vids {
            for chunk in vids.chunks(CHUNK) {
                let batches = storage
                    .neighbor_dst_ids_batch(space, chunk, EdgeDirection::Out, &edge_types)
                    .ok()?;
                if batches.iter().any(|neighbours| !neighbours.is_empty()) {
                    src_tags.insert(tag.clone());
                }
                dst_candidates.extend(batches.into_iter().flatten());
            }
            for chunk in vids.chunks(CHUNK) {
                let batches = storage
                    .neighbor_dst_ids_batch(space, chunk, EdgeDirection::In, &edge_types)
                    .ok()?;
                if batches.iter().any(|neighbours| !neighbours.is_empty()) {
                    dst_tags.insert(tag.clone());
                }
                src_candidates.extend(batches.into_iter().flatten());
            }
        }
        // Resolve the far ends back to labels with per-tag presence probes.
        // A vertex id may probe present under several tags only when labels
        // overlap; every hit is recorded since any of them can carry edges.
        let dst_vids: Vec<VertexId> = dst_candidates.into_iter().collect();
        let src_vids: Vec<VertexId> = src_candidates.into_iter().collect();
        for tag_info in &tag_infos {
            for chunk in dst_vids.chunks(CHUNK) {
                let present = storage
                    .get_vertices_batch(space, &tag_info.tag_name, chunk)
                    .ok()?;
                if present.iter().any(Option::is_some) {
                    dst_tags.insert(tag_info.tag_name.clone());
                    break;
                }
            }
            for chunk in src_vids.chunks(CHUNK) {
                let present = storage
                    .get_vertices_batch(space, &tag_info.tag_name, chunk)
                    .ok()?;
                if present.iter().any(Option::is_some) {
                    src_tags.insert(tag_info.tag_name.clone());
                    break;
                }
            }
        }
        Some(EdgeEndpointCensus {
            src_tags: src_tags.into_iter().collect(),
            dst_tags: dst_tags.into_iter().collect(),
            schema_proven: false,
        })
    }

    /// Standard deviation of degree frequencies.
    fn degree_std(freq: &HashMap<u64, u64>, mean: f64) -> f64 {
        if freq.is_empty() {
            return 0.0;
        }
        let n = freq.len() as f64;
        let var = freq
            .values()
            .map(|&c| {
                let d = c as f64 - mean;
                d * d
            })
            .sum::<f64>()
            / n.max(1.0);
        var.sqrt()
    }

    /// Gini coefficient of degree frequencies (0 = equal, 1 = skewed).
    fn degree_gini(freq: &HashMap<u64, u64>) -> f64 {
        if freq.len() < 2 {
            return 0.0;
        }
        let mut vals: Vec<f64> = freq.values().map(|&c| c as f64).collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = vals.len() as f64;
        let total: f64 = vals.iter().sum();
        if total <= 0.0 {
            return 0.0;
        }
        let mut cum = 0.0;
        let mut lorenz = 0.0;
        for v in &vals {
            cum += *v;
            lorenz += cum;
        }
        let b = lorenz / (total * n);
        (1.0 + 1.0 / n - 2.0 * b).clamp(0.0, 1.0)
    }

    /// Estimate average out/in degree from a sampled page of edges.
    /// Average degree is edges per distinct endpoint, matching the tag
    /// sampling path (`total edges / sampled vertices`). Max, std, gini,
    /// and hot vertices are derived from the same sample so skew
    /// consumers always have a source.
    fn sample_edge_degrees(
        storage: &dyn QueryStorage,
        space: &str,
        edge_type: &str,
        sample_limit: usize,
        offset: usize,
    ) -> Result<EdgeDegreeSample, String> {
        let edges = storage
            .scan_edges_by_type_paginated(space, edge_type, offset, sample_limit)
            .or_else(|_| {
                storage
                    .scan_edges_by_type(space, edge_type)
                    .map(|edges| edges.into_iter().skip(offset).take(sample_limit).collect())
            })
            .map_err(|e| format!("Failed to scan edges for edge type '{}': {}", edge_type, e))?;

        if edges.is_empty() {
            return Ok(EdgeDegreeSample {
                avg_out: 0.0,
                avg_in: 0.0,
                max_out: 0,
                max_in: 0,
                distinct_out: 0,
                out_std: 0.0,
                in_std: 0.0,
                gini: 0.0,
                gini_in: 0.0,
                hot_vertices: Vec::new(),
            });
        }

        let mut out_freq: HashMap<u64, u64> = HashMap::new();
        let mut in_freq: HashMap<u64, u64> = HashMap::new();
        for edge in &edges {
            *out_freq
                .entry(edge.src().as_int64().unwrap_or(0) as u64)
                .or_insert(0) += 1;
            *in_freq
                .entry(edge.dst().as_int64().unwrap_or(0) as u64)
                .or_insert(0) += 1;
        }

        let n = edges.len() as f64;
        let distinct_out = out_freq.len().max(1) as f64;
        let distinct_in = in_freq.len().max(1) as f64;
        let avg_out = n / distinct_out;
        let avg_in = n / distinct_in;
        let max_out = out_freq.values().copied().max().unwrap_or(0);
        let max_in = in_freq.values().copied().max().unwrap_or(0);
        let out_std = Self::degree_std(&out_freq, avg_out);
        let in_std = Self::degree_std(&in_freq, avg_in);
        let gini = Self::degree_gini(&out_freq);
        let gini_in = Self::degree_gini(&in_freq);
        let mut hot: Vec<(u64, u64, u64)> = Vec::new();
        for (vid, c) in out_freq.iter() {
            let in_c = in_freq.get(vid).copied().unwrap_or(0);
            hot.push((*vid, *c, in_c));
        }
        for (vid, c) in in_freq.iter() {
            if !out_freq.contains_key(vid) {
                hot.push((*vid, 0, *c));
            }
        }
        hot.sort_by_key(|entry| std::cmp::Reverse(entry.1 + entry.2));
        hot.truncate(3);
        let hot_vertices = hot
            .into_iter()
            .map(|(vid, out_c, in_c)| super::edge::HotVertexInfo {
                vertex_id: vid as i64,
                out_degree: out_c,
                in_degree: in_c,
            })
            .collect();
        Ok(EdgeDegreeSample {
            avg_out,
            avg_in,
            max_out,
            max_in,
            distinct_out: out_freq.len() as u64,
            out_std,
            in_std,
            gini,
            gini_in,
            hot_vertices,
        })
    }

    /// Window NDV projected to the full relation.
    ///
    /// A fully-distinct window implies a high-cardinality column, so the
    /// estimate scales to the relation size; otherwise the sampled distinct
    /// count is kept as a conservative lower bound (scaling a low-cardinality
    /// sample such as a boolean would explode the estimate).
    fn window_ndv_estimate(sampled_distinct: u64, window_len: usize, total_rows: usize) -> u64 {
        if total_rows == 0 || window_len == 0 {
            return sampled_distinct;
        }
        if sampled_distinct as usize >= window_len {
            (total_rows as u64).max(sampled_distinct)
        } else {
            sampled_distinct
        }
    }

    /// Merge storage-level snapshot bounds and cardinality into a property
    /// statistics entry, overriding the sampled envelope when the snapshot
    /// carries usable bounds. Returns `true` when the snapshot provides
    /// information.
    fn merge_snapshot_bounds(
        stat: &mut PropertyStatistics,
        snapshot: Option<&crate::storage::stats_reader::ColumnStatsSnapshot>,
    ) -> bool {
        let Some(snap) = snapshot else {
            return false;
        };
        let mut useful = false;
        if snap.has_envelope() {
            // The zone-map envelope is conservative (never shrinks after writes)
            // and covers the full column rather than a head-biased sample, so it
            // is always preferred when available.
            stat.min_value.clone_from(&snap.min_value);
            stat.max_value.clone_from(&snap.max_value);
            useful = true;
        }
        if snap.row_count > 0 {
            stat.total_rows = Some(snap.row_count);
            useful = true;
        }
        if let Some(nulls) = snap.null_count {
            stat.null_count = Some(nulls);
            useful = true;
        }
        // The snapshot HLL estimate covers the full column while sampling
        // only sees a head-biased window, so a snapshot estimate larger than
        // the sampled distinct count replaces it. Both sides are estimates:
        // keeping the larger avoids underestimation that would inflate
        // selectivity and misorder joins.
        if let Some(ndv) = snap.distinct_count {
            if ndv > 0 {
                stat.distinct_values = stat.distinct_values.max(ndv);
                useful = true;
            }
        }
        useful
    }

    /// Collect per-property distinct-value (NDV) estimates from a sampled
    /// row window, then override the min/max envelope from storage-level
    /// column snapshots when available.
    ///
    /// Populates `PropertyStatistics` for both vertex tags and edge types,
    /// enabling column-narrow CBO (selectivity = 1/NDV) and range-predicate
    /// interpolation. Histograms are built from the same sample window
    /// (10 buckets) so range selectivity has a production source; joint
    /// combination stats for the full property set per tag/edge give
    /// GROUP BY cardinality a source with NDV-product fallback.
    ///
    /// `property_allowlist` prunes the collected columns to the query's
    /// referenced properties (`None` collects everything): the sample scan
    /// decodes only the kept columns and NDV/histogram work skips the rest.
    /// Row counts still follow the full width so the sampled window matches
    /// the unpruned pass. Pruned passes only narrow cost inputs; missing
    /// property stats degrade to planner defaults, so correctness is
    /// unaffected and a repeated query still reports a zero-cost hit.
    /// `table_allowlist` additionally skips unreferenced tables outright,
    /// mirroring degree sampling; their previously sampled values remain.
    fn collect_property_stats(
        manager: &StatisticsManager,
        storage: &dyn QueryStorage,
        space: &str,
        data_epoch: u64,
        sample_limit: usize,
        property_allowlist: Option<&std::collections::HashSet<String>>,
        table_allowlist: Option<&std::collections::HashSet<String>>,
    ) -> Result<usize, String> {
        // Stable distinct-count key for a value: type-tagged canonical form.
        fn ndv_key(v: &linkrs_core::Value) -> String {
            match v {
                linkrs_core::Value::Null(_) => "n".to_string(),
                linkrs_core::Value::Bool(b) => format!("b:{b}"),
                linkrs_core::Value::Int(i) => format!("i:{i}"),
                linkrs_core::Value::BigInt(i) => format!("l:{i}"),
                linkrs_core::Value::Float(f) => format!("f:{:?}", f.to_bits()),
                linkrs_core::Value::Double(d) => format!("d:{:?}", d.to_bits()),
                linkrs_core::Value::String(s) => format!("s:{s}"),
                linkrs_core::Value::FixedString(s) => format!("s:{s}"),
                other => format!("o:{other:?}"),
            }
        }

        let mut collected = 0usize;

        // ── Vertex tag properties ──
        let tag_infos = storage.list_tags(space).map_err(|e| {
            format!(
                "Failed to list tags for property stats in space '{}': {}",
                space, e
            )
        })?;
        for tag_info in &tag_infos {
            let tag_name = &tag_info.tag_name;
            if tag_info.properties.is_empty() {
                continue;
            }
            // Table scope mirrors degree sampling: a tag the query does
            // not reference keeps its previously sampled property stats
            // instead of paying a fresh sample. Column names alone are
            // not a table scope (nearly every table shares `id`), so
            // without this a single-tag write samples every wide table.
            if let Some(allow) = table_allowlist {
                if !allow.contains(tag_name) {
                    continue;
                }
            }
            // Column prune: tags with no referenced property contribute no
            // cost input to this query, so skip their sampling entirely.
            let kept_props: Vec<&linkrs_core::types::PropertyDef> = match property_allowlist {
                Some(allow) => tag_info
                    .properties
                    .iter()
                    .filter(|prop| allow.contains(&prop.name))
                    .collect(),
                None => tag_info.properties.iter().collect(),
            };
            if property_allowlist.is_some() && kept_props.is_empty() {
                continue;
            }
            let total = storage.count_vertices_by_tag(space, tag_name).unwrap_or(0) as usize;
            let prop_sample_limit =
                Self::capped_sample_limit(sample_limit, tag_info.properties.len());
            let offset =
                Self::vertex_tag_offset(total, prop_sample_limit, data_epoch, tag_name);
            let kept_names: Vec<String> =
                kept_props.iter().map(|prop| prop.name.clone()).collect();

            // Sample a window of vertices for this tag (no full materialization).
            // Env-gated sample timing for statistics-collection attribution.
            let pdiag = std::env::var("LINKRS_STATS_PHASES").is_ok();
            let t_sample = pdiag.then(std::time::Instant::now);
            let vertices = Self::sample_vertices_by_tag(
                storage,
                space,
                tag_name,
                prop_sample_limit,
                offset,
                Some(&kept_names),
            );
            if pdiag {
                eprintln!(
                    "STATS-DIAG tag={} sample_rows={} sample_us={}",
                    tag_name,
                    vertices.len(),
                    t_sample.map(|t| t.elapsed().as_micros()).unwrap_or(0)
                );
            }
            // Build NDV per property via exact distinct count on the sample;
            // the same pass maintains the per-column min/max envelope and
            // retains sampled values for histogram construction.
            let mut distinct_per_prop: HashMap<String, std::collections::HashSet<String>> =
                HashMap::new();
            let mut stats_per_prop: HashMap<String, PropertyStatistics> = HashMap::new();
            let mut samples_per_prop: HashMap<String, Vec<linkrs_core::Value>> = HashMap::new();
            for prop in &kept_props {
                distinct_per_prop.insert(prop.name.clone(), std::collections::HashSet::new());
                stats_per_prop.insert(
                    prop.name.clone(),
                    PropertyStatistics::new(prop.name.clone(), Some(tag_name.clone())),
                );
                samples_per_prop.insert(prop.name.clone(), Vec::new());
            }
            let mut joint_set: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut prop_names: Vec<String> = kept_props
                .iter()
                .map(|p| p.name.clone())
                .collect();
            prop_names.sort();
            for vertex in &vertices {
                let tag_props = &vertex.tag.properties;
                let mut joint_parts: Vec<String> = Vec::with_capacity(prop_names.len());
                for prop_name in &prop_names {
                    match tag_props.get(prop_name.as_str()) {
                        Some(v) if !v.is_null() => joint_parts.push(ndv_key(v)),
                        _ => joint_parts.push("-".to_string()),
                    }
                }
                if !prop_names.is_empty() {
                    joint_set.insert(joint_parts.join("|"));
                }
                for (prop_name, bucket) in distinct_per_prop.iter_mut() {
                    if let Some(v) = tag_props.get(prop_name.as_str()) {
                        if !v.is_null() {
                            bucket.insert(ndv_key(v));
                        }
                        if let Some(stat) = stats_per_prop.get_mut(prop_name) {
                            stat.observe_value(v);
                        }
                        if let Some(samples) = samples_per_prop.get_mut(prop_name) {
                            if samples.len() < sample_limit {
                                samples.push(v.clone());
                            }
                        }
                    }
                }
            }
            // Joint combination stat for the full property set (GROUP BY source).
            if !prop_names.is_empty() && !joint_set.is_empty() {
                use super::property::PropertyCombinationStats;
                let mut combo = PropertyCombinationStats::new(
                    String::new(),
                    Some(tag_name.clone()),
                    prop_names.clone(),
                );
                combo.update(joint_set.len() as u64, vertices.len() as u64);
                manager.update_property_combo_stats(space, combo);
            }
            for prop_def in &tag_info.properties {
                let sampled_distinct = distinct_per_prop
                    .get(&prop_def.name)
                    .map(|s| s.len() as u64)
                    .unwrap_or(0);

                // Try the storage snapshot first for the envelope.
                let snapshot = storage.vertex_column_stats(space, tag_name, &prop_def.name);

                // Emit the property when the snapshot carries bounds or when
                // sampling observed at least one value.
                let snap_has_bounds = snapshot.as_ref().map(|s| s.has_envelope()).unwrap_or(false);
                if sampled_distinct == 0 && !snap_has_bounds {
                    continue;
                }

                let mut stat = stats_per_prop.remove(&prop_def.name).unwrap_or_else(|| {
                    PropertyStatistics::new(prop_def.name.clone(), Some(tag_name.clone()))
                });
                stat.distinct_values =
                    Self::window_ndv_estimate(sampled_distinct, vertices.len(), total).max(1);
                // Histogram from the same sample window (10 buckets).
                if let Some(samples) = samples_per_prop.remove(&prop_def.name) {
                    if samples.len() >= 10 {
                        let hist = super::histogram::ValueHistogram::from_samples(
                            samples,
                            10,
                            total.max(1) as u64,
                        );
                        if hist.bucket_count() > 0 {
                            stat = stat.with_histogram(hist);
                        }
                    }
                }
                Self::merge_snapshot_bounds(&mut stat, snapshot.as_deref());
                manager.update_property_stats(space, stat);
                collected += 1;
            }
        }

        // ── Edge type properties ──
        let edge_infos = storage.list_edge_types(space).map_err(|e| {
            format!(
                "Failed to list edge types for property stats in space '{}': {}",
                space, e
            )
        })?;
        for edge_info in &edge_infos {
            let edge_type = &edge_info.edge_type_name;
            if edge_info.properties.is_empty() {
                continue;
            }
            if let Some(allow) = table_allowlist {
                if !allow.contains(edge_type) {
                    continue;
                }
            }
            // Same column prune as the vertex path: edge types with no
            // referenced property skip sampling; the row scan itself has
            // no projection pushdown, so pruning saves the NDV, envelope
            // and histogram work per skipped column.
            let kept_edge_props: Vec<&linkrs_core::types::PropertyDef> =
                match property_allowlist {
                    Some(allow) => edge_info
                        .properties
                        .iter()
                        .filter(|prop| allow.contains(&prop.name))
                        .collect(),
                    None => edge_info.properties.iter().collect(),
                };
            if property_allowlist.is_some() && kept_edge_props.is_empty() {
                continue;
            }
            let total = storage.count_edges_by_type(space, edge_type).unwrap_or(0) as usize;
            let edge_prop_sample_limit =
                Self::capped_sample_limit(sample_limit, edge_info.properties.len());
            let offset = Self::edge_type_offset(
                total,
                edge_prop_sample_limit,
                data_epoch,
                edge_type,
            );

            let edges = storage
                .scan_edges_by_type_paginated(space, edge_type, offset, edge_prop_sample_limit)
                .or_else(|_| {
                    storage.scan_edges_by_type(space, edge_type).map(|edges| {
                        edges
                            .into_iter()
                            .skip(offset)
                            .take(edge_prop_sample_limit)
                            .collect()
                    })
                })
                .unwrap_or_default();
            let mut distinct_per_prop: HashMap<String, std::collections::HashSet<String>> =
                HashMap::new();
            let mut stats_per_prop: HashMap<String, PropertyStatistics> = HashMap::new();
            let mut samples_per_prop: HashMap<String, Vec<linkrs_core::Value>> = HashMap::new();
            for prop in &kept_edge_props {
                distinct_per_prop.insert(prop.name.clone(), std::collections::HashSet::new());
                stats_per_prop.insert(
                    prop.name.clone(),
                    PropertyStatistics::new(prop.name.clone(), Some(edge_type.clone())),
                );
                samples_per_prop.insert(prop.name.clone(), Vec::new());
            }
            let mut joint_set: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut prop_names: Vec<String> = kept_edge_props
                .iter()
                .map(|p| p.name.clone())
                .collect();
            prop_names.sort();
            for edge in &edges {
                let mut joint_parts: Vec<String> = Vec::with_capacity(prop_names.len());
                for prop_name in &prop_names {
                    match edge.get_property(prop_name.as_str()) {
                        Some(v) if !v.is_null() => joint_parts.push(ndv_key(v)),
                        _ => joint_parts.push("-".to_string()),
                    }
                }
                if !prop_names.is_empty() {
                    joint_set.insert(joint_parts.join("|"));
                }
                for (prop_name, bucket) in distinct_per_prop.iter_mut() {
                    if let Some(v) = edge.get_property(prop_name.as_str()) {
                        if !v.is_null() {
                            bucket.insert(ndv_key(v));
                        }
                        if let Some(stat) = stats_per_prop.get_mut(prop_name) {
                            stat.observe_value(v);
                        }
                        if let Some(samples) = samples_per_prop.get_mut(prop_name) {
                            if samples.len() < sample_limit {
                                samples.push(v.clone());
                            }
                        }
                    }
                }
            }
            if !prop_names.is_empty() && !joint_set.is_empty() {
                use super::property::PropertyCombinationStats;
                let mut combo = PropertyCombinationStats::new(
                    String::new(),
                    Some(edge_type.clone()),
                    prop_names.clone(),
                );
                combo.update(joint_set.len() as u64, edges.len() as u64);
                manager.update_property_combo_stats(space, combo);
            }
            for prop_def in &kept_edge_props {
                let sampled_distinct = distinct_per_prop
                    .get(&prop_def.name)
                    .map(|s| s.len() as u64)
                    .unwrap_or(0);
                let snapshot = storage.edge_column_stats(space, edge_type, &prop_def.name);
                let snap_has_bounds = snapshot.as_ref().map(|s| s.has_envelope()).unwrap_or(false);
                if sampled_distinct == 0 && !snap_has_bounds {
                    continue;
                }
                let mut stat = stats_per_prop.remove(&prop_def.name).unwrap_or_else(|| {
                    PropertyStatistics::new(prop_def.name.clone(), Some(edge_type.clone()))
                });
                stat.distinct_values =
                    Self::window_ndv_estimate(sampled_distinct, edges.len(), total).max(1);
                if let Some(samples) = samples_per_prop.remove(&prop_def.name) {
                    if samples.len() >= 10 {
                        let hist = super::histogram::ValueHistogram::from_samples(
                            samples,
                            10,
                            total.max(1) as u64,
                        );
                        if hist.bucket_count() > 0 {
                            stat = stat.with_histogram(hist);
                        }
                    }
                }
                Self::merge_snapshot_bounds(&mut stat, snapshot.as_deref());
                manager.update_property_stats(space, stat);
                collected += 1;
            }
        }

        Ok(collected)
    }
}

#[cfg(test)]
mod tests {
    use super::StatisticsCollector;

    #[test]
    fn window_ndv_scales_only_fully_distinct_windows() {
        // Unique column: window fully distinct, project to the relation size.
        assert_eq!(
            StatisticsCollector::window_ndv_estimate(100, 100, 10_000),
            10_000
        );
        // Low-cardinality column: keep the sampled count, never explode.
        assert_eq!(
            StatisticsCollector::window_ndv_estimate(2, 100, 1_000_000),
            2
        );
        // Degenerate inputs pass through.
        assert_eq!(StatisticsCollector::window_ndv_estimate(7, 0, 100), 7);
        assert_eq!(StatisticsCollector::window_ndv_estimate(7, 10, 0), 7);
    }
}
