//! Operator type definition
//!
//! Define the various types of operators used in graph databases

use serde::{Deserialize, Serialize};
use std::fmt;

/// Implementation of a binary operator
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Exponent,
    Equal,
    NotEqual,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    And,
    Or,
    Xor,
    StringConcat,
    Like,
    In,
    NotIn,
    Contains,
    StartsWith,
    EndsWith,
    Subscript,
    Attribute,
    // JSONB operators
    JsonGet,         // ->
    JsonGetText,     // ->>
    JsonPathGet,     // #>
    JsonPathGetText, // #>>
    BitwiseOr,
    BitwiseAnd,
    ShiftLeft,
    ShiftRight,
    Union,
    Intersect,
    Except,
}

impl BinaryOperator {
    pub fn name(&self) -> &str {
        match self {
            BinaryOperator::Add => "+",
            BinaryOperator::Subtract => "-",
            BinaryOperator::Multiply => "*",
            BinaryOperator::Divide => "/",
            BinaryOperator::Modulo => "%",
            BinaryOperator::Exponent => "**",
            BinaryOperator::Equal => "==",
            BinaryOperator::NotEqual => "!=",
            BinaryOperator::LessThan => "<",
            BinaryOperator::LessThanOrEqual => "<=",
            BinaryOperator::GreaterThan => ">",
            BinaryOperator::GreaterThanOrEqual => ">=",
            BinaryOperator::And => "AND",
            BinaryOperator::Or => "OR",
            BinaryOperator::Xor => "XOR",
            BinaryOperator::StringConcat => "||",
            BinaryOperator::Like => "=~",
            BinaryOperator::In => "IN",
            BinaryOperator::NotIn => "NOT IN",
            BinaryOperator::Contains => "CONTAINS",
            BinaryOperator::StartsWith => "STARTS WITH",
            BinaryOperator::EndsWith => "ENDS WITH",
            BinaryOperator::Subscript => "[]",
            BinaryOperator::Attribute => ".",
            BinaryOperator::JsonGet => "->",
            BinaryOperator::JsonGetText => "->>",
            BinaryOperator::JsonPathGet => "#>",
            BinaryOperator::JsonPathGetText => "#>>",
            BinaryOperator::Union => "UNION",
            BinaryOperator::Intersect => "INTERSECT",
            BinaryOperator::Except => "EXCEPT",
            BinaryOperator::BitwiseOr => "|",
            BinaryOperator::BitwiseAnd => "&",
            BinaryOperator::ShiftLeft => "<<",
            BinaryOperator::ShiftRight => ">>",
        }
    }

    pub fn precedence(&self) -> u8 {
        match self {
            BinaryOperator::Or => 1,
            BinaryOperator::And | BinaryOperator::Xor => 2,
            BinaryOperator::Equal
            | BinaryOperator::NotEqual
            | BinaryOperator::LessThan
            | BinaryOperator::LessThanOrEqual
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterThanOrEqual => 3,
            BinaryOperator::In
            | BinaryOperator::NotIn
            | BinaryOperator::Like
            | BinaryOperator::Contains
            | BinaryOperator::StartsWith
            | BinaryOperator::EndsWith => 4,
            BinaryOperator::BitwiseOr
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight => 5,
            BinaryOperator::Union | BinaryOperator::Intersect | BinaryOperator::Except => 6,
            BinaryOperator::Add | BinaryOperator::Subtract => 7,
            BinaryOperator::Multiply | BinaryOperator::Divide | BinaryOperator::Modulo => 8,
            BinaryOperator::Exponent => 9,
            BinaryOperator::StringConcat => 10,
            BinaryOperator::Subscript
            | BinaryOperator::Attribute
            | BinaryOperator::JsonGet
            | BinaryOperator::JsonGetText
            | BinaryOperator::JsonPathGet
            | BinaryOperator::JsonPathGetText => 11,
        }
    }

    pub fn is_left_associative(&self) -> bool {
        true
    }

    pub fn arity(&self) -> usize {
        2
    }

    pub fn is_arithmetic(&self) -> bool {
        matches!(
            self,
            BinaryOperator::Add
                | BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo
                | BinaryOperator::Exponent
        )
    }

    pub fn is_comparison(&self) -> bool {
        matches!(
            self,
            BinaryOperator::Equal
                | BinaryOperator::NotEqual
                | BinaryOperator::LessThan
                | BinaryOperator::LessThanOrEqual
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterThanOrEqual
        )
    }

    pub fn is_logical(&self) -> bool {
        matches!(
            self,
            BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor
        )
    }

    pub fn is_bitwise(&self) -> bool {
        matches!(
            self,
            BinaryOperator::BitwiseOr
                | BinaryOperator::BitwiseAnd
                | BinaryOperator::ShiftLeft
                | BinaryOperator::ShiftRight
        )
    }
}

impl fmt::Display for BinaryOperator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

/// Implementation of a unary operator
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOperator {
    Plus,
    Minus,
    Not,
    BitNot,
    IsNull,
    IsNotNull,
    IsEmpty,
    IsNotEmpty,
}

impl UnaryOperator {
    pub fn name(&self) -> &str {
        match self {
            UnaryOperator::Plus => "+",
            UnaryOperator::Minus => "-",
            UnaryOperator::Not => "NOT",
            UnaryOperator::BitNot => "~",
            UnaryOperator::IsNull => "IS NULL",
            UnaryOperator::IsNotNull => "IS NOT NULL",
            UnaryOperator::IsEmpty => "IS EMPTY",
            UnaryOperator::IsNotEmpty => "IS NOT EMPTY",
        }
    }

    pub fn precedence(&self) -> u8 {
        match self {
            UnaryOperator::Plus
            | UnaryOperator::Minus
            | UnaryOperator::Not
            | UnaryOperator::BitNot => 9,
            UnaryOperator::IsNull
            | UnaryOperator::IsNotNull
            | UnaryOperator::IsEmpty
            | UnaryOperator::IsNotEmpty => 3,
        }
    }

    pub fn is_left_associative(&self) -> bool {
        false
    }

    pub fn arity(&self) -> usize {
        1
    }
}

impl fmt::Display for UnaryOperator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

/// Aggregate function kind (parameterless).
///
/// Parameters (field name, separator, percentile, order-by columns) are
/// carried by `Expression::Aggregate.args` instead of being embedded in
/// each variant, so the operator enum stays a pure kind descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunctionKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Collect,
    CollectSet,
    Percentile,
    Std,
    StddevPop,
    StddevSamp,
    Variance,
    Product,
    PercentileCont,
    Median,
    Mode,
    BitAnd,
    BitOr,
    BoolAnd,
    BoolOr,
    GroupConcat,
    /// GROUP_CONCAT with ORDER BY support for WITHIN GROUP clause
    GroupConcatWithOrder,
    /// Vector sum - element-wise sum of vectors
    VecSum,
    /// Vector average - element-wise average of vectors
    VecAvg,
    /// Aggregate registered as a custom user-defined function.
    ///
    /// The interned id resolves to a canonical upper-case name through
    /// [`custom_aggregate_name`], keeping the operator enum `Copy` so it can
    /// flow through plans unchanged.
    Custom(u32),
}

#[derive(Serialize, Deserialize)]
enum AggregateFunctionKindRepr {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Collect,
    CollectSet,
    Percentile,
    Std,
    StddevPop,
    StddevSamp,
    Variance,
    Product,
    PercentileCont,
    Median,
    Mode,
    BitAnd,
    BitOr,
    BoolAnd,
    BoolOr,
    GroupConcat,
    GroupConcatWithOrder,
    VecSum,
    VecAvg,
    Custom(String),
}

impl Serialize for AggregateFunctionKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use AggregateFunctionKind as F;
        let repr = match *self {
            F::Count => AggregateFunctionKindRepr::Count,
            F::Sum => AggregateFunctionKindRepr::Sum,
            F::Avg => AggregateFunctionKindRepr::Avg,
            F::Min => AggregateFunctionKindRepr::Min,
            F::Max => AggregateFunctionKindRepr::Max,
            F::Collect => AggregateFunctionKindRepr::Collect,
            F::CollectSet => AggregateFunctionKindRepr::CollectSet,
            F::Percentile => AggregateFunctionKindRepr::Percentile,
            F::Std => AggregateFunctionKindRepr::Std,
            F::StddevPop => AggregateFunctionKindRepr::StddevPop,
            F::StddevSamp => AggregateFunctionKindRepr::StddevSamp,
            F::Variance => AggregateFunctionKindRepr::Variance,
            F::Product => AggregateFunctionKindRepr::Product,
            F::PercentileCont => AggregateFunctionKindRepr::PercentileCont,
            F::Median => AggregateFunctionKindRepr::Median,
            F::Mode => AggregateFunctionKindRepr::Mode,
            F::BitAnd => AggregateFunctionKindRepr::BitAnd,
            F::BitOr => AggregateFunctionKindRepr::BitOr,
            F::BoolAnd => AggregateFunctionKindRepr::BoolAnd,
            F::BoolOr => AggregateFunctionKindRepr::BoolOr,
            F::GroupConcat => AggregateFunctionKindRepr::GroupConcat,
            F::GroupConcatWithOrder => AggregateFunctionKindRepr::GroupConcatWithOrder,
            F::VecSum => AggregateFunctionKindRepr::VecSum,
            F::VecAvg => AggregateFunctionKindRepr::VecAvg,
            F::Custom(id) => {
                AggregateFunctionKindRepr::Custom(custom_aggregate_name(id).to_string())
            }
        };
        repr.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AggregateFunctionKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use AggregateFunctionKind as F;
        Ok(match AggregateFunctionKindRepr::deserialize(deserializer)? {
            AggregateFunctionKindRepr::Count => F::Count,
            AggregateFunctionKindRepr::Sum => F::Sum,
            AggregateFunctionKindRepr::Avg => F::Avg,
            AggregateFunctionKindRepr::Min => F::Min,
            AggregateFunctionKindRepr::Max => F::Max,
            AggregateFunctionKindRepr::Collect => F::Collect,
            AggregateFunctionKindRepr::CollectSet => F::CollectSet,
            AggregateFunctionKindRepr::Percentile => F::Percentile,
            AggregateFunctionKindRepr::Std => F::Std,
            AggregateFunctionKindRepr::StddevPop => F::StddevPop,
            AggregateFunctionKindRepr::StddevSamp => F::StddevSamp,
            AggregateFunctionKindRepr::Variance => F::Variance,
            AggregateFunctionKindRepr::Product => F::Product,
            AggregateFunctionKindRepr::PercentileCont => F::PercentileCont,
            AggregateFunctionKindRepr::Median => F::Median,
            AggregateFunctionKindRepr::Mode => F::Mode,
            AggregateFunctionKindRepr::BitAnd => F::BitAnd,
            AggregateFunctionKindRepr::BitOr => F::BitOr,
            AggregateFunctionKindRepr::BoolAnd => F::BoolAnd,
            AggregateFunctionKindRepr::BoolOr => F::BoolOr,
            AggregateFunctionKindRepr::GroupConcat => F::GroupConcat,
            AggregateFunctionKindRepr::GroupConcatWithOrder => F::GroupConcatWithOrder,
            AggregateFunctionKindRepr::VecSum => F::VecSum,
            AggregateFunctionKindRepr::VecAvg => F::VecAvg,
            AggregateFunctionKindRepr::Custom(name) => F::custom(&name),
        })
    }
}

impl fmt::Display for AggregateFunctionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;

struct CustomAggregateNames {
    by_name: HashMap<String, u32>,
    by_id: Vec<&'static str>,
}

fn custom_aggregate_names() -> &'static Mutex<CustomAggregateNames> {
    static NAMES: OnceLock<Mutex<CustomAggregateNames>> = OnceLock::new();
    NAMES.get_or_init(|| {
        Mutex::new(CustomAggregateNames {
            by_name: HashMap::new(),
            by_id: Vec::new(),
        })
    })
}

/// Intern a custom aggregate name in canonical upper-case form.
///
/// Names are interned because `AggregateFunctionKind` is a `Copy` plan value;
/// the number of distinct registered aggregate names is bounded by UDF
/// registrations, not by query volume.
pub fn intern_custom_aggregate_name(name: &str) -> u32 {
    let upper = name.to_ascii_uppercase();
    let mut names = custom_aggregate_names().lock();
    if let Some(&id) = names.by_name.get(&upper) {
        return id;
    }
    let leaked: &'static str = Box::leak(upper.clone().into_boxed_str());
    let id = names.by_id.len() as u32;
    names.by_id.push(leaked);
    names.by_name.insert(upper, id);
    id
}

/// Resolve an interned custom aggregate id back to its canonical name.
pub fn custom_aggregate_name(id: u32) -> &'static str {
    custom_aggregate_names()
        .lock()
        .by_id
        .get(id as usize)
        .copied()
        .unwrap_or("<unknown>")
}

impl AggregateFunctionKind {
    /// Build a custom aggregate descriptor for `name`.
    pub fn custom(name: &str) -> Self {
        AggregateFunctionKind::Custom(intern_custom_aggregate_name(name))
    }

    /// Whether this descriptor refers to a custom aggregate UDF.
    pub fn is_custom(&self) -> bool {
        matches!(self, AggregateFunctionKind::Custom(_))
    }

    pub fn name(&self) -> &str {
        match self {
            AggregateFunctionKind::Count => "COUNT",
            AggregateFunctionKind::Sum => "SUM",
            AggregateFunctionKind::Avg => "AVG",
            AggregateFunctionKind::Min => "MIN",
            AggregateFunctionKind::Max => "MAX",
            AggregateFunctionKind::Collect => "COLLECT",
            AggregateFunctionKind::CollectSet => "COLLECT_SET",
            AggregateFunctionKind::Percentile => "PERCENTILE",
            AggregateFunctionKind::Std => "STD",
            AggregateFunctionKind::StddevPop => "STDDEV_POP",
            AggregateFunctionKind::StddevSamp => "STDDEV_SAMP",
            AggregateFunctionKind::Variance => "VARIANCE",
            AggregateFunctionKind::Product => "PRODUCT",
            AggregateFunctionKind::PercentileCont => "PERCENTILE_CONT",
            AggregateFunctionKind::Median => "MEDIAN",
            AggregateFunctionKind::Mode => "MODE",
            AggregateFunctionKind::BitAnd => "BIT_AND",
            AggregateFunctionKind::BitOr => "BIT_OR",
            AggregateFunctionKind::BoolAnd => "BOOL_AND",
            AggregateFunctionKind::BoolOr => "BOOL_OR",
            AggregateFunctionKind::GroupConcat => "GROUP_CONCAT",
            AggregateFunctionKind::GroupConcatWithOrder => "GROUP_CONCAT",
            AggregateFunctionKind::VecSum => "VEC_SUM",
            AggregateFunctionKind::VecAvg => "VEC_AVG",
            AggregateFunctionKind::Custom(id) => custom_aggregate_name(*id),
        }
    }

    pub fn precedence(&self) -> u8 {
        10
    }

    pub fn is_left_associative(&self) -> bool {
        true
    }

    pub fn arity(&self) -> usize {
        match self {
            AggregateFunctionKind::Count
            | AggregateFunctionKind::Sum
            | AggregateFunctionKind::Avg
            | AggregateFunctionKind::Min
            | AggregateFunctionKind::Max
            | AggregateFunctionKind::Collect
            | AggregateFunctionKind::CollectSet
            | AggregateFunctionKind::Std
            | AggregateFunctionKind::StddevPop
            | AggregateFunctionKind::StddevSamp
            | AggregateFunctionKind::Product
            | AggregateFunctionKind::Variance
            | AggregateFunctionKind::Median
            | AggregateFunctionKind::Mode
            | AggregateFunctionKind::BitAnd
            | AggregateFunctionKind::BitOr
            | AggregateFunctionKind::BoolAnd
            | AggregateFunctionKind::BoolOr
            | AggregateFunctionKind::VecSum
            | AggregateFunctionKind::VecAvg => 1,
            AggregateFunctionKind::Percentile | AggregateFunctionKind::PercentileCont => 2,
            AggregateFunctionKind::GroupConcat | AggregateFunctionKind::GroupConcatWithOrder => 1,
            AggregateFunctionKind::Custom(_) => 1,
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(
            self,
            AggregateFunctionKind::Sum
                | AggregateFunctionKind::Avg
                | AggregateFunctionKind::Min
                | AggregateFunctionKind::Max
                | AggregateFunctionKind::Percentile
                | AggregateFunctionKind::PercentileCont
                | AggregateFunctionKind::Std
                | AggregateFunctionKind::StddevPop
                | AggregateFunctionKind::StddevSamp
                | AggregateFunctionKind::Product
                | AggregateFunctionKind::Variance
                | AggregateFunctionKind::Median
                | AggregateFunctionKind::VecSum
                | AggregateFunctionKind::VecAvg
        )
    }

    pub fn is_collection(&self) -> bool {
        matches!(
            self,
            AggregateFunctionKind::Count
                | AggregateFunctionKind::Collect
                | AggregateFunctionKind::CollectSet
        )
    }

    pub fn is_variadic(&self) -> bool {
        false
    }

    pub fn description(&self) -> &str {
        match self {
            AggregateFunctionKind::Count => "Calculated quantity",
            AggregateFunctionKind::Sum => "Calculate the sum",
            AggregateFunctionKind::Avg => "Calculation of average values",
            AggregateFunctionKind::Min => "Calculate minimum",
            AggregateFunctionKind::Max => "Calculate the maximum value",
            AggregateFunctionKind::Collect => "Collect all values",
            AggregateFunctionKind::CollectSet => "Collection of unique values",
            AggregateFunctionKind::Percentile => "Calculation of percentile",
            AggregateFunctionKind::PercentileCont => "Continuous percentile (with interpolation)",
            AggregateFunctionKind::Std => "calculate the standard deviation",
            AggregateFunctionKind::StddevPop => "Population standard deviation",
            AggregateFunctionKind::StddevSamp => "Sample standard deviation",
            AggregateFunctionKind::Product => "Compute the product of values",
            AggregateFunctionKind::Variance => "Calculate the variance",
            AggregateFunctionKind::Median => "Calculate the median",
            AggregateFunctionKind::Mode => "Calculate the mode",
            AggregateFunctionKind::BitAnd => "compatibility with",
            AggregateFunctionKind::BitOr => "bitwise OR",
            AggregateFunctionKind::BoolAnd => "logical AND",
            AggregateFunctionKind::BoolOr => "logical OR",
            AggregateFunctionKind::GroupConcat => "packet connection",
            AggregateFunctionKind::GroupConcatWithOrder => {
                "Group concatenation with ORDER BY (WITHIN GROUP)"
            }
            AggregateFunctionKind::VecSum => "Calculate the element-by-element sum of vector",
            AggregateFunctionKind::VecAvg => {
                "Calculate the element-by-element average of the vector"
            }
            AggregateFunctionKind::Custom(_) => "Custom aggregate function",
        }
    }
}

/// Backward-compatible alias for callers that only need the kind.
pub type AggregateFunction = AggregateFunctionKind;
