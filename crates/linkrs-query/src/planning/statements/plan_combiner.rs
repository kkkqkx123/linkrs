use crate::planning::plan::core::next_node_id;
use crate::planning::plan::core::nodes::base::plan_node_traits::PlanNode;
use crate::planning::plan::core::nodes::operation::sort_node::SortItem;
use crate::planning::plan::core::nodes::{CrossJoinNode, LeftJoinNode, UnionNode};
use crate::planning::plan::logical::logical_nodes::access::LogicalStartNode;
use crate::planning::plan::logical::logical_nodes::control_flow::LogicalArgumentNode;
use crate::planning::plan::logical::logical_nodes::graph_ops::LogicalUnionNode;
use crate::planning::plan::logical::logical_nodes::join::{
    LogicalCrossJoinNode, LogicalLeftJoinNode,
};
use crate::planning::plan::logical::logical_nodes::operation::{
    LogicalDedupNode, LogicalFilterNode, LogicalLimitNode, LogicalProjectNode, LogicalSortNode,
};
use crate::planning::plan::logical::LogicalNodeEnum;
use crate::planning::plan::PlanNodeEnum;
use crate::planning::plan::SubPlan;
use crate::planning::planner::PlannerError;
use crate::planning::statements::join_keys;
use crate::planning::statements::projection_util;
use linkrs_core::types::expr::contextual::ContextualExpression;
use linkrs_core::YieldColumn;
use std::collections::HashSet;

/// Wrap the attached logical mirror (if any) of `input` with `wrap`.
///
/// Clause planners stack a node on top of the physical root; the mirror is
/// wrapped in lock-step so the compiler keeps consuming a native logical
/// tree.
pub(crate) fn wrap_logical(
    input: &SubPlan,
    wrap: impl FnOnce(LogicalNodeEnum) -> LogicalNodeEnum,
) -> Option<LogicalNodeEnum> {
    input.logical_root().cloned().map(wrap)
}

/// Seed a native logical tree for a standalone plan over a single empty row.
pub(crate) fn logical_start_root() -> LogicalNodeEnum {
    LogicalNodeEnum::Start(LogicalStartNode::new())
}

/// Seed a native logical tree for a standalone plan fed by an argument.
pub(crate) fn logical_argument_root(
    var: &str,
    col_names: Vec<String>,
    output_var: Option<String>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::Argument(LogicalArgumentNode {
        id: next_node_id(),
        var: var.to_string(),
        output_var,
        col_names,
        column_types: vec![],
    })
}

/// Stack a projection mirror on top of a standalone logical tree.
pub(crate) fn wrap_logical_project(
    input: LogicalNodeEnum,
    columns: Vec<YieldColumn>,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    wrap_logical_project_with(input, columns, Vec::new(), false, col_names)
}

/// Stack a projection mirror carrying expression-level subqueries.
pub(crate) fn wrap_logical_project_with(
    input: LogicalNodeEnum,
    columns: Vec<YieldColumn>,
    subqueries: Vec<crate::planning::statements::clauses::exists_planner::PlannedSubquery>,
    has_folded_expressions: bool,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    let column_types = projection_util::project_column_types(&columns);
    LogicalNodeEnum::Project(LogicalProjectNode {
        id: next_node_id(),
        input: Some(Box::new(input)),
        columns,
        subqueries,
        has_folded_expressions,
        emit_rowless: false,
        output_var: None,
        col_names,
        column_types,
    })
}

/// Stack a filter mirror on top of a standalone logical tree.
pub(crate) fn wrap_logical_filter(
    input: LogicalNodeEnum,
    condition: ContextualExpression,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::Filter(LogicalFilterNode {
        id: next_node_id(),
        input: Some(Box::new(input)),
        condition,
        output_var: None,
        col_names,
        column_types: vec![],
    })
}

/// Stack a dedup mirror on top of a standalone logical tree.
pub(crate) fn wrap_logical_dedup(
    input: LogicalNodeEnum,
    col_names: Vec<String>,
    column_types: Vec<linkrs_core::DataType>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::Dedup(LogicalDedupNode {
        id: next_node_id(),
        input: Some(Box::new(input)),
        output_var: None,
        col_names,
        column_types,
    })
}

/// Stack a sort mirror on top of a standalone logical tree.
pub(crate) fn wrap_logical_sort(
    input: LogicalNodeEnum,
    sort_items: Vec<SortItem>,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::Sort(LogicalSortNode {
        id: next_node_id(),
        input: Some(Box::new(input)),
        sort_items,
        limit: None,
        output_var: None,
        col_names,
        column_types: vec![],
    })
}

/// Stack a limit/offset mirror on top of a standalone logical tree.
pub(crate) fn wrap_logical_limit(
    input: LogicalNodeEnum,
    offset: i64,
    count: i64,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::Limit(LogicalLimitNode {
        id: next_node_id(),
        input: Some(Box::new(input)),
        offset,
        count,
        output_var: None,
        col_names,
        column_types: vec![],
    })
}

pub fn cross_join_plans(left: SubPlan, right: SubPlan) -> Result<SubPlan, PlannerError> {
    let left_root = match left.root {
        Some(ref r) => r,
        None => return Ok(right),
    };

    let right_root = match right.root {
        Some(ref r) => r,
        None => return Ok(left),
    };

    let (right_root, needs_id_update) = if let Some(expand_all) = right_root.as_expand_all() {
        if expand_all.get_input_var().is_none() {
            let marker_var = "__CROSSJOIN_ID_MARKER__".to_string();
            let mut new_expand = expand_all.clone();
            new_expand.set_input_var(marker_var);
            (new_expand.into_enum(), true)
        } else {
            (right_root.clone(), false)
        }
    } else {
        (right_root.clone(), false)
    };

    let mut join_node = CrossJoinNode::new(left_root.clone(), right_root.clone())
        .map_err(|e| PlannerError::JoinFailed(format!("Cross-connection failed: {}", e)))?;

    if needs_id_update {
        let join_id = join_node.id();
        let actual_var = format!("left_{}", join_id);

        if let Some(expand_all) = join_node.right_input().as_expand_all() {
            let mut new_expand = expand_all.clone();
            new_expand.set_input_var(actual_var);
            join_node = CrossJoinNode::new(left_root.clone(), new_expand.into_enum())
                .map_err(|e| PlannerError::JoinFailed(format!("Cross-connection failed: {}", e)))?;
        }
    }

    let output_var = if let Some(expand_all) = join_node.right_input().as_expand_all() {
        expand_all.get_input_var().map(|v| v.to_string())
    } else {
        None
    };

    if let Some(var) = output_var {
        join_node.set_output_var(var);
    }

    // Logical mirror: replicate the same structure on the logical roots —
    // an input-less expand on the right side receives the join id as its
    // input variable (matching the physical marker wiring).
    let logical_root = {
        let left_logical = left.logical_root().cloned();
        let right_logical = right.logical_root().cloned();
        match (left_logical, right_logical) {
            (Some(left), Some(mut right)) => {
                if let LogicalNodeEnum::ExpandAll(expand) = &mut right {
                    if expand.input_var.is_none() {
                        if let Some(var) = join_node
                            .right_input()
                            .as_expand_all()
                            .and_then(|e| e.get_input_var())
                        {
                            expand.input_var = Some(var.to_string());
                        }
                    }
                }
                Some(LogicalNodeEnum::CrossJoin(LogicalCrossJoinNode {
                    id: next_node_id(),
                    left: Box::new(left),
                    right: Box::new(right),
                    hash_keys: vec![],
                    probe_keys: vec![],
                    output_var: join_node.output_var().map(|s| s.to_string()),
                    col_names: vec![],
                    column_types: vec![],
                }))
            }
            _ => None,
        }
    };

    Ok(SubPlan::from_dual(
        Some(join_node.into_enum()),
        left.tail.or(right.tail),
        logical_root,
    ))
}

/// Combine two pattern sides that no relationship connects.
///
/// The WHERE clause may equate a column of one side with a column of the
/// other. Such an equality is a join condition, so the combination becomes
/// an equi-join on those keys instead of a cartesian product: the executor
/// then hashes one side rather than materializing the whole product.
pub fn join_plans(
    left: SubPlan,
    right: SubPlan,
    where_clause: Option<&ContextualExpression>,
) -> Result<SubPlan, PlannerError> {
    let keys = match (left.root.as_ref(), right.root.as_ref()) {
        (Some(left_root), Some(right_root)) => {
            let left_vars: HashSet<String> = left_root.col_names().iter().cloned().collect();
            let right_vars: HashSet<String> = right_root.col_names().iter().cloned().collect();
            // Sides that share a variable are not independent, so no key
            // pair can be attributed to one side only.
            if left_vars.is_disjoint(&right_vars) {
                join_keys::equi_join_keys(where_clause, &left_vars, &right_vars)
            } else {
                None
            }
        }
        _ => None,
    };

    match keys {
        Some((build_keys, probe_keys)) => inner_join_plans(left, right, build_keys, probe_keys),
        None => cross_join_plans(left, right),
    }
}

/// Build an equi-join between two sub-plans.
///
/// The build keys are evaluated on the right side and the probe keys on the
/// left side, matching the executor's default build side.
fn inner_join_plans(
    mut left: SubPlan,
    mut right: SubPlan,
    build_keys: Vec<ContextualExpression>,
    probe_keys: Vec<ContextualExpression>,
) -> Result<SubPlan, PlannerError> {
    let Some(left_root) = left.root.take() else {
        return Ok(right);
    };
    let Some(right_root) = right.root.take() else {
        left.root = Some(left_root);
        return Ok(left);
    };

    let join_node = PlanNodeEnum::InnerJoin(
        crate::planning::plan::core::nodes::InnerJoinNode::new(
            left_root,
            right_root,
            build_keys.clone(),
            probe_keys.clone(),
        )
        .map_err(|e| PlannerError::JoinFailed(format!("Inner join node creation failed: {}", e)))?,
    );

    let logical_root = match (left.logical_root.take(), right.logical_root.take()) {
        (Some(left_logical), Some(right_logical)) => Some(LogicalNodeEnum::InnerJoin(
            crate::planning::plan::logical::logical_nodes::join::LogicalInnerJoinNode {
                id: next_node_id(),
                left: Box::new(left_logical),
                right: Box::new(right_logical),
                hash_keys: build_keys,
                probe_keys,
                recommended_algorithm: None,
                output_var: None,
                col_names: join_node.col_names().to_vec(),
                column_types: vec![],
            },
        )),
        _ => None,
    };

    Ok(SubPlan::from_dual(
        Some(join_node),
        left.tail.or(right.tail),
        logical_root,
    ))
}

pub fn connect_node_to_edge_expansion(
    node_plan: SubPlan,
    edge_plan: SubPlan,
    node_alias: &str,
) -> Result<SubPlan, PlannerError> {
    let node_root = node_plan
        .root
        .as_ref()
        .ok_or_else(|| PlannerError::PlanGenerationFailed("Node plan has no root".to_string()))?;

    let edge_root = edge_plan
        .root
        .as_ref()
        .ok_or_else(|| PlannerError::PlanGenerationFailed("Edge plan has no root".to_string()))?;

    if let Some(expand_all) = edge_root.as_expand_all() {
        let mut new_expand = expand_all.clone();
        new_expand.set_input_var(node_alias.to_string());
        new_expand.set_output_var(format!("expand_{}", new_expand.id()));

        // Capture the logical mirrors before the physical tails move.
        let node_logical = node_plan.logical_root().cloned();
        let edge_logical = edge_plan.logical_root().cloned();

        // Structurally close the plan: the node root becomes the expand
        // node's input inside the SubPlan itself.
        let upper = new_expand.into_enum();
        let seed = node_root.clone();
        let mut connected = SubPlan::connect_upstream(
            SubPlan::new(Some(upper.clone()), Some(upper)),
            SubPlan::new(Some(seed.clone()), Some(seed)),
        )?;
        connected.tail = node_plan.tail.or(edge_plan.tail);

        // Logical mirror: the expand node depends on the node root (the
        // converter wires deps into physical inputs).
        if let (Some(node_logical), Some(edge_logical)) = (node_logical, edge_logical) {
            if let LogicalNodeEnum::ExpandAll(mut expand) = edge_logical {
                expand.input_var = Some(node_alias.to_string());
                expand.output_var = Some(format!("expand_{}", expand.id()));
                expand.deps = vec![node_logical.clone()];
                connected.logical_root = Some(LogicalNodeEnum::ExpandAll(expand));
            } else {
                connected.logical_root = None;
            }
        }
        Ok(connected)
    } else {
        cross_join_plans(node_plan, edge_plan)
    }
}

pub fn join_edge_expansions(
    left_plan: SubPlan,
    right_plan: SubPlan,
    left_dst_alias: &str,
) -> Result<SubPlan, PlannerError> {
    let left_root = left_plan
        .root
        .as_ref()
        .ok_or_else(|| PlannerError::PlanGenerationFailed("Left plan has no root".to_string()))?;

    let right_root = right_plan
        .root
        .as_ref()
        .ok_or_else(|| PlannerError::PlanGenerationFailed("Right plan has no root".to_string()))?;

    if let Some(expand_all) = right_root.as_expand_all() {
        let mut new_expand = expand_all.clone();
        new_expand.set_input_var(left_dst_alias.to_string());
        new_expand.set_output_var(format!("expand_{}", new_expand.id()));

        // Capture the logical mirrors before the physical tails move.
        let left_logical = left_plan.logical_root().cloned();
        let right_logical = right_plan.logical_root().cloned();

        // Structurally close the plan: the left root becomes the expand
        // node's input inside the SubPlan itself.
        let upper = new_expand.into_enum();
        let seed = left_root.clone();
        let mut connected = SubPlan::connect_upstream(
            SubPlan::new(Some(upper.clone()), Some(upper)),
            SubPlan::new(Some(seed.clone()), Some(seed)),
        )?;
        connected.tail = left_plan.tail.or(right_plan.tail);

        // Logical mirror: the expand node depends on the left root.
        if let (Some(left_logical), Some(right_logical)) = (left_logical, right_logical) {
            if let LogicalNodeEnum::ExpandAll(mut expand) = right_logical {
                expand.input_var = Some(left_dst_alias.to_string());
                expand.output_var = Some(format!("expand_{}", expand.id()));
                expand.deps = vec![left_logical.clone()];
                connected.logical_root = Some(LogicalNodeEnum::ExpandAll(expand));
            } else {
                connected.logical_root = None;
            }
        }
        Ok(connected)
    } else {
        cross_join_plans(left_plan, right_plan)
    }
}

/// Join two pattern sides on the variables both sides bind.
///
/// A shared variable name denotes the same vertex on both sides, so
/// the combination is an equi-join on those names instead of a
/// cartesian product. `left_join` selects the left-outer variant
/// (unmatched left rows survive with null-extended right columns).
pub fn join_on_shared_variables(
    left: SubPlan,
    right: SubPlan,
    vars: &[String],
    context: &std::sync::Arc<
        linkrs_core::types::expr::expression_context::ExpressionAnalysisContext,
    >,
    left_join: bool,
) -> Result<SubPlan, PlannerError> {
    let (build_keys, probe_keys) = join_keys::shared_variable_keys(vars, context);
    if left_join {
        keyed_left_join_plans(left, right, build_keys, probe_keys)
    } else {
        keyed_inner_join_plans(left, right, build_keys, probe_keys)
    }
}

/// Build a keyed inner join between two sub-plans.
///
/// The build keys are evaluated on the right side and the probe keys
/// on the left side, matching the executor's default build side. The
/// hash algorithm is pinned because shared-variable keys carry the
/// same name on both sides, which a combined-row condition cannot
/// tell apart (`b == b` would always hold).
fn keyed_inner_join_plans(
    mut left: SubPlan,
    mut right: SubPlan,
    build_keys: Vec<ContextualExpression>,
    probe_keys: Vec<ContextualExpression>,
) -> Result<SubPlan, PlannerError> {
    let Some(left_root) = left.root.take() else {
        return Ok(right);
    };
    let Some(right_root) = right.root.take() else {
        left.root = Some(left_root);
        return Ok(left);
    };
    let (left_id, right_id) = (left_root.id(), right_root.id());

    let mut join_node = crate::planning::plan::core::nodes::InnerJoinNode::new(
        left_root,
        right_root,
        build_keys.clone(),
        probe_keys.clone(),
    )
    .map_err(|e| PlannerError::JoinFailed(format!("Inner join node creation failed: {}", e)))?;
    join_node.set_algorithm(Some(crate::optimizer::JoinAlgorithm::HashJoin {
        build_side: right_id.to_string(),
        probe_side: left_id.to_string(),
    }));
    let join_node = PlanNodeEnum::InnerJoin(join_node);

    let logical_root = match (left.logical_root.take(), right.logical_root.take()) {
        (Some(left_logical), Some(right_logical)) => Some(LogicalNodeEnum::InnerJoin(
            crate::planning::plan::logical::logical_nodes::join::LogicalInnerJoinNode {
                id: next_node_id(),
                left: Box::new(left_logical),
                right: Box::new(right_logical),
                hash_keys: build_keys,
                probe_keys,
                recommended_algorithm: None,
                output_var: None,
                col_names: join_node.col_names().to_vec(),
                column_types: vec![],
            },
        )),
        _ => None,
    };

    Ok(SubPlan::from_dual(
        Some(join_node),
        left.tail.or(right.tail),
        logical_root,
    ))
}

/// Build a keyed left join between two sub-plans.
///
/// The build keys are evaluated on the right side and the probe keys
/// on the left side, matching the executor's default build side.
fn keyed_left_join_plans(
    mut left: SubPlan,
    mut right: SubPlan,
    build_keys: Vec<ContextualExpression>,
    probe_keys: Vec<ContextualExpression>,
) -> Result<SubPlan, PlannerError> {
    let Some(left_root) = left.root.take() else {
        return Ok(right);
    };
    let Some(right_root) = right.root.take() else {
        left.root = Some(left_root);
        return Ok(left);
    };

    let (left_id, right_id) = (left_root.id(), right_root.id());
    let mut left_join_node = crate::planning::plan::core::nodes::LeftJoinNode::new(
        left_root,
        right_root,
        build_keys.clone(),
        probe_keys.clone(),
    )
    .map_err(|e| PlannerError::JoinFailed(format!("Left join node creation failed: {}", e)))?;
    // Pin the hash algorithm: shared-variable keys carry the same name
    // on both sides, which a combined-row condition cannot tell apart.
    left_join_node.set_algorithm(Some(crate::optimizer::JoinAlgorithm::HashJoin {
        build_side: right_id.to_string(),
        probe_side: left_id.to_string(),
    }));
    let join_node = PlanNodeEnum::LeftJoin(left_join_node);

    let logical_root = match (left.logical_root.take(), right.logical_root.take()) {
        (Some(left_logical), Some(right_logical)) => Some(LogicalNodeEnum::LeftJoin(
            crate::planning::plan::logical::logical_nodes::join::LogicalLeftJoinNode {
                id: next_node_id(),
                left: Box::new(left_logical),
                right: Box::new(right_logical),
                hash_keys: build_keys,
                probe_keys,
                output_var: None,
                col_names: join_node.col_names().to_vec(),
                column_types: vec![],
            },
        )),
        _ => None,
    };

    Ok(SubPlan::from_dual(
        Some(join_node),
        left.tail.or(right.tail),
        logical_root,
    ))
}

pub fn left_join_plans(left: SubPlan, right: SubPlan) -> Result<SubPlan, PlannerError> {
    let left_root = match left.root {
        Some(ref r) => r,
        None => return Ok(right),
    };

    let right_root = match right.root {
        Some(ref r) => r,
        None => return Ok(left),
    };

    let join_node = LeftJoinNode::new(left_root.clone(), right_root.clone(), vec![], vec![])
        .map_err(|e| PlannerError::JoinFailed(format!("Left connection failed: {}", e)))?;

    let logical_root = match (left.logical_root().cloned(), right.logical_root().cloned()) {
        (Some(left), Some(right)) => Some(LogicalNodeEnum::LeftJoin(LogicalLeftJoinNode {
            id: next_node_id(),
            left: Box::new(left),
            right: Box::new(right),
            hash_keys: vec![],
            probe_keys: vec![],
            output_var: None,
            col_names: vec![],
            column_types: vec![],
        })),
        _ => None,
    };

    Ok(SubPlan::from_dual(
        Some(join_node.into_enum()),
        left.tail.or(right.tail),
        logical_root,
    ))
}

pub fn union_plans(left: SubPlan, right: SubPlan) -> Result<SubPlan, PlannerError> {
    let left_root = match left.root {
        Some(ref r) => r,
        None => return Ok(right),
    };

    let right_root = match right.root {
        Some(ref r) => r,
        None => return Ok(left),
    };

    let union_node = UnionNode::new(left_root.clone(), right_root.clone(), true).map_err(|e| {
        PlannerError::PlanGenerationFailed(format!("Concatenation operation failed: {}", e))
    })?;

    // Logical mirror: the left chain is the single input, the right branch
    // rides in deps[1] (matching the physical converter).
    let logical_root = match (left.logical_root().cloned(), right.logical_root().cloned()) {
        (Some(left), Some(right)) => Some(LogicalNodeEnum::Union(LogicalUnionNode {
            id: next_node_id(),
            deps: vec![left, right],
            distinct: true,
            output_var: None,
            col_names: vec![],
            column_types: vec![],
        })),
        _ => None,
    };

    Ok(SubPlan::from_dual(
        Some(union_node.into_enum()),
        left.tail.or(right.tail),
        logical_root,
    ))
}
