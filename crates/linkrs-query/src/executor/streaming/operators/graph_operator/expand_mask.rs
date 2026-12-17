//! Static edge-predicate mask for filtered expands.
//!
//! A filtered expand assembles one output row per traversed edge and then
//! evaluates the filter expression against the assembled row. The assembly
//! (seed-row clone, column-name vector, slot layout, expression context)
//! costs more than the predicate itself, so a cheap pre-check that drops
//! provably failing edges before assembly is a direct saving with no
//! semantic change: the full row filter still runs on every surviving edge.
//!
//! The mask is a conjunction of edge-property comparisons against constant
//! literals (`e.weight > 5 AND e.kind = 'x'`), extracted from the top-level
//! `AND` chain of the expand filter. Parameters and session variables
//! resolve against the statement environment captured at operator open
//! and enter the mask exactly like literals; the resolved values are
//! recompiled per operator instance and never enter the plan cache.
//! Only comparisons on the plan edge variable (the second plan column,
//! e.g. `e` in `[src, e, dst]`) enter the mask; every other conjunct
//! shape (destination predicates, `OR`, `NOT`, functions, subqueries,
//! non-deterministic calls) is ignored by the mask and left to the row
//! filter. Extraction therefore never fails loudly: no supported
//! conjunct means no mask (`None`) and the caller keeps the
//! row-after-assembly path unchanged.
//!
//! Soundness: the mask holds a subset of the filter's top-level `AND`
//! conjuncts, evaluated with the same [`Value`] operators the expression
//! evaluator uses. A mask miss implies the matching conjunct is false, hence
//! the whole filter is false and the row filter would drop the row. A mask
//! hit proves nothing and always falls through to the full row filter, so
//! the mask can only skip rows the filter would drop.

use linkrs_core::types::expr::Expression;
use linkrs_core::types::operators::BinaryOperator;
use linkrs_core::{Edge, Value};

use crate::executor::streaming::subquery::EvalEnv;

/// Resolve a compile-time constant operand: a literal, or a parameter /
/// session variable present in the statement environment snapshot.
/// Anything else (property reads, functions, subqueries, missing names)
/// declines, and the conjunct stays with the row filter.
fn resolve_constant(expr: &Expression, env: Option<&EvalEnv>) -> Option<Value> {
    match expr {
        Expression::Literal(value) => Some(value.clone()),
        Expression::Parameter(name) => env
            .and_then(|env| env.params.as_ref())
            .and_then(|params| params.get(name))
            .cloned(),
        Expression::SessionVariable(name) => env
            .and_then(|env| env.session_variables.as_ref())
            .and_then(|vars| vars.get(name))
            .cloned(),
        _ => None,
    }
}

/// One edge-property comparison against a constant literal.
#[derive(Debug, Clone)]
struct MaskCondition {
    prop: String,
    op: MaskOp,
    literal: Value,
}

/// Supported comparison operators. Mirrors the evaluator's direct [`Value`]
/// operators; anything else (LIKE, IN, CONTAINS, string functions) never
/// enters a mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl MaskOp {
    /// Map a binary operator to a mask operator, flipping the direction when
    /// the literal sits on the left (`5 < e.x` means `e.x > 5`).
    fn from_binary(op: &BinaryOperator, literal_on_left: bool) -> Option<Self> {
        let direct = match op {
            BinaryOperator::Equal => MaskOp::Eq,
            BinaryOperator::NotEqual => MaskOp::Ne,
            BinaryOperator::LessThan => MaskOp::Lt,
            BinaryOperator::LessThanOrEqual => MaskOp::Le,
            BinaryOperator::GreaterThan => MaskOp::Gt,
            BinaryOperator::GreaterThanOrEqual => MaskOp::Ge,
            _ => return None,
        };
        if !literal_on_left {
            return Some(direct);
        }
        let flipped = match direct {
            MaskOp::Eq => MaskOp::Eq,
            MaskOp::Ne => MaskOp::Ne,
            MaskOp::Lt => MaskOp::Gt,
            MaskOp::Le => MaskOp::Ge,
            MaskOp::Gt => MaskOp::Lt,
            MaskOp::Ge => MaskOp::Le,
        };
        Some(flipped)
    }

    /// Evaluate with the same [`Value`] operators the expression evaluator
    /// uses, so mask and row-filter results agree on every input.
    fn evaluate(&self, actual: &Value, literal: &Value) -> bool {
        match self {
            MaskOp::Eq => actual == literal,
            MaskOp::Ne => actual != literal,
            MaskOp::Lt => actual < literal,
            MaskOp::Le => actual <= literal,
            MaskOp::Gt => actual > literal,
            MaskOp::Ge => actual >= literal,
        }
    }
}

/// Pre-compiled static predicate over one expand hop's edge properties.
///
/// A miss guarantees the row filter would drop the edge; a hit still runs
/// the full row filter. Never constructed directly: use
/// [`compile_edge_mask`], which returns `None` when the filter carries no
/// maskable edge conjunct.
#[derive(Debug, Clone)]
pub(super) struct EdgeMask {
    conditions: Vec<MaskCondition>,
}

impl EdgeMask {
    /// Whether the edge survives the static predicate. Missing properties
    /// read as NULL through the same operators, matching row-filter
    /// behavior for absent columns.
    pub(super) fn matches(&self, edge: &Edge) -> bool {
        self.conditions.iter().all(|condition| {
            let actual = edge
                .props
                .get(condition.prop.as_str())
                .cloned()
                .unwrap_or(Value::Null(linkrs_core::NullType::Null));
            condition.op.evaluate(&actual, &condition.literal)
        })
    }
}

/// Flatten a top-level `AND` chain into conjuncts. Anything else (including
/// `OR`, `NOT`, function calls, subqueries) is a single opaque conjunct the
/// mask compiler will ignore.
fn flatten_conjunctions<'e>(expr: &'e Expression, out: &mut Vec<&'e Expression>) {
    match expr {
        Expression::Binary {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            flatten_conjunctions(left, out);
            flatten_conjunctions(right, out);
        }
        other => out.push(other),
    }
}

/// Try to read one conjunct as `edge_var.prop <op> literal` (either side).
/// Returns the condition on success, `None` for every other shape: the
/// caller ignores unsupported conjuncts and keeps the row filter as the
/// correctness gate.
fn conjunct_as_condition(
    expr: &Expression,
    edge_var: &str,
    env: Option<&EvalEnv>,
) -> Option<MaskCondition> {
    let Expression::Binary { left, op, right } = expr else {
        return None;
    };
    let as_property_of_edge = |operand: &Expression| -> Option<String> {
        match operand {
            Expression::Property { object, property } => match object.as_ref() {
                Expression::Variable(var) if var == edge_var => Some(property.clone()),
                _ => None,
            },
            _ => None,
        }
    };
    if let (Some(prop), Some(literal)) =
        (as_property_of_edge(left), resolve_constant(right, env))
    {
        return MaskOp::from_binary(op, false).map(|op| MaskCondition { prop, op, literal });
    }
    if let (Some(literal), Some(prop)) =
        (resolve_constant(left, env), as_property_of_edge(right))
    {
        return MaskOp::from_binary(op, true).map(|op| MaskCondition { prop, op, literal });
    }
    None
}

/// Compile the static edge mask for one expand hop.
///
/// `col_names_template` carries the plan columns (`[src, edge, dst]`); the
/// second entry names the edge variable the filter predicates reference. A
/// shorter template means the filter cannot name the edge, so no mask is
/// compiled. Returns `None` when no top-level conjunct is a maskable
/// edge-property comparison; the caller then keeps the row-filter path.
pub(super) fn compile_edge_mask(
    filter: &Option<Expression>,
    col_names_template: &[String],
    env: Option<&EvalEnv>,
) -> Option<EdgeMask> {
    let expr = filter.as_ref()?;
    let edge_var = col_names_template.get(1)?;
    let mut conjuncts = Vec::new();
    flatten_conjunctions(expr, &mut conjuncts);
    let conditions: Vec<MaskCondition> = conjuncts
        .iter()
        .filter_map(|conjunct| conjunct_as_condition(conjunct, edge_var, env))
        .collect();
    if conditions.is_empty() {
        return None;
    }
    Some(EdgeMask { conditions })
}

/// Build-side destination key set for scan-side pruning.
///
/// Holds the known destination ids from the build side (static `IN` list
/// or a dynamic runtime set). Membership still runs the full row filter;
/// the set only skips edges that cannot match. Group ids (`id >> 12`)
/// back the segment-level skip: a group with no overlap never holds a hit.
/// An empty set prunes everything; `None` (no set) keeps the full path.
#[derive(Debug, Clone, Default)]
pub(super) struct BuildKeySet {
    keys: std::collections::HashSet<linkrs_core::types::storage_ids::VertexId>,
    groups: std::collections::HashSet<usize>,
    min: Option<i64>,
    max: Option<i64>,
}

impl BuildKeySet {
    pub fn from_vids(ids: &[linkrs_core::types::storage_ids::VertexId]) -> Option<Self> {
        if ids.is_empty() {
            return None;
        }
        let mut set = Self::default();
        for id in ids {
            set.keys.insert(*id);
            if let Some(n) = id.as_int64() {
                set.min = Some(set.min.map_or(n, |m: i64| m.min(n)));
                set.max = Some(set.max.map_or(n, |m: i64| m.max(n)));
                if let Some(u) = id.as_internal_u32() {
                    set.groups.insert(
                        (u >> linkrs_core::types::storage_ids::INTERNAL_ID_GROUP_BITS) as usize,
                    );
                }
            }
        }
        if set.keys.is_empty() {
            return None;
        }
        Some(set)
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn contains(&self, id: &linkrs_core::types::storage_ids::VertexId) -> bool {
        self.keys.contains(id)
    }
    pub fn should_skip_group(&self, group: usize) -> bool {
        !self.groups.is_empty() && !self.groups.contains(&group)
    }
    /// Destination groups for the storage batch pre-filter. An empty set
    /// means the keys carry no internal form, so the caller must pass no
    /// filter and keep the full read path.
    pub fn groups(&self) -> &std::collections::HashSet<usize> {
        &self.groups
    }
    pub fn range(&self) -> Option<(i64, i64)> {
        self.min.zip(self.max)
    }
}

/// Extract a destination key set from `dst.id IN [...]` or
/// `dst.id = <constant>` conjuncts, where a constant is a literal or a
/// parameter/session variable resolved against the statement env.
///
/// Only constant lists on the plan destination variable enter the set;
/// `OR`, functions, subqueries, or unknown shapes return `None` so the
/// caller keeps the full scan path. A parameter resolving to a list
/// enters item by item; any item that does not convert to a vertex id
/// declines the whole conjunct, mirroring the literal-list rule.
///
/// Expression detail: `dst.id` parses as `Property { object: Variable(dst),
/// property: "id" }`; some planners emit the attribute form
/// `Variable(dst) Attribute Variable(id)`. Both spellings are accepted and
/// mean the same key lookup.
pub(super) fn compile_dst_key_set(
    filter: &Option<Expression>,
    col_names_template: &[String],
    env: Option<&EvalEnv>,
) -> Option<BuildKeySet> {
    let expr = filter.as_ref()?;
    let dst_var = col_names_template.get(2)?;
    if dst_var.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_conjunctions(expr, &mut conjuncts);
    let mut ids: Vec<linkrs_core::types::storage_ids::VertexId> = Vec::new();
    for conjunct in conjuncts {
        if let Some(mut found) = dst_key_conjunct(conjunct, dst_var, env) {
            ids.append(&mut found);
        }
    }
    if ids.is_empty() {
        return None;
    }
    ids.sort_by_key(|id| id.as_int64().unwrap_or(i64::MAX));
    ids.dedup();
    BuildKeySet::from_vids(&ids)
}

fn dst_key_conjunct(
    expr: &Expression,
    dst_var: &str,
    env: Option<&EvalEnv>,
) -> Option<Vec<linkrs_core::types::storage_ids::VertexId>> {
    match expr {
        Expression::Binary { left, op, right } if *op == BinaryOperator::Equal => {
            let id = dst_key_side(left, dst_var)
                .and_then(|_| constant_to_vid(right, env))
                .or_else(|| {
                    dst_key_side(right, dst_var).and_then(|_| constant_to_vid(left, env))
                })?;
            Some(vec![id])
        }
        Expression::Binary { left, op, right } if *op == BinaryOperator::In => {
            if dst_key_side(left, dst_var).is_none() {
                return None;
            }
            match right.as_ref() {
                Expression::List(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(constant_to_vid(item, env)?);
                    }
                    if out.is_empty() {
                        return None;
                    }
                    Some(out)
                }
                Expression::Parameter(_) | Expression::SessionVariable(_) => {
                    let Value::List(items) = resolve_constant(right, env)? else {
                        return None;
                    };
                    if items.is_empty() {
                        return None;
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for item in items.iter() {
                        out.push(linkrs_core::types::storage_ids::VertexId::try_from(item).ok()?);
                    }
                    Some(out)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn dst_key_side(expr: &Expression, dst_var: &str) -> Option<()> {
    if is_dst_id_expr(expr, dst_var) {
        Some(())
    } else {
        None
    }
}

fn is_dst_id_expr(expr: &Expression, dst_var: &str) -> bool {
    match expr {
        Expression::Property { object, property } if property == "id" => matches!(
            object.as_ref(),
            Expression::Variable(var) if var == dst_var
        ),
        Expression::Binary { left, op, right } if *op == BinaryOperator::Attribute => {
            matches!(
                (left.as_ref(), right.as_ref()),
                (Expression::Variable(var), Expression::Variable(prop))
                    if var == dst_var && prop == "id"
            )
        }
        Expression::Variable(var) if var == &format!("{dst_var}.id") => true,
        _ => false,
    }
}

fn constant_to_vid(
    expr: &Expression,
    env: Option<&EvalEnv>,
) -> Option<linkrs_core::types::storage_ids::VertexId> {
    let value = resolve_constant(expr, env)?;
    linkrs_core::types::storage_ids::VertexId::try_from(&value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrs_core::types::storage_ids::VertexId;
    use std::collections::HashMap;

    fn edge_with(props: &[(&str, Value)]) -> Edge {
        Edge {
            src: VertexId::from_u32(1),
            dst: VertexId::from_u32(2),
            edge_type: "R".to_string(),
            ranking: 0,
            props: props
                .iter()
                .map(|(k, v)| (std::sync::Arc::from(*k), v.clone()))
                .collect::<HashMap<_, _>>(),
        }
    }

    fn prop_eq(var: &str, prop: &str, literal: Value) -> Expression {
        Expression::Binary {
            left: Box::new(Expression::Binary {
                left: Box::new(Expression::Variable(var.to_string())),
                op: BinaryOperator::Attribute,
                right: Box::new(Expression::Variable(prop.to_string())),
            }),
            op: BinaryOperator::Equal,
            right: Box::new(Expression::Literal(literal)),
        }
    }

    fn edge_prop_cmp(var: &str, prop: &str, op: BinaryOperator, literal: Value) -> Expression {
        Expression::Binary {
            left: Box::new(Expression::Property {
                object: Box::new(Expression::Variable(var.to_string())),
                property: prop.to_string(),
            }),
            op,
            right: Box::new(Expression::Literal(literal)),
        }
    }

    fn template() -> Vec<String> {
        vec!["a".to_string(), "r".to_string(), "b".to_string()]
    }

    #[test]
    fn compiles_single_edge_comparison() {
        let filter = Some(edge_prop_cmp(
            "r",
            "weight",
            BinaryOperator::GreaterThan,
            Value::Int(5),
        ));
        let mask = compile_edge_mask(&filter, &template(), None).expect("mask compiles");
        assert!(mask.matches(&edge_with(&[("weight", Value::Int(7))])));
        assert!(!mask.matches(&edge_with(&[("weight", Value::Int(3))])));
    }

    #[test]
    fn and_chain_keeps_edge_conjuncts_and_ignores_dst_conjuncts() {
        let filter = Some(Expression::Binary {
            left: Box::new(edge_prop_cmp(
                "r",
                "weight",
                BinaryOperator::GreaterThan,
                Value::Int(5),
            )),
            op: BinaryOperator::And,
            right: Box::new(edge_prop_cmp(
                "b",
                "age",
                BinaryOperator::LessThan,
                Value::Int(30),
            )),
        });
        let mask = compile_edge_mask(&filter, &template(), None).expect("mask compiles");
        assert_eq!(mask.conditions.len(), 1);
        assert!(mask.matches(&edge_with(&[("weight", Value::Int(7))])));
        assert!(!mask.matches(&edge_with(&[("weight", Value::Int(3))])));
    }

    #[test]
    fn literal_on_left_flips_direction() {
        let filter = Some(Expression::Binary {
            left: Box::new(Expression::Literal(Value::Int(5))),
            op: BinaryOperator::LessThan,
            right: Box::new(Expression::Property {
                object: Box::new(Expression::Variable("r".to_string())),
                property: "weight".to_string(),
            }),
        });
        let mask = compile_edge_mask(&filter, &template(), None).expect("mask compiles");
        assert!(mask.matches(&edge_with(&[("weight", Value::Int(7))])));
        assert!(!mask.matches(&edge_with(&[("weight", Value::Int(3))])));
    }

    #[test]
    fn missing_property_reads_null_and_fails_positive_comparison() {
        let filter = Some(edge_prop_cmp(
            "r",
            "weight",
            BinaryOperator::GreaterThan,
            Value::Int(5),
        ));
        let mask = compile_edge_mask(&filter, &template(), None).expect("mask compiles");
        assert!(!mask.matches(&edge_with(&[])));
    }

    #[test]
    fn declines_or_function_and_wrong_variable() {
        let or_filter = Some(Expression::Binary {
            left: Box::new(edge_prop_cmp(
                "r",
                "weight",
                BinaryOperator::GreaterThan,
                Value::Int(5),
            )),
            op: BinaryOperator::Or,
            right: Box::new(edge_prop_cmp(
                "r",
                "kind",
                BinaryOperator::Equal,
                Value::String("x".into()),
            )),
        });
        assert!(compile_edge_mask(&or_filter, &template(), None).is_none());

        let func_filter = Some(Expression::Function {
            name: "rand".to_string(),
            args: Vec::new(),
        });
        assert!(compile_edge_mask(&func_filter, &template(), None).is_none());

        let dst_only = Some(edge_prop_cmp(
            "b",
            "age",
            BinaryOperator::LessThan,
            Value::Int(30),
        ));
        assert!(compile_edge_mask(&dst_only, &template(), None).is_none());

        assert!(compile_edge_mask(&None, &template(), None).is_none());
        let short: Vec<String> = vec!["a".to_string()];
        let filter = Some(edge_prop_cmp(
            "r",
            "weight",
            BinaryOperator::GreaterThan,
            Value::Int(5),
        ));
        assert!(compile_edge_mask(&filter, &short, None).is_none());
    }

    #[test]
    fn malformed_attribute_shape_never_enters_mask() {
        // `Variable Attribute Variable` is not a property read; it must not
        // compile even though it mentions the edge variable.
        let filter = Some(prop_eq("r", "weight", Value::Int(5)));
        assert!(compile_edge_mask(&filter, &template(), None).is_none());
    }

    #[test]
    fn build_key_set_prunes_groups_and_falls_back_on_unknown() {
        let ids = vec![
            VertexId::from_u32(1),
            VertexId::from_u32(5000),
        ];
        let set = BuildKeySet::from_vids(&ids).expect("key set");
        assert_eq!(set.len(), 2);
        assert!(set.contains(&VertexId::from_u32(1)));
        assert!(!set.contains(&VertexId::from_u32(2)));
        let g0 = (1u32 >> linkrs_core::types::storage_ids::INTERNAL_ID_GROUP_BITS) as usize;
        assert!(!set.should_skip_group(g0));
        assert!(BuildKeySet::from_vids(&[]).is_none());
        assert!(compile_dst_key_set(&None, &template(), None).is_none());
    }

    fn env_with(params: &[(&str, Value)], vars: &[(&str, Value)]) -> EvalEnv {
        EvalEnv {
            params: (!params.is_empty()).then(|| {
                std::sync::Arc::new(
                    params
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                )
            }),
            session_variables: (!vars.is_empty()).then(|| {
                std::sync::Arc::new(
                    vars.iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                )
            }),
            ..EvalEnv::default()
        }
    }

    #[test]
    fn parameter_conjunct_resolves_against_env_and_recompiles_per_env() {
        let filter = Some(Expression::Binary {
            left: Box::new(Expression::Property {
                object: Box::new(Expression::Variable("r".to_string())),
                property: "weight".to_string(),
            }),
            op: BinaryOperator::GreaterThan,
            right: Box::new(Expression::Parameter("min_w".to_string())),
        });
        // Without the env snapshot the conjunct declines to the row filter.
        assert!(compile_edge_mask(&filter, &template(), None).is_none());
        let env = env_with(&[("min_w", Value::Int(5))], &[]);
        let mask =
            compile_edge_mask(&filter, &template(), Some(&env)).expect("parameter mask compiles");
        assert!(mask.matches(&edge_with(&[("weight", Value::Int(7))])));
        assert!(!mask.matches(&edge_with(&[("weight", Value::Int(3))])));
        // Same filter, different statement env: recompilation tracks the
        // new snapshot, proving resolved values stay out of any cache.
        let env = env_with(&[("min_w", Value::Int(10))], &[]);
        let mask =
            compile_edge_mask(&filter, &template(), Some(&env)).expect("parameter mask compiles");
        assert!(!mask.matches(&edge_with(&[("weight", Value::Int(7))])));
        // Missing name declines instead of guessing.
        let env = env_with(&[("other", Value::Int(5))], &[]);
        assert!(compile_edge_mask(&filter, &template(), Some(&env)).is_none());
    }

    #[test]
    fn session_variable_dst_key_and_parameter_list_enter_key_set() {
        let eq_filter = Some(Expression::Binary {
            left: Box::new(Expression::Property {
                object: Box::new(Expression::Variable("b".to_string())),
                property: "id".to_string(),
            }),
            op: BinaryOperator::Equal,
            right: Box::new(Expression::SessionVariable("target".to_string())),
        });
        let env = env_with(&[], &[("target", Value::Int(42))]);
        let set = compile_dst_key_set(&eq_filter, &template(), Some(&env))
            .expect("session key set compiles");
        assert!(set.contains(&VertexId::try_from(&Value::Int(42)).expect("vid")));
        assert!(compile_dst_key_set(&eq_filter, &template(), None).is_none());

        let in_filter = Some(Expression::Binary {
            left: Box::new(Expression::Property {
                object: Box::new(Expression::Variable("b".to_string())),
                property: "id".to_string(),
            }),
            op: BinaryOperator::In,
            right: Box::new(Expression::Parameter("ids".to_string())),
        });
        let env = env_with(
            &[("ids", Value::List(Box::new(linkrs_core::value::list::List {
                values: vec![Value::Int(1), Value::Int(2)],
            })))],
            &[],
        );
        let set = compile_dst_key_set(&in_filter, &template(), Some(&env))
            .expect("parameter list compiles");
        assert_eq!(set.len(), 2);
        assert!(set.contains(&VertexId::try_from(&Value::Int(1)).expect("vid")));
        assert!(!set.contains(&VertexId::try_from(&Value::Int(9)).expect("vid")));
    }
}
