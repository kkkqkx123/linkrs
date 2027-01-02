//! RETURN Statement Planner
//!
//! Query planning for statements that handle the RETURN command

use crate::binder::BoundStatement;
use crate::parser::ast::stmt::OrderDirection;
use crate::planning::plan::core::nodes::{DedupNode, LimitNode, ProjectNode, SortNode, StartNode};
use crate::planning::plan::logical::LogicalNodeEnum;
use crate::planning::plan::{PlanNodeEnum, SubPlan};
use crate::planning::planner::{Planner, PlannerError};
use crate::planning::statements::clauses::exists_planner;
use crate::planning::statements::plan_combiner::{
    logical_start_root, wrap_logical_dedup, wrap_logical_limit, wrap_logical_project_with,
    wrap_logical_sort,
};
use linkrs_core::YieldColumn;
use std::sync::Arc;

/// RETURN statement planner
/// Responsible for converting the RETURN statement into an execution plan.
#[derive(Debug, Clone)]
pub struct ReturnPlanner;

impl ReturnPlanner {
    /// Create a new RETURN planner.
    pub fn new() -> Self {
        Self
    }
}

impl Planner for ReturnPlanner {
    fn plan_bound(
        &mut self,
        ctx: &crate::planning::context::PlanContext<'_>,
    ) -> Result<SubPlan, PlannerError> {
        let bound = ctx.bound;
        let qctx = ctx.qctx.clone();
        let return_stmt = match bound {
            BoundStatement::Return(r) => r,
            _ => {
                return Err(PlannerError::PlanGenerationFailed(
                    "statement does not contain a RETURN".to_string(),
                ));
            }
        };

        let expr_ctx = Arc::new(
            linkrs_core::types::expr::expression_context::ExpressionAnalysisContext::new(),
        );

        let mut yield_columns: Vec<YieldColumn> = return_stmt
            .items
            .iter()
            .map(|item| {
                crate::binder::expr_converter::bound_projection_to_yield_column(item, &expr_ctx)
                    .map_err(PlannerError::PlanGenerationFailed)
            })
            .collect::<Result<Vec<_>, PlannerError>>()?;

        let space_id = qctx.space_id().unwrap_or(1);
        let space_name = qctx.space_name().unwrap_or_else(|| "default".to_string());
        let outer_col_names: Vec<String> = Vec::new();
        let mut id_alloc = exists_planner::SubqueryIdAllocator::new();
        let mut yield_subqueries: Vec<exists_planner::PlannedSubquery> = Vec::new();
        for col in &mut yield_columns {
            let subqueries = exists_planner::plan_contextual_subqueries(
                &mut col.expression,
                &qctx,
                space_id,
                &space_name,
                &outer_col_names,
                &mut id_alloc,
            )?;
            yield_subqueries.extend(subqueries);
        }

        let start_node = StartNode::new();
        let mut current_node = PlanNodeEnum::Start(start_node.clone());
        let mut current_logical: LogicalNodeEnum = logical_start_root();

        let has_aggregate = yield_columns.iter().any(|col| {
            col.expression.expression().is_some_and(|expr| {
                crate::planning::statements::clauses::return_clause_planner::expression_contains_aggregate(
                    expr.inner(),
                )
            })
        });
        let project_types = if has_aggregate {
            let input_plan = SubPlan::from_dual(
                Some(current_node),
                Some(PlanNodeEnum::Start(start_node.clone())),
                Some(current_logical),
            );
            let planned = crate::planning::statements::clauses::ReturnClausePlanner::default()
                .plan_projection(
                    qctx.clone(),
                    yield_columns,
                    false,
                    None,
                    None,
                    input_plan,
                )?;
            current_node = planned.root.ok_or_else(|| {
                PlannerError::PlanGenerationFailed(
                    "RETURN aggregate planning produced no root plan".to_string(),
                )
            })?;
            current_logical = planned.logical_root.ok_or_else(|| {
                PlannerError::PlanGenerationFailed(
                    "RETURN aggregate planning produced no logical plan".to_string(),
                )
            })?;
            Vec::new()
        } else {
            let project_node = ProjectNode::new(current_node.clone(), yield_columns.clone())
                .map_err(|e| {
                    PlannerError::PlanGenerationFailed(format!(
                        "Failed to create ProjectNode: {}",
                        e
                    ))
                })?
                .with_subqueries(yield_subqueries.clone());
            let project_types = project_node.column_types().to_vec();
            current_node = PlanNodeEnum::Project(project_node);
            current_logical = wrap_logical_project_with(
                current_logical,
                yield_columns,
                yield_subqueries,
                false,
                current_node.col_names().to_vec(),
            );
            project_types
        };

        if return_stmt.distinct {
            let output_types = project_types.clone();
            let mut dedup_node = DedupNode::new(current_node.clone()).map_err(|e| {
                PlannerError::PlanGenerationFailed(format!("Failed to create DedupNode: {}", e))
            })?;
            dedup_node.set_column_types(output_types);
            current_node = PlanNodeEnum::Dedup(dedup_node);
            current_logical = wrap_logical_dedup(
                current_logical,
                current_node.col_names().to_vec(),
                project_types,
            );
        }

        if let Some(ref order_by) = return_stmt.order_by {
            let sort_items: Vec<crate::planning::plan::core::nodes::SortItem> = order_by
                .iter()
                .map(|item| {
                    let direction = match item.direction {
                        OrderDirection::Asc => {
                            linkrs_core::types::graph_schema::OrderDirection::Asc
                        }
                        OrderDirection::Desc => {
                            linkrs_core::types::graph_schema::OrderDirection::Desc
                        }
                    };
                    let ctx_expr = crate::binder::expr_converter::bound_expr_to_contextual(
                        &item.expression,
                        &expr_ctx,
                    )
                    .map_err(PlannerError::PlanGenerationFailed)?;
                    let expression = ctx_expr
                        .expression()
                        .map(|e| e.inner().clone())
                        .unwrap_or_else(|| {
                            linkrs_core::Expression::Variable(ctx_expr.to_expression_string())
                        });
                    Ok(crate::planning::plan::core::nodes::SortItem::new(
                        expression, direction,
                    ))
                })
                .collect::<Result<Vec<_>, PlannerError>>()?;
            let sort_node =
                SortNode::new(current_node.clone(), sort_items.clone()).map_err(|e| {
                    PlannerError::PlanGenerationFailed(format!("Failed to create SortNode: {}", e))
                })?;
            current_node = PlanNodeEnum::Sort(sort_node);
            current_logical = wrap_logical_sort(
                current_logical,
                sort_items,
                current_node.col_names().to_vec(),
            );
        }

        if let Some(skip) = &return_stmt.skip {
            let limit_node =
                LimitNode::new(current_node.clone(), skip.count as i64, 0).map_err(|e| {
                    PlannerError::PlanGenerationFailed(format!("Failed to create LimitNode: {}", e))
                })?;
            current_node = PlanNodeEnum::Limit(limit_node);
            current_logical = wrap_logical_limit(
                current_logical,
                skip.count as i64,
                0,
                current_node.col_names().to_vec(),
            );
        }

        if let Some(limit) = &return_stmt.limit {
            let limit_node =
                LimitNode::new(current_node.clone(), 0, limit.count as i64).map_err(|e| {
                    PlannerError::PlanGenerationFailed(format!("Failed to create LimitNode: {}", e))
                })?;
            current_node = PlanNodeEnum::Limit(limit_node);
            current_logical = wrap_logical_limit(
                current_logical,
                0,
                limit.count as i64,
                current_node.col_names().to_vec(),
            );
        }

        let sub_plan = SubPlan::from_dual(
            Some(current_node),
            Some(PlanNodeEnum::Start(start_node)),
            Some(current_logical),
        );
        Ok(sub_plan)
    }
}

impl Default for ReturnPlanner {
    fn default() -> Self {
        Self::new()
    }
}
