//! Plan-time evaluation of literal arguments.
//!
//! `LOAD FROM` table functions and `CALL` pass their arguments to the
//! executor as a JSON value array. Only literals are accepted: evaluating
//! arbitrary expressions there would require an expression evaluator inside
//! the DDL operator, which is outside its responsibility.

use crate::planning::planner::PlannerError;
use linkrs_core::types::expr::contextual::ContextualExpression;
use linkrs_core::types::expr::Expression;
use linkrs_core::types::operators::UnaryOperator;
use linkrs_core::value::list::List;
use linkrs_core::Value;
use std::collections::HashMap;

/// Serialize `args` as a JSON array of literal values.
///
/// `clause` names the statement in error messages.
pub(super) fn literal_arguments_json(
    args: &[ContextualExpression],
    clause: &str,
) -> Result<String, PlannerError> {
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        let value = constant_value(arg).ok_or_else(|| {
            PlannerError::UnsupportedOperation(format!(
                "{} arguments must be literals, got: {}",
                clause,
                arg.to_expression_string()
            ))
        })?;
        values.push(value_to_json(&value, clause)?);
    }
    serde_json::to_string(&values).map_err(|e| {
        PlannerError::PlanGenerationFailed(format!("{} arguments cannot be encoded: {}", clause, e))
    })
}

/// Evaluate a literal tree (scalars, list literals, map literals, and
/// unary-signed numbers) into a runtime value at plan time.
fn constant_value(expr: &ContextualExpression) -> Option<Value> {
    let expression = expr.get_expression()?;
    constant_expression_value(&expression)
}

fn constant_expression_value(expression: &Expression) -> Option<Value> {
    match expression {
        Expression::Literal(value) => Some(value.clone()),
        Expression::List(items) => {
            let values = items
                .iter()
                .map(constant_expression_value)
                .collect::<Option<Vec<_>>>()?;
            Some(Value::list(List::from(values)))
        }
        Expression::Map(pairs) => {
            let mut map = HashMap::with_capacity(pairs.len());
            for (key, value_expression) in pairs {
                let value = constant_expression_value(value_expression)?;
                map.insert(Value::string(key.clone()), value);
            }
            Some(Value::Map(Box::new(map)))
        }
        Expression::Unary { op, operand } => {
            let value = constant_expression_value(operand)?;
            match op {
                UnaryOperator::Plus => Some(value),
                UnaryOperator::Minus => negate_value(&value),
                _ => None,
            }
        }
        _ => None,
    }
}

fn negate_value(value: &Value) -> Option<Value> {
    match value {
        Value::SmallInt(v) => Some(Value::Int(-(*v as i32))),
        Value::Int(v) => Some(Value::BigInt(-(*v as i64))),
        Value::BigInt(v) => Some(Value::BigInt(-*v)),
        Value::Float(v) => Some(Value::Float(-*v)),
        Value::Double(v) => Some(Value::Double(-*v)),
        _ => None,
    }
}

fn value_to_json(value: &Value, clause: &str) -> Result<serde_json::Value, PlannerError> {
    match value {
        Value::Empty | Value::Null(_) => Ok(serde_json::Value::Null),
        Value::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        Value::SmallInt(i) => Ok(serde_json::Value::from(*i as i64)),
        Value::Int(i) => Ok(serde_json::Value::from(*i as i64)),
        Value::BigInt(i) => Ok(serde_json::Value::from(*i)),
        Value::Float(f) => number_from_f64(*f as f64, clause),
        Value::Double(f) => number_from_f64(*f, clause),
        Value::String(s) => Ok(serde_json::Value::String(s.to_string())),
        Value::FixedString(s) => Ok(serde_json::Value::String(s.clone())),
        Value::List(list) => list
            .iter()
            .map(|item| value_to_json(item, clause))
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        Value::Map(map) => {
            let mut object = serde_json::Map::with_capacity(map.len());
            for (key, item) in map.iter() {
                let key = match key {
                    Value::String(s) => s.to_string(),
                    Value::FixedString(s) => s.clone(),
                    other => {
                        return Err(PlannerError::UnsupportedOperation(format!(
                            "{} map arguments require string keys, got: {}",
                            clause, other
                        )))
                    }
                };
                object.insert(key, value_to_json(item, clause)?);
            }
            Ok(serde_json::Value::Object(object))
        }
        other => Err(PlannerError::UnsupportedOperation(format!(
            "{} argument type is not supported: {}",
            clause, other
        ))),
    }
}

fn number_from_f64(value: f64, clause: &str) -> Result<serde_json::Value, PlannerError> {
    serde_json::Number::from_f64(value)
        .map(serde_json::Value::Number)
        .ok_or_else(|| {
            PlannerError::UnsupportedOperation(format!(
                "{} arguments cannot carry non-finite numbers: {}",
                clause, value
            ))
        })
}
