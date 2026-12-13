use crate::error::VectorClientError;
use crate::types::*;

use super::super::common::filter::{
    classify_match_any, classify_match_value, process_filter, ClassifiedMatch, ClassifiedMatchAny,
    ConditionHandler,
};
use super::proto;

pub fn filter_to_proto(filter: &VectorFilter) -> Result<Option<proto::Filter>, VectorClientError> {
    let handler = ProtoConditionHandler;
    process_filter(filter, &handler)
}

struct ProtoConditionHandler;

fn point_id_to_proto(id: &str) -> proto::PointId {
    if let Ok(num) = id.parse::<u64>() {
        proto::PointId {
            point_id_options: Some(proto::point_id::PointIdOptions::Num(num)),
        }
    } else {
        proto::PointId {
            point_id_options: Some(proto::point_id::PointIdOptions::Uuid(id.to_string())),
        }
    }
}

fn field_condition(
    key: String,
    r#match: Option<proto::Match>,
    range: Option<proto::Range>,
    geo_bounding_box: Option<proto::GeoBoundingBox>,
    geo_radius: Option<proto::GeoRadius>,
    values_count: Option<proto::ValuesCount>,
) -> proto::Condition {
    proto::Condition {
        condition_one_of: Some(proto::condition::ConditionOneOf::Field(
            proto::FieldCondition {
                key,
                r#match,
                range,
                geo_bounding_box,
                geo_radius,
                values_count,
                geo_polygon: None,
                datetime_range: None,
            },
        )),
    }
}

impl ConditionHandler for ProtoConditionHandler {
    type Condition = proto::Condition;
    type Filter = proto::Filter;

    fn handle_match(&self, field: &str, value: &str) -> proto::Condition {
        // Typed matching: real Qdrant matches by payload type, so an
        // integer/boolean-shaped string must not degrade to keyword matching
        // (which would miss integer payloads and fork from the local engine).
        let match_value = match classify_match_value(value) {
            ClassifiedMatch::Integer(i) => proto::r#match::MatchValue::Integer(i),
            ClassifiedMatch::Boolean(b) => proto::r#match::MatchValue::Boolean(b),
            ClassifiedMatch::Keyword(k) => proto::r#match::MatchValue::Keyword(k),
        };
        field_condition(
            field.to_string(),
            Some(proto::Match {
                match_value: Some(match_value),
            }),
            None,
            None,
            None,
            None,
        )
    }

    fn handle_match_any(&self, field: &str, values: &[serde_json::Value]) -> proto::Condition {
        // Preserve every element's type instead of silently dropping
        // non-strings; mixed lists degrade to stringified keywords.
        let match_value = match classify_match_any(values) {
            ClassifiedMatchAny::Integers(integers) => {
                proto::r#match::MatchValue::Integers(proto::RepeatedIntegers { integers })
            }
            ClassifiedMatchAny::Strings(strings) => {
                proto::r#match::MatchValue::Keywords(proto::RepeatedStrings { strings })
            }
            ClassifiedMatchAny::Booleans(booleans) => {
                // Upstream Qdrant has no repeated-boolean match variant, so a
                // pure-boolean list is expressed as an OR over singular
                // boolean matches inside a bare filter condition — the same
                // semantics the local engine's stringified comparison yields
                // for boolean payloads.
                let should = booleans
                    .into_iter()
                    .map(|b| {
                        field_condition(
                            field.to_string(),
                            Some(proto::Match {
                                match_value: Some(proto::r#match::MatchValue::Boolean(b)),
                            }),
                            None,
                            None,
                            None,
                            None,
                        )
                    })
                    .collect();
                return proto::Condition {
                    condition_one_of: Some(proto::condition::ConditionOneOf::Filter(
                        proto::Filter {
                            should,
                            must: Vec::new(),
                            must_not: Vec::new(),
                            min_should: None,
                        },
                    )),
                };
            }
        };
        field_condition(
            field.to_string(),
            Some(proto::Match {
                match_value: Some(match_value),
            }),
            None,
            None,
            None,
            None,
        )
    }

    fn handle_range(&self, field: &str, range: &RangeCondition) -> proto::Condition {
        // The filter surface is numeric: `linkrs_core::vector::RangeCondition`
        // holds `f64` endpoints and every filter built from a statement lands
        // here as `RangeBound::Num`. A datetime or uuid bound is reachable only
        // through the engine's own API, and the numeric `Range` message has no
        // way to carry it, so such a bound is not sent rather than being
        // coerced into a number it is not.
        field_condition(
            field.to_string(),
            None,
            Some(proto::Range {
                lt: numeric_bound(range.lt.as_ref()),
                gt: numeric_bound(range.gt.as_ref()),
                gte: numeric_bound(range.gte.as_ref()),
                lte: numeric_bound(range.lte.as_ref()),
            }),
            None,
            None,
            None,
        )
    }

    fn handle_is_empty(&self, field: &str) -> proto::Condition {
        proto::Condition {
            condition_one_of: Some(proto::condition::ConditionOneOf::IsEmpty(
                proto::IsEmptyCondition {
                    key: field.to_string(),
                },
            )),
        }
    }

    fn handle_is_null(&self, field: &str) -> proto::Condition {
        proto::Condition {
            condition_one_of: Some(proto::condition::ConditionOneOf::IsNull(
                proto::IsNullCondition {
                    key: field.to_string(),
                },
            )),
        }
    }

    fn handle_has_id(&self, ids: &[PointId]) -> proto::Condition {
        let proto_ids: Vec<proto::PointId> = ids
            .iter()
            .map(|id| point_id_to_proto(&id.to_string()))
            .collect();
        proto::Condition {
            condition_one_of: Some(proto::condition::ConditionOneOf::HasId(
                proto::HasIdCondition { has_id: proto_ids },
            )),
        }
    }

    fn handle_geo_radius(&self, field: &str, radius: &GeoRadius) -> proto::Condition {
        field_condition(
            field.to_string(),
            None,
            None,
            None,
            Some(proto::GeoRadius {
                center: Some(proto::GeoPoint {
                    lon: radius.center.lon,
                    lat: radius.center.lat,
                }),
                radius: radius.radius as f32,
            }),
            None,
        )
    }

    fn handle_geo_bounding_box(&self, field: &str, bbox: &GeoBoundingBox) -> proto::Condition {
        field_condition(
            field.to_string(),
            None,
            None,
            Some(proto::GeoBoundingBox {
                top_left: Some(proto::GeoPoint {
                    lon: bbox.top_left.lon,
                    lat: bbox.top_left.lat,
                }),
                bottom_right: Some(proto::GeoPoint {
                    lon: bbox.bottom_right.lon,
                    lat: bbox.bottom_right.lat,
                }),
            }),
            None,
            None,
        )
    }

    fn handle_values_count(&self, field: &str, count: &ValuesCountCondition) -> proto::Condition {
        field_condition(
            field.to_string(),
            None,
            None,
            None,
            None,
            Some(proto::ValuesCount {
                lt: count.lt,
                gt: count.gt,
                gte: count.gte,
                lte: count.lte,
            }),
        )
    }

    fn handle_contains(&self, field: &str, value: &str) -> proto::Condition {
        field_condition(
            field.to_string(),
            Some(proto::Match {
                match_value: Some(proto::r#match::MatchValue::Text(value.to_string())),
            }),
            None,
            None,
            None,
            None,
        )
    }

    fn handle_nested(&self, field: &str, filter: proto::Filter) -> proto::Condition {
        proto::Condition {
            condition_one_of: Some(proto::condition::ConditionOneOf::Nested(
                proto::NestedCondition {
                    key: field.to_string(),
                    filter: Some(filter),
                },
            )),
        }
    }

    fn handle_not(&self, condition: proto::Condition) -> proto::Condition {
        // Mirrors the JSON translation: a bare filter is itself a valid
        // Qdrant condition, so negation is a single-clause filter.
        proto::Condition {
            condition_one_of: Some(proto::condition::ConditionOneOf::Filter(proto::Filter {
                should: Vec::new(),
                must: Vec::new(),
                must_not: vec![condition],
                min_should: None,
            })),
        }
    }

    fn build_filter(
        &self,
        must: Vec<proto::Condition>,
        must_not: Vec<proto::Condition>,
        should: Vec<proto::Condition>,
        min_should: Option<(Vec<proto::Condition>, usize)>,
    ) -> Option<proto::Filter> {
        let min_should = min_should.map(|(conditions, min_count)| proto::MinShould {
            conditions,
            min_count: min_count as u64,
        });

        Some(proto::Filter {
            should,
            must,
            must_not,
            min_should,
        })
    }
}

/// Narrow an engine range bound to the number the proto `Range` carries.
fn numeric_bound(bound: Option<&simvec::RangeBound>) -> Option<f64> {
    match bound {
        Some(simvec::RangeBound::Num(value)) => Some(*value),
        Some(simvec::RangeBound::Datetime(_)) | Some(simvec::RangeBound::Uuid(_)) => None,
        None => None,
    }
}
