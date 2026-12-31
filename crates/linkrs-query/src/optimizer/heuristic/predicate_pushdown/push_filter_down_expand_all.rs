//! Rules that push the filtering conditions to the ExpandAll operation
//!
//! This rule identifies the "Filter -> ExpandAll" mode.
//! And push the filtering criteria up to the ExpandAll node.

use crate::optimizer::heuristic::context::RewriteContext;
use crate::optimizer::heuristic::pattern::Pattern;
use crate::optimizer::heuristic::result::{RewriteResult, TransformResult};
use crate::optimizer::heuristic::rule::{PushDownRule, RewriteRule};
use crate::planning::plan::core::nodes::base::plan_node_enum::PlanNodeEnum;
use crate::planning::plan::core::nodes::base::plan_node_traits::{
    MultipleInputNode, PlanNode, SingleInputNode,
};
use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;
use crate::planning::scan_predicate::{and_of, split_conjuncts};
use linkrs_core::types::expr::{ContextualExpression, ExpressionMeta};

/// Rules that push the filtering criteria forward to the ExpandAll operation
///
/// # Conversion example
///
/// Before:
/// ```text
///   Filter(e.likeness > 78)
///           |
///   ExpandAll
/// ```
///
/// After:
/// ```text
///   ExpandAll(filter: e.likeness > 78)
/// ```
///
/// # Applicable Conditions
///
/// The “ExpandAll” node is used to retrieve the properties of the edges.
/// The minimum step size for “ExpandAll” is equal to the maximum step size.
/// The filtering criteria can be pushed down to the storage layer.
#[derive(Debug)]
pub struct PushFilterDownExpandAllRule;

impl PushFilterDownExpandAllRule {
    /// Create a rule instance.
    pub fn new() -> Self {
        Self
    }
}

impl Default for PushFilterDownExpandAllRule {
    fn default() -> Self {
        Self::new()
    }
}

impl RewriteRule for PushFilterDownExpandAllRule {
    fn name(&self) -> &'static str {
        "PushFilterDownExpandAllRule"
    }

    fn pattern(&self) -> Pattern {
        Pattern::new_with_name("Filter").with_dependency_name("ExpandAll")
    }
    fn apply(
        &self,
        _ctx: &mut RewriteContext,
        node: &PlanNodeEnum,
    ) -> RewriteResult<Option<TransformResult>> {
        // Check whether it is a Filter node.
        let filter_node = match node {
            PlanNodeEnum::Filter(n) => n,
            _ => return Ok(None),
        };

        // Obtain the input node
        let input = filter_node.input();

        // Check whether the input node is of the ExpandAll type.
        let expand_all = match input {
            PlanNodeEnum::ExpandAll(n) => n,
            _ => return Ok(None),
        };

        // Obtain the filtering criteria
        let filter_condition = filter_node.condition();

        // Split the filter into top-level conjuncts and route each one:
        // anchor-only conjuncts go below the expand (so non-matching
        // anchors are never expanded), this hop's output conjuncts become
        // the hop filter (enabling the columnar mask path), and the rest
        // stay in a residual filter above the expand. A compound filter
        // such as an anchored tail predicate must not be rejected whole
        // just because one conjunct references an earlier variable.
        let Some(expression) = filter_condition.get_expression() else {
            return Ok(None);
        };
        let conjuncts: Vec<linkrs_core::types::expr::Expression> =
            split_conjuncts(&expression).into_iter().cloned().collect();
        let output_cols = expand_all.col_names().clone();
        let input_cols: Vec<String> = expand_all
            .inputs()
            .first()
            .map(|input| available_columns(input).to_vec())
            .unwrap_or_default();
        let special_vars = ["$$", "$^", "edge", "src", "dst", "target"];
        let mut input_only: Vec<linkrs_core::types::expr::Expression> = Vec::new();
        let mut output_only: Vec<linkrs_core::types::expr::Expression> = Vec::new();
        let mut residual: Vec<linkrs_core::types::expr::Expression> = Vec::new();
        for conjunct in conjuncts {
            let vars = conjunct.get_variables();
            if !input_cols.is_empty() && vars.iter().all(|v| input_cols.contains(v)) {
                input_only.push(conjunct);
            } else if vars
                .iter()
                .all(|v| special_vars.contains(&v.as_str()) || output_cols.contains(v))
            {
                output_only.push(conjunct);
            } else {
                residual.push(conjunct);
            }
        }
        if input_only.is_empty() && output_only.is_empty() {
            return Ok(None);
        }
        let mut new_expand_all = expand_all.clone();
        if !output_only.is_empty() {
            if expand_all.filter().is_some() {
                residual.extend(output_only);
            } else {
                let pushed = and_of(output_only).expect("non-empty conjuncts");
                let ctx = filter_condition.context().clone();
                let id = ctx.register_expression(ExpressionMeta::new(pushed));
                new_expand_all.set_filter(ContextualExpression::new(id, ctx));
            }
        }
        if !input_only.is_empty() {
            let Some(anchor) = expand_all.inputs().first() else {
                return Ok(None);
            };
            let pushed = and_of(input_only).expect("non-empty conjuncts");
            let ctx = filter_condition.context().clone();
            let id = ctx.register_expression(ExpressionMeta::new(pushed));
            let mut new_filter = filter_node.clone();
            new_filter.set_condition(ContextualExpression::new(id, ctx));
            let rebuilt = insert_filter_below_row_preserving(anchor, new_filter);
            new_expand_all.inputs_mut().clear();
            new_expand_all.add_input(rebuilt);
        }
        let mut result = TransformResult::new();
        if residual.is_empty() {
            result.erase_curr = true;
            result.add_new_node(PlanNodeEnum::ExpandAll(new_expand_all));
        } else {
            let residual_expr = and_of(residual).expect("non-empty conjuncts");
            let ctx = filter_condition.context().clone();
            let id = ctx.register_expression(ExpressionMeta::new(residual_expr));
            let mut new_filter = filter_node.clone();
            new_filter.set_condition(ContextualExpression::new(id, ctx));
            new_filter.set_input(PlanNodeEnum::ExpandAll(new_expand_all));
            result.add_new_node(PlanNodeEnum::Filter(new_filter));
        }
        Ok(Some(result))
    }
}

/// Columns visible at `node`'s output, looking through row-preserving
/// `Flatten` wrappers. A `Flatten` replays its child's rows and may carry no
/// `col_names`, so it is transparent; the first non-wrapper node's output
/// columns are the variables a filter may safely reference at this point.
fn available_columns(node: &PlanNodeEnum) -> &[String] {
    match node {
        PlanNodeEnum::Flatten(flatten) => available_columns(flatten.input()),
        _ => node.col_names(),
    }
}

/// Insert `filter` directly above the first non-`Flatten` node in `node`,
/// rebuilding any row-preserving `Flatten` wrappers on top.
fn insert_filter_below_row_preserving(
    node: &PlanNodeEnum,
    mut filter: crate::planning::plan::core::nodes::operation::filter_node::FilterNode,
) -> PlanNodeEnum {
    match node {
        PlanNodeEnum::Flatten(flatten) => {
            let mut new_flatten = flatten.clone();
            let below = insert_filter_below_row_preserving(flatten.input(), filter);
            new_flatten.set_input(below);
            PlanNodeEnum::Flatten(new_flatten)
        }
        _ => {
            filter.set_input(node.clone());
            PlanNodeEnum::Filter(filter)
        }
    }
}

impl PushDownRule for PushFilterDownExpandAllRule {
    fn can_push_down(&self, node: &PlanNodeEnum, target: &PlanNodeEnum) -> bool {
        matches!(
            (node, target),
            (PlanNodeEnum::Filter(_), PlanNodeEnum::ExpandAll(_))
        )
    }

    fn push_down(
        &self,
        ctx: &mut RewriteContext,
        node: &PlanNodeEnum,
        _target: &PlanNodeEnum,
    ) -> RewriteResult<Option<TransformResult>> {
        self.apply(ctx, node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planning::plan::core::nodes::control_flow::start_node::StartNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;
    use linkrs_core::Expression;

    #[test]
    fn test_rule_name() {
        let rule = PushFilterDownExpandAllRule::new();
        assert_eq!(rule.name(), "PushFilterDownExpandAllRule");
    }

    #[test]
    fn test_rule_pattern() {
        let rule = PushFilterDownExpandAllRule::new();
        let pattern = rule.pattern();
        assert!(pattern.node.is_some());
    }

    #[test]
    fn test_can_push_down() {
        let rule = PushFilterDownExpandAllRule::new();
        use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
        use std::sync::Arc;

        let start = StartNode::new();
        let start_enum = PlanNodeEnum::Start(start);

        let condition = Expression::Variable("test".to_string());
        let ctx = Arc::new(ExpressionAnalysisContext::new());
        let expr_meta = linkrs_core::types::expr::ExpressionMeta::new(condition);
        let id = ctx.register_expression(expr_meta);
        let ctx_expr = linkrs_core::types::ContextualExpression::new(id, ctx);
        let filter = crate::planning::plan::core::nodes::operation::filter_node::FilterNode::new(
            start_enum.clone(),
            ctx_expr,
        )
        .expect("Failed to create FilterNode");
        let filter_enum = PlanNodeEnum::Filter(filter);

        let expand_all = ExpandAllNode::new(1, vec![], "OUT");
        let expand_enum = PlanNodeEnum::ExpandAll(expand_all);

        assert!(rule.can_push_down(&filter_enum, &expand_enum));
    }

    fn anchor_scan(var: &str) -> PlanNodeEnum {
        use crate::planning::plan::core::nodes::access::graph_scan_node::ScanVerticesNode;
        let mut scan = ScanVerticesNode::new(1, "space");
        scan.set_tag("Node");
        scan.set_col_names(vec![var.to_string()]);
        PlanNodeEnum::ScanVertices(scan)
    }

    fn anchor_filter_expr(var: &str, property: &str) -> linkrs_core::types::ContextualExpression {
        use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
        use linkrs_core::types::operators::BinaryOperator;
        use linkrs_core::Value;
        use std::sync::Arc;

        let expr = Expression::Binary {
            left: Box::new(Expression::Property {
                object: Box::new(Expression::Variable(var.to_string())),
                property: property.to_string(),
            }),
            op: BinaryOperator::LessThan,
            right: Box::new(Expression::Literal(Value::Int(100))),
        };
        let ctx = Arc::new(ExpressionAnalysisContext::new());
        let id = ctx.register_expression(linkrs_core::types::expr::ExpressionMeta::new(expr));
        linkrs_core::types::ContextualExpression::new(id, ctx)
    }

    fn filter_above(
        condition: linkrs_core::types::ContextualExpression,
        input: PlanNodeEnum,
    ) -> PlanNodeEnum {
        use crate::planning::plan::core::nodes::operation::filter_node::FilterNode;
        PlanNodeEnum::Filter(FilterNode::new(input, condition).expect("filter node"))
    }

    #[test]
    fn pushes_anchor_only_filter_below_expand() {
        let mut expand_all = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand_all.set_col_names(vec!["a".to_string(), "edge".to_string(), "b".to_string()]);
        expand_all.add_input(anchor_scan("a"));
        let filter = filter_above(
            anchor_filter_expr("a", "value"),
            PlanNodeEnum::ExpandAll(expand_all),
        );

        let rule = PushFilterDownExpandAllRule::new();
        let result = rule
            .apply(
                &mut crate::optimizer::heuristic::context::RewriteContext::new(),
                &filter,
            )
            .expect("rewrite");
        let result = result.expect("some result");

        let new_node = result.new_nodes.first().expect("node");
        let PlanNodeEnum::ExpandAll(expanded) = new_node else {
            panic!("expected ExpandAll root, got {new_node:?}");
        };
        // The filter must now be below the expand (on the anchor input).
        let PlanNodeEnum::Filter(pushed) = expanded.inputs().first().expect("anchor input") else {
            panic!("expected Filter below expand");
        };
        assert!(matches!(pushed.input(), PlanNodeEnum::ScanVertices(_)));
        // The expand itself carries no filter anymore.
        assert!(expanded.filter().is_none());
    }

    #[test]
    fn pushes_earlier_variable_filter_through_flatten_to_anchor() {
        use crate::planning::plan::core::nodes::operation::flatten_node::FlattenNode;

        let mut expand1 = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand1.set_col_names(vec!["a".to_string(), "edge".to_string(), "b".to_string()]);
        expand1.add_input(anchor_scan("a"));

        let mut flatten = FlattenNode::new(PlanNodeEnum::ExpandAll(expand1), 0).expect("flatten");
        // Production `Flatten` nodes are built from a logical node whose
        // `col_names` may be empty; the rule must see through the wrapper to
        // the first hop's output columns.
        flatten.set_col_names(Vec::new());
        let flatten_enum = PlanNodeEnum::Flatten(flatten);

        let mut expand2 = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand2.set_col_names(vec![
            "a".to_string(),
            "edge".to_string(),
            "b".to_string(),
            "c".to_string(),
        ]);
        expand2.add_input(flatten_enum);

        let filter = filter_above(
            anchor_filter_expr("a", "value"),
            PlanNodeEnum::ExpandAll(expand2),
        );

        let rule = PushFilterDownExpandAllRule::new();
        let result = rule
            .apply(
                &mut crate::optimizer::heuristic::context::RewriteContext::new(),
                &filter,
            )
            .expect("rewrite")
            .expect("some result");

        let new_node = result.new_nodes.first().expect("node");
        let PlanNodeEnum::ExpandAll(expanded) = new_node else {
            panic!("expected ExpandAll root, got {new_node:?}");
        };
        // The filter must descend through the Flatten and land directly above
        // the first hop, so the earlier-variable predicate runs before the
        // second expansion.
        let PlanNodeEnum::Flatten(rebuilt_flatten) = expanded.inputs().first().expect("input")
        else {
            panic!("expected Flatten below expand");
        };
        let PlanNodeEnum::Filter(pushed) = rebuilt_flatten.input() else {
            panic!("expected Filter below Flatten");
        };
        assert!(matches!(pushed.input(), PlanNodeEnum::ExpandAll(_)));
    }

    #[test]
    fn does_not_push_filter_over_column_dropping_anchor() {
        use crate::planning::plan::core::nodes::operation::project_node::ProjectNode;
        use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
        use linkrs_core::types::expr::ExpressionMeta;
        use linkrs_core::types::ContextualExpression;
        use linkrs_core::Expression;
        use linkrs_core::YieldColumn;
        use std::sync::Arc;

        // Anchor subtree produces `x`, but the projection drops it: only `a`
        // reaches the expand input. A filter on `x` must not be pushed below
        // the expand, because `x` is unavailable there.
        let scan = anchor_scan("x");
        let expr_ctx = Arc::new(ExpressionAnalysisContext::new());
        let id = expr_ctx
            .register_expression(ExpressionMeta::new(Expression::Variable("a".to_string())));
        let project = ProjectNode::new(
            scan,
            vec![YieldColumn {
                expression: ContextualExpression::new(id, expr_ctx),
                alias: "a".to_string(),
            }],
        )
        .expect("project");
        let anchor = PlanNodeEnum::Project(project);

        let mut expand = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand.set_col_names(vec!["a".to_string(), "edge".to_string(), "b".to_string()]);
        expand.add_input(anchor);

        let filter = filter_above(
            anchor_filter_expr("x", "value"),
            PlanNodeEnum::ExpandAll(expand),
        );

        let rule = PushFilterDownExpandAllRule::new();
        let result = rule
            .apply(
                &mut crate::optimizer::heuristic::context::RewriteContext::new(),
                &filter,
            )
            .expect("rewrite");
        assert!(
            result.is_none(),
            "filter over a dropped variable must not be pushed"
        );
    }

    #[test]
    fn keeps_neighbor_filter_absorbed_in_expand() {
        let mut expand_all = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand_all.set_col_names(vec!["a".to_string(), "edge".to_string(), "b".to_string()]);
        expand_all.add_input(anchor_scan("a"));
        // Filter on the neighbor variable `b` must stay on the expand.
        let filter = filter_above(
            anchor_filter_expr("b", "value"),
            PlanNodeEnum::ExpandAll(expand_all),
        );

        let rule = PushFilterDownExpandAllRule::new();
        let result = rule
            .apply(
                &mut crate::optimizer::heuristic::context::RewriteContext::new(),
                &filter,
            )
            .expect("rewrite");
        let result = result.expect("some result");
        let new_node = result.new_nodes.first().expect("node");
        let PlanNodeEnum::ExpandAll(expanded) = new_node else {
            panic!("expected ExpandAll root");
        };
        assert!(
            expanded.filter().is_some(),
            "neighbor filter must stay absorbed on the expand"
        );
    }

    #[test]
    fn pushes_output_conjuncts_of_compound_filter_into_hop() {
        use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
        use linkrs_core::types::operators::BinaryOperator;
        use linkrs_core::Value;
        use std::sync::Arc;

        fn comparison(var: &str, prop: &str) -> Expression {
            Expression::Binary {
                left: Box::new(Expression::Property {
                    object: Box::new(Expression::Variable(var.to_string())),
                    property: prop.to_string(),
                }),
                op: BinaryOperator::GreaterThan,
                right: Box::new(Expression::Literal(Value::Int(1))),
            }
        }

        let mut expand_all = ExpandAllNode::new(1, vec!["Link".to_string()], "OUT");
        expand_all.set_col_names(vec!["b".to_string(), "r".to_string(), "c".to_string()]);
        expand_all.add_input(anchor_scan("b"));
        let compound = Expression::Binary {
            left: Box::new(comparison("a", "value")),
            op: BinaryOperator::And,
            right: Box::new(comparison("r", "weight")),
        };
        let ctx = Arc::new(ExpressionAnalysisContext::new());
        let id = ctx.register_expression(ExpressionMeta::new(compound));
        let condition = ContextualExpression::new(id, ctx);
        let filter = filter_above(condition, PlanNodeEnum::ExpandAll(expand_all));

        let rule = PushFilterDownExpandAllRule::new();
        let result = rule
            .apply(
                &mut crate::optimizer::heuristic::context::RewriteContext::new(),
                &filter,
            )
            .expect("rewrite")
            .expect("some result");
        let new_node = result.new_nodes.first().expect("node");
        let PlanNodeEnum::Filter(retained) = new_node else {
            panic!("full filter must stay above the expand, got {new_node:?}");
        };
        let PlanNodeEnum::ExpandAll(expanded) = retained.input() else {
            panic!("expected ExpandAll below retained filter");
        };
        let hop_filter = expanded.filter().expect("hop filter must be set");
        let hop_expr = hop_filter.get_expression().expect("hop filter expression");
        assert_eq!(
            hop_expr.get_variables(),
            vec!["r".to_string()],
            "only the output-var conjunct may be pushed into the hop"
        );
    }
}
