//! Unary, blocking, graph-pattern and recursive-fragment spec builders.

use crate::executor::base::ExecutionContext;
use crate::executor::build_error::PlanBuildError;
use crate::executor::streaming::operators::spec::{
    BlockingSpec, GraphSpec, RecursiveFragmentSpec, UnarySpec,
};
use crate::executor::streaming::subquery::SubqueryRunnerSpec;
use crate::planning::plan::core::nodes::base::plan_node_enum::PlanNodeEnum;
use crate::planning::plan::core::nodes::base::plan_node_traits::{PlanNode, SingleInputNode};
use linkrs_core::types::expr::Expression;
use linkrs_core::types::operators::AggregateFunction;

use super::contextual_to_expression;

pub(in crate::executor::streaming::plan::arena_builder) fn build_filter_spec(
    node: &crate::planning::plan::core::nodes::operation::filter_node::FilterNode,
    subquery_runners: Vec<SubqueryRunnerSpec>,
) -> Result<UnarySpec, PlanBuildError> {
    let condition = node.condition();
    let predicate = contextual_to_expression(condition)?;
    Ok(UnarySpec::Filter {
        predicate,
        subquery_runners,
    })
}

/// Build the storage-backed `AppendVertices` unary spec from the plan node.
///
/// The vertex to fetch is resolved per input row: the node's
/// `src_expression` takes precedence, falling back to `input_var` as a
/// row-column reference.  The appended columns are the flat
/// `{entity_var}.{prop}` names (or a single `{entity_var}` full-vertex
/// column when no properties are demanded).
pub(in crate::executor::streaming::plan::arena_builder) fn build_append_vertices_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::AppendVerticesNode,
    exec_ctx: &ExecutionContext,
) -> Result<UnarySpec, PlanBuildError> {
    let entity_expr = if let Some(src) = node.src_expression() {
        contextual_to_expression(src)?
    } else if let Some(input_var) = node.input_var() {
        Expression::Variable(input_var.to_string())
    } else {
        return Err(PlanBuildError::capability(
            "append_vertices_entity",
            "AppendVertices requires an entity expression (src_expression or input_var)",
        ));
    };
    let entity_var = node
        .node_alias()
        .map(|s| s.to_string())
        .or_else(|| node.col_names().first().cloned())
        .unwrap_or_else(|| node.vertex_tag().to_string());
    let prop_names: Vec<String> = node
        .vertex_props()
        .iter()
        .flat_map(|tp| tp.props.iter().cloned())
        .collect();
    Ok(UnarySpec::AppendVertices {
        space_name: exec_ctx.space_name.clone().unwrap_or_default(),
        tag: node.vertex_tag().to_string(),
        entity_var,
        entity_expr,
        prop_names,
    })
}

/// Name of the single column a count-only expand emits (the per-chunk edge
/// count).  The count-only aggregate above rewrites `COUNT` to
/// `SUM(_expand_count)` over this column.
pub(in crate::executor::streaming::plan::arena_builder) const COUNT_ONLY_COLUMN: &str =
    "_expand_count";

/// Walk down from `node` through consecutive `Project` operators to find a
/// `count_only`-annotated `ExpandAll`.  Any other operator (including a
/// `Filter`) interrupts the walk and returns `None`.
///
/// The optimizer's `ExpandPushdown` batch only sets `count_only` when the
/// chain between the expand and its count-only aggregate consists of pure
/// `Project` pass-throughs, so a successful walk guarantees the count column
/// flows untouched into the aggregate.
pub(in crate::executor::streaming::plan::arena_builder) fn count_only_expand_below(
    node: &PlanNodeEnum,
) -> Option<crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode> {
    let mut current = node;
    loop {
        match current {
            PlanNodeEnum::Project(project) => current = project.input(),
            PlanNodeEnum::ExpandAll(expand) if expand.count_only() => return Some(expand.clone()),
            _ => return None,
        }
    }
}

/// Whether the aggregate node is a simple count-only aggregate: no GROUP BY
/// keys, no per-aggregate FILTERs, and all aggregate functions are COUNT.
/// This pattern allows the upstream ExpandAll to skip materializing output
/// rows entirely. Any FILTER keeps the normal plan so the predicate is
/// evaluated per row instead of being folded away.
pub(in crate::executor::streaming::plan::arena_builder) fn is_count_only_aggregate(
    agg: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
) -> bool {
    agg.group_keys().is_empty()
        && !agg.aggregation_functions().is_empty()
        && agg.aggregation_filters().iter().all(|f| f.is_none())
        && agg
            .aggregation_functions()
            .iter()
            .all(|f| matches!(f, linkrs_core::types::operators::AggregateFunction::Count))
}

/// Collapsed metadata-count request proven equal to the seed-driven sum.
///
/// The arena builder skips the whole input chain and emits one count row
/// from storage instead; the aggregate above is rewritten to sum it like
/// the count-only expand tail.
pub(in crate::executor::streaming::plan::arena_builder) enum MetadataCount {
    Vertices {
        space: String,
        tag: Option<String>,
    },
    Edges {
        space: String,
        edge_type: String,
        direction: linkrs_core::EdgeDirection,
    },
}

/// Detect a pure-count aggregate whose input chain folds into one metadata
/// count. Walks through value-only `Project` pass-throughs (bare variable
/// or literal columns, no subqueries) down to a pure scan or a pure
/// chain-tail expand over a pure scan. Any `Filter`, grouping, distinct,
/// aggregate filter, limit, recursion, subquery or write-shaped node
/// refuses the fold and keeps the normal plan.
///
/// Storage gates run against the bound handle: write transactions refuse
/// (their staged rows are invisible to metadata counts), unknown
/// tags/types refuse, and any TTL on the counted path refuses (expiry is
/// decided at decode time). All checks re-verify at execution through the
/// same snapshot, so a concurrent schema change fails loudly instead of
/// miscounting.
pub(in crate::executor::streaming::plan::arena_builder) fn metadata_count_below(
    agg: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
    exec_ctx: &ExecutionContext,
) -> Option<MetadataCount> {
    if !is_plain_global_count(agg) {
        return None;
    }
    let storage = exec_ctx.storage.as_ref()?;
    let reader = storage.read();
    // Staged-write gate: explicit write transactions (and autocommit group
    // mode, which shares staging across statements) may hold uncommitted
    // rows that table walks cannot see while scans merge them in, so they
    // keep the normal plan. Plain autocommit statements cannot stage
    // anything the scan would see: the statement itself is a pure read,
    // and earlier statements are already committed.
    // The same predicate feeds the plan-cache key, so a plain-read plan
    // carrying this optimization is never reused in a write context.
    if crate::context::staged_writes_visible(reader.operation_context().as_deref()) {
        return None;
    }
    let space = exec_ctx.space_name.clone().unwrap_or_default();
    let mut current = agg.input();
    let mut filters = Vec::new();
    loop {
        match current {
            PlanNodeEnum::Project(project) => {
                if !project.subqueries().is_empty() || !project_columns_value_only(project) {
                    return None;
                }
                current = project.input();
            }
            PlanNodeEnum::Filter(filter) => {
                if !filter.subqueries().is_empty() {
                    return None;
                }
                filters.push(filter);
                current = filter.input();
            }
            PlanNodeEnum::ScanVertices(scan) => {
                return metadata_vertex_count(scan, agg, &*reader, &space, &filters);
            }
            PlanNodeEnum::ExpandAll(expand) => {
                return metadata_edge_count(expand, agg, &*reader, &space, &filters);
            }
            _ => return None,
        }
    }
}

/// Strict global-count shape: no grouping of any kind, no distinct, no
/// aggregate filters, every function a `COUNT`. Per-argument nullability is
/// checked against the chain terminal by the caller.
fn is_plain_global_count(
    agg: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
) -> bool {
    if !agg.group_keys().is_empty()
        || !agg.grouping_sets().is_empty()
        || agg.group_key_exprs().is_some_and(|exprs| !exprs.is_empty())
    {
        return false;
    }
    let funcs = agg.aggregation_functions();
    if funcs.is_empty()
        || funcs.len() != agg.aggregation_args().len()
        || agg.aggregation_distinct().iter().any(|d| *d)
        || agg.aggregation_filters().iter().any(|f| f.is_some())
    {
        return false;
    }
    funcs.iter().all(|func| {
        matches!(
            func,
            linkrs_core::types::operators::AggregateFunction::Count
        )
    })
}

/// Projects on a metadata chain compute nothing: every column is a bare
/// variable or a literal, so skipping the project drops no values, no
/// errors and no rows. Anything else keeps the normal plan.
fn project_columns_value_only(
    project: &crate::planning::plan::core::nodes::operation::project_node::ProjectNode,
) -> bool {
    !project.columns().is_empty()
        && project.columns().iter().all(|col| {
            col.expression
                .expression()
                .map(|meta| {
                    matches!(
                        meta.inner(),
                        Expression::Variable(_) | Expression::Literal(_)
                    )
                })
                .unwrap_or(false)
        })
}

/// Whether a `COUNT` argument counts every logical row without evaluation:
/// empty args, the star literal, or a bare variable proven non-null by the
/// chain terminal. Anything else (nullable expressions, constants that
/// could be null) keeps the normal plan.
fn is_row_count_arg(arg: &[Expression], non_null_vars: &[&str]) -> bool {
    if arg.is_empty()
        || crate::executor::streaming::operators::blocking::helpers::count_star_arg(arg)
    {
        return true;
    }
    matches!(arg, [Expression::Variable(var)] if non_null_vars.contains(&var.as_str()))
}

/// Filters on a metadata chain must all be scan-implied tag checks: every
/// conjunct is `contains(labels(var), 'Tag')` naming the scan's own tag
/// and variable. Such filters drop nothing, so skipping them with the
/// chain preserves the row count. Untagged scans admit no filter at all.
fn filters_redundant_for_scan(
    filters: &[&crate::planning::plan::core::nodes::operation::filter_node::FilterNode],
    scan: &crate::planning::plan::core::nodes::access::graph_scan_node::ScanVerticesNode,
) -> bool {
    filters.iter().all(|filter| {
        let Some(meta) = filter.condition().expression() else {
            return false;
        };
        // A constant-true residual (left by tag-conjunct elimination) drops
        // nothing, exactly like a scan-implied tag check.
        if matches!(
            meta.inner(),
            Expression::Literal(linkrs_core::Value::Bool(true))
        ) {
            return true;
        }
        // Untagged scans admit no tag-anchored check: any label conjunct
        // there restricts the rows and stays on the normal plan.
        let Some(tag) = scan.tag() else {
            return false;
        };
        let conjuncts = crate::planning::scan_predicate::split_conjuncts(meta.inner());
        !conjuncts.is_empty()
            && conjuncts.iter().all(|conjunct| {
                match crate::optimizer::heuristic::predicate_pushdown::eliminate_redundant_tag_filter::tag_membership(
                    conjunct,
                ) {
                    Some((var, conj_tag)) => {
                        conj_tag == *tag
                            && (scan.output_var() == Some(var.as_str())
                                || scan.col_names().iter().any(|name| name == &var))
                    }
                    None => false,
                }
            })
    })
}

/// Vertex terminal: pure tag scan (or untagged whole-space scan) feeding a
/// global count of the scan variable. The scan variable is non-null on
/// every scanned row, so counting it equals the row count.
fn metadata_vertex_count(
    scan: &crate::planning::plan::core::nodes::access::graph_scan_node::ScanVerticesNode,
    agg: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
    reader: &dyn crate::storage::QueryStorage,
    space: &str,
    filters: &[&crate::planning::plan::core::nodes::operation::filter_node::FilterNode],
) -> Option<MetadataCount> {
    if scan.filter().is_some() || scan.limit().is_some() {
        return None;
    }
    if !filters_redundant_for_scan(filters, scan) {
        return None;
    }
    if let Some(tag) = scan.tag() {
        if crate::cte::is_cte_tag(tag) {
            return None;
        }
        let info = reader.get_tag(space, tag).ok()??;
        if linkrs_core::types::ttl::has_valid_ttl(info.ttl_duration, info.ttl_col.as_deref()) {
            return None;
        }
    } else {
        let tags = reader.list_tags(space).ok()?;
        if tags.iter().any(|info| {
            linkrs_core::types::ttl::has_valid_ttl(info.ttl_duration, info.ttl_col.as_deref())
        }) {
            return None;
        }
    }
    let scan_vars: Vec<&str> = scan.col_names().iter().map(String::as_str).collect();
    let ok = agg
        .aggregation_args()
        .iter()
        .all(|arg| is_row_count_arg(arg, &scan_vars));
    if !ok {
        return None;
    }
    Some(MetadataCount::Vertices {
        space: space.to_string(),
        tag: scan.tag().cloned(),
    })
}

/// Edge terminal: chain-tail count-only expand fed directly by a pure
/// source scan. Inherits the optimizer's single-step, filter-free,
/// demand-free shape proof through `count_only`, then adds the metadata
/// gates: one typed edge type, directed walk, no path semantics, no
/// sampling, schema endpoint tags matching the pattern (or untagged
/// wildcards), and no TTL on the edge type or the counted endpoint tag.
/// The counted variable may be the edge or the destination: each is
/// non-null on every expanded row of the inner match.
fn metadata_edge_count(
    expand: &crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode,
    agg: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
    reader: &dyn crate::storage::QueryStorage,
    space: &str,
    filters: &[&crate::planning::plan::core::nodes::operation::filter_node::FilterNode],
) -> Option<MetadataCount> {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    // The optimizer's count-only proof covers the aggregate-to-expand
    // segment (pure project pass-throughs only), so no filter may sit
    // above the expand here; seed-side filters below it are validated
    // against the source scan instead.
    if !filters.is_empty() {
        return None;
    }
    if !expand.count_only()
        || expand.any_edge_type()
        || expand.edge_types().len() != 1
        || expand.path_semantic().is_some()
        || expand.sample()
        || expand.join_input()
        || !expand.src_vids().is_empty()
        || expand.filter().is_some()
    {
        return None;
    }
    if expand.step_limit().unwrap_or(1) != 1 || expand.step_limits().is_some() {
        return None;
    }
    let Ok(direction) = linkrs_core::EdgeDirection::parse(expand.direction()) else {
        return None;
    };
    if !matches!(
        direction,
        linkrs_core::EdgeDirection::Out | linkrs_core::EdgeDirection::In
    ) {
        return None;
    }
    let inputs = expand.inputs();
    if inputs.len() != 1 {
        return None;
    }
    let mut seed = &inputs[0];
    let mut seed_filters = Vec::new();
    let scan = loop {
        match seed {
            PlanNodeEnum::ScanVertices(scan) => break scan,
            PlanNodeEnum::Filter(filter) => {
                if !filter.subqueries().is_empty() {
                    return None;
                }
                seed_filters.push(filter);
                seed = filter.input();
            }
            _ => return None,
        }
    };
    if scan.filter().is_some() || scan.limit().is_some() {
        return None;
    }
    if !filters_redundant_for_scan(&seed_filters, scan) {
        return None;
    }
    if let Some(tag) = scan.tag() {
        if crate::cte::is_cte_tag(tag) {
            return None;
        }
    }
    let edge_type = &expand.edge_types()[0];
    let info = reader.get_edge_type(space, edge_type).ok()??;
    if info.src_tag_name.is_empty() || info.dst_tag_name.is_empty() {
        return None;
    }
    if linkrs_core::types::ttl::has_valid_ttl(info.ttl_duration, info.ttl_col.as_deref()) {
        return None;
    }
    let schema_src = info.src_tag_name.as_str();
    let schema_dst = info.dst_tag_name.as_str();
    let seed_matches = match direction {
        linkrs_core::EdgeDirection::Out => scan.tag().is_none_or(|tag| tag == schema_src),
        linkrs_core::EdgeDirection::In => scan.tag().is_none_or(|tag| tag == schema_dst),
        linkrs_core::EdgeDirection::Both => false,
    };
    if !seed_matches {
        return None;
    }
    let endpoint_tag = if matches!(direction, linkrs_core::EdgeDirection::Out) {
        schema_src
    } else {
        schema_dst
    };
    if let Some(tag_info) = reader.get_tag(space, endpoint_tag).ok()? {
        if linkrs_core::types::ttl::has_valid_ttl(
            tag_info.ttl_duration,
            tag_info.ttl_col.as_deref(),
        ) {
            return None;
        }
    }
    let (Some(edge_var), Some(dst_var)) = (expand.col_names().get(1), expand.col_names().get(2))
    else {
        return None;
    };
    // Seed-variable counts never enter the count-only tail (the optimizer
    // only proves edge/destination counts), so only those two plus the star
    // and empty forms are row-counting here.
    let non_null = [edge_var.as_str(), dst_var.as_str()];
    let ok = agg
        .aggregation_args()
        .iter()
        .all(|arg| is_row_count_arg(arg, &non_null));
    if !ok {
        return None;
    }
    Some(MetadataCount::Edges {
        space: space.to_string(),
        edge_type: edge_type.clone(),
        direction,
    })
}

/// Aggregate spec for a collapsed metadata chain: every `COUNT` sums the
/// single count row the metadata source emits, exactly like the count-only
/// expand tail rewrite. Grouping is empty by construction.
pub(in crate::executor::streaming::plan::arena_builder) fn build_metadata_count_aggregate_spec(
    node: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
) -> Result<BlockingSpec, PlanBuildError> {
    let aggregate_functions: Vec<(AggregateFunction, Vec<Expression>)> = node
        .aggregation_functions()
        .iter()
        .map(|_| {
            (
                AggregateFunction::Sum,
                vec![Expression::Variable(COUNT_ONLY_COLUMN.to_string())],
            )
        })
        .collect();
    Ok(BlockingSpec::Aggregate {
        group_by_expressions: Vec::new(),
        aggregate_functions,
        aggregate_filters: node.aggregation_filters().to_vec(),
        output_col_names: node.col_names().to_vec(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_project_spec(
    node: &crate::planning::plan::core::nodes::operation::project_node::ProjectNode,
    subquery_runners: Vec<SubqueryRunnerSpec>,
) -> Result<UnarySpec, PlanBuildError> {
    // A Project sitting directly above a count_only expand only forwards the
    // aggregate argument of a count-only aggregate.  Replace it with a
    // pass-through of the expand's single count column so the count flows
    // unchanged into the rewritten `SUM(_expand_count)` aggregate.
    if let Some(expand) = count_only_expand_below(node.input()) {
        if project_forwards_expand_dst(node, &expand) {
            return Ok(UnarySpec::Project {
                output_expressions: vec![Expression::Variable(COUNT_ONLY_COLUMN.to_string())],
                output_col_names: vec![COUNT_ONLY_COLUMN.to_string()],
                output_col_types: vec![linkrs_core::DataType::Int],
                subquery_runners,
                emit_rowless: false,
                identity_as_unit: false,
            });
        }
    }
    let columns = node.columns();
    let output_expressions: Vec<Expression> = columns
        .iter()
        .map(|col| contextual_to_expression(&col.expression))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UnarySpec::Project {
        output_expressions,
        output_col_names: node.col_names().to_vec(),
        output_col_types: node.column_types().to_vec(),
        subquery_runners,
        emit_rowless: node.emit_rowless(),
        identity_as_unit: node.col_names().len() > 1,
    })
}

/// True when every column of `project` is a bare reference to the count-only
/// expand's counted variable (either the edge or the destination slot, both
/// equal the expanded row count for a closed-loop tail).
fn project_forwards_expand_dst(
    project: &crate::planning::plan::core::nodes::operation::project_node::ProjectNode,
    expand: &crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode,
) -> bool {
    let Some(edge_var) = expand.col_names().get(1) else {
        return false;
    };
    let Some(dst_var) = expand.col_names().get(2) else {
        return false;
    };
    !project.columns().is_empty()
        && project.columns().iter().all(|col| {
            col.expression
                .expression()
                .and_then(|meta| {
                    if let Expression::Variable(var) = meta.inner() {
                        Some(var.as_str() == edge_var || var.as_str() == dst_var)
                    } else if let Expression::Literal(value) = meta.inner() {
                        Some(
                        crate::executor::streaming::operators::blocking::helpers::is_star_literal(
                            value,
                        ),
                    )
                    } else {
                        None
                    }
                })
                .unwrap_or(false)
        })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_limit_spec(
    node: &crate::planning::plan::core::nodes::operation::sort_node::LimitNode,
) -> Result<UnarySpec, PlanBuildError> {
    let offset = u32::try_from(node.offset()).map_err(|_| {
        PlanBuildError::missing_value("Limit", node.id(), "offset", "Limit offset must fit in u32")
    })?;
    let limit = if node.is_unbounded() {
        u32::MAX
    } else {
        u32::try_from(node.count()).map_err(|_| {
            PlanBuildError::missing_value(
                "Limit",
                node.id(),
                "count",
                "Limit count must fit in u32",
            )
        })?
    };
    Ok(UnarySpec::Limit { offset, limit })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_sample_spec(
    node: &crate::planning::plan::core::nodes::operation::sample_node::SampleNode,
) -> Result<UnarySpec, PlanBuildError> {
    let count = if node.count() > 0 {
        node.count() as u64
    } else {
        return Err(PlanBuildError::missing_value(
            "Sample",
            node.id(),
            "count",
            "Sample count must be positive",
        ));
    };
    Ok(UnarySpec::Sample { count })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_assign_spec(
    node: &crate::planning::plan::core::nodes::graph_operations::graph_operations_node::AssignNode,
    subquery_runners: Vec<SubqueryRunnerSpec>,
) -> Result<UnarySpec, PlanBuildError> {
    let assignments: Vec<(String, Expression)> = node
        .assignments()
        .iter()
        .filter_map(|(name, expr)| expr.get_expression().map(|e| (name.clone(), e)))
        .collect();
    Ok(UnarySpec::Assign {
        assignments,
        subquery_runners,
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_unwind_spec(
    node: &crate::planning::plan::core::nodes::graph_operations::graph_operations_node::UnwindNode,
) -> Result<UnarySpec, PlanBuildError> {
    Ok(UnarySpec::Unwind {
        unwind_column: node.alias().to_string(),
        list_expression: node.list_expression().get_expression(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_flatten_spec(
    node: &crate::planning::plan::core::nodes::operation::flatten_node::FlattenNode,
) -> Result<UnarySpec, PlanBuildError> {
    Ok(UnarySpec::Flatten {
        group_pos: node.group_pos(),
        group_columns: node.group_columns().to_vec(),
        expected_groups: node.expected_groups(),
    })
}

// ── Blocking spec builders ────────────────────────────────────────────────────

pub(in crate::executor::streaming::plan::arena_builder) fn build_sort_spec(
    node: &crate::planning::plan::core::nodes::operation::sort_node::SortNode,
) -> Result<BlockingSpec, PlanBuildError> {
    let sort_items = node.sort_items();
    if sort_items.is_empty() {
        return Err(PlanBuildError::unsupported(
            "Sort",
            node.id(),
            "empty sort items",
        ));
    }
    let (sort_expressions, sort_directions) = sort_items_to_expressions(sort_items)?;
    Ok(BlockingSpec::Sort {
        sort_expressions,
        sort_directions,
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_aggregate_spec(
    node: &crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode,
) -> Result<BlockingSpec, PlanBuildError> {
    let group_keys = node.group_keys();
    let group_by_expressions: Vec<Expression> = group_keys
        .iter()
        .map(|key| Expression::Variable(key.clone()))
        .collect();
    let count_only =
        is_count_only_aggregate(node) && count_only_expand_below(node.input()).is_some();
    let agg_functions = node.aggregation_functions();
    let agg_args = node.aggregation_args();
    let aggregate_functions: Vec<(AggregateFunction, Vec<Expression>)> = agg_functions
        .iter()
        .enumerate()
        .map(|(i, func)| {
            if count_only {
                // The input is a count_only expand emitting one per-chunk edge
                // count per chunk.  Sum those counts instead of counting rows.
                return (
                    AggregateFunction::Sum,
                    vec![Expression::Variable(COUNT_ONLY_COLUMN.to_string())],
                );
            }
            let args = agg_args.get(i).cloned().unwrap_or_default();
            (*func, args)
        })
        .collect();
    Ok(BlockingSpec::Aggregate {
        group_by_expressions,
        aggregate_functions,
        aggregate_filters: node.aggregation_filters().to_vec(),
        output_col_names: node.col_names().to_vec(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_topn_spec(
    node: &crate::planning::plan::core::nodes::operation::sort_node::TopNNode,
) -> Result<BlockingSpec, PlanBuildError> {
    let sort_items = node.sort_items();
    let (sort_expressions, sort_directions) = sort_items_to_expressions(sort_items)?;
    let n = u32::try_from(node.limit()).map_err(|_| {
        PlanBuildError::unsupported(
            "TopN",
            node.id(),
            "limit must fit in u32 for physical execution",
        )
    })?;
    Ok(BlockingSpec::TopN {
        n,
        sort_expressions,
        sort_directions,
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_window_spec(
    node: &crate::planning::plan::core::nodes::graph_operations::window_node::WindowNode,
) -> Result<BlockingSpec, PlanBuildError> {
    let window_functions = node.window_functions();
    let mut window_exprs = Vec::new();
    let mut partition_by_exprs = Vec::new();
    let mut order_by_exprs = Vec::new();
    let mut order_by_directions = Vec::new();
    for wf in window_functions {
        window_exprs.push(Expression::WindowFunction {
            name: wf.name.clone(),
            args: wf.args.clone(),
            over_partition_by: wf.partition_by.clone(),
            over_order_by: wf.order_by.clone(),
            over_order_desc: wf.order_desc.clone(),
        });
        if partition_by_exprs.is_empty() {
            partition_by_exprs = wf.partition_by.clone();
        }
        if order_by_exprs.is_empty() {
            order_by_exprs = wf.order_by.clone();
            order_by_directions = wf
                .order_desc
                .iter()
                .map(|&desc| {
                    if desc {
                        crate::executor::streaming::executor::SortDirection::Descending
                    } else {
                        crate::executor::streaming::executor::SortDirection::Ascending
                    }
                })
                .collect();
        }
    }
    Ok(BlockingSpec::WindowFunction {
        window_exprs,
        partition_by_exprs,
        order_by_exprs,
        order_by_directions,
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn sort_items_to_expressions(
    items: &[crate::planning::plan::core::nodes::operation::sort_node::SortItem],
) -> Result<
    (
        Vec<Expression>,
        Vec<crate::executor::streaming::executor::SortDirection>,
    ),
    PlanBuildError,
> {
    let mut expressions = Vec::new();
    let mut directions = Vec::new();
    for item in items {
        expressions.push(item.expression.clone());
        let direction = match item.direction {
            linkrs_core::types::graph_schema::OrderDirection::Asc => {
                crate::executor::streaming::executor::SortDirection::Ascending
            }
            linkrs_core::types::graph_schema::OrderDirection::Desc => {
                crate::executor::streaming::executor::SortDirection::Descending
            }
        };
        directions.push(direction);
    }
    Ok((expressions, directions))
}

// ── Graph spec builders ───────────────────────────────────────────────────────

pub(in crate::executor::streaming::plan::arena_builder) fn build_expand_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::ExpandNode,
    _exec_ctx: &ExecutionContext,
) -> Result<GraphSpec, PlanBuildError> {
    Ok(GraphSpec::Expand {
        edge_types: node.edge_types().to_vec(),
        direction: node.direction(),
        filter_expr: node.filter().map(contextual_to_expression).transpose()?,
        col_names: node.col_names().to_vec(),
        dst_tag: node.dst_tag().unwrap_or_default().to_string(),
        src_tag: node.src_tag().unwrap_or_default().to_string(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_expand_all_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode,
    _exec_ctx: &ExecutionContext,
) -> Result<GraphSpec, PlanBuildError> {
    build_expand_all_spec_with_flags(node, _exec_ctx, node.count_only(), None, None)
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_expand_all_spec_with_flags(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode,
    _exec_ctx: &ExecutionContext,
    count_only: bool,
    packed_key_name: Option<String>,
    packed_identity_type: Option<linkrs_core::DataType>,
) -> Result<GraphSpec, PlanBuildError> {
    Ok(GraphSpec::ExpandAll {
        edge_types: node.edge_types().to_vec(),
        direction: linkrs_core::EdgeDirection::parse(node.direction())
            .map_err(|error| PlanBuildError::unsupported("ExpandAll", node.id(), error))?,
        filter_expr: node.filter().map(contextual_to_expression).transpose()?,
        col_names: node.col_names().to_vec(),
        src_vids: node.src_vids().to_vec(),
        // `step_limit == 0` is the unbounded sentinel produced by
        // `set_unbounded_steps`, so it must pass through untouched.
        step_limit: node.step_limit().unwrap_or(1),
        step_limits: node.step_limits().cloned(),
        count_only,
        emit_raw_ids: node.id_only() || node.count_only(),
        lightweight_source: node.lightweight_source(),
        path_semantic: node.path_semantic(),
        dst_tag: node.dst_tag().unwrap_or_default().to_string(),
        src_tag: node.src_tag().unwrap_or_default().to_string(),
        edge_required_props: node.edge_required_props().map(<[String]>::to_vec),
        dst_required_props: node.dst_required_props().map(<[String]>::to_vec),
        packed_key_name,
        packed_identity_type,
        closed_loop: node.closed_loop(),
        skip_rows: node.skip_rows(),
        include_empty_paths: node.include_empty_paths(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_traverse_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::TraverseNode,
    _exec_ctx: &ExecutionContext,
) -> Result<GraphSpec, PlanBuildError> {
    Ok(GraphSpec::Traverse {
        edge_types: node.edge_types().to_vec(),
        direction: node.direction(),
        min_depth: node.min_steps(),
        max_depth: node.max_steps(),
        filter_expr: node
            .e_filter()
            .or_else(|| node.v_filter())
            .map(contextual_to_expression)
            .transpose()?,
        path_semantic: node.path_semantic(),
        dst_tag: node.dst_tag().unwrap_or_default().to_string(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_bi_expand_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::BiExpandNode,
    _exec_ctx: &ExecutionContext,
) -> Result<GraphSpec, PlanBuildError> {
    Ok(GraphSpec::BiExpand {
        edge_types: node.edge_types().to_vec(),
        direction: node.left_direction(),
        dst_tag: node.dst_tag().unwrap_or_default().to_string(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_bi_traverse_spec(
    node: &crate::planning::plan::core::nodes::traversal::traversal_node::BiTraverseNode,
    _exec_ctx: &ExecutionContext,
) -> Result<GraphSpec, PlanBuildError> {
    Ok(GraphSpec::BiTraverse {
        edge_types: node.edge_types().to_vec(),
        direction: node.left_direction(),
        min_depth: node.min_hops() as u32,
        max_depth: node.max_hops() as u32,
        dst_tag: node.dst_tag().unwrap_or_default().to_string(),
    })
}

// ── Recursive fragment spec builders ─────────────────────────────────────────

pub(in crate::executor::streaming::plan::arena_builder) fn build_shortest_path_spec(
    node: &crate::planning::plan::core::nodes::traversal::path_algorithms::ShortestPathNode,
    _exec_ctx: &ExecutionContext,
) -> Result<RecursiveFragmentSpec, PlanBuildError> {
    if node.heuristic_expression().is_some() {
        return Err(PlanBuildError::capability(
            "weighted_shortest_path",
            "A* (heuristic) shortest path is not supported by the streaming executor",
        ));
    }
    // The plan carries no vertex label; the executor derives endpoint
    // labels from the edge type schema (or uses tagged vertex values) and
    // skips pairs it cannot resolve instead of fabricating empty tags.
    Ok(RecursiveFragmentSpec::ShortestPath {
        edge_types: node.edge_types().to_vec(),
        direction: linkrs_core::EdgeDirection::Both,
        max_depth: node.max_step(),
        start_vertices: node.start_vertex_ids().to_vec(),
        target_vertices: node.end_vertex_ids().to_vec(),
        vertex_tag: String::new(),
        weight: node.weight_expression().clone(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_multi_shortest_path_spec(
    node: &crate::planning::plan::core::nodes::traversal::path_algorithms::MultiShortestPathNode,
    _exec_ctx: &ExecutionContext,
) -> Result<RecursiveFragmentSpec, PlanBuildError> {
    // The plan carries no vertex label; the executor derives endpoint
    // labels from the edge type schema (or uses tagged vertex values) and
    // skips pairs it cannot resolve instead of fabricating empty tags.
    Ok(RecursiveFragmentSpec::MultiShortestPath {
        edge_types: node.edge_types().to_vec(),
        direction: node.direction(),
        max_depth: node.steps(),
        left_vertex_column: node.left_vid_var().to_string(),
        right_vertex_column: node.right_vid_var().to_string(),
        single_shortest: node.single_shortest(),
        vertex_tag: String::new(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_bfs_shortest_spec(
    node: &crate::planning::plan::core::nodes::traversal::path_algorithms::BFSShortestNode,
    _exec_ctx: &ExecutionContext,
) -> Result<RecursiveFragmentSpec, PlanBuildError> {
    // The plan carries no vertex label; the executor derives endpoint
    // labels from the edge type schema (or uses tagged vertex values) and
    // skips pairs it cannot resolve instead of fabricating empty tags.
    Ok(RecursiveFragmentSpec::BFSShortest {
        edge_types: node.edge_types().to_vec(),
        direction: linkrs_core::EdgeDirection::Both,
        max_depth: node.steps(),
        allow_loops: node.with_loop(),
        vertex_tag: String::new(),
    })
}

pub(in crate::executor::streaming::plan::arena_builder) fn build_all_paths_spec(
    node: &crate::planning::plan::core::nodes::traversal::path_algorithms::AllPathsNode,
    _exec_ctx: &ExecutionContext,
) -> Result<RecursiveFragmentSpec, PlanBuildError> {
    if node.max_hop() < node.min_hop() {
        return Err(PlanBuildError::missing_value(
            "AllPaths",
            node.id(),
            "max_hop",
            "AllPaths max hop must not be smaller than min hop",
        ));
    }
    let offset = usize::try_from(node.offset()).map_err(|_| {
        PlanBuildError::missing_value(
            "AllPaths",
            node.id(),
            "offset",
            "offset must be non-negative",
        )
    })?;
    let limit = if node.limit() < 0 {
        None
    } else {
        Some(usize::try_from(node.limit()).map_err(|_| {
            PlanBuildError::missing_value(
                "AllPaths",
                node.id(),
                "limit",
                "limit does not fit in usize",
            )
        })?)
    };
    // The plan carries no vertex label; the executor derives endpoint
    // labels from the edge type schema (or uses tagged vertex values) and
    // skips pairs it cannot resolve instead of fabricating empty tags.
    Ok(RecursiveFragmentSpec::AllPaths {
        edge_types: node.edge_types().to_vec(),
        direction: node.direction(),
        min_depth: node.min_hop(),
        max_depth: node.max_hop(),
        path_uniqueness: node.path_uniqueness(),
        limit,
        offset,
        start_vertices: node
            .start_vertex_ids()
            .iter()
            .map(|vid| linkrs_core::Value::from(*vid))
            .collect(),
        target_vertices: node
            .end_vertex_ids()
            .iter()
            .map(|vid| linkrs_core::Value::from(*vid))
            .collect(),
        vertex_tag: String::new(),
    })
}
