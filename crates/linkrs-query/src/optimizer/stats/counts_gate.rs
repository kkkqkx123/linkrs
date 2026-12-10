//! Counts-only plan gate for statistics collection.
//!
//! Decides whether a planned query is count-shaped: its optimization makes
//! no property-, degree- or census-driven choice (no property predicates,
//! joins, expansions, group keys or property projections), so collecting tag/edge
//! counts alone preserves plan quality while skipping the property phase that
//! dominates wide-table collection cost.
//!
//! The gate is conservative by construction: any unrecognized node,
//! expression shape or subquery falls back to full collection. A wrong
//! "counts-only" answer can only degrade plan quality, never results,
//! but the fallback keeps even that risk off unknown shapes.

use linkrs_core::types::expr::visitor::ExpressionVisitor;
use linkrs_core::types::expr::visitor_collectors::PropertyCollector;
use linkrs_core::types::expr::Expression;

use crate::optimizer::analysis::ExpressionAnalyzer;
use crate::planning::plan::core::nodes::base::plan_node_traits::SingleInputNode;
use crate::planning::plan::ExecutionPlan;
use crate::planning::plan::PlanNodeEnum;

/// Whether `plan` is count-shaped, so counts-only statistics suffice.
pub fn plan_is_counts_only(plan: &ExecutionPlan) -> bool {
    let Some(root) = plan.root.as_ref() else {
        return false;
    };
    node_is_counts_only(root)
}

fn node_is_counts_only(node: &PlanNodeEnum) -> bool {
    match node {
        PlanNodeEnum::Start(_) => true,
        PlanNodeEnum::ScanVertices(n) => n.filter().is_none(),
        PlanNodeEnum::ScanEdges(n) => n.filter().is_none(),
        PlanNodeEnum::Limit(n) => node_is_counts_only(n.input()),
        PlanNodeEnum::DataCollect(n) => node_is_counts_only(n.input()),
        PlanNodeEnum::Filter(n) => {
            // Label/tag filters mention variables and labels, never
            // properties, so they need no selectivity statistics; any
            // property predicate falls back to full collection.
            contextual_is_property_free(n.condition()) && node_is_counts_only(n.input())
        }
        PlanNodeEnum::Aggregate(n) => aggregate_is_counts_only(n) && node_is_counts_only(n.input()),
        PlanNodeEnum::Project(n) => project_is_counts_only(n) && node_is_counts_only(n.input()),
        _ => false,
    }
}

/// Aggregates are count-safe without group keys, grouping sets, distinct
/// modifiers or argument filters, and with property- and subquery-free
/// arguments (`count(*)` and `count(1)` shapes).
fn aggregate_is_counts_only(n: &crate::planning::plan::core::nodes::AggregateNode) -> bool {
    if !n.group_keys().is_empty() || !n.grouping_sets().is_empty() {
        return false;
    }
    if n.aggregation_distinct().iter().any(|distinct| *distinct) {
        return false;
    }
    if n.aggregation_filters()
        .iter()
        .any(|filter| filter.is_some())
    {
        return false;
    }
    n.aggregation_args()
        .iter()
        .all(|args| args.iter().all(expr_is_property_free))
}

/// Projections are count-safe when no output column references a property
/// or embeds a subquery (bare `count(*)` result columns).
fn project_is_counts_only(n: &crate::planning::plan::core::nodes::ProjectNode) -> bool {
    n.columns()
        .iter()
        .all(|column| contextual_is_property_free(&column.expression))
}

/// Whether a bound contextual expression mentions no property and embeds
/// no subquery, via the shared expression analyzer.
fn contextual_is_property_free(expr: &linkrs_core::types::expr::ContextualExpression) -> bool {
    let analyzer = ExpressionAnalyzer::new();
    let analysis = analyzer.analyze(expr);
    analysis.referenced_properties.is_empty() && !analysis.contains_subquery
}

/// Whether a plain aggregate argument expression mentions no property and
/// embeds no subquery. Conservative: collection misses only degrade plan
/// quality, so unknown shapes stay out via the visitor's coverage.
fn expr_is_property_free(expr: &Expression) -> bool {
    if expr.find(&is_subquery).is_some() {
        return false;
    }
    let mut collector = PropertyCollector::new();
    collector.visit(expr);
    collector.properties.is_empty()
}

fn is_subquery(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Exists { .. }
            | Expression::In { .. }
            | Expression::CountSubquery { .. }
            | Expression::ScalarSubquery { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_plan_needs_full_collection() {
        let plan = ExecutionPlan::new(None);
        assert!(!plan_is_counts_only(&plan));
    }

    #[test]
    fn bare_scan_is_counts_only() {
        use crate::planning::plan::core::nodes::ScanVerticesNode;
        let scan = ScanVerticesNode::new(0, "bench");
        let plan = ExecutionPlan::new(Some(PlanNodeEnum::ScanVertices(scan)));
        assert!(plan_is_counts_only(&plan));
    }

    #[test]
    fn star_count_argument_is_property_free() {
        let expr = Expression::Variable("count(*)".to_string());
        assert!(expr_is_property_free(&expr));
        let expr = Expression::Literal(linkrs_core::Value::Int(1));
        assert!(expr_is_property_free(&expr));
    }

    #[test]
    fn property_access_is_not_property_free() {
        let expr = Expression::property(Expression::variable("n"), "name");
        assert!(!expr_is_property_free(&expr));
    }

    #[test]
    fn subquery_argument_is_not_property_free() {
        let expr = Expression::CountSubquery {
            body: Box::new(linkrs_core::types::expr::SubqueryBody {
                id: 0,
                patterns: Vec::new(),
                parsed_patterns: Vec::new(),
                where_clause: None,
                return_expr: None,
            }),
        };
        assert!(!expr_is_property_free(&expr));
    }
}
