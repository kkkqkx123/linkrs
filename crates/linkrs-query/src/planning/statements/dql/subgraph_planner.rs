//! SUBGRAPH Query Planner
//! Planning for handling Nebula SUBGRAPH queries
//!
//! ## Explanation of the improvements
//! Supports zero-step expansion (0 STEPS).
//! Support for the range of M to N steps.
//! Optimize the starting point search strategy

use std::sync::Arc;

use crate::binder::{BoundExpression, BoundStatement};
use crate::parser::ast::stmt::Steps;
use crate::planning::plan::core::node_id_generator::next_node_id;
use crate::planning::plan::core::nodes::{
    ArgumentNode as Argument, ExpandAllNode, FilterNode, GetVerticesNode, PlanNodeEnum,
    ProjectNode as Project,
};
use crate::planning::plan::logical::logical_nodes::access::LogicalGetVerticesNode;
use crate::planning::plan::logical::logical_nodes::operation::{
    LogicalFilterNode, LogicalProjectNode,
};
use crate::planning::plan::logical::logical_nodes::traversal::LogicalExpandAllNode;
use crate::planning::plan::logical::LogicalNodeEnum;
use crate::planning::plan::SubPlan;
use crate::planning::planner::{Planner, PlannerError};
use crate::planning::statements::clauses::yield_planner::{
    apply_bound_tail_logical, apply_bound_tail_physical,
};
use crate::planning::statements::plan_combiner::logical_argument_root;
use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
use linkrs_core::types::EdgeDirection;

/// SUBGRAPH Query Planner
/// Responsible for converting SUBGRAPH queries into execution plans.
#[derive(Debug, Clone)]
pub struct SubgraphPlanner;

impl SubgraphPlanner {
    /// Create a new SUBGRAPH planner.
    pub fn new() -> Self {
        Self
    }
}

impl Planner for SubgraphPlanner {
    fn plan_bound(
        &mut self,
        ctx: &crate::planning::context::PlanContext<'_>,
    ) -> Result<SubPlan, PlannerError> {
        let bound = ctx.bound;
        let subgraph = match bound {
            BoundStatement::Subgraph(s) => s,
            _ => {
                return Err(PlannerError::InvalidOperation(
                    "SubgraphPlanner requires the Subgraph statement.".to_string(),
                ));
            }
        };

        log::debug!("Processing SUBGRAPH query planning (plan_bound)");

        let (m_steps, n_steps) = match &subgraph.steps {
            Steps::Fixed(n) => (*n, *n),
            Steps::Range { min, max } => (*min, *max),
            Steps::Variable(_) => {
                return Err(PlannerError::InvalidOperation(
                    "SUBGRAPH does not support variable steps".to_string(),
                ));
            }
        };

        log::debug!("SUBGRAPH steps: {} to {}", m_steps, n_steps);

        let pipe_var = detect_pipe_input_from_bound(&subgraph.from);
        let var_name = pipe_var.as_deref().unwrap_or("subgraph_args");
        let arg_node = Argument::new(1, var_name);
        let mut current_node: PlanNodeEnum = PlanNodeEnum::Argument(arg_node.clone());
        let mut current_logical = logical_argument_root(var_name, vec![], None);

        let (edge_types, direction_str) = match &subgraph.over {
            Some((types, dir)) => {
                let direction_str = match dir {
                    EdgeDirection::Out => "out",
                    EdgeDirection::In => "in",
                    EdgeDirection::Both => "both",
                };
                (types.clone(), direction_str)
            }
            None => (vec![], "out"),
        };

        if m_steps == 0 {
            log::debug!("SUBGRAPH with 0 steps - returning only start vertices");

            let get_vertices_node = GetVerticesNode::new(1, "default", var_name);
            current_logical = LogicalNodeEnum::GetVertices(LogicalGetVerticesNode {
                id: next_node_id(),
                deps: vec![current_logical],
                space_id: get_vertices_node.space_id(),
                space_name: get_vertices_node.space_name().to_string(),
                tag: get_vertices_node.tag().map(|s| s.to_string()),
                src_ref: get_vertices_node.src_ref().clone(),
                src_vids: get_vertices_node.src_vids().to_string(),
                tag_props: get_vertices_node.tag_props().to_vec(),
                expression: None,
                dedup: false,
                limit: None,
                projected_properties: vec![],
                output_var: None,
                col_names: get_vertices_node.col_names().to_vec(),
                column_types: vec![],
            });
            current_node = PlanNodeEnum::GetVertices(get_vertices_node);

            let expr_ctx = Arc::new(ExpressionAnalysisContext::new());
            if let Some(ref where_clause) = subgraph.where_clause {
                let condition = crate::binder::expr_converter::bound_expr_to_contextual(
                    &where_clause.condition,
                    &expr_ctx,
                )
                .map_err(PlannerError::PlanGenerationFailed)?;
                current_node = match FilterNode::new(current_node.clone(), condition.clone()) {
                    Ok(node) => PlanNodeEnum::Filter(node),
                    Err(_) => current_node,
                };
                if matches!(current_node, PlanNodeEnum::Filter(_)) {
                    current_logical = LogicalNodeEnum::Filter(LogicalFilterNode {
                        id: next_node_id(),
                        input: Some(Box::new(current_logical)),
                        condition,
                        output_var: None,
                        col_names: current_node.col_names().to_vec(),
                        column_types: vec![],
                    });
                }
            }

            if let Some(ref yield_clause) = subgraph.yield_clause {
                (current_node, current_logical) =
                    project_and_tail(current_node, current_logical, yield_clause, &expr_ctx)?;
            } else {
                let project_node = match Project::new(current_node.clone(), vec![]) {
                    Ok(node) => {
                        let project_enum = PlanNodeEnum::Project(node);
                        current_logical = LogicalNodeEnum::Project(LogicalProjectNode {
                            id: next_node_id(),
                            input: Some(Box::new(current_logical)),
                            columns: vec![],
                            subqueries: Vec::new(),
                            has_folded_expressions: false,
                            emit_rowless: false,
                            output_var: None,
                            col_names: project_enum.col_names().to_vec(),
                            column_types: vec![],
                        });
                        project_enum
                    }
                    Err(_) => current_node,
                };
                current_node = project_node;
            }

            let sub_plan = SubPlan::from_dual(
                Some(current_node),
                Some(PlanNodeEnum::Argument(arg_node)),
                Some(current_logical),
            );
            return Ok(sub_plan);
        }

        if m_steps > 0 {
            current_node = self.create_expand_node(
                current_node,
                &edge_types,
                direction_str,
                m_steps as u32,
                n_steps as u32,
            )?;
            current_logical = expand_mirror(
                current_logical,
                &edge_types,
                direction_str,
                n_steps as u32,
                current_node.col_names().to_vec(),
            );

            if n_steps > m_steps {
                for step in (m_steps + 1)..=n_steps {
                    log::debug!("Adding expansion step {}", step);
                    current_node = self.create_expand_node(
                        current_node,
                        &edge_types,
                        direction_str,
                        step as u32,
                        n_steps as u32,
                    )?;
                    current_logical = expand_mirror(
                        current_logical,
                        &edge_types,
                        direction_str,
                        n_steps as u32,
                        current_node.col_names().to_vec(),
                    );
                }
            }
        }

        let expr_ctx = Arc::new(ExpressionAnalysisContext::new());
        if let Some(ref where_clause) = subgraph.where_clause {
            let condition = crate::binder::expr_converter::bound_expr_to_contextual(
                &where_clause.condition,
                &expr_ctx,
            )
            .map_err(PlannerError::PlanGenerationFailed)?;
            current_node = match FilterNode::new(current_node.clone(), condition.clone()) {
                Ok(node) => PlanNodeEnum::Filter(node),
                Err(_) => current_node,
            };
            if matches!(current_node, PlanNodeEnum::Filter(_)) {
                current_logical = LogicalNodeEnum::Filter(LogicalFilterNode {
                    id: next_node_id(),
                    input: Some(Box::new(current_logical)),
                    condition,
                    output_var: None,
                    col_names: current_node.col_names().to_vec(),
                    column_types: vec![],
                });
            }
        }

        if let Some(ref yield_clause) = subgraph.yield_clause {
            (current_node, current_logical) =
                project_and_tail(current_node, current_logical, yield_clause, &expr_ctx)?;
        } else {
            let project_node = match Project::new(current_node.clone(), vec![]) {
                Ok(node) => {
                    let project_enum = PlanNodeEnum::Project(node);
                    current_logical = LogicalNodeEnum::Project(LogicalProjectNode {
                        id: next_node_id(),
                        input: Some(Box::new(current_logical)),
                        columns: vec![],
                        subqueries: Vec::new(),
                        has_folded_expressions: false,
                        emit_rowless: false,
                        output_var: None,
                        col_names: project_enum.col_names().to_vec(),
                        column_types: vec![],
                    });
                    project_enum
                }
                Err(_) => current_node,
            };
            current_node = project_node;
        }

        let sub_plan = SubPlan::from_dual(
            Some(current_node),
            Some(PlanNodeEnum::Argument(arg_node)),
            Some(current_logical),
        );
        Ok(sub_plan)
    }
}

impl SubgraphPlanner {
    /// Create an extended node.
    fn create_expand_node(
        &self,
        input: PlanNodeEnum,
        edge_types: &[String],
        direction: &str,
        _current_step: u32,
        max_step: u32,
    ) -> Result<PlanNodeEnum, PlannerError> {
        let mut expand_node = ExpandAllNode::new(1, edge_types.to_vec(), direction);
        expand_node.set_step_limit(max_step);

        // Structurally close the plan: the input becomes the expand node's
        // input inside the SubPlan itself.
        let upper = PlanNodeEnum::ExpandAll(expand_node);
        let connected = SubPlan::connect_upstream(
            SubPlan::new(Some(upper.clone()), Some(upper)),
            SubPlan::new(Some(input.clone()), Some(input)),
        )?;
        connected.root.ok_or_else(|| {
            PlannerError::PlanGenerationFailed(
                "SUBGRAPH expand sub-plan has no root node".to_string(),
            )
        })
    }
}

/// Mirror a physical expand step over the standalone logical tree.
fn expand_mirror(
    input: LogicalNodeEnum,
    edge_types: &[String],
    direction: &str,
    max_step: u32,
    col_names: Vec<String>,
) -> LogicalNodeEnum {
    LogicalNodeEnum::ExpandAll(LogicalExpandAllNode {
        id: next_node_id(),
        deps: vec![input],
        space_id: 1,
        edge_types: edge_types.to_vec(),
        direction: direction.to_string(),
        any_edge_type: false,
        step_limit: Some(max_step),
        step_limits: None,
        join_input: false,
        sample: false,
        edge_props: vec![],
        vertex_props: vec![],
        filter: None,
        src_vids: vec![],
        include_empty_paths: true,
        input_var: None,
        path_semantic: None,
        dst_tag: None,
        src_tag: None,
        output_var: None,
        col_names,
        column_types: vec![],
    })
}

/// Detect whether the FROM clause references pipe input (`$-`).
///
/// Returns `Some(var_name)` if the first FROM expression is a pipe reference
/// (e.g. `$-` or `$-.id`), indicating the subgraph should receive vertex IDs
/// from an upstream pipe stage rather than using literal IDs.
fn detect_pipe_input_from_bound(from: &[BoundExpression]) -> Option<String> {
    from.first().and_then(|expr| match expr {
        BoundExpression::Variable(name, _) if name == "$-" => Some(name.clone()),
        BoundExpression::Property { object, .. } => match object.as_ref() {
            BoundExpression::Variable(name, _) if name == "$-" => Some(name.clone()),
            _ => None,
        },
        _ => None,
    })
}

impl Default for SubgraphPlanner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_core::DataType;

    #[test]
    fn test_detect_pipe_input_from_bound_variable() {
        let from = vec![BoundExpression::Variable(
            "$-".to_string(),
            DataType::BigInt,
        )];
        assert_eq!(detect_pipe_input_from_bound(&from), Some("$-".to_string()));
    }

    #[test]
    fn test_detect_pipe_input_from_bound_property() {
        let from = vec![BoundExpression::Property {
            object: Box::new(BoundExpression::Variable(
                "$-".to_string(),
                DataType::BigInt,
            )),
            property: "id".to_string(),
            value_type: DataType::BigInt,
        }];
        assert_eq!(detect_pipe_input_from_bound(&from), Some("$-".to_string()));
    }

    #[test]
    fn test_detect_pipe_input_from_bound_literal() {
        let from = vec![BoundExpression::Literal(
            linkrs_core::Value::Int(1),
            DataType::BigInt,
        )];
        assert_eq!(detect_pipe_input_from_bound(&from), None);
    }

    #[test]
    fn test_detect_pipe_input_from_bound_named_variable() {
        let from = vec![BoundExpression::Variable(
            "myvar".to_string(),
            DataType::BigInt,
        )];
        assert_eq!(detect_pipe_input_from_bound(&from), None);
    }

    #[test]
    fn test_detect_pipe_input_from_bound_empty() {
        let from: Vec<BoundExpression> = vec![];
        assert_eq!(detect_pipe_input_from_bound(&from), None);
    }
}

/// Build the YIELD projection and append the shared embedded tail.
///
/// The caller owns the traversal output; this projects the bound YIELD
/// items (an empty item list, i.e. `YIELD *`, stays a passthrough project)
/// and lowers row filter, dedup, sort, sample, and pagination above it on
/// both trees.
fn project_and_tail(
    current_node: PlanNodeEnum,
    current_logical: LogicalNodeEnum,
    yield_clause: &crate::binder::bound::BoundProjectionClause,
    expr_ctx: &Arc<ExpressionAnalysisContext>,
) -> Result<(PlanNodeEnum, LogicalNodeEnum), PlannerError> {
    let yield_columns: Vec<linkrs_core::YieldColumn> = yield_clause
        .items
        .iter()
        .map(|item| {
            crate::binder::expr_converter::bound_projection_to_yield_column(item, expr_ctx)
                .map_err(PlannerError::PlanGenerationFailed)
        })
        .collect::<Result<Vec<_>, PlannerError>>()?;
    let project_enum = match Project::new(current_node.clone(), yield_columns.clone()) {
        Ok(node) => PlanNodeEnum::Project(node),
        Err(e) => {
            return Err(PlannerError::PlanGenerationFailed(format!(
                "Failed to create ProjectNode: {}",
                e
            )));
        }
    };
    let project_aliases = project_enum.col_names().to_vec();
    let current_logical = LogicalNodeEnum::Project(LogicalProjectNode {
        id: next_node_id(),
        input: Some(Box::new(current_logical)),
        columns: yield_columns,
        subqueries: Vec::new(),
        has_folded_expressions: false,
        emit_rowless: false,
        output_var: None,
        col_names: project_aliases.clone(),
        column_types: vec![],
    });
    let current_node = apply_bound_tail_physical(project_enum, yield_clause, expr_ctx)?;
    let current_logical =
        apply_bound_tail_logical(current_logical, yield_clause, expr_ctx, &project_aliases)?;
    Ok((current_node, current_logical))
}
