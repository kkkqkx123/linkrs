//! Unified MATCH Statement Planner
//!
//! Implement the StatementPlanner interface to handle the complete planning of MATCH queries.
//! It integrates the following functions:
//!   - Node and edge pattern matching (supports multiple paths)
//!   - WHERE condition filtering
//!   - RETURN Projection
//!   - ORDER BY: Sorting
//!   - LIMIT/SKIP – Pagination options
//!   - Selection of intelligent scanning strategies (index scanning, attribute scanning, full table scanning)

use crate::binder::expr_converter::{bound_expr_to_contextual, bound_projection_to_yield_column};
use crate::binder::validation::CypherClauseKind;
use crate::binder::BoundStatement;
use crate::metadata::MetadataContext;
use crate::parser::ast::Stmt;
use crate::parser::OrderByItem;
use crate::planning::join_order::JoinOrderStats;
use crate::planning::plan::SubPlan;
use crate::planning::planner::{Planner, PlannerError};
use crate::planning::statements::clauses::{
    OrderByClausePlanner, PaginationPlanner, ReturnClausePlanner, WhereClausePlanner,
};
use crate::planning::statements::pattern_planner;
use crate::planning::statements::pattern_planner::PlanningContext;
use crate::planning::statements::plan_combiner;
use crate::planning::statements::statement_planner::{ClausePlanner, StatementPlanner};
use crate::QueryContext;
use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
use std::sync::Arc;

/// Pagination Information Structure
#[derive(Debug, Clone)]
pub struct PaginationInfo {
    pub skip: usize,
    pub limit: usize,
}

/// MATCH Statement Planner
///
/// Responsible for converting MATCH queries into executable execution plans.
/// Implement the StatementPlanner interface to provide a unified planning entry point.
/// Delegates clause-level planning (WHERE, RETURN, ORDER BY, LIMIT) to ClausePlanner implementations.
/// Delegates pattern planning, index selection, plan combination, and expression construction
/// to dedicated sub-modules.
#[derive(Debug, Clone)]
pub struct MatchStatementPlanner {
    config: MatchPlannerConfig,
    expr_context: Option<Arc<ExpressionAnalysisContext>>,
    metadata_context: Option<MetadataContext>,
    where_planner: WhereClausePlanner,
    return_planner: ReturnClausePlanner,
    order_by_planner: OrderByClausePlanner,
    pagination_planner: PaginationPlanner,
}

#[derive(Debug, Clone)]
pub struct MatchPlannerConfig {
    pub default_limit: usize,
    pub max_limit: usize,
    pub enable_index_optimization: bool,
}

impl Default for MatchPlannerConfig {
    fn default() -> Self {
        Self {
            default_limit: 10000,
            max_limit: 100000,
            enable_index_optimization: true,
        }
    }
}

impl Default for MatchStatementPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl MatchStatementPlanner {
    pub fn new() -> Self {
        Self {
            config: MatchPlannerConfig::default(),
            expr_context: None,
            metadata_context: None,
            where_planner: WhereClausePlanner::new(),
            return_planner: ReturnClausePlanner::new(),
            order_by_planner: OrderByClausePlanner::new(),
            pagination_planner: PaginationPlanner::new(),
        }
    }

    pub fn with_config(config: MatchPlannerConfig) -> Self {
        Self {
            config,
            expr_context: None,
            metadata_context: None,
            where_planner: WhereClausePlanner::new(),
            return_planner: ReturnClausePlanner::new(),
            order_by_planner: OrderByClausePlanner::new(),
            pagination_planner: PaginationPlanner::new(),
        }
    }
}

impl Planner for MatchStatementPlanner {
    fn plan_bound(
        &mut self,
        ctx: &crate::planning::context::PlanContext<'_>,
    ) -> Result<SubPlan, PlannerError> {
        let bound = ctx.bound;
        let qctx = ctx.qctx.clone();
        let metadata = ctx.metadata;
        let bound_match = match bound {
            BoundStatement::Match(m) => m,
            _ => {
                return Err(PlannerError::UnsupportedOperation(
                    "Expected a MATCH bound statement".to_string(),
                ));
            }
        };
        let bound_delete = bound_match.delete_clause.clone();

        let space_id = qctx.space_id().unwrap_or(1);
        let space_name = qctx.space_name().unwrap_or_else(|| "default".to_string());

        if let Some(metadata_context) = metadata {
            self.metadata_context = Some(metadata_context.clone());
        }

        // Pattern topology still comes from the parsed statement supplied
        // by the caller; clause inputs (WHERE / RETURN / ORDER BY /
        // LIMIT / SKIP) come from the bound statement. The caller must
        // attach the AST; there is no query-text re-parse here.
        let source_ast = ctx.ast.clone().ok_or_else(|| {
            PlannerError::MissingInput(
                "MatchStatementPlanner requires PlanContext with AST".to_string(),
            )
        })?;
        // A piped query carries the whole statement in the parsed form; when planning
        // one of its stages, unwrap the pipe and plan its first MATCH stage.
        let mut stmt = source_ast.stmt().clone();
        let mut unwrapped = false;
        loop {
            match stmt {
                Stmt::Pipe(pipe) => {
                    stmt = *pipe.left.clone();
                    unwrapped = true;
                }
                Stmt::Explain(explain) => {
                    stmt = *explain.statement.clone();
                    unwrapped = true;
                }
                Stmt::Profile(profile) => {
                    stmt = *profile.statement.clone();
                    unwrapped = true;
                }
                _ => break,
            }
        }
        let ast = if unwrapped {
            Arc::new(crate::parser::ast::stmt::Ast::new(
                stmt,
                source_ast.expr_context().clone(),
            ))
        } else {
            source_ast
        };
        self.expr_context = Some(ast.expr_context().clone());

        // Variable existence comes from the bound query graph, not from a
        // synthesized validation wrapper: the planner consumes the resolved
        // statement and never rebuilds binder output.
        let known_variables = bound_match
            .query_graph
            .nodes
            .iter()
            .map(|node| node.variable.clone())
            .chain(bound_match.query_graph.edges.iter().flat_map(|edge| {
                [
                    edge.variable.clone(),
                    edge.src_variable.clone(),
                    edge.dst_variable.clone(),
                ]
            }))
            .filter(|name| !name.is_empty())
            .collect::<std::collections::HashSet<_>>();

        self.plan_match_pattern(
            &ast,
            space_id,
            &space_name,
            &known_variables,
            &qctx,
            bound_match,
            bound_delete,
            ctx.join_order_stats.as_ref(),
        )
    }
}

impl StatementPlanner for MatchStatementPlanner {
    fn statement_type(&self) -> &'static str {
        "MATCH"
    }

    fn supported_clause_kinds(&self) -> &[CypherClauseKind] {
        const SUPPORTED_CLAUSES: &[CypherClauseKind] = &[
            CypherClauseKind::Match,
            CypherClauseKind::Where,
            CypherClauseKind::Return,
            CypherClauseKind::OrderBy,
            CypherClauseKind::Pagination,
        ];
        SUPPORTED_CLAUSES
    }
}

impl MatchStatementPlanner {
    fn plan_match_pattern(
        &mut self,
        ast: &Arc<crate::parser::ast::stmt::Ast>,
        space_id: u64,
        space_name: &str,
        known_variables: &std::collections::HashSet<String>,
        qctx: &Arc<QueryContext>,
        bound_match: &crate::binder::bound::BoundMatchStatement,
        bound_delete: Option<crate::binder::bound::BoundMatchDeleteClause>,
        join_stats: Option<&JoinOrderStats>,
    ) -> Result<SubPlan, PlannerError> {
        let stmt = ast.stmt();
        match stmt {
            Stmt::Match(match_stmt) => {
                // Resolved-clause conversions share the statement expression
                // context. Pattern topology still comes from the AST (the
                // bound query graph only represents conjunctive single-hop
                // shapes), so this context stays syntax-derived until
                // patterns bind fully.
                let expr_ctx = self
                    .expr_context
                    .as_ref()
                    .ok_or_else(|| {
                        PlannerError::PlanGenerationFailed(
                            "Expression context is unavailable".to_string(),
                        )
                    })?
                    .clone();
                // The bound WHERE condition is converted once and shared by
                // index selection (via the planning context) and the filter
                // step below, so both observe the resolved expression.
                let bound_where_ctx = bound_match
                    .where_clause
                    .as_ref()
                    .map(|w| bound_expr_to_contextual(&w.condition, &expr_ctx))
                    .transpose()
                    .map_err(PlannerError::PlanGenerationFailed)?;
                // Each pattern plans under its own optionality and the
                // variables bound by the patterns planned before it.
                macro_rules! pattern_ctx {
                    ($optional:expr, $known:expr) => {
                        PlanningContext {
                            space_id,
                            space_name,
                            known_variables: $known,
                            qctx,
                            enable_index_optimization: self.config.enable_index_optimization,
                            metadata_context: &self.metadata_context,
                            expr_context: &self.expr_context,
                            where_expression: bound_where_ctx
                                .as_ref()
                                .or(match_stmt.where_clause.as_ref()),
                            optional: $optional,
                        }
                    };
                }

                // The join-order path covers every pattern at once; the
                // fallback path plans the first pattern here and cross joins
                // the rest below.
                let stats_backed = join_stats.map(|s| !s.is_empty()).unwrap_or(false);
                let (mut plan, joined_by_optimizer) = if match_stmt.patterns.is_empty() {
                    (
                        pattern_planner::plan_node_pattern(space_id, space_name)?,
                        false,
                    )
                } else if let Some(mut join_plan) = self.try_join_order_plan(
                    match_stmt,
                    bound_match,
                    space_id,
                    space_name,
                    join_stats,
                ) {
                    join_plan.join_order_stats_backed = stats_backed;
                    (join_plan, true)
                } else {
                    let first_pattern = &match_stmt.patterns[0];
                    let first_ctx =
                        pattern_ctx!(match_stmt.pattern_is_optional(0), known_variables);
                    (
                        pattern_planner::plan_path_pattern(first_pattern, &first_ctx)?,
                        false,
                    )
                };

                if !joined_by_optimizer {
                    // Equi-join keys come from the same resolved condition
                    // the filter step plans below. Patterns that share a
                    // variable with the accumulated plan correlate on it:
                    // a pattern headed by a bound variable stacks its edge
                    // chain onto the accumulated rows (optional clauses
                    // null-extend per seed), other shared variables join
                    // on equality, and only disjoint patterns fall back
                    // to the WHERE-keyed or cartesian combination.
                    let join_condition = bound_where_ctx
                        .as_ref()
                        .or(match_stmt.where_clause.as_ref());
                    let mut bound_variables: std::collections::HashSet<String> =
                        known_variables.clone();
                    if let Some(root) = plan.root.as_ref() {
                        bound_variables.extend(root.col_names().iter().cloned());
                    }
                    for (idx, pattern) in match_stmt.patterns.iter().enumerate().skip(1) {
                        let pat_optional = match_stmt.pattern_is_optional(idx);
                        let pat_ctx = pattern_ctx!(pat_optional, &bound_variables);
                        let plan_cols: std::collections::HashSet<String> = plan
                            .root
                            .as_ref()
                            .map(|root| root.col_names().iter().cloned().collect())
                            .unwrap_or_default();
                        let anchored_head = pattern_planner::pattern_anchored_head(pattern)
                            .filter(|head| plan_cols.contains(head));
                        if let Some(head) = anchored_head {
                            let anchored = pattern_planner::plan_path_pattern_anchored(
                                pattern, &pat_ctx, &head,
                            )?;
                            plan = if anchored.root.is_some() {
                                plan_combiner::connect_node_to_edge_expansion(
                                    plan, anchored, &head,
                                )?
                            } else {
                                plan
                            };
                        } else {
                            let pat_vars = pattern_planner::pattern_variable_names(pattern);
                            let mut shared: Vec<String> =
                                pat_vars.intersection(&plan_cols).cloned().collect();
                            shared.sort();
                            let path_plan = pattern_planner::plan_path_pattern(pattern, &pat_ctx)?;
                            plan = if !shared.is_empty() {
                                plan_combiner::join_on_shared_variables(
                                    plan,
                                    path_plan,
                                    &shared,
                                    &expr_ctx,
                                    pat_optional,
                                )?
                            } else if pat_optional {
                                plan_combiner::left_join_plans(plan, path_plan)?
                            } else {
                                plan_combiner::join_plans(plan, path_plan, join_condition)?
                            };
                        }
                        bound_variables = known_variables.clone();
                        if let Some(root) = plan.root.as_ref() {
                            bound_variables.extend(root.col_names().iter().cloned());
                        }
                    }
                }

                // Clause convergence: the bound statement is the
                // authoritative clause source. Each clause prefers its bound
                // form and falls back to the syntax tree only when the
                // binder produced nothing, which only happens for direct
                // planner invocations that bypass binding. Pattern topology
                // (`patterns`, `optional`) still reads the AST: the bound
                // query graph only represents conjunctive single-hop shapes.
                if let Some(condition) = bound_where_ctx {
                    plan = self
                        .where_planner
                        .plan_condition(qctx.clone(), condition, plan)?;
                } else if has_where_clause(stmt) {
                    plan = self
                        .where_planner
                        .transform_clause(qctx.clone(), stmt, plan)?;
                }

                if let Some(bound_return) = bound_match.return_clause.as_ref() {
                    let columns = bound_return
                        .items
                        .iter()
                        .map(|item| bound_projection_to_yield_column(item, &expr_ctx))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(PlannerError::PlanGenerationFailed)?;
                    let having = bound_return
                        .having
                        .as_ref()
                        .map(|h| bound_expr_to_contextual(h, &expr_ctx))
                        .transpose()
                        .map_err(PlannerError::PlanGenerationFailed)?;
                    let sample = bound_return.sample.as_ref().map(|s| s.count);
                    plan = self.return_planner.plan_projection(
                        qctx.clone(),
                        columns,
                        bound_return.distinct,
                        having,
                        sample,
                        plan,
                    )?;
                } else if has_return_clause(stmt) {
                    let distinct = extract_distinct_flag_from_stmt(stmt);
                    self.return_planner.set_distinct(distinct);
                    plan = self
                        .return_planner
                        .transform_clause(qctx.clone(), stmt, plan)?;
                }

                if let Some(bound_order) = bound_match.order_by.as_ref() {
                    let items = bound_order
                        .iter()
                        .map(|item| {
                            bound_expr_to_contextual(&item.expression, &expr_ctx).map(
                                |expression| OrderByItem {
                                    expression,
                                    direction: item.direction,
                                },
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(PlannerError::PlanGenerationFailed)?;
                    plan = self
                        .order_by_planner
                        .plan_items(qctx.clone(), items, plan)?;
                } else if has_order_by_clause(stmt) {
                    plan = self
                        .order_by_planner
                        .transform_clause(qctx.clone(), stmt, plan)?;
                }

                // The parser clones RETURN's LIMIT/SKIP onto the MATCH
                // statement, and the binder clones them again onto the bound
                // statement, so bound presence mirrors the AST check.
                if bound_match.limit.is_some() || bound_match.skip.is_some() {
                    let skip = bound_match.skip.as_ref().map(|s| s.count).unwrap_or(0);
                    let limit = bound_match.limit.as_ref().map(|l| l.count).unwrap_or(100);
                    plan = self.pagination_planner.plan_pagination(skip, limit, plan)?;
                } else if has_pagination(stmt) {
                    plan = self
                        .pagination_planner
                        .transform_clause(qctx.clone(), stmt, plan)?;
                }

                if let Some(delete_clause) = &match_stmt.delete_clause {
                    plan = if let Some(bound_delete_clause) = bound_delete.as_ref() {
                        let edge_type =
                            pattern_planner::extract_edge_type_from_patterns(&match_stmt.patterns);
                        pattern_planner::plan_match_delete_bound(
                            plan,
                            bound_delete_clause,
                            space_name,
                            edge_type,
                        )?
                    } else {
                        pattern_planner::plan_match_delete(
                            plan,
                            delete_clause,
                            space_name,
                            match_stmt,
                        )?
                    };
                }

                Ok(plan)
            }
            _ => Err(PlannerError::InvalidOperation(
                "Expected MATCH statement".to_string(),
            )),
        }
    }

    /// Try the join-order path for conjunctive MATCH patterns.
    ///
    /// Returns `None` (caller falls back to the `ExpandAll` chain)
    /// when the patterns are ineligible: optional matches, deletes,
    /// patterns the graph converter rejected, graphs without rels
    /// (single-node lookups plan better as direct scans), or single
    /// pattern queries (extend joins do not correlate node-rel pairs).
    fn try_join_order_plan(
        &self,
        match_stmt: &crate::parser::ast::MatchStmt,
        bound_match: &crate::binder::bound::BoundMatchStatement,
        space_id: u64,
        space_name: &str,
        join_stats: Option<&JoinOrderStats>,
    ) -> Option<SubPlan> {
        if match_stmt.optional
            || match_stmt.pattern_optional.iter().any(|o| *o)
            || match_stmt.delete_clause.is_some()
        {
            return None;
        }
        // Single-pattern queries use the ExpandAll chain because
        // the join-order enumerator's extend joins cannot correlate
        // node-rel pairs (rel-only base scans don't include endpoint
        // nodes, leading to cross products).
        if match_stmt.patterns.len() <= 1 {
            return None;
        }
        // A pattern without an edge contributes only a node scan, and
        // the enumerator cannot correlate that scan with the endpoint
        // of another pattern's rel scan (same cross-product failure
        // as the single-pattern case). Such statements take the
        // fallback chain, which anchors shared variables directly.
        let all_patterns_have_edges = match_stmt.patterns.iter().all(|pattern| {
            matches!(pattern, crate::parser::ast::pattern::Pattern::Path(path)
            if path.elements.iter().any(|element| matches!(
                element,
                crate::parser::ast::pattern::PathElement::Edge(_)
            )))
        });
        if !all_patterns_have_edges {
            return None;
        }
        // Prefer the bound query graph; fall back to the AST converter for
        // shapes the binder does not represent.
        let graph =
            crate::planning::join_order::query_graph_from_bound_graph(&bound_match.query_graph)
                .or_else(|| {
                    crate::planning::join_order::query_graph_from_match_patterns(
                        &match_stmt.patterns,
                    )
                })?;
        if graph.num_rels() == 0 {
            return None;
        }
        let graph = std::sync::Arc::new(graph);
        let mut enumerator = crate::planning::join_order::JoinOrderEnumerator::new()
            .with_space(space_id, space_name);
        if let Some(stats) = join_stats {
            enumerator = enumerator.with_stats(stats.clone());
        }
        // A user join hint takes precedence over automatic enumeration; an
        // unresolvable hint falls back to the ExpandAll path rather than
        // failing the query. The bound hint (already scope-checked by the
        // binder) wins over the parsed AST hint.
        let logical = match &bound_match.join_hint {
            Some(hint) => {
                let join_hint = crate::planning::join_order::JoinHint::from_bound(hint)?;
                enumerator.plan_with_hint(&graph, &join_hint).ok()?
            }
            None => match &match_stmt.join_hint {
                Some(hint) => {
                    let join_hint = crate::planning::join_order::JoinHint::from_ast(hint)?;
                    enumerator.plan_with_hint(&graph, &join_hint).ok()?
                }
                None => enumerator.plan_query_graph(&graph)?,
            },
        };
        Some(SubPlan::from_logical_root(logical))
    }
}

fn has_where_clause(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Match(match_stmt) if match_stmt.where_clause.is_some())
}

fn has_return_clause(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Match(match_stmt) if match_stmt.return_clause.is_some())
}

fn has_order_by_clause(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Match(match_stmt) if match_stmt.order_by.is_some())
}

fn has_pagination(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Match(match_stmt) if match_stmt.limit.is_some() || match_stmt.skip.is_some())
}

fn extract_distinct_flag_from_stmt(stmt: &Stmt) -> bool {
    if let Stmt::Match(match_stmt) = stmt {
        if let Some(return_clause) = &match_stmt.return_clause {
            return return_clause.distinct;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::bound::{
        BoundAggregateCall, BoundExpression, BoundMatchStatement, BoundOrderByItem,
        BoundProjectionClause, BoundProjectionItem, BoundWhereClause,
    };
    use crate::parser::ast::hint::JoinHintAst;
    use crate::parser::ast::pattern::{
        EdgePattern, NodePattern, PathElement, PathPattern, Pattern,
    };
    use crate::parser::ast::types::{LimitClause, SkipClause};
    use crate::parser::ast::MatchStmt;
    use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
    use linkrs_core::types::graph_schema::EdgeDirection;
    use linkrs_core::types::operators::BinaryOperator;
    use linkrs_core::types::semantic::ValueType;
    use linkrs_core::types::OrderDirection;
    use linkrs_core::types::Span;
    use linkrs_core::{DataType, Value};

    fn node(var: &str) -> PathElement {
        PathElement::Node(NodePattern::new(
            Some(var.to_string()),
            Vec::new(),
            None,
            Vec::new(),
            Span::default(),
        ))
    }

    fn edge(var: &str) -> PathElement {
        PathElement::Edge(EdgePattern::new(
            Some(var.to_string()),
            Vec::new(),
            None,
            Vec::new(),
            EdgeDirection::Out,
            None,
            Span::default(),
        ))
    }

    fn path(elements: Vec<PathElement>) -> Pattern {
        Pattern::Path(PathPattern::new(elements, Span::default()))
    }

    fn stmt(patterns: Vec<Pattern>, join_hint: Option<JoinHintAst>, optional: bool) -> MatchStmt {
        let pattern_optional = vec![optional; patterns.len()];
        MatchStmt {
            span: Span::default(),
            patterns,
            join_hint,
            where_clause: None,
            return_clause: None,
            order_by: None,
            limit: None,
            skip: None,
            optional,
            pattern_optional,
            delete_clause: None,
        }
    }

    fn two_hop() -> Vec<Pattern> {
        vec![
            path(vec![node("a"), edge("e1"), node("b")]),
            path(vec![node("a"), edge("e2"), node("c")]),
        ]
    }

    fn empty_bound() -> crate::binder::bound::BoundMatchStatement {
        crate::binder::bound::BoundMatchStatement {
            query_graph: crate::binder::QueryGraph::new(),
            join_hint: None,
            where_clause: None,
            return_clause: None,
            order_by: None,
            limit: None,
            skip: None,
            optional: false,
            delete_clause: None,
        }
    }

    #[test]
    fn conjunctive_match_uses_join_order() {
        let planner = MatchStatementPlanner::new();
        let bound = empty_bound();
        let plan =
            planner.try_join_order_plan(&stmt(two_hop(), None, false), &bound, 1, "default", None);
        assert!(plan.is_some(), "two-hop MATCH should take the join path");
    }

    #[test]
    fn binary_hint_plans_through_solver() {
        let planner = MatchStatementPlanner::new();
        let hint = JoinHintAst::Binary {
            left: "e1".to_string(),
            right: "e2".to_string(),
        };
        let bound = empty_bound();
        let plan = planner.try_join_order_plan(
            &stmt(two_hop(), Some(hint), false),
            &bound,
            1,
            "default",
            None,
        );
        assert!(plan.is_some(), "hinted MATCH should plan");
    }

    #[test]
    fn optional_match_falls_back() {
        let planner = MatchStatementPlanner::new();
        let bound = empty_bound();
        let plan =
            planner.try_join_order_plan(&stmt(two_hop(), None, true), &bound, 1, "default", None);
        assert!(plan.is_none(), "OPTIONAL MATCH keeps the fallback path");
    }

    #[test]
    fn unknown_hint_variable_falls_back() {
        let planner = MatchStatementPlanner::new();
        let hint = JoinHintAst::Binary {
            left: "e1".to_string(),
            right: "zzz".to_string(),
        };
        let bound = empty_bound();
        let plan = planner.try_join_order_plan(
            &stmt(two_hop(), Some(hint), false),
            &bound,
            1,
            "default",
            None,
        );
        assert!(plan.is_none(), "bad hint falls back instead of failing");
    }

    #[test]
    fn single_pattern_falls_back() {
        let planner = MatchStatementPlanner::new();
        let patterns = vec![path(vec![node("a"), edge("e1"), node("b")])];
        let bound = empty_bound();
        let plan =
            planner.try_join_order_plan(&stmt(patterns, None, false), &bound, 1, "default", None);
        assert!(
            plan.is_none(),
            "single-pattern MATCH uses the fallback ExpandAll path"
        );
    }

    // ── Bound-clause convergence ─────────────────────────────────────
    //
    // Clauses must come from the bound statement even when the syntax tree
    // carries nothing; the AST entries below only cover direct invocations
    // that bypass binding.

    fn bound_var(name: &str) -> BoundExpression {
        BoundExpression::Variable(name.to_string(), DataType::Unknown)
    }

    fn plan_with_clauses(match_stmt: MatchStmt, bound: BoundMatchStatement) -> SubPlan {
        let expr_ctx = Arc::new(ExpressionAnalysisContext::new());
        let ast = Arc::new(crate::parser::ast::stmt::Ast::new(
            Stmt::Match(match_stmt),
            expr_ctx,
        ));
        let qctx = Arc::new(QueryContext::new(Arc::new(crate::QueryRequestContext {
            session_id: None,
            user_name: None,
            space_name: None,
            query: String::new(),
            parameters: std::collections::HashMap::new(),
            ..Default::default()
        })));
        let owned = crate::binder::BoundStatement::Match(bound);
        let ctx =
            crate::planning::context::PlanContext::without_metadata(&owned, qctx).with_ast(ast);
        let mut planner = MatchStatementPlanner::new();
        planner
            .plan_bound(&ctx)
            .expect("bound planning should succeed")
    }

    fn bound_with_clauses(
        where_clause: Option<BoundWhereClause>,
        return_clause: Option<BoundProjectionClause>,
        order_by: Option<Vec<BoundOrderByItem>>,
        limit: Option<LimitClause>,
        skip: Option<SkipClause>,
    ) -> BoundMatchStatement {
        BoundMatchStatement {
            query_graph: crate::binder::QueryGraph::new(),
            join_hint: None,
            where_clause,
            return_clause,
            order_by,
            limit,
            skip,
            optional: false,
            delete_clause: None,
        }
    }

    fn plan_root_name(plan: &SubPlan) -> &'static str {
        match plan.root.as_ref().expect("plan should have a root") {
            crate::planning::plan::PlanNodeEnum::Filter(_) => "Filter",
            crate::planning::plan::PlanNodeEnum::Project(_) => "Project",
            crate::planning::plan::PlanNodeEnum::Sort(_) => "Sort",
            crate::planning::plan::PlanNodeEnum::Limit(_) => "Limit",
            crate::planning::plan::PlanNodeEnum::Aggregate(_) => "Aggregate",
            _ => "other",
        }
    }

    #[test]
    fn bound_where_applies_filter_without_ast_clause() {
        let bound = bound_with_clauses(
            Some(BoundWhereClause {
                condition: bound_var("a"),
            }),
            None,
            None,
            None,
            None,
        );
        let plan = plan_with_clauses(stmt(two_hop(), None, false), bound);
        assert_eq!(plan_root_name(&plan), "Filter");
    }

    #[test]
    fn bound_return_applies_projection_without_ast_clause() {
        let bound = bound_with_clauses(
            None,
            Some(BoundProjectionClause {
                items: vec![BoundProjectionItem {
                    expression: bound_var("a"),
                    alias: Some("n".to_string()),
                }],
                distinct: false,
                where_clause: None,
                order_by: None,
                limit: None,
                skip: None,
                sample: None,
                having: None,
            }),
            None,
            None,
            None,
        );
        let plan = plan_with_clauses(stmt(two_hop(), None, false), bound);
        assert_eq!(plan_root_name(&plan), "Project");
    }

    #[test]
    fn bound_order_by_applies_sort_without_ast_clause() {
        let bound = bound_with_clauses(
            None,
            None,
            Some(vec![BoundOrderByItem {
                expression: bound_var("a"),
                direction: OrderDirection::Desc,
            }]),
            None,
            None,
        );
        let plan = plan_with_clauses(stmt(two_hop(), None, false), bound);
        assert_eq!(plan_root_name(&plan), "Sort");
    }

    #[test]
    fn bound_pagination_applies_limit_without_ast_clause() {
        let bound = bound_with_clauses(
            None,
            None,
            None,
            Some(LimitClause {
                count: 10,
                span: Span::default(),
            }),
            None,
        );
        let plan = plan_with_clauses(stmt(two_hop(), None, false), bound);
        assert_eq!(plan_root_name(&plan), "Limit");
    }

    #[test]
    fn bound_having_applies_filter_over_aggregate() {
        let bound = bound_with_clauses(
            None,
            Some(BoundProjectionClause {
                items: vec![
                    BoundProjectionItem {
                        expression: bound_var("a"),
                        alias: Some("a".to_string()),
                    },
                    BoundProjectionItem {
                        expression: BoundExpression::Aggregate(BoundAggregateCall {
                            function_name: "COUNT".to_string(),
                            arguments: vec![bound_var("a")],
                            distinct: false,
                            alias: None,
                            filter: None,
                            return_type: ValueType::Int,
                        }),
                        alias: Some("c".to_string()),
                    },
                ],
                distinct: false,
                where_clause: None,
                order_by: None,
                limit: None,
                skip: None,
                sample: None,
                having: Some(BoundExpression::BinaryOp {
                    left: Box::new(bound_var("c")),
                    op: BinaryOperator::GreaterThan,
                    right: Box::new(BoundExpression::Literal(Value::Int(1), DataType::Int)),
                    return_type: DataType::Bool,
                }),
            }),
            None,
            None,
            None,
        );
        let plan = plan_with_clauses(stmt(two_hop(), None, false), bound);
        assert_eq!(
            plan_root_name(&plan),
            "Filter",
            "bound HAVING must wrap the aggregate"
        );
    }

    #[test]
    fn ast_clause_fallback_preserved_when_bound_absent() {
        let expr_ctx = Arc::new(ExpressionAnalysisContext::new());
        let expr_meta = linkrs_core::types::expr::ExpressionMeta::new(
            linkrs_core::Expression::Variable("a".to_string()),
        );
        let id = expr_ctx.register_expression(expr_meta);
        let ctx_expr = linkrs_core::types::ContextualExpression::new(id, expr_ctx.clone());
        let mut match_stmt = stmt(two_hop(), None, false);
        match_stmt.where_clause = Some(ctx_expr);
        let plan = plan_with_clauses(match_stmt, empty_bound());
        assert_eq!(plan_root_name(&plan), "Filter");
    }

    #[test]
    fn no_clauses_yields_no_clause_nodes() {
        let plan = plan_with_clauses(stmt(two_hop(), None, false), empty_bound());
        assert!(
            !matches!(
                plan.root.as_ref().expect("plan should have a root"),
                crate::planning::plan::PlanNodeEnum::Filter(_)
                    | crate::planning::plan::PlanNodeEnum::Project(_)
                    | crate::planning::plan::PlanNodeEnum::Sort(_)
                    | crate::planning::plan::PlanNodeEnum::Limit(_)
            ),
            "clauseless plan must not grow clause nodes"
        );
    }
}
