use crate::executor::expression::evaluation_context::graph_storage::GraphStorageRef;
use crate::executor::expression::ExpressionError;
use linkrs_core::types::VertexId;
use linkrs_core::value::list::List;
use linkrs_core::value::NullType;
use linkrs_core::Value;

pub(crate) fn endpoint_vertex_with_storage(
    edge_type: &str,
    vid: VertexId,
    endpoint_src: bool,
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let reader = storage.storage.read();
    let info = reader
        .get_edge_type(&storage.space, edge_type)
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?
        .ok_or_else(|| {
            ExpressionError::function_error(format!("Edge type '{edge_type}' not found"))
        })?;
    let tag = if endpoint_src {
        &info.src_tag_name
    } else {
        &info.dst_tag_name
    };
    if tag.is_empty() {
        return Err(ExpressionError::function_error(format!(
            "Edge type '{edge_type}' declares no endpoint label"
        )));
    }
    let vertex = reader
        .get_vertex(&storage.space, tag, &vid)
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
    match vertex {
        Some(vertex) => Ok(Value::Vertex(Box::new(vertex))),
        None => Ok(Value::Null(NullType::Null)),
    }
}

pub(crate) fn execute_startnode_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    match &args[0] {
        Value::Edge(e) => endpoint_vertex_with_storage(&e.edge_type, e.src, true, storage),
        Value::EdgeHeader(h) => endpoint_vertex_with_storage(&h.edge_type, h.src, true, storage),
        Value::Null(_) => Ok(Value::Null(NullType::Null)),
        _ => Err(ExpressionError::type_error(
            "The startnode function requires the edge type",
        )),
    }
}

pub(crate) fn execute_endnode_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    match &args[0] {
        Value::Edge(e) => endpoint_vertex_with_storage(&e.edge_type, e.dst, false, storage),
        Value::EdgeHeader(h) => endpoint_vertex_with_storage(&h.edge_type, h.dst, false, storage),
        Value::Null(_) => Ok(Value::Null(NullType::Null)),
        _ => Err(ExpressionError::type_error(
            "The endnode function requires an edge type",
        )),
    }
}

pub(crate) fn extract_vertex_id(value: &Value) -> Result<VertexId, ExpressionError> {
    match value {
        Value::Vertex(v) => Ok(v.vid),
        Value::BigInt(id) => {
            VertexId::try_from_int64(*id).map_err(|e| ExpressionError::type_error(e.to_string()))
        }
        Value::Int(id) => VertexId::try_from_int64(*id as i64)
            .map_err(|e| ExpressionError::type_error(e.to_string())),
        Value::Null(_) => Err(ExpressionError::type_error(
            "Expected a vertex or vertex ID, got null",
        )),
        _ => Err(ExpressionError::type_error(
            "Expected a vertex or vertex ID",
        )),
    }
}

pub(crate) fn execute_neighbors_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let vid = extract_vertex_id(&args[0])?;
    let neighbors = storage
        .get_neighbors(&vid)
        .map_err(ExpressionError::function_error)?;
    let neighbor_ids: Vec<Value> = neighbors
        .into_iter()
        .map(|(nid, _)| Value::from(nid))
        .collect();
    Ok(Value::list(List {
        values: neighbor_ids,
    }))
}

pub(crate) fn execute_degree_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let vid = extract_vertex_id(&args[0])?;
    let neighbors = storage
        .get_neighbors(&vid)
        .map_err(ExpressionError::function_error)?;
    Ok(Value::BigInt(neighbors.len() as i64))
}

pub(crate) fn execute_out_edges_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    use linkrs_core::types::EdgeDirection;
    let vid = extract_vertex_id(&args[0])?;
    let reader = storage.storage.read();
    let edges = reader
        .get_node_edges(&storage.space, &vid, EdgeDirection::Out, &[])
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
    drop(reader);
    let edge_values: Vec<Value> = edges
        .into_iter()
        .map(|e| Value::Edge(Box::new(e)))
        .collect();
    Ok(Value::list(List {
        values: edge_values,
    }))
}

pub(crate) fn execute_in_edges_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    use linkrs_core::types::EdgeDirection;
    let vid = extract_vertex_id(&args[0])?;
    let reader = storage.storage.read();
    let edges = reader
        .get_node_edges(&storage.space, &vid, EdgeDirection::In, &[])
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
    drop(reader);
    let edge_values: Vec<Value> = edges
        .into_iter()
        .map(|e| Value::Edge(Box::new(e)))
        .collect();
    Ok(Value::list(List {
        values: edge_values,
    }))
}

pub(crate) fn execute_shortest_path_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let start_vid = extract_vertex_id(&args[0])?;
    let end_vid = extract_vertex_id(&args[1])?;

    if start_vid == end_vid {
        return Ok(Value::BigInt(0));
    }

    // Simple BFS to find shortest path length
    use std::collections::{HashMap, VecDeque};
    let mut visited: HashMap<VertexId, i64> = HashMap::new();
    let mut queue: VecDeque<VertexId> = VecDeque::new();

    visited.insert(start_vid, 0);
    queue.push_back(start_vid);

    while let Some(current) = queue.pop_front() {
        let distance = visited[&current];

        let neighbors = storage
            .get_neighbors(&current)
            .map_err(ExpressionError::function_error)?;

        for (neighbor_id, _) in neighbors {
            if neighbor_id == end_vid {
                return Ok(Value::BigInt(distance + 1));
            }
            if let std::collections::hash_map::Entry::Vacant(e) = visited.entry(neighbor_id) {
                e.insert(distance + 1);
                queue.push_back(neighbor_id);
            }
        }
    }

    Ok(Value::BigInt(-1))
}

pub(crate) fn execute_bfs_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let start_vid = extract_vertex_id(&args[0])?;
    let max_depth = match &args[1] {
        Value::BigInt(d) => *d,
        Value::Int(d) => *d as i64,
        _ => {
            return Err(ExpressionError::type_error(
                "bfs max_depth must be an integer",
            ))
        }
    };

    use std::collections::{HashSet, VecDeque};
    let mut visited: HashSet<VertexId> = HashSet::new();
    let mut queue: VecDeque<(VertexId, i64)> = VecDeque::new();
    let mut result: Vec<Value> = Vec::new();

    visited.insert(start_vid);
    queue.push_back((start_vid, 0));
    result.push(Value::from(start_vid));

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }

        let neighbors = storage
            .get_neighbors(&current)
            .map_err(ExpressionError::function_error)?;

        for (neighbor_id, _) in neighbors {
            if visited.insert(neighbor_id) {
                queue.push_back((neighbor_id, depth + 1));
                result.push(Value::from(neighbor_id));
            }
        }
    }

    Ok(Value::list(List { values: result }))
}

pub(crate) fn execute_connected_components_with_storage(
    _args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    // Get all vertices from storage
    let reader = storage.storage.read();
    let all_vertices = reader
        .scan_vertices(&storage.space)
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
    drop(reader);

    use std::collections::{HashSet, VecDeque};

    let all_vids: HashSet<VertexId> = all_vertices.iter().map(|v| v.vid).collect();
    let mut visited: HashSet<VertexId> = HashSet::new();
    let mut components: Vec<Vec<Value>> = Vec::new();

    for start_vid in &all_vids {
        if visited.contains(start_vid) {
            continue;
        }

        let mut component: Vec<Value> = Vec::new();
        let mut queue: VecDeque<VertexId> = VecDeque::new();
        visited.insert(*start_vid);
        queue.push_back(*start_vid);
        component.push(Value::from(*start_vid));

        while let Some(current) = queue.pop_front() {
            let neighbors = match storage.get_neighbors(&current) {
                Ok(n) => n,
                Err(_) => continue,
            };
            for (neighbor_id, _) in neighbors {
                if visited.insert(neighbor_id) {
                    queue.push_back(neighbor_id);
                    component.push(Value::from(neighbor_id));
                }
            }
        }

        components.push(component);
    }

    let component_lists: Vec<Value> = components
        .into_iter()
        .map(|comp| Value::list(List { values: comp }))
        .collect();

    Ok(Value::list(List {
        values: component_lists,
    }))
}

pub(crate) fn execute_variable_length_path_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let (start_vid, end_vid, min_depth, max_depth) = match args.len() {
        3 => {
            let sv = extract_vertex_id(&args[0])?;
            let ev = extract_vertex_id(&args[1])?;
            let md = match &args[2] {
                Value::BigInt(d) => *d,
                Value::Int(d) => *d as i64,
                _ => {
                    return Err(ExpressionError::type_error(
                        "variable_length_path max_depth must be an integer",
                    ))
                }
            };
            (sv, ev, 1i64, md)
        }
        4 => {
            let sv = extract_vertex_id(&args[0])?;
            let ev = extract_vertex_id(&args[1])?;
            let mind = match &args[2] {
                Value::BigInt(d) => *d,
                Value::Int(d) => *d as i64,
                _ => {
                    return Err(ExpressionError::type_error(
                        "variable_length_path min_depth must be an integer",
                    ))
                }
            };
            let maxd = match &args[3] {
                Value::BigInt(d) => *d,
                Value::Int(d) => *d as i64,
                _ => {
                    return Err(ExpressionError::type_error(
                        "variable_length_path max_depth must be an integer",
                    ))
                }
            };
            (sv, ev, mind, maxd)
        }
        _ => {
            return Err(ExpressionError::type_error(
                "variable_length_path takes 3 or 4 arguments (start_vid, end_vid, max_depth) or (start_vid, end_vid, min_depth, max_depth)",
            ))
        }
    };

    if min_depth < 1 || max_depth < min_depth {
        return Err(ExpressionError::type_error(
            "variable_length_path: min_depth must be >= 1 and max_depth must be >= min_depth",
        ));
    }

    if start_vid == end_vid && min_depth <= 0 {
        return Ok(Value::list(List {
            values: vec![Value::list(List {
                values: vec![Value::from(start_vid)],
            })],
        }));
    }

    // DFS with depth limit to find all paths from start_vid to end_vid
    // within the depth range [min_depth, max_depth]
    use std::collections::VecDeque;
    // Each element: (current_vertex, path_so_far, depth)
    // path_so_far is the list of vertex IDs visited (excluding current)
    let mut results: Vec<Vec<Value>> = Vec::new();
    let mut queue: VecDeque<(VertexId, Vec<Value>, i64)> = VecDeque::new();

    queue.push_back((start_vid, vec![Value::from(start_vid)], 0));

    while let Some((current, path, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }

        let neighbors = match storage.get_neighbors(&current) {
            Ok(n) => n,
            Err(_) => continue,
        };

        for (neighbor_id, _) in neighbors {
            // Avoid cycles - skip if neighbor already in path
            let neighbor_val = Value::from(neighbor_id);
            if path.contains(&neighbor_val) {
                continue;
            }

            let new_depth = depth + 1;
            let mut new_path = path.clone();
            new_path.push(neighbor_val.clone());

            if neighbor_id == end_vid && new_depth >= min_depth {
                results.push(new_path.clone());
            }

            // Limit total results to avoid excessive memory usage
            if results.len() >= 1000 {
                break;
            }

            queue.push_back((neighbor_id, new_path, new_depth));
        }

        if results.len() >= 1000 {
            break;
        }
    }

    let path_values: Vec<Value> = results
        .into_iter()
        .map(|path| Value::list(List { values: path }))
        .collect();

    Ok(Value::list(List {
        values: path_values,
    }))
}

struct PageRankParams {
    damping_factor: f64,
    max_iterations: usize,
    tolerance: f64,
    weight_attribute: Option<String>,
}

impl Default for PageRankParams {
    fn default() -> Self {
        Self {
            damping_factor: 0.85,
            max_iterations: 100,
            tolerance: 1e-6,
            weight_attribute: None,
        }
    }
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::SmallInt(v) => Some(*v as f64),
        Value::Int(v) => Some(*v as f64),
        Value::BigInt(v) => Some(*v as f64),
        Value::Float(v) => Some(*v as f64),
        Value::Double(v) => Some(*v),
        _ => None,
    }
}

fn value_as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::SmallInt(v) if *v >= 0 => Some(*v as u64),
        Value::Int(v) if *v >= 0 => Some(*v as u64),
        Value::BigInt(v) if *v >= 0 => Some(*v as u64),
        Value::Float(v) if v.is_finite() && *v >= 0.0 => Some(*v as u64),
        Value::Double(v) if v.is_finite() && *v >= 0.0 => Some(*v as u64),
        _ => None,
    }
}

fn parse_pagerank_params(args: &[Value]) -> Result<PageRankParams, ExpressionError> {
    if args.is_empty() {
        return Ok(PageRankParams::default());
    }
    if args.len() > 1 {
        return Err(ExpressionError::function_error(format!(
            "pagerank accepts at most one options map, got {} arguments",
            args.len()
        )));
    }
    let options = match &args[0] {
        Value::Map(map) => map,
        Value::Null(_) => return Ok(PageRankParams::default()),
        _ => {
            return Err(ExpressionError::type_error(
                "pagerank options must be a map",
            ))
        }
    };
    let mut params = PageRankParams::default();
    for (key, value) in options.iter() {
        let key = key
            .string_value()
            .ok_or_else(|| ExpressionError::type_error("pagerank options require string keys"))?;
        match key {
            "damping" | "damping_factor" | "dampingFactor" => {
                params.damping_factor = value_as_f64(value).ok_or_else(|| {
                    ExpressionError::type_error("pagerank damping must be a number")
                })?;
            }
            "maxIter" | "max_iter" | "maxIterations" | "max_iterations" => {
                params.max_iterations = value_as_u64(value).ok_or_else(|| {
                    ExpressionError::type_error("pagerank maxIter must be a non-negative integer")
                })? as usize;
            }
            "tolerance" | "tol" => {
                params.tolerance = value_as_f64(value).ok_or_else(|| {
                    ExpressionError::type_error("pagerank tolerance must be a number")
                })?;
            }
            "weight" | "weight_attribute" | "weightAttribute" => {
                params.weight_attribute = Some(
                    value
                        .string_value()
                        .ok_or_else(|| {
                            ExpressionError::type_error("pagerank weight must be a string")
                        })?
                        .to_string(),
                );
            }
            other => {
                return Err(ExpressionError::function_error(format!(
                    "unknown pagerank option: {other}"
                )));
            }
        }
    }
    if !params.damping_factor.is_finite()
        || params.damping_factor <= 0.0
        || params.damping_factor >= 1.0
    {
        return Err(ExpressionError::function_error(
            "pagerank damping must be in (0, 1)",
        ));
    }
    if params.max_iterations == 0 {
        return Err(ExpressionError::function_error(
            "pagerank maxIter must be >= 1",
        ));
    }
    if !params.tolerance.is_finite() || params.tolerance <= 0.0 {
        return Err(ExpressionError::function_error(
            "pagerank tolerance must be a positive finite number",
        ));
    }
    Ok(params)
}

fn edge_weight(edge: &linkrs_core::vertex_edge_path::Edge, attribute: Option<&str>) -> f64 {
    let Some(attribute) = attribute else {
        return 1.0;
    };
    match edge.get_property(attribute).and_then(value_as_f64) {
        Some(weight) if weight.is_finite() && weight > 0.0 => weight,
        Some(weight) if !weight.is_finite() || weight <= 0.0 => 0.0,
        Some(_) => 0.0,
        None => 1.0,
    }
}

pub(crate) fn execute_pagerank_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let params = parse_pagerank_params(args)?;
    let reader = storage.storage.read();
    let all_vertices = reader
        .scan_vertices(&storage.space)
        .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
    drop(reader);

    let vertex_count = all_vertices.len();
    if vertex_count == 0 {
        return Ok(Value::map(std::collections::HashMap::new()));
    }

    use std::collections::HashMap;

    let vertex_ids: Vec<VertexId> = all_vertices.iter().map(|v| v.vid).collect();
    let mut vid_to_index: HashMap<VertexId, usize> = HashMap::new();
    for (i, vid) in vertex_ids.iter().enumerate() {
        vid_to_index.insert(*vid, i);
    }

    let mut scores: Vec<f64> = vec![1.0 / vertex_count as f64; vertex_count];
    let mut out_weight_sum: Vec<f64> = vec![0.0; vertex_count];
    let mut adjacency: Vec<Vec<(usize, f64)>> = vec![Vec::new(); vertex_count];

    for vid in &vertex_ids {
        let reader = storage.storage.read();
        let edges = reader
            .get_node_edges(
                &storage.space,
                vid,
                linkrs_core::types::EdgeDirection::Out,
                &[],
            )
            .map_err(|e| ExpressionError::function_error(format!("Storage error: {}", e)))?;
        drop(reader);

        let src_index = vid_to_index[vid];
        for edge in edges {
            if let Some(&dst_index) = vid_to_index.get(&edge.dst) {
                let weight = edge_weight(&edge, params.weight_attribute.as_deref());
                if weight > 0.0 {
                    adjacency[src_index].push((dst_index, weight));
                    out_weight_sum[src_index] += weight;
                }
            }
        }
    }

    for _ in 0..params.max_iterations {
        let mut new_scores: Vec<f64> = vec![0.0; vertex_count];
        let mut dangling_sum: f64 = 0.0;

        for i in 0..vertex_count {
            if out_weight_sum[i] <= 0.0 {
                dangling_sum += scores[i];
            }
        }

        let base = (1.0 - params.damping_factor) / vertex_count as f64
            + params.damping_factor * dangling_sum / vertex_count as f64;
        for score in new_scores.iter_mut() {
            *score = base;
        }

        for i in 0..vertex_count {
            if out_weight_sum[i] > 0.0 {
                let source_mass = scores[i] / out_weight_sum[i];
                for &(j, weight) in &adjacency[i] {
                    new_scores[j] += params.damping_factor * source_mass * weight;
                }
            }
        }

        let mut diff: f64 = 0.0;
        for i in 0..vertex_count {
            diff += (new_scores[i] - scores[i]).abs();
        }

        scores = new_scores;

        if diff < params.tolerance {
            break;
        }
    }

    let mut result: HashMap<String, Value> = HashMap::new();
    for (i, vid) in vertex_ids.iter().enumerate() {
        let vid_str = vid.to_string();
        result.insert(vid_str, Value::Double(scores[i]));
    }

    Ok(Value::string_map(result))
}

fn parse_ppr_seed_entry(value: &Value) -> Result<(VertexId, f64), ExpressionError> {
    match value {
        Value::Vertex(v) => Ok((v.vid.clone(), 1.0)),
        Value::SmallInt(id) => VertexId::try_from_int64(*id as i64)
            .map(|vid| (vid, 1.0))
            .map_err(|e| ExpressionError::type_error(e.to_string())),
        Value::Int(id) => VertexId::try_from_int64(*id as i64)
            .map(|vid| (vid, 1.0))
            .map_err(|e| ExpressionError::type_error(e.to_string())),
        Value::BigInt(id) => VertexId::try_from_int64(*id)
            .map(|vid| (vid, 1.0))
            .map_err(|e| ExpressionError::type_error(e.to_string())),
        Value::String(text) => VertexId::try_from_string(text.as_str())
            .map(|vid| (vid, 1.0))
            .map_err(|e| ExpressionError::type_error(e.to_string())),
        Value::List(list) if list.values.len() == 1 || list.values.len() == 2 => {
            let (vid, _) = parse_ppr_seed_entry(&list.values[0])?;
            let weight = if list.values.len() == 2 {
                value_as_f64(&list.values[1]).ok_or_else(|| {
                    ExpressionError::type_error("ppr seed weight must be a number")
                })?
            } else {
                1.0
            };
            Ok((vid, weight))
        }
        Value::Map(map) => {
            let mut id_value: Option<&Value> = None;
            let mut weight = 1.0;
            for (key, entry) in map.iter() {
                match key.string_value() {
                    Some("id" | "vid" | "vertex") => id_value = Some(entry),
                    Some("weight") => {
                        weight = value_as_f64(entry).ok_or_else(|| {
                            ExpressionError::type_error("ppr seed weight must be a number")
                        })?;
                    }
                    _ => {}
                }
            }
            let id_value = id_value.ok_or_else(|| {
                ExpressionError::type_error("ppr seed map requires an 'id' entry")
            })?;
            let (vid, _) = parse_ppr_seed_entry(id_value)?;
            Ok((vid, weight))
        }
        _ => Err(ExpressionError::type_error(
            "ppr seeds must be vertex ids, vertices, [id, weight] lists, or {id, weight} maps",
        )),
    }
}

fn parse_ppr_options(
    args: &[Value],
) -> Result<(Vec<(VertexId, f64)>, crate::ppr::PprParams), ExpressionError> {
    if args.len() != 1 {
        return Err(ExpressionError::function_error(format!(
            "ppr requires exactly one options map, got {} arguments",
            args.len()
        )));
    }
    let options = match &args[0] {
        Value::Map(map) => map,
        _ => return Err(ExpressionError::type_error("ppr options must be a map")),
    };
    let mut seeds: Option<Vec<(VertexId, f64)>> = None;
    let mut params = crate::ppr::PprParams::default();
    let need_number = |key: &str, value: &Value| -> Result<f64, ExpressionError> {
        value_as_f64(value)
            .ok_or_else(|| ExpressionError::type_error(format!("ppr {key} must be a number")))
    };
    for (key, value) in options.iter() {
        let key = key
            .string_value()
            .ok_or_else(|| ExpressionError::type_error("ppr options require string keys"))?;
        match key {
            "seeds" => {
                let list = match value {
                    Value::List(list) => list,
                    _ => return Err(ExpressionError::type_error("ppr seeds must be a list")),
                };
                let mut parsed = Vec::with_capacity(list.values.len());
                for entry in &list.values {
                    parsed.push(parse_ppr_seed_entry(entry)?);
                }
                seeds = Some(parsed);
            }
            "restart" | "alpha" | "restart_probability" | "restartProbability" => {
                params.restart = need_number("restart", value)?;
            }
            "maxIter" | "max_iter" | "maxIterations" | "max_iterations" | "iters" => {
                params.max_iterations = value_as_u64(value).ok_or_else(|| {
                    ExpressionError::type_error("ppr maxIter must be a non-negative integer")
                })? as usize;
            }
            "tolerance" | "tol" => {
                params.tolerance = need_number("tolerance", value)?;
            }
            "max_hops" | "maxHops" | "hops" => {
                params.max_hops = value_as_u64(value).ok_or_else(|| {
                    ExpressionError::type_error("ppr max_hops must be a non-negative integer")
                })? as usize;
            }
            "reverse_factor" | "reverseFactor" => {
                params.reverse_factor = need_number("reverse_factor", value)?;
            }
            "edge_types" | "edgeTypes" => {
                let list = match value {
                    Value::List(list) => list,
                    _ => {
                        return Err(ExpressionError::type_error(
                            "ppr edge_types must be a list of strings",
                        ))
                    }
                };
                let mut types = Vec::with_capacity(list.values.len());
                for entry in &list.values {
                    types.push(
                        entry
                            .string_value()
                            .ok_or_else(|| {
                                ExpressionError::type_error(
                                    "ppr edge_types entries must be strings",
                                )
                            })?
                            .to_string(),
                    );
                }
                params.edge_types = Some(types);
            }
            "edge_type_weights" | "edgeTypeWeights" => {
                let map = match value {
                    Value::Map(map) => map,
                    _ => {
                        return Err(ExpressionError::type_error(
                            "ppr edge_type_weights must be a map",
                        ))
                    }
                };
                for (type_key, type_value) in map.iter() {
                    let edge_type = type_key.string_value().ok_or_else(|| {
                        ExpressionError::type_error("ppr edge_type_weights keys must be strings")
                    })?;
                    params.edge_type_weights.insert(
                        edge_type.to_string(),
                        need_number("edge_type_weights", type_value)?,
                    );
                }
            }
            "weight" | "weight_attribute" | "weightAttribute" => {
                params.weight_attribute = Some(
                    value
                        .string_value()
                        .ok_or_else(|| ExpressionError::type_error("ppr weight must be a string"))?
                        .to_string(),
                );
            }
            "min_score" | "minScore" => {
                params.min_score = need_number("min_score", value)?;
            }
            "limit" => {
                params.limit = value_as_u64(value).ok_or_else(|| {
                    ExpressionError::type_error("ppr limit must be a non-negative integer")
                })? as usize;
            }
            "max_vertices" | "maxVertices" => {
                params.max_vertices = value_as_u64(value).ok_or_else(|| {
                    ExpressionError::type_error("ppr max_vertices must be a non-negative integer")
                })? as usize;
            }
            other => {
                return Err(ExpressionError::function_error(format!(
                    "unknown ppr option: {other}"
                )));
            }
        }
    }
    let seeds =
        seeds.ok_or_else(|| ExpressionError::function_error("ppr requires a 'seeds' option"))?;
    params.validate().map_err(ExpressionError::function_error)?;
    Ok((seeds, params))
}

pub(crate) fn execute_ppr_with_storage(
    args: &[Value],
    storage: &GraphStorageRef,
) -> Result<Value, ExpressionError> {
    let (seeds, params) = parse_ppr_options(args)?;
    let reader = storage.storage.read();
    let fetch_edges = |vid: &VertexId| {
        reader
            .get_node_edges(
                &storage.space,
                vid,
                linkrs_core::types::EdgeDirection::Both,
                &[],
            )
            .map_err(|e| format!("Storage error: {e}"))
    };
    let hits = crate::ppr::run_ppr(&seeds, &params, &fetch_edges)
        .map_err(ExpressionError::function_error)?;
    drop(reader);

    let rows: Vec<Value> = hits
        .iter()
        .map(|hit| {
            let mut row: std::collections::HashMap<String, Value> =
                std::collections::HashMap::new();
            row.insert("vertex".to_string(), Value::string(hit.vertex.to_string()));
            row.insert("score".to_string(), Value::Double(hit.score));
            row.insert("hop".to_string(), Value::BigInt(hit.hop as i64));
            row.insert(
                "path".to_string(),
                Value::list(List {
                    values: hit
                        .path
                        .iter()
                        .map(|vid| Value::string(vid.to_string()))
                        .collect(),
                }),
            );
            row.insert(
                "via".to_string(),
                Value::list(List {
                    values: hit.via.iter().cloned().map(Value::string).collect(),
                }),
            );
            Value::string_map(row)
        })
        .collect();
    Ok(Value::list(List { values: rows }))
}

#[cfg(test)]
mod ppr_options_tests {
    use super::*;
    use std::collections::HashMap;

    fn options_map(entries: Vec<(&str, Value)>) -> Value {
        let map: HashMap<Value, Value> = entries
            .into_iter()
            .map(|(k, v)| (Value::string(k), v))
            .collect();
        Value::Map(Box::new(map))
    }

    #[test]
    fn parse_ppr_options_reads_seeds_and_tunables() {
        let args = vec![options_map(vec![
            (
                "seeds",
                Value::list(List {
                    values: vec![
                        Value::BigInt(1),
                        Value::list(List {
                            values: vec![Value::BigInt(2), Value::Double(2.5)],
                        }),
                        options_map(vec![("id", Value::string("3")), ("weight", Value::Int(2))]),
                    ],
                }),
            ),
            ("alpha", Value::Double(0.45)),
            ("max_hops", Value::Int(2)),
            ("reverse_factor", Value::Double(0.5)),
            (
                "edge_types",
                Value::list(List {
                    values: vec![Value::string("knows")],
                }),
            ),
            (
                "edge_type_weights",
                options_map(vec![("knows", Value::Double(2.0))]),
            ),
        ])];
        let (seeds, params) = parse_ppr_options(&args).expect("options parse");
        assert_eq!(seeds.len(), 3);
        assert_eq!(seeds[1].1, 2.5);
        assert_eq!(seeds[2].1, 2.0);
        assert_eq!(params.restart, 0.45);
        assert_eq!(params.max_hops, 2);
        assert_eq!(params.reverse_factor, 0.5);
        assert_eq!(params.edge_types, Some(vec!["knows".to_string()]));
        assert_eq!(params.edge_type_weights.get("knows"), Some(&2.0));
    }

    #[test]
    fn parse_ppr_options_rejects_missing_seeds_and_unknown_keys() {
        let no_seeds = vec![options_map(vec![("alpha", Value::Double(0.2))])];
        assert!(parse_ppr_options(&no_seeds).is_err());
        let unknown = vec![options_map(vec![
            (
                "seeds",
                Value::list(List {
                    values: vec![Value::BigInt(1)],
                }),
            ),
            ("bogus", Value::Int(1)),
        ])];
        assert!(parse_ppr_options(&unknown).is_err());
        let bad_restart = vec![options_map(vec![
            (
                "seeds",
                Value::list(List {
                    values: vec![Value::BigInt(1)],
                }),
            ),
            ("restart", Value::Double(1.0)),
        ])];
        assert!(parse_ppr_options(&bad_restart).is_err());
    }
}
