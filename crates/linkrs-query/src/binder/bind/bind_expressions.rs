use crate::parser::ast::ReturnItem;
use linkrs_core::types::expr::contextual::ContextualExpression;
use linkrs_core::types::expr::Expression;
use linkrs_core::types::semantic::{AliasType, ValueType};
use linkrs_core::value::NullType;
use linkrs_core::DBResult;
use linkrs_core::DataType;
use linkrs_core::Value;

use crate::binder::bound::*;
use crate::binder::expr_binder::ExpressionBinder;
use crate::binder::scope::{BinderScope, BinderVariable};

use super::Binder;

impl Binder {
    // ── Expression binding ─────────────────────────────────────────────────

    pub(crate) fn bind_expr(&mut self, expr: &ContextualExpression) -> DBResult<BoundExpression> {
        super::super::semantic_checker::validate_expression(expr)?;
        let type_hint = expr.data_type();
        let Some(inner) = expr.get_expression() else {
            return Err(super::super::error::invalid_query(
                "Expression not found in context".to_string(),
            ));
        };
        self.bind_inner_expr(&inner, type_hint.as_ref())
    }

    /// Walk an expression and reject any variable reference that is not
    /// defined in the current binding scope.
    ///
    /// Scope-sensitive existence check and the only such implementation.
    /// The generic `walk_expr` validator covers scope-free structural
    /// checks; this check keeps explicit scope push for lambdas,
    /// comprehensions, predicates and reduce, so the two traversals do not
    /// overlap. Used by clause binders that must validate their output
    /// variables (e.g. RETURN), where an undefined reference is a user error
    /// rather than a silently-null value.
    pub(crate) fn ensure_variables_defined(&self, expr: &ContextualExpression) -> DBResult<()> {
        fn check(scope: &BinderScope, e: &Expression, depth: usize) -> DBResult<()> {
            if depth > linkrs_core::types::expr::MAX_EXPR_DEPTH {
                return Err(super::super::error::invalid_query(
                    "expressions are nested too deeply in levels".to_string(),
                ));
            }
            match e {
                Expression::Variable(name) => {
                    if !scope.contains(name) {
                        return Err(super::super::error::undefined_variable(name));
                    }
                    Ok(())
                }
                Expression::Property { object, .. } => check(scope, object, depth + 1),
                Expression::Binary { left, right, .. } => {
                    check(scope, left, depth + 1)?;
                    check(scope, right, depth + 1)
                }
                Expression::Unary { operand, .. } => check(scope, operand, depth + 1),
                Expression::Function { name, args } => {
                    let lower = name.to_ascii_lowercase();
                    let is_higher_order = matches!(
                        lower.as_str(),
                        "list_filter"
                            | "list_transform"
                            | "list_any"
                            | "list_all"
                            | "list_single"
                            | "list_reduce"
                    );
                    if is_higher_order {
                        if let Some(lambda_arg) = args
                            .iter()
                            .find(|a| matches!(a.as_expr(), Expression::Lambda { .. }))
                        {
                            // Source and initial value resolve in the outer
                            // scope; only the lambda body sees the bound
                            // iteration variables.
                            for arg in args {
                                if !matches!(arg.as_expr(), Expression::Lambda { .. }) {
                                    check(scope, arg.as_expr(), depth + 1)?;
                                }
                            }
                            if let Expression::Lambda { params, body } = lambda_arg.as_expr() {
                                let mut inner = BinderScope::with_parent(scope.clone());
                                for param in params {
                                    inner.define_variable(local_variable(param));
                                }
                                return check(&inner, body, depth + 1);
                            }
                            return Ok(());
                        }
                    }
                    args.iter()
                        .try_for_each(|a| check(scope, a.as_expr(), depth + 1))
                }
                Expression::Aggregate { args, filter, .. } => {
                    args.iter().try_for_each(|a| check(scope, a, depth + 1))?;
                    if let Some(f) = filter {
                        check(scope, f, depth + 1)?;
                    }
                    Ok(())
                }
                Expression::List(items) => {
                    items.iter().try_for_each(|i| check(scope, i, depth + 1))
                }
                Expression::Map(pairs) => pairs
                    .iter()
                    .try_for_each(|(_, v)| check(scope, v, depth + 1)),
                Expression::Case {
                    test_expr,
                    conditions,
                    default,
                } => {
                    if let Some(t) = test_expr {
                        check(scope, t, depth + 1)?;
                    }
                    for (c, v) in conditions {
                        check(scope, c, depth + 1)?;
                        check(scope, v, depth + 1)?;
                    }
                    if let Some(d) = default {
                        check(scope, d, depth + 1)?;
                    }
                    Ok(())
                }
                Expression::TypeCast { expression, .. } => check(scope, expression, depth + 1),
                Expression::Subscript { collection, index } => {
                    check(scope, collection, depth + 1)?;
                    check(scope, index, depth + 1)
                }
                Expression::Range { collection, .. } => check(scope, collection, depth + 1),
                Expression::Path(items) => {
                    items.iter().try_for_each(|i| check(scope, i, depth + 1))
                }
                Expression::ListComprehension {
                    variable,
                    source,
                    filter,
                    map,
                } => {
                    check(scope, source, depth + 1)?;
                    let inner = inner_scope_with_variable(scope, variable);
                    if let Some(f) = filter {
                        check(&inner, f, depth + 1)?;
                    }
                    if let Some(m) = map {
                        check(&inner, m, depth + 1)?;
                    }
                    Ok(())
                }
                Expression::LabelTagProperty { tag, .. } => check(scope, tag, depth + 1),
                Expression::Predicate { args, .. } => {
                    // First argument is the locally bound iteration variable;
                    // the source is checked in the outer scope and the
                    // predicate condition in a scope where it is bound.
                    let Some(Expression::Variable(variable)) = args.first() else {
                        return args.iter().try_for_each(|a| check(scope, a, depth + 1));
                    };
                    let Some(source_expr) = args.get(1) else {
                        return args.iter().try_for_each(|a| check(scope, a, depth + 1));
                    };
                    let Some(predicate_expr) = args.get(2) else {
                        return args.iter().try_for_each(|a| check(scope, a, depth + 1));
                    };
                    check(scope, source_expr, depth + 1)?;
                    let inner = inner_scope_with_variable(scope, variable);
                    check(&inner, predicate_expr, depth + 1)
                }
                Expression::Reduce {
                    accumulator,
                    initial,
                    variable,
                    source,
                    mapping,
                } => {
                    check(scope, initial, depth + 1)?;
                    check(scope, source, depth + 1)?;
                    let mut inner = inner_scope_with_variable(scope, variable);
                    inner.define_variable(local_variable(accumulator));
                    check(&inner, mapping, depth + 1)
                }
                Expression::PathBuild(items) => {
                    items.iter().try_for_each(|i| check(scope, i, depth + 1))
                }
                Expression::WindowFunction {
                    args,
                    over_partition_by,
                    over_order_by,
                    ..
                } => {
                    args.iter().try_for_each(|a| check(scope, a, depth + 1))?;
                    over_partition_by
                        .iter()
                        .try_for_each(|a| check(scope, a, depth + 1))?;
                    over_order_by
                        .iter()
                        .try_for_each(|a| check(scope, a, depth + 1))
                }
                Expression::StructField { base, .. } => check(scope, base, depth + 1),
                Expression::Exists { body } => check_subquery_body(scope, body, depth + 1),
                Expression::CountSubquery { body } => check_subquery_body(scope, body, depth + 1),
                Expression::ScalarSubquery { body } => check_subquery_body(scope, body, depth + 1),
                Expression::In {
                    expr: inner_expr,
                    subquery,
                    ..
                } => {
                    check(scope, inner_expr, depth + 1)?;
                    check_subquery_body(scope, subquery, depth + 1)
                }
                Expression::Lambda { params, body } => {
                    let mut inner = BinderScope::with_parent(scope.clone());
                    for param in params {
                        inner.define_variable(local_variable(param));
                    }
                    check(&inner, body, depth + 1)
                }
                Expression::Label(_)
                | Expression::TagProperty { .. }
                | Expression::EdgeProperty { .. }
                | Expression::Parameter(_)
                | Expression::SessionVariable(_)
                | Expression::Vector(_)
                | Expression::Literal(_) => Ok(()),
            }
        }
        fn check_subquery_body(
            scope: &BinderScope,
            body: &linkrs_core::types::expr::SubqueryBody,
            depth: usize,
        ) -> DBResult<()> {
            // Bind the subquery's own MATCH variables in a child scope
            // before checking its WHERE / RETURN: inner references resolve
            // locally while outer references stay visible as correlated
            // bindings. Mirrors the clause binder, which registers the same
            // variables before binding the subquery body.
            let mut inner = BinderScope::with_parent(scope.clone());
            for name in subquery_pattern_variables(body)? {
                inner.define_variable(local_variable(&name));
            }
            if let Some(where_clause) = body.where_clause.as_ref() {
                check(&inner, where_clause, depth + 1)?;
            }
            if let Some(return_expr) = body.return_expr.as_ref() {
                check(&inner, return_expr, depth + 1)?;
            }
            Ok(())
        }
        fn subquery_pattern_variables(
            body: &linkrs_core::types::expr::SubqueryBody,
        ) -> DBResult<Vec<String>> {
            use linkrs_core::types::pattern::{PathElement, Pattern};
            fn collect(pattern: &Pattern, out: &mut Vec<String>) {
                match pattern {
                    Pattern::Node(node) => {
                        if let Some(name) = node.variable.as_ref() {
                            out.push(name.clone());
                        }
                    }
                    Pattern::Edge(edge) => {
                        if let Some(name) = edge.variable.as_ref() {
                            out.push(name.clone());
                        }
                    }
                    Pattern::Path(path) => {
                        if let Some(name) = path.name.as_ref() {
                            out.push(name.clone());
                        }
                        for element in &path.elements {
                            collect_path_element(element, out);
                        }
                    }
                    Pattern::Variable(variable) => out.push(variable.name.clone()),
                }
            }
            fn collect_path_element(element: &PathElement, out: &mut Vec<String>) {
                match element {
                    PathElement::Node(node) => {
                        if let Some(name) = node.variable.as_ref() {
                            out.push(name.clone());
                        }
                    }
                    PathElement::Edge(edge) => {
                        if let Some(name) = edge.variable.as_ref() {
                            out.push(name.clone());
                        }
                    }
                    PathElement::Alternative(patterns) => {
                        for pattern in patterns {
                            collect(pattern, out);
                        }
                    }
                    PathElement::Optional(inner) | PathElement::Repeated(inner, _) => {
                        collect_path_element(inner, out)
                    }
                    // Recursive comprehensions and CREATE-only hops bind no
                    // plain variables for the existence check.
                    _ => {}
                }
            }
            let mut parsed = body.parsed_patterns.clone();
            if parsed.is_empty() {
                let mut parser = crate::parser::parsing::TraversalParser::new();
                for pattern_str in &body.patterns {
                    parsed.push(
                        parser
                            .parse_pattern(&mut crate::parser::ParseContext::new(pattern_str))
                            .map_err(|e| {
                                super::super::error::invalid_query(format!(
                                    "Invalid subquery pattern `{pattern_str}`: {e}"
                                ))
                            })?,
                    );
                }
            }
            let mut names = Vec::new();
            for pattern in &parsed {
                collect(pattern, &mut names);
            }
            Ok(names)
        }
        let Some(inner) = expr.get_expression() else {
            return Ok(());
        };
        check(&self.scope, &inner, 0)
    }

    pub(crate) fn bind_inner_expr(
        &mut self,
        expr: &Expression,
        type_hint: Option<&DataType>,
    ) -> DBResult<BoundExpression> {
        match expr {
            Expression::Literal(v) => {
                let dt = v.data_type();
                Ok(BoundExpression::Literal(v.clone(), dt))
            }
            Expression::Variable(v) => {
                let dt = type_hint.cloned().unwrap_or(DataType::Unknown);
                let _col_type = if let Some(var_info) = self.scope.lookup(v) {
                    var_info.properties.get(v).cloned()
                } else {
                    None
                };
                Ok(BoundExpression::Variable(v.clone(), dt))
            }
            Expression::Property { object, property } => {
                let obj = self.bind_inner_expr(object, type_hint)?;
                let var_name = match object.as_ref() {
                    Expression::Variable(v) => Some(v.clone()),
                    _ => None,
                };
                let prop_type = if let Some(ref var_name) = var_name {
                    self.resolve_property_type(var_name, property)
                } else {
                    DataType::Unknown
                };
                Ok(BoundExpression::Property {
                    object: Box::new(obj),
                    property: property.clone(),
                    value_type: prop_type,
                })
            }
            Expression::StructField { base, field } => {
                let obj = self.bind_inner_expr(base, None)?;
                let field_type = self.resolve_struct_field_type(&obj, field);
                if matches!(&obj.return_type(), DataType::Struct(_))
                    && field_type == DataType::Empty
                {
                    return Err(super::super::error::undefined_struct_field(
                        field,
                        &obj.return_type(),
                    ));
                }
                Ok(BoundExpression::StructField {
                    base: Box::new(obj),
                    field: field.clone(),
                    return_type: field_type,
                })
            }
            Expression::Binary { left, op, right } => {
                let left = self.bind_inner_expr(left, None)?;
                let right = self.bind_inner_expr(right, None)?;
                let return_type = type_hint.cloned().unwrap_or_else(|| {
                    let expr_binder = ExpressionBinder::new(&self.scope);
                    expr_binder.deduce_arithmetic_type(&left.return_type(), &right.return_type())
                });
                Ok(BoundExpression::BinaryOp {
                    left: Box::new(left),
                    op: *op,
                    right: Box::new(right),
                    return_type,
                })
            }
            Expression::Unary { op, operand } => {
                let operand = self.bind_inner_expr(operand, None)?;
                let return_type = type_hint.cloned().unwrap_or(DataType::Bool);
                Ok(BoundExpression::UnaryOp {
                    op: *op,
                    operand: Box::new(operand),
                    return_type,
                })
            }
            Expression::Function { name, args } => {
                // User-defined macros expand before function resolution.
                if let Some(expanded) = self.try_expand_macro(name, args, type_hint)? {
                    return Ok(expanded);
                }
                let args = args
                    .iter()
                    .map(|a| self.bind_inner_expr(a.as_expr(), None))
                    .collect::<DBResult<Vec<_>>>()?;
                let arg_types: Vec<DataType> = args.iter().map(|a| a.return_type()).collect();
                let return_type = {
                    let expr_binder = ExpressionBinder::new(&self.scope);
                    ValueType::from_data_type(
                        &expr_binder.deduce_function_return_type(name, &arg_types),
                    )
                };
                Ok(BoundExpression::Function(BoundFunctionCall {
                    name: name.clone(),
                    args,
                    return_type,
                }))
            }
            Expression::Aggregate {
                func,
                args,
                distinct,
                filter,
            } => {
                let args = args
                    .iter()
                    .map(|a| self.bind_inner_expr(a, None))
                    .collect::<DBResult<Vec<_>>>()?;
                // The FILTER predicate sees the pre-grouping row scope,
                // exactly like the aggregate arguments.
                let filter = filter
                    .as_ref()
                    .map(|f| self.bind_inner_expr(f, None))
                    .transpose()?
                    .map(Box::new);
                let arg_type = args
                    .first()
                    .map(|a| a.return_type())
                    .unwrap_or(DataType::Unknown);
                let return_type = {
                    let expr_binder = ExpressionBinder::new(&self.scope);
                    ValueType::from_data_type(
                        &expr_binder.deduce_aggregate_return_type(func, &arg_type),
                    )
                };
                let function_name = match func {
                    linkrs_core::types::operators::AggregateFunction::Custom(_) => func.name().to_string(),
                    _ => format!("{:?}", func),
                };
                Ok(BoundExpression::Aggregate(BoundAggregateCall {
                    function_name,
                    arguments: args,
                    distinct: *distinct,
                    alias: None,
                    filter,
                    return_type,
                }))
            }
            Expression::List(items) => {
                let items = items
                    .iter()
                    .map(|i| self.bind_inner_expr(i, None))
                    .collect::<DBResult<Vec<_>>>()?;
                let element_type = {
                    let mut common = DataType::Unknown;
                    for item in &items {
                        let item_type = item.return_type();
                        common = if common == DataType::Unknown {
                            item_type
                        } else {
                            linkrs_core::type_system::TypeUtils::get_common_type(
                                &common, &item_type,
                            )
                        };
                        if common == DataType::Empty {
                            break;
                        }
                    }
                    if common == DataType::Empty {
                        DataType::Unknown
                    } else {
                        common
                    }
                };
                Ok(BoundExpression::List(
                    items,
                    DataType::List(Box::new(element_type)),
                ))
            }
            Expression::Map(entries) => {
                let entries = entries
                    .iter()
                    .map(|(k, v)| self.bind_inner_expr(v, None).map(|b| (k.clone(), b)))
                    .collect::<DBResult<Vec<_>>>()?;
                Ok(BoundExpression::Map(
                    entries,
                    DataType::Map(Box::new(DataType::Empty)),
                ))
            }
            Expression::Case {
                test_expr,
                conditions,
                default,
            } => {
                let test = test_expr
                    .as_ref()
                    .map(|e| self.bind_inner_expr(e, None))
                    .transpose()?;
                let conds = conditions
                    .iter()
                    .map(|(c, r)| {
                        self.bind_inner_expr(c, None)
                            .and_then(|bc| self.bind_inner_expr(r, None).map(|br| (bc, br)))
                    })
                    .collect::<DBResult<Vec<_>>>()?;
                let def = default
                    .as_ref()
                    .map(|e| self.bind_inner_expr(e, None))
                    .transpose()?;
                let return_type = conds
                    .first()
                    .map(|(_, v)| v.return_type())
                    .or_else(|| def.as_ref().map(|d| d.return_type()))
                    .unwrap_or(DataType::Unknown);
                Ok(BoundExpression::Case {
                    expr: test.map(Box::new),
                    when_then: conds,
                    else_expr: def.map(Box::new),
                    return_type,
                })
            }
            Expression::TypeCast {
                expression,
                target_type,
            } => {
                let e = self.bind_inner_expr(expression, Some(target_type))?;
                Ok(BoundExpression::Cast {
                    expr: Box::new(e),
                    target_type: target_type.clone(),
                })
            }
            Expression::Subscript { collection, index } => {
                let col = self.bind_inner_expr(collection, None)?;
                let idx = self.bind_inner_expr(index, None)?;
                Ok(BoundExpression::Subscript {
                    collection: Box::new(col),
                    index: Box::new(idx),
                    return_type: DataType::Unknown,
                })
            }
            Expression::Range {
                collection,
                start,
                end,
            } => {
                let col = self.bind_inner_expr(collection, None)?;
                let s = start
                    .as_ref()
                    .map(|e| self.bind_inner_expr(e, None))
                    .transpose()?;
                let e = end
                    .as_ref()
                    .map(|r| self.bind_inner_expr(r, None))
                    .transpose()?;
                Ok(BoundExpression::List(
                    vec![
                        col,
                        s.unwrap_or(BoundExpression::Literal(
                            Value::Null(NullType::Null),
                            DataType::Null,
                        )),
                        e.unwrap_or(BoundExpression::Literal(
                            Value::Null(NullType::Null),
                            DataType::Null,
                        )),
                    ],
                    DataType::List(Box::new(DataType::Empty)),
                ))
            }
            Expression::Path(elements) => {
                let elems = elements
                    .iter()
                    .map(|e| self.bind_inner_expr(e, None))
                    .collect::<DBResult<Vec<_>>>()?;
                Ok(BoundExpression::Path(
                    elems,
                    DataType::List(Box::new(DataType::Unknown)),
                ))
            }
            Expression::Label(l) => Ok(BoundExpression::Label(l.clone())),
            Expression::ListComprehension {
                variable,
                source,
                filter,
                map,
            } => {
                let src = self.bind_inner_expr(source, None)?;
                let flt = filter
                    .as_ref()
                    .map(|f| self.bind_inner_expr(f, None))
                    .transpose()?;
                let mp = map
                    .as_ref()
                    .map(|m| self.bind_inner_expr(m, None))
                    .transpose()?;
                Ok(BoundExpression::ListComprehension {
                    variable: variable.clone(),
                    source: Box::new(src),
                    filter: flt.map(Box::new),
                    map: mp.map(Box::new),
                    return_type: DataType::List(Box::new(DataType::Unknown)),
                })
            }
            Expression::LabelTagProperty { tag, property } => {
                let tag_name = match tag.as_ref() {
                    Expression::Variable(v) => v.clone(),
                    _ => format!("{:?}", tag),
                };
                Ok(BoundExpression::TagProperty {
                    tag_name,
                    property: property.clone(),
                    value_type: DataType::Unknown,
                })
            }
            Expression::TagProperty { tag_name, property } => Ok(BoundExpression::TagProperty {
                tag_name: tag_name.clone(),
                property: property.clone(),
                value_type: DataType::Unknown,
            }),
            Expression::EdgeProperty {
                edge_name,
                property,
            } => Ok(BoundExpression::EdgeProperty {
                edge_name: edge_name.clone(),
                property: property.clone(),
                value_type: DataType::Unknown,
            }),
            Expression::Predicate { func, args } => {
                let args = args
                    .iter()
                    .map(|a| self.bind_inner_expr(a, None))
                    .collect::<DBResult<Vec<_>>>()?;
                Ok(BoundExpression::Predicate {
                    func: func.clone(),
                    args,
                    return_type: DataType::Bool,
                })
            }
            Expression::Reduce {
                accumulator,
                initial,
                variable,
                source,
                mapping,
            } => {
                let init = self.bind_inner_expr(initial, None)?;
                let src = self.bind_inner_expr(source, None)?;
                let map = self.bind_inner_expr(mapping, None)?;
                // The REDUCE result type is the accumulator type: prefer the
                // initial value type, fall back to the mapping result type.
                let mut return_type = init.return_type();
                if return_type == DataType::Unknown {
                    return_type = map.return_type();
                }
                Ok(BoundExpression::Reduce {
                    accumulator: accumulator.clone(),
                    initial: Box::new(init),
                    variable: variable.clone(),
                    source: Box::new(src),
                    mapping: Box::new(map),
                    return_type,
                })
            }
            Expression::PathBuild(elements) => {
                let elems = elements
                    .iter()
                    .map(|e| self.bind_inner_expr(e, None))
                    .collect::<DBResult<Vec<_>>>()?;
                Ok(BoundExpression::PathBuild(
                    elems,
                    DataType::List(Box::new(DataType::Unknown)),
                ))
            }
            Expression::Parameter(p) => {
                Ok(BoundExpression::ParameterRef(p.clone(), DataType::Unknown))
            }
            Expression::SessionVariable(name) => Ok(BoundExpression::SessionVariable(
                name.clone(),
                DataType::Unknown,
            )),
            Expression::Vector(v) => Ok(BoundExpression::Vector(v.clone())),
            Expression::WindowFunction {
                name,
                args,
                over_partition_by,
                over_order_by,
                over_order_desc,
            } => {
                let args = args
                    .iter()
                    .map(|a| self.bind_inner_expr(a, None))
                    .collect::<DBResult<Vec<_>>>()?;
                let part_by = over_partition_by
                    .iter()
                    .map(|p| self.bind_inner_expr(p, None))
                    .collect::<DBResult<Vec<_>>>()?;
                let order_by = over_order_by
                    .iter()
                    .map(|o| self.bind_inner_expr(o, None))
                    .collect::<DBResult<Vec<_>>>()?;
                // Window functions derive their return type from the
                // underlying function name and argument types.
                let return_type = {
                    let expr_binder = ExpressionBinder::new(&self.scope);
                    let arg_types: Vec<DataType> = args.iter().map(|a| a.return_type()).collect();
                    expr_binder.deduce_function_return_type(name, &arg_types)
                };
                Ok(BoundExpression::WindowFunction {
                    name: name.clone(),
                    args,
                    over_partition_by: part_by,
                    over_order_by: order_by,
                    over_order_desc: over_order_desc.clone(),
                    return_type,
                })
            }
            Expression::Exists { body } => {
                let original = body.clone();
                let query = self.bind_subquery_body(body)?;
                Ok(BoundExpression::Exists {
                    query: Box::new(query),
                    original_body: Some(original),
                })
            }
            Expression::In {
                expr: innerexpr,
                subquery,
                negated,
            } => {
                let original = subquery.clone();
                let bound_expr = self.bind_inner_expr(innerexpr, None)?;
                let query = self.bind_subquery_body(subquery)?;
                Ok(BoundExpression::In {
                    expr: Box::new(bound_expr),
                    subquery: Box::new(query),
                    negated: *negated,
                    original_body: Some(original),
                })
            }
            Expression::CountSubquery { body } => {
                let original = body.clone();
                let query = self.bind_subquery_body(body)?;
                Ok(BoundExpression::CountSubquery {
                    query: Box::new(query),
                    original_body: Some(original),
                })
            }
            Expression::ScalarSubquery { body } => {
                let original = body.clone();
                let query = self.bind_subquery_body(body)?;
                Ok(BoundExpression::Subquery {
                    query: Box::new(query),
                    original_body: Some(original),
                })
            }
            Expression::Lambda { params, body } => {
                let bound_body = self.bind_inner_expr(body, None)?;
                Ok(BoundExpression::Lambda {
                    params: params.clone(),
                    body: Box::new(bound_body),
                })
            }
        }
    }

    /// Sole property-type entry for expression binding: scope first, then schema fallback.
    ///
    /// Branches must not bypass this entry with direct scope lookups, so scope
    /// and catalog semantics stay in one place. The pure scope part lives in
    /// `ExpressionBinder::resolve_property_type`.
    fn resolve_property_type(&self, var_name: &str, property: &str) -> DataType {
        let scope_type =
            ExpressionBinder::new(&self.scope).resolve_property_type(var_name, property);
        if scope_type != DataType::Unknown {
            return scope_type;
        }
        if let Some(var_info) = self.scope.lookup(var_name) {
            if let Some(ref sm) = self.schema_manager {
                if let Some(ref space_name) = self.space_name {
                    for tag_name in &var_info.tags {
                        if let Ok(Some(tag_info)) = sm.get_tag(space_name, tag_name) {
                            for prop in &tag_info.properties {
                                if prop.name == property {
                                    return prop.data_type.clone();
                                }
                            }
                        }
                    }
                }
            }
        }
        DataType::Unknown
    }

    /// Resolve the type of a STRUCT field access `base.field`.
    ///
    /// The base expression carries its own concrete type when schema context
    /// is available (a `STRUCT{...}` literal, or a `Property` whose schema
    /// declares a Struct type). Falls back to `Unknown` otherwise, mirroring
    /// `Property` semantics.
    fn resolve_struct_field_type(&self, base: &BoundExpression, field: &str) -> DataType {
        if let DataType::Struct(info) = base.return_type() {
            if let Some((_, field_type)) = info.fields.iter().find(|(name, _)| name == field) {
                return field_type.clone();
            }
        }
        DataType::Unknown
    }

    // ── Clause helpers ─────────────────────────────────────────────────────

    pub(crate) fn bind_projection_expression(
        &mut self,
        expression: &ContextualExpression,
        alias: Option<String>,
        check_defined: bool,
    ) -> DBResult<BoundProjectionItem> {
        // Return clauses reject undefined variables eagerly while yield
        // clauses leave the check to later stages.
        if check_defined {
            self.ensure_variables_defined(expression)?;
        }
        self.bind_expr(expression).map(|be| BoundProjectionItem {
            expression: be,
            alias,
        })
    }

    pub(crate) fn bind_order_by_clause(
        &mut self,
        order_by: Option<&crate::parser::ast::OrderByClause>,
    ) -> DBResult<Option<Vec<BoundOrderByItem>>> {
        order_by
            .map(|ob| {
                ob.items
                    .iter()
                    .map(|item| {
                        self.bind_expr(&item.expression).map(|be| BoundOrderByItem {
                            expression: be,
                            direction: item.direction,
                        })
                    })
                    .collect::<DBResult<Vec<_>>>()
            })
            .transpose()
    }

    pub(crate) fn bind_return_clause(
        &mut self,
        rc: &crate::parser::ast::ReturnClause,
    ) -> DBResult<BoundProjectionClause> {
        self.bind_projection_clause(
            &rc.items
                .iter()
                .map(|item| match item {
                    ReturnItem::Expression { expression, alias } => {
                        (expression.clone(), alias.clone())
                    }
                })
                .collect::<Vec<_>>(),
            rc.distinct,
            None,
            rc.order_by.as_ref(),
            rc.limit.clone(),
            rc.skip.clone(),
            rc.sample.clone(),
            rc.having_clause.clone(),
            true,
        )
    }

    pub(crate) fn bind_yield_clause(
        &mut self,
        yc: &crate::parser::ast::YieldClause,
    ) -> DBResult<BoundProjectionClause> {
        self.bind_projection_clause(
            &yc.items
                .iter()
                .map(|item| (item.expression.clone(), item.alias.clone()))
                .collect::<Vec<_>>(),
            yc.distinct,
            yc.where_clause.clone(),
            yc.order_by.as_ref(),
            yc.limit.clone(),
            yc.skip.clone(),
            yc.sample.clone(),
            None,
            false,
        )
    }

    /// Shared RETURN / YIELD clause binding path.
    ///
    /// Both clauses bind items, ordering, pagination, and sampling
    /// identically; only the undefined-variable check differs (RETURN
    /// rejects eagerly, YIELD defers it to later stages). The row filter
    /// and HAVING bind without the definedness check: they may reference
    /// SELECT aliases that never enter the binder scope, mirroring the
    /// deferred YIELD rule.
    #[allow(clippy::too_many_arguments)]
    fn bind_projection_clause(
        &mut self,
        items: &[(ContextualExpression, Option<String>)],
        distinct: bool,
        row_filter: Option<ContextualExpression>,
        order_by: Option<&crate::parser::ast::OrderByClause>,
        limit: Option<crate::parser::ast::LimitClause>,
        skip: Option<crate::parser::ast::SkipClause>,
        sample: Option<crate::parser::ast::SampleClause>,
        having: Option<ContextualExpression>,
        check_defined: bool,
    ) -> DBResult<BoundProjectionClause> {
        let items = items
            .iter()
            .map(|(expression, alias)| {
                self.bind_projection_expression(expression, alias.clone(), check_defined)
            })
            .collect::<DBResult<Vec<_>>>()?;

        let where_clause = row_filter.as_ref().map(|w| self.bind_expr(w)).transpose()?;

        let order_by = self.bind_order_by_clause(order_by)?;

        let having = having.as_ref().map(|h| self.bind_expr(h)).transpose()?;

        Ok(BoundProjectionClause {
            items,
            distinct,
            where_clause,
            order_by,
            limit,
            skip,
            sample,
            having,
        })
    }
}

// ── Scope helpers for runtime-context expressions ──────────────────────────

/// Create a child scope that additionally binds `variable` as a local
/// iteration variable (list comprehension / predicate / reduce).
fn inner_scope_with_variable(scope: &BinderScope, variable: &str) -> BinderScope {
    let mut inner = BinderScope::with_parent(scope.clone());
    inner.define_variable(local_variable(variable));
    inner
}

/// Build a runtime-typed local binder variable for a scope-local
/// iteration variable.
fn local_variable(name: &str) -> BinderVariable {
    BinderVariable {
        name: name.to_string(),
        alias_type: AliasType::Runtime,
        tags: Vec::new(),
        properties: std::collections::HashMap::new(),
        is_defined: true,
    }
}
