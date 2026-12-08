//! Plan metadata inferred after arena assembly.

use std::collections::HashMap;
use std::sync::Arc;

use super::super::super::operators::spec::{
    ApplySpec, BlockingSpec, DdlSpec, ExchangeSpec, FulltextSpec, GraphSpec, JoinSpec,
    RecursiveFragmentSpec, SetSpec, SinkSpec, SourceSpec, TxnSpec, UnarySpec, VectorSpec,
};
use super::super::super::slot::{combine_layouts, SlotInfo, SlotLayout};
use super::super::properties::{PhysicalProperties, SPILL_DEFAULT_THRESHOLD};
use super::super::types::{
    CapabilitySet, FragmentInput, FragmentSpec, InputContract, InputDistribution, OperatorKindSpec,
    OutputContract, PartitionInput, PartitionSide, PhysicalOperatorId, PhysicalOperatorSpec,
    StateOwnership,
};
use crate::executor::base::ExecutionContext;
use crate::executor::build_error::PlanBuildError;
use crate::executor::streaming::operators::index_manage::{layout_of, IndexKind, ManageShape};
use crate::executor::streaming::operators::spec::{FulltextManageCommand, VectorManageCommand};

pub(super) fn output_contract(
    spec: &OperatorKindSpec,
    output_layout: SlotLayout,
) -> OutputContract {
    OutputContract {
        output_layout,
        always_produces_row: false,
        nullability: Vec::new(),
        ordering: Vec::new(),
        delivery_streamable: true,
        pipeline_mode: match spec {
            OperatorKindSpec::Blocking(_)
            | OperatorKindSpec::Exchange(
                ExchangeSpec::Barrier | ExchangeSpec::Materialize { .. },
            ) => super::super::types::PipelineMode::Blocking,
            _ => super::super::types::PipelineMode::Pipelined,
        },
    }
}

/// Populate every arena operator's input and output layout after the
/// fragment graph is assembled.  This keeps schema an immutable plan
/// property instead of allowing executors to infer it from their first
/// non-empty chunk.
pub(super) fn propagate_layouts(
    operators: &mut [PhysicalOperatorSpec],
    fragments: &[FragmentSpec],
) -> Result<(), PlanBuildError> {
    let mut layouts: HashMap<PhysicalOperatorId, SlotLayout> = operators
        .iter()
        .filter_map(|operator| match &operator.spec {
            OperatorKindSpec::Source(spec) => {
                Some((operator.operator_id, source_output_layout(spec)))
            }
            _ => None,
        })
        .collect();

    for fragment in fragments {
        let fragment_inputs = fragment
            .inputs
            .iter()
            .map(|input_id| {
                let root = fragments.get(input_id.0).ok_or_else(|| {
                    PlanBuildError::unsupported("PhysicalPlan", 0, "input fragment not found")
                })?;
                layouts.get(&root.root_operator).cloned().ok_or_else(|| {
                    PlanBuildError::unsupported("PhysicalPlan", 0, "input layout not available")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut previous = None;

        for operator_id in &fragment.operators {
            let operator = operators.get_mut(operator_id.0).ok_or_else(|| {
                PlanBuildError::unsupported("PhysicalPlan", 0, "operator not found")
            })?;
            let input_layouts = previous
                .clone()
                .map(|layout| vec![layout])
                .unwrap_or_else(|| fragment_inputs.clone());
            operator.input_layout = input_layouts.first().cloned();
            let output_layout = infer_output_layout(&operator.spec, &input_layouts);
            operator.output_layout = output_layout.clone();
            layouts.insert(*operator_id, output_layout.clone());
            previous = Some(output_layout);
        }
    }
    Ok(())
}

pub(super) fn populate_input_contracts(
    operators: &mut [PhysicalOperatorSpec],
    fragments: &[FragmentSpec],
) -> Result<(), PlanBuildError> {
    for fragment in fragments {
        let external_inputs = fragment
            .inputs
            .iter()
            .map(|fragment_id| {
                let input_fragment = fragments.get(fragment_id.0).ok_or_else(|| {
                    PlanBuildError::unsupported("PhysicalPlan", 0, "input fragment not found")
                })?;
                let input_operator =
                    operators
                        .get(input_fragment.root_operator.0)
                        .ok_or_else(|| {
                            PlanBuildError::unsupported(
                                "PhysicalPlan",
                                0,
                                "input operator not found",
                            )
                        })?;
                Ok(FragmentInput {
                    fragment: *fragment_id,
                    layout: Arc::new(input_operator.output_layout.clone()),
                    properties: input_operator.properties.clone(),
                })
            })
            .collect::<Result<Vec<_>, PlanBuildError>>()?;

        let mut previous_operator = None;
        for operator_id in &fragment.operators {
            let previous_input = previous_operator.and_then(|previous: PhysicalOperatorId| {
                operators.get(previous.0).map(|operator| FragmentInput {
                    fragment: fragment.id,
                    layout: Arc::new(operator.output_layout.clone()),
                    properties: operator.properties.clone(),
                })
            });
            let operator = operators.get_mut(operator_id.0).ok_or_else(|| {
                PlanBuildError::unsupported("PhysicalPlan", 0, "operator not found")
            })?;
            let inputs = previous_input
                .map(|input| vec![input])
                .unwrap_or_else(|| external_inputs.clone());
            operator.input_contract = match &operator.spec {
                OperatorKindSpec::Source(_) => InputContract::NoInput,
                OperatorKindSpec::Join(_)
                | OperatorKindSpec::Set(_)
                | OperatorKindSpec::Apply(ApplySpec::Apply { .. })
                | OperatorKindSpec::Apply(ApplySpec::PatternApply { .. })
                | OperatorKindSpec::Apply(ApplySpec::RollUpApply { .. }) => {
                    if inputs.len() >= 2 {
                        InputContract::BinaryInputs {
                            left: inputs[0].clone(),
                            right: inputs[1].clone(),
                        }
                    } else {
                        InputContract::NoInput
                    }
                }
                OperatorKindSpec::Wco(wco) => {
                    if inputs.len() > wco.bound_names.len() {
                        InputContract::WcoInputs {
                            probe: inputs[0].clone(),
                            builds: inputs[1..]
                                .iter()
                                .take(wco.bound_names.len())
                                .cloned()
                                .collect(),
                        }
                    } else {
                        InputContract::NoInput
                    }
                }
                OperatorKindSpec::Exchange(ExchangeSpec::RepartitionHash {
                    hash_expressions,
                    ..
                }) => {
                    let key_slot = hash_expressions
                        .first()
                        .and_then(|expr| {
                            if let linkrs_core::types::expr::Expression::Variable(name) = expr {
                                inputs.first().and_then(|input| input.layout.slot_id(name))
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    InputContract::PartitionedInputs {
                        side: PartitionSide::Unary,
                        distribution: InputDistribution::HashRepartition { key_slot },
                        members: inputs
                            .iter()
                            .enumerate()
                            .map(|(partition_id, input)| PartitionInput {
                                partition_id,
                                fragment: input.fragment,
                                layout: Arc::clone(&input.layout),
                                properties: input.properties.clone(),
                            })
                            .collect(),
                    }
                }
                OperatorKindSpec::Exchange(_) => InputContract::PartitionedInputs {
                    side: PartitionSide::Unary,
                    distribution: InputDistribution::Concatenate,
                    members: inputs
                        .iter()
                        .enumerate()
                        .map(|(partition_id, input)| PartitionInput {
                            partition_id,
                            fragment: input.fragment,
                            layout: Arc::clone(&input.layout),
                            properties: input.properties.clone(),
                        })
                        .collect(),
                },
                _ => inputs
                    .into_iter()
                    .next()
                    .map(InputContract::UnaryInput)
                    .unwrap_or(InputContract::NoInput),
            };
            previous_operator = Some(*operator_id);
        }
    }
    Ok(())
}

pub(super) fn populate_runtime_metadata(operators: &mut [PhysicalOperatorSpec]) {
    for operator in operators {
        operator.state_ownership = match &operator.spec {
            OperatorKindSpec::Blocking(_) | OperatorKindSpec::Exchange(_) => {
                StateOwnership::TaskLocal
            }
            _ => StateOwnership::TreeLocal,
        };
        let working_set_bytes = operator.estimated_cardinality.unwrap_or(0.0).max(0.0) as u64
            * crate::optimizer::cost::config::ESTIMATED_ROW_WIDTH_BYTES as u64;
        operator.properties = derive_physical_properties(&operator.spec, working_set_bytes);
    }
}

/// Populate per-operator `choice_reason` strings after full arena assembly.
///
/// This pass is the single place that turns physical spec facts into
/// human-readable decision summaries for EXPLAIN: source scan modes
/// (index scan vs full scan vs point lookup) and join algorithm choice.
/// CBO decision notes (unnest / join order) are plan-level and carried
/// separately in [`PhysicalPlan`]'s `cbo_notes`.
pub(super) fn populate_choice_reasons(operators: &mut [PhysicalOperatorSpec]) {
    for operator in operators {
        operator.choice_reason = choice_reason_for_spec(&operator.spec);
    }
}

/// Populate `estimated_cardinality` for every operator.
///
/// Estimates are carried on the operator specs themselves: source operators
/// arrive with `estimate_source_cardinality` already set at conversion, and
/// this pass fills the remaining operators from their input's estimate,
/// keeping EXPLAIN free of large `est_rows = None` gaps. No id-keyed map is
/// consulted, so physical rebuilds cannot stale the values.
pub(super) fn populate_estimated_rows(
    operators: &mut [PhysicalOperatorSpec],
    fragments: &[FragmentSpec],
) {
    // Fragments form a DAG; propagate input-fragment root estimates so the
    // fallback can flow across fragment boundaries.
    let mut fragment_input_rows: std::collections::HashMap<
        crate::executor::streaming::plan::types::FragmentId,
        f64,
    > = std::collections::HashMap::new();

    for fragment in fragments {
        let mut previous_rows = fragment
            .inputs
            .iter()
            .filter_map(|input_id| fragment_input_rows.get(input_id))
            .copied()
            .fold(0.0, f64::max);
        if previous_rows == 0.0 {
            previous_rows = fragment
                .inputs
                .first()
                .and_then(|input_id| fragment_input_rows.get(input_id))
                .copied()
                .unwrap_or(1.0);
        }

        for operator_id in &fragment.operators {
            let Some(operator) = operators.get_mut(operator_id.0) else {
                continue;
            };
            if operator.estimated_cardinality.is_none() {
                operator.estimated_cardinality = Some(match &operator.spec {
                    // A global aggregation emits exactly one row by
                    // construction: the single group row, or the default
                    // aggregate row on empty input. Never scale by input.
                    OperatorKindSpec::Blocking(BlockingSpec::Aggregate {
                        group_by_expressions,
                        ..
                    }) if group_by_expressions.is_empty() => 1.0,
                    _ => previous_rows * fallback_selectivity_factor(&operator.spec),
                });
            }
            previous_rows = operator.estimated_cardinality.unwrap_or(previous_rows);
        }
        fragment_input_rows.insert(
            fragment.id,
            operators
                .get(fragment.root_operator.0)
                .and_then(|operator| operator.estimated_cardinality)
                .unwrap_or(previous_rows),
        );
    }
}

/// Fallback selectivity factor for operators without a CBO estimate.
fn fallback_selectivity_factor(spec: &OperatorKindSpec) -> f64 {
    match spec {
        OperatorKindSpec::Unary(UnarySpec::Filter { .. }) => 0.5,
        OperatorKindSpec::Blocking(BlockingSpec::Aggregate { .. })
        | OperatorKindSpec::Blocking(BlockingSpec::PartialAggregate { .. })
        | OperatorKindSpec::Blocking(BlockingSpec::FinalAggregate { .. }) => 0.1,
        _ => 1.0,
    }
}

fn choice_reason_for_spec(spec: &OperatorKindSpec) -> Option<String> {
    match spec {
        OperatorKindSpec::Source(source) => Some(match source {
            SourceSpec::IndexScan {
                index_name,
                order_proof,
                limit,
                offset,
                ..
            } => {
                let proof = match order_proof {
                    Some(reason) => format!("order_proof:{reason}"),
                    None => "order_unproven".to_string(),
                };
                let bounds = match limit {
                    Some(limit) => format!(",limit:{limit},offset:{offset}"),
                    None => String::new(),
                };
                format!("index_scan({index_name},{proof}{bounds})")
            }
            SourceSpec::StorageScanVertices {
                partition_range: Some(_),
                ..
            }
            | SourceSpec::StorageScanVertices {
                shard_slice: Some(_),
                ..
            }
            | SourceSpec::StorageScanEdges {
                shard_slice: Some(_),
                ..
            } => "partitioned_full_scan".to_string(),
            SourceSpec::OrderedExistenceScan {
                index_name,
                proof,
                limit,
                ..
            } => format!("ordered_existence_scan({index_name},{proof},limit:{limit})"),
            SourceSpec::StorageScanVertices { .. } | SourceSpec::StorageScanEdges { .. } => {
                "storage_full_scan".to_string()
            }
            SourceSpec::MetadataCount { .. } => "metadata_count".to_string(),
            SourceSpec::ScanVertices { .. } | SourceSpec::ScanEdges { .. } => {
                "materialized_scan".to_string()
            }
            SourceSpec::GetVertices { .. } => "point_lookup".to_string(),
            SourceSpec::GetEdges { .. } => "edge_lookup".to_string(),
            SourceSpec::GetNeighbors { .. } => "neighborhood_scan".to_string(),
            SourceSpec::GetProp { .. } => "property_lookup".to_string(),
            SourceSpec::StandaloneValues { .. } => "values".to_string(),
            SourceSpec::Argument { .. } | SourceSpec::Start => "seed".to_string(),
            SourceSpec::CteScan { .. } => "cte_scan".to_string(),
        }),
        OperatorKindSpec::Join(_) => Some("hash_join".to_string()),
        OperatorKindSpec::Blocking(spec) => Some(match spec {
            BlockingSpec::TopN { .. } => "topn".to_string(),
            BlockingSpec::Sort { .. } => "sort".to_string(),
            BlockingSpec::Distinct => "distinct".to_string(),
            BlockingSpec::LocalTopKDistinct { push_reason, .. }
            | BlockingSpec::LocalTopKRows { push_reason, .. } => {
                format!("local_topk:pushed:{push_reason}")
            }
            BlockingSpec::Aggregate { .. }
            | BlockingSpec::PartialAggregate { .. }
            | BlockingSpec::FinalAggregate { .. } => "aggregate".to_string(),
            _ => "blocking".to_string(),
        }),
        OperatorKindSpec::Exchange(_) => Some("exchange".to_string()),
        _ => None,
    }
}

/// Derive [`PhysicalProperties`] from the operator spec directly instead of
/// relying on each builder call site to pass a consistent default.
///
/// This is the single source of truth for per-operator physical properties.
/// Every call site that pushes an operator should leave its properties at
/// a reasonable default; this pass corrects them after full assembly.
///
/// This makes Phase D requirement #7 observable: properties are derived from
/// the node / spec, not hardcoded at each call site.
pub(super) fn derive_physical_properties(
    spec: &OperatorKindSpec,
    working_set_bytes: u64,
) -> PhysicalProperties {
    let spill_threshold = if working_set_bytes > 0 {
        working_set_bytes
    } else {
        SPILL_DEFAULT_THRESHOLD
    };
    match spec {
        OperatorKindSpec::Source(_) => PhysicalProperties::single_streaming(),
        OperatorKindSpec::Unary(_) => PhysicalProperties::single_streaming(),
        OperatorKindSpec::Blocking(spec) => {
            match spec {
                // These blocking operators have a real disk spill path.
                BlockingSpec::Sort { .. }
                | BlockingSpec::Aggregate { .. }
                | BlockingSpec::GroupBy { .. }
                | BlockingSpec::WindowFunction { .. }
                | BlockingSpec::Window { .. }
                | BlockingSpec::Distinct
                | BlockingSpec::Materialize
                | BlockingSpec::DataCollect
                | BlockingSpec::RollUpApply { .. } => {
                    PhysicalProperties::single_blocking_spillable(spill_threshold)
                }
                // Partial/final aggregates and bounded top-k operators only
                // track the shared budget; they have no spill implementation.
                BlockingSpec::PartialAggregate { .. }
                | BlockingSpec::FinalAggregate { .. }
                | BlockingSpec::TopN { .. }
                | BlockingSpec::LocalTopKDistinct { .. }
                | BlockingSpec::LocalTopKRows { .. } => {
                    PhysicalProperties::single_blocking_with_budget()
                }
            }
        }
        // Grace hash joins spill their build side; other join shapes only
        // track the shared budget.
        OperatorKindSpec::Join(join_spec) => match join_spec {
            crate::executor::streaming::operators::spec::JoinSpec::HashJoin { .. }
            | crate::executor::streaming::operators::spec::JoinSpec::HashLeftJoin { .. } => {
                PhysicalProperties::single_blocking_spillable(spill_threshold)
            }
            _ => PhysicalProperties::single_blocking_with_budget(),
        },
        OperatorKindSpec::Set(_) | OperatorKindSpec::Apply(_) | OperatorKindSpec::Wco(_) => {
            PhysicalProperties::single_blocking_with_budget()
        }
        OperatorKindSpec::Exchange(_) => PhysicalProperties::single_blocking(),
        OperatorKindSpec::Graph(_) | OperatorKindSpec::RecursiveFragment(_) => {
            PhysicalProperties::single_streaming()
        }
        OperatorKindSpec::Sink(_) => PhysicalProperties::single_blocking(),
        OperatorKindSpec::Ddl(_) => PhysicalProperties::single_blocking(),
        OperatorKindSpec::Fulltext(_) | OperatorKindSpec::Vector(_) => {
            PhysicalProperties::single_streaming()
        }
        OperatorKindSpec::Txn(_) => PhysicalProperties::single_blocking(),
    }
}
pub(super) fn capability_for_operator(spec: &OperatorKindSpec) -> CapabilitySet {
    match spec {
        OperatorKindSpec::Source(_) | OperatorKindSpec::Unary(_) => CapabilitySet::PARALLEL_BASIC,
        OperatorKindSpec::Blocking(_) => CapabilitySet::PARALLEL_BLOCKING,
        OperatorKindSpec::Join(_)
        | OperatorKindSpec::Set(_)
        | OperatorKindSpec::Apply(_)
        | OperatorKindSpec::Wco(_) => CapabilitySet::PARALLEL_JOIN,
        OperatorKindSpec::Exchange(_)
        | OperatorKindSpec::Graph(_)
        | OperatorKindSpec::RecursiveFragment(_)
        | OperatorKindSpec::Sink(_)
        | OperatorKindSpec::Ddl(_)
        | OperatorKindSpec::Fulltext(_)
        | OperatorKindSpec::Vector(_)
        | OperatorKindSpec::Txn(_) => CapabilitySet::PARALLEL_FULL,
    }
}

pub(super) fn input_layout(inputs: &[SlotLayout]) -> SlotLayout {
    inputs
        .first()
        .cloned()
        .unwrap_or_else(|| SlotLayout::new(Vec::new()))
}

pub(super) fn estimate_source_cardinality(
    spec: &SourceSpec,
    exec_ctx: Option<&ExecutionContext>,
) -> Option<f64> {
    match spec {
        SourceSpec::ScanVertices { rows, .. } | SourceSpec::ScanEdges { rows, .. } => {
            Some(rows.len() as f64)
        }
        SourceSpec::StandaloneValues { values, .. } => Some(values.len() as f64),
        SourceSpec::StorageScanVertices {
            limit,
            tag,
            predicate,
            partition_range,
            shard_slice,
            space_name,
            ..
        } => {
            // Partitioned copies enumerate only their slice, and pushed
            // predicates filter rows storage counts cannot see: both keep
            // the old limit-or-nothing heuristic instead of overstating.
            let full = if predicate.is_empty() && partition_range.is_none() && shard_slice.is_none()
            {
                exec_ctx.and_then(|ctx| storage_vertex_estimate(ctx, space_name, tag.as_deref()))
            } else {
                None
            };
            cap_scan_estimate(full, *limit)
        }
        SourceSpec::StorageScanEdges {
            limit,
            edge_type,
            predicate,
            shard_slice,
            space_name,
            ..
        } => {
            let full = if predicate.is_empty() && shard_slice.is_none() {
                exec_ctx
                    .and_then(|ctx| storage_edge_estimate(ctx, space_name, edge_type.as_deref()))
            } else {
                None
            };
            cap_scan_estimate(full, *limit)
        }
        SourceSpec::GetVertices { vertex_ids, .. } => {
            vertex_ids.as_ref().map(|ids| ids.len() as f64)
        }
        SourceSpec::Argument { .. } | SourceSpec::Start => Some(1.0),
        // The metadata count source emits exactly one row by construction.
        SourceSpec::MetadataCount { .. } => Some(1.0),
        // CTE working tables are populated at execution time.
        SourceSpec::CteScan { .. } => None,
        SourceSpec::GetEdges { .. }
        | SourceSpec::GetNeighbors { .. }
        | SourceSpec::IndexScan { .. }
        | SourceSpec::OrderedExistenceScan { .. }
        | SourceSpec::GetProp { .. } => None,
    }
}

/// Cap a full-table storage estimate by the scan limit. `None` storage
/// results keep the previous limit-or-nothing behavior unchanged.
fn cap_scan_estimate(full: Option<f64>, limit: Option<usize>) -> Option<f64> {
    match (full, limit) {
        (Some(n), Some(upper)) => Some(n.min(upper as f64)),
        (Some(n), None) => Some(n),
        (None, Some(upper)) => Some(upper as f64),
        (None, None) => None,
    }
}

/// Best-effort snapshot row estimate for an unfiltered whole-table vertex
/// scan. Uses the cheap hole-statistics counter, never a row walk; any
/// failure (no storage handle, unknown tag) returns `None` so callers keep
/// the old heuristic. Sizing only, never a correctness input.
fn storage_vertex_estimate(
    exec_ctx: &ExecutionContext,
    space: &str,
    tag: Option<&str>,
) -> Option<f64> {
    let storage = exec_ctx.storage.as_ref()?;
    let reader = storage.read();
    if let Some(tag) = tag {
        reader
            .count_vertices_by_tag(space, tag)
            .ok()
            .map(|n| n as f64)
    } else {
        let tags = reader.list_tags(space).ok()?;
        let mut total = 0f64;
        for info in &tags {
            total += reader.count_vertices_by_tag(space, &info.tag_name).ok()? as f64;
        }
        Some(total)
    }
}

/// Best-effort physical edge total for an unfiltered whole-type edge scan.
/// Uses the timestamp-blind physical counter, never a visibility walk; any
/// failure returns `None` so callers keep the old heuristic. Sizing only:
/// tables with uncommitted writes or tombstones may overstate the visible
/// rows, which is conservative for buffer and partition sizing.
fn storage_edge_estimate(
    exec_ctx: &ExecutionContext,
    space: &str,
    edge_type: Option<&str>,
) -> Option<f64> {
    let storage = exec_ctx.storage.as_ref()?;
    let reader = storage.read();
    if let Some(edge_type) = edge_type {
        reader
            .approximate_edge_count(space, edge_type)
            .ok()
            .map(|n| n as f64)
    } else {
        let types = reader.list_edge_types(space).ok()?;
        let mut total = 0f64;
        for info in &types {
            total += reader
                .approximate_edge_count(space, &info.edge_type_name)
                .ok()? as f64;
        }
        Some(total)
    }
}

pub(super) fn layout_with_added_names(
    input: &SlotLayout,
    names: impl IntoIterator<Item = String>,
) -> SlotLayout {
    let mut all_names = input.names();
    all_names.extend(names);
    SlotLayout::from_names(&all_names)
}

/// Rename the two appended expand slots to the hop's edge and destination
/// variables, preserving the input prefix (including any upstream bypass
/// columns) untouched.
fn rename_expand_output(base: SlotLayout, input: &SlotLayout, col_names: &[String]) -> SlotLayout {
    if col_names.len() < 3 {
        return base;
    }
    let edge_slot_id = base
        .resolve("_expand_edge")
        .unwrap_or(base.slots.len().saturating_sub(2));
    let dst_slot_id = base
        .resolve("_expand_dst")
        .unwrap_or(edge_slot_id.saturating_add(1));
    let mut slots = base.slots;
    let mut name_to_slot = base.name_to_slot;
    let src_slot_id = input.resolve(&col_names[0]).unwrap_or(0);
    name_to_slot.insert(col_names[0].clone(), src_slot_id);
    if let Some(slot) = slots.get_mut(edge_slot_id) {
        slot.name = col_names[1].clone();
    }
    name_to_slot.insert(col_names[1].clone(), edge_slot_id);
    if let Some(slot) = slots.get_mut(dst_slot_id) {
        slot.name = col_names[2].clone();
    }
    name_to_slot.insert(col_names[2].clone(), dst_slot_id);
    name_to_slot.insert("$$".to_string(), dst_slot_id);
    name_to_slot.insert("$^".to_string(), src_slot_id);
    name_to_slot.insert("target".into(), dst_slot_id);
    for extra_name in col_names.iter().skip(3) {
        if let Some(slot) = slots.get_mut(edge_slot_id) {
            if slot.alias.is_none() {
                slot.alias = Some(extra_name.clone());
            }
        }
        name_to_slot.insert(extra_name.clone(), edge_slot_id);
    }
    SlotLayout {
        slots,
        name_to_slot,
    }
}

/// Sorted flat bypass names (`{var}.{prop}`) for the hop's demanded edge and
/// destination properties. Sorting keeps the layout deterministic regardless
/// of the demand collection order; the executor assembles bypass columns in
/// this same order.
fn expand_bypass_names(
    col_names: &[String],
    edge_props: &Option<Vec<String>>,
    dst_props: &Option<Vec<String>>,
) -> Vec<String> {
    let Some(edge_var) = col_names.get(1) else {
        return Vec::new();
    };
    let Some(dst_var) = col_names.get(2) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    if let Some(props) = edge_props {
        let mut sorted = props.clone();
        sorted.sort();
        sorted.dedup();
        names.extend(sorted.iter().map(|prop| format!("{edge_var}.{prop}")));
    }
    if let Some(props) = dst_props {
        let mut sorted = props.clone();
        sorted.sort();
        sorted.dedup();
        names.extend(sorted.iter().map(|prop| format!("{dst_var}.{prop}")));
    }
    names
}

/// Append flat bypass slots after the three main expand slots so the columnar
/// evaluator's compound-slot reads (`b.name`) hit without entity extraction.
/// Names already present (e.g. an upstream bypass column carried in the input
/// prefix) are never overwritten.
fn append_expand_bypass(
    mut layout: SlotLayout,
    col_names: &[String],
    edge_props: &Option<Vec<String>>,
    dst_props: &Option<Vec<String>>,
) -> SlotLayout {
    for name in expand_bypass_names(col_names, edge_props, dst_props) {
        if layout.name_to_slot.contains_key(&name) {
            continue;
        }
        let id = layout.slots.len();
        layout.slots.push(SlotInfo {
            slot_id: id,
            name: name.clone(),
            alias: None,
            data_type: None,
            nullable: true,
            origin: None,
        });
        layout.name_to_slot.insert(name, id);
    }
    layout
}

pub(super) fn infer_output_layout(spec: &OperatorKindSpec, inputs: &[SlotLayout]) -> SlotLayout {
    let input = input_layout(inputs);
    match spec {
        OperatorKindSpec::Source(spec) => source_output_layout(spec),
        OperatorKindSpec::Unary(UnarySpec::Project {
            output_col_names,
            output_col_types,
            ..
        }) => {
            let typed: Vec<Option<linkrs_core::DataType>> =
                output_col_types.iter().cloned().map(Some).collect();
            if typed.len() == output_col_names.len() && !typed.is_empty() {
                SlotLayout::from_names_and_types(output_col_names, &typed)
            } else {
                SlotLayout::from_names(output_col_names)
            }
        }
        OperatorKindSpec::Unary(UnarySpec::Assign { assignments, .. }) => {
            layout_with_added_names(&input, assignments.iter().map(|(name, _)| name.clone()))
        }
        OperatorKindSpec::Unary(UnarySpec::AppendVertices {
            entity_var,
            prop_names,
            ..
        }) => {
            let added: Vec<String> = if prop_names.is_empty() {
                vec![entity_var.clone()]
            } else {
                prop_names
                    .iter()
                    .map(|prop| format!("{entity_var}.{prop}"))
                    .collect()
            };
            layout_with_added_names(&input, added)
        }
        OperatorKindSpec::Blocking(
            BlockingSpec::Aggregate {
                output_col_names, ..
            }
            | BlockingSpec::PartialAggregate {
                output_col_names, ..
            }
            | BlockingSpec::FinalAggregate {
                output_col_names, ..
            },
        ) => SlotLayout::from_names(output_col_names),
        OperatorKindSpec::Blocking(BlockingSpec::RollUpApply { rollup_expressions }) => {
            layout_with_added_names(
                &input,
                (0..rollup_expressions.len()).map(|index| format!("rollup_{index}")),
            )
        }
        OperatorKindSpec::Wco(wco) => SlotLayout::from_names(&wco.output_col_names),
        OperatorKindSpec::Join(JoinSpec::SemiJoin { .. }) => input,
        OperatorKindSpec::Join(_) => inputs
            .get(1)
            .map(|right| combine_layouts(&input, right))
            .unwrap_or(input),
        OperatorKindSpec::Apply(ApplySpec::Apply {
            kind:
                super::super::super::operators::spec::ApplyKind::Standard
                | super::super::super::operators::spec::ApplyKind::Single,
            ..
        }) => inputs
            .get(1)
            .map(|right| combine_layouts(&input, right))
            .unwrap_or(input),
        OperatorKindSpec::Apply(ApplySpec::RollUpApply { collect_column, .. }) => {
            layout_with_added_names(
                &input,
                [collect_column
                    .clone()
                    .unwrap_or_else(|| "rollup".to_string())],
            )
        }
        OperatorKindSpec::Apply(ApplySpec::PatternApply { .. })
        | OperatorKindSpec::Apply(ApplySpec::CorrelatedApply { .. })
        | OperatorKindSpec::Apply(ApplySpec::Apply { .. })
        | OperatorKindSpec::Set(_)
        | OperatorKindSpec::Exchange(_)
        | OperatorKindSpec::Ddl(_)
        | OperatorKindSpec::Txn(_)
        | OperatorKindSpec::Blocking(_) => input,
        OperatorKindSpec::Unary(UnarySpec::Unwind { unwind_column, .. }) => {
            layout_with_added_names(&input, [unwind_column.clone()])
        }
        OperatorKindSpec::Unary(_) => input,
        OperatorKindSpec::Sink(_) => {
            SlotLayout::from_names(&["operation".to_string(), "count".to_string()])
        }
        OperatorKindSpec::Graph(GraphSpec::ExpandAll {
            col_names,
            count_only: true,
            ..
        }) => {
            // A count-only expand emits a single per-chunk edge-count column.
            let _ = col_names;
            SlotLayout::from_names(&["_expand_count".to_string()])
        }
        OperatorKindSpec::Graph(GraphSpec::Expand { col_names, .. }) => {
            let base = layout_with_added_names(
                &input,
                ["_expand_edge".to_string(), "_expand_dst".to_string()],
            );
            rename_expand_output(base, &input, col_names)
        }
        OperatorKindSpec::Graph(GraphSpec::ExpandAll {
            col_names,
            edge_required_props,
            dst_required_props,
            ..
        }) => {
            let base = layout_with_added_names(
                &input,
                ["_expand_edge".to_string(), "_expand_dst".to_string()],
            );
            let renamed = rename_expand_output(base, &input, col_names);
            append_expand_bypass(renamed, col_names, edge_required_props, dst_required_props)
        }
        OperatorKindSpec::Graph(GraphSpec::Traverse { .. }) => layout_with_added_names(
            &input,
            [
                "_traverse_vertex".to_string(),
                "_traverse_edge_type".to_string(),
                "_traverse_direction".to_string(),
                "_traverse_depth".to_string(),
            ],
        ),
        OperatorKindSpec::RecursiveFragment(RecursiveFragmentSpec::ShortestPath { .. }) => {
            layout_with_added_names(&input, ["path".to_string()])
        }
        OperatorKindSpec::RecursiveFragment(RecursiveFragmentSpec::MultiShortestPath {
            ..
        }) => layout_with_added_names(&input, ["_multi_shortest_path".to_string()]),
        OperatorKindSpec::RecursiveFragment(RecursiveFragmentSpec::BFSShortest { .. }) => {
            layout_with_added_names(&input, ["_bfs_path".to_string()])
        }
        OperatorKindSpec::RecursiveFragment(RecursiveFragmentSpec::AllPaths { .. }) => {
            layout_with_added_names(&input, ["path".to_string()])
        }
        OperatorKindSpec::RecursiveFragment(RecursiveFragmentSpec::Fixpoint {
            col_names, ..
        }) => SlotLayout::from_names(col_names),
        OperatorKindSpec::Graph(GraphSpec::BiExpand { .. } | GraphSpec::BiTraverse { .. }) => input,
        OperatorKindSpec::Fulltext(FulltextSpec::FulltextManage { command, .. }) => layout_of(
            IndexKind::Fulltext,
            match command {
                FulltextManageCommand::Show { .. } => ManageShape::Show,
                FulltextManageCommand::Describe { .. } => ManageShape::Describe,
                FulltextManageCommand::Create { .. }
                | FulltextManageCommand::Drop { .. }
                | FulltextManageCommand::Alter { .. } => ManageShape::Status,
            },
        ),
        OperatorKindSpec::Vector(VectorSpec::VectorManage { command, .. }) => layout_of(
            IndexKind::Vector,
            match command {
                VectorManageCommand::Show { .. } => ManageShape::Show,
                VectorManageCommand::Describe { .. } => ManageShape::Describe,
                VectorManageCommand::Create { .. } | VectorManageCommand::Drop { .. } => {
                    ManageShape::Status
                }
            },
        ),
        OperatorKindSpec::Fulltext(
            FulltextSpec::FulltextSearch { .. }
            | FulltextSpec::FulltextLookup { .. }
            | FulltextSpec::MatchFulltext { .. },
        ) => SlotLayout::from_names(&["doc_id".to_string(), "score".to_string()]),
        OperatorKindSpec::Vector(
            VectorSpec::VectorSearch { .. }
            | VectorSpec::VectorLookup { .. }
            | VectorSpec::VectorMatch { .. },
        ) => SlotLayout::from_names(&["id".to_string(), "score".to_string()]),
    }
}

// ── Helper functions ──

pub(super) fn source_output_layout(spec: &SourceSpec) -> SlotLayout {
    match spec {
        SourceSpec::Start => SlotLayout::new(vec![]),
        SourceSpec::Argument { col_names } => SlotLayout::from_names(col_names),
        // Same single count column the count-only expand emits, so the
        // shared `COUNT` to `SUM` rewrite applies unchanged.
        SourceSpec::MetadataCount { .. } => SlotLayout::from_names(&["_expand_count".to_string()]),
        SourceSpec::ScanVertices { col_names, .. } => SlotLayout::from_names(col_names),
        SourceSpec::CteScan { col_names, .. } => SlotLayout::from_names(col_names),
        SourceSpec::StandaloneValues { col_names, .. } => SlotLayout::from_names(col_names),
        SourceSpec::StorageScanVertices {
            col_names,
            projected_properties,
            ..
        } => SlotLayout::from_names(&flat_scan_col_names(col_names, projected_properties)),
        SourceSpec::ScanEdges { col_names, .. } => SlotLayout::from_names(col_names),
        SourceSpec::StorageScanEdges {
            col_names,
            projected_properties,
            ..
        } => SlotLayout::from_names(&flat_scan_col_names(col_names, projected_properties)),
        SourceSpec::GetVertices {
            col_names,
            projected_properties,
            ..
        } => SlotLayout::from_names(&flat_scan_col_names(col_names, projected_properties)),
        SourceSpec::GetEdges {
            projected_properties,
            ..
        } => SlotLayout::from_names(&flat_scan_col_names(
            &["edge".to_string()],
            projected_properties,
        )),
        SourceSpec::GetNeighbors {
            projected_properties,
            ..
        } => SlotLayout::from_names(&flat_scan_col_names(
            &["vertex".to_string()],
            projected_properties,
        )),
        SourceSpec::IndexScan { output_layout, .. }
        | SourceSpec::OrderedExistenceScan { output_layout, .. } => (**output_layout).clone(),
        SourceSpec::GetProp { output_layout, .. } => (**output_layout).clone(),
    }
}

/// Append flat property columns (`{var}.{prop}`) after the entity column so
/// that scan sources expose a compound slot per projected property, letting
/// the columnar evaluator's `Property` branch hit without per-row extraction.
fn flat_scan_col_names(col_names: &[String], projected_properties: &[String]) -> Vec<String> {
    flat_scan_col_names_set(
        col_names,
        &crate::planning::plan::core::nodes::access::ProjectionSet::from_vec(
            projected_properties.to_vec(),
        ),
    )
}

/// Layout columns for a storage scan under an explicit [`ProjectionSet`].
///
/// [`ProjectionSet::All`] yields the binding columns only (the scan reads
/// everything at the storage level); [`ProjectionSet::Some`] additionally
/// exposes the flat `{var}.{prop}` columns.
fn flat_scan_col_names_set(
    col_names: &[String],
    projected: &crate::planning::plan::core::nodes::access::ProjectionSet,
) -> Vec<String> {
    use crate::planning::plan::core::nodes::access::ProjectionSet;
    let mut names = col_names.to_vec();
    if let ProjectionSet::Some(properties) = projected {
        if let Some(var) = col_names.first() {
            names.extend(properties.iter().map(|prop| format!("{var}.{prop}")));
        }
    }
    names
}

pub(super) fn source_explain_name(spec: &SourceSpec) -> &'static str {
    match spec {
        SourceSpec::Start => "Start",
        SourceSpec::Argument { .. } => "Argument",
        SourceSpec::ScanVertices { .. } => "ScanVertices",
        SourceSpec::CteScan { .. } => "CteScan",
        SourceSpec::StandaloneValues { .. } => "StandaloneValues",
        SourceSpec::StorageScanVertices { .. } => "StorageScanVertices",
        SourceSpec::ScanEdges { .. } => "ScanEdges",
        SourceSpec::StorageScanEdges { .. } => "StorageScanEdges",
        SourceSpec::GetVertices { .. } => "GetVertices",
        SourceSpec::GetEdges { .. } => "GetEdges",
        SourceSpec::GetNeighbors { .. } => "GetNeighbors",
        SourceSpec::IndexScan { .. } => "IndexScan",
        SourceSpec::OrderedExistenceScan { .. } => "OrderedExistenceScan",
        SourceSpec::GetProp { .. } => "GetProp",
        SourceSpec::MetadataCount { .. } => "MetadataCount",
    }
}

pub(super) fn unary_explain_name(spec: &UnarySpec) -> &'static str {
    match spec {
        UnarySpec::Filter { .. } => "Filter",
        UnarySpec::Project { .. } => "Project",
        UnarySpec::Limit { .. } => "Limit",
        UnarySpec::OrderedExistenceContract { .. } => "OrderedExistenceContract",
        UnarySpec::Assign { .. } => "Assign",
        UnarySpec::Unwind { .. } => "Unwind",
        UnarySpec::AppendVertices { .. } => "AppendVertices",
        UnarySpec::Sample { .. } => "Sample",
        UnarySpec::Flatten { .. } => "Flatten",
    }
}

pub(super) fn blocking_explain_name(spec: &BlockingSpec) -> &'static str {
    match spec {
        BlockingSpec::Sort { .. } => "Sort",
        BlockingSpec::Aggregate { .. } => "Aggregate",
        BlockingSpec::GroupBy { .. } => "GroupBy",
        BlockingSpec::WindowFunction { .. } => "WindowFunction",
        BlockingSpec::Window { .. } => "Window",
        BlockingSpec::TopN { .. } => "TopN",
        BlockingSpec::Distinct => "Distinct",
        BlockingSpec::LocalTopKDistinct { .. } => "LocalTopKDistinct",
        BlockingSpec::LocalTopKRows { .. } => "LocalTopKRows",
        BlockingSpec::Materialize => "Materialize",
        BlockingSpec::DataCollect => "DataCollect",
        BlockingSpec::RollUpApply { .. } => "RollUpApply",
        BlockingSpec::PartialAggregate { .. } => "PartialAggregate",
        BlockingSpec::FinalAggregate { .. } => "FinalAggregate",
    }
}

pub(super) fn join_explain_name(spec: &JoinSpec) -> &'static str {
    match spec {
        JoinSpec::InnerJoin { .. } => "InnerJoin",
        JoinSpec::LeftJoin { .. } => "LeftJoin",
        JoinSpec::RightJoin { .. } => "RightJoin",
        JoinSpec::FullOuterJoin { .. } => "FullOuterJoin",
        JoinSpec::CrossJoin => "CrossJoin",
        JoinSpec::SemiJoin { .. } => "SemiJoin",
        JoinSpec::HashJoin { .. } => "HashJoin",
        JoinSpec::HashLeftJoin { .. } => "HashLeftJoin",
        JoinSpec::NestedLoopJoin { .. } => "NestedLoopJoin",
    }
}

pub(super) fn wco_explain_name(
    _spec: &crate::executor::streaming::operators::spec::WcoSpec,
) -> &'static str {
    "WcoIntersect"
}

pub(super) fn graph_explain_name(spec: &GraphSpec) -> &'static str {
    match spec {
        GraphSpec::Expand { .. } => "Expand",
        GraphSpec::ExpandAll { .. } => "ExpandAll",
        GraphSpec::Traverse { .. } => "Traverse",
        GraphSpec::BiExpand { .. } => "BiExpand",
        GraphSpec::BiTraverse { .. } => "BiTraverse",
    }
}

pub(super) fn recursive_fragment_explain_name(spec: &RecursiveFragmentSpec) -> &'static str {
    match spec {
        RecursiveFragmentSpec::ShortestPath { .. } => "RecursiveShortestPath",
        RecursiveFragmentSpec::MultiShortestPath { .. } => "RecursiveMultiShortestPath",
        RecursiveFragmentSpec::BFSShortest { .. } => "RecursiveBFSShortest",
        RecursiveFragmentSpec::AllPaths { .. } => "RecursiveAllPaths",
        RecursiveFragmentSpec::Fixpoint { .. } => "RecursiveFixpoint",
    }
}

pub(super) fn sink_explain_name(spec: &SinkSpec) -> &'static str {
    match spec {
        SinkSpec::CopyFrom { .. } => "CopyFrom",
        SinkSpec::CopyTo { .. } => "CopyTo",
        SinkSpec::InsertVertices { .. } => "InsertVertices",
        SinkSpec::InsertEdges { .. } => "InsertEdges",
        SinkSpec::UpdateVertices { .. } => "UpdateVertices",
        SinkSpec::UpdateEdges { .. } => "UpdateEdges",
        SinkSpec::DeleteVertices { .. } => "DeleteVertices",
        SinkSpec::DeleteEdges { .. } => "DeleteEdges",
        SinkSpec::PipeDeleteVertices { .. } => "PipeDeleteVertices",
        SinkSpec::PipeDeleteEdges { .. } => "PipeDeleteEdges",
    }
}

pub(super) fn set_explain_name(spec: &SetSpec) -> &'static str {
    match spec {
        SetSpec::Union => "Union",
        SetSpec::UnionAll => "UnionAll",
        SetSpec::Intersect => "Intersect",
        SetSpec::Except => "Except",
        SetSpec::Minus => "Minus",
    }
}

pub(super) fn apply_explain_name(spec: &ApplySpec) -> &'static str {
    match spec {
        ApplySpec::Apply { .. } => "Apply",
        ApplySpec::PatternApply { .. } => "PatternApply",
        ApplySpec::CorrelatedApply { .. } => "CorrelatedApply",
        ApplySpec::RollUpApply { .. } => "RollUpApply",
    }
}

pub(super) fn ddl_explain_name(spec: &DdlSpec) -> &'static str {
    match spec {
        DdlSpec::SpaceManage { .. } => "SpaceManage",
        DdlSpec::TagManage { .. } => "TagManage",
        DdlSpec::EdgeManage { .. } => "EdgeManage",
        DdlSpec::IndexManage { .. } => "IndexManage",
        DdlSpec::DeleteIndex { .. } => "DeleteIndex",
        DdlSpec::UserManage { .. } => "UserManage",
        DdlSpec::ShowStats { .. } => "ShowStats",
        DdlSpec::ShowConfigs { .. } => "ShowConfigs",
        DdlSpec::ShowQueries { .. } => "ShowQueries",
        DdlSpec::ShowSessions { .. } => "ShowSessions",
        DdlSpec::ShowFunctions { .. } => "ShowFunctions",
        DdlSpec::ShowGraphs { .. } => "ShowGraphs",
        DdlSpec::ShowMacros { .. } => "ShowMacros",
        DdlSpec::ShowAttachedDatabases { .. } => "ShowAttachedDatabases",
        DdlSpec::ShowExtensions { .. } => "ShowExtensions",
        DdlSpec::LoadFrom { .. } => "LoadFrom",
        DdlSpec::InQueryCall { .. } => "InQueryCall",
        DdlSpec::Analyze { .. } => "Analyze",
        DdlSpec::SequenceManage { .. } => "SequenceManage",
        DdlSpec::MacroManage { .. } => "MacroManage",
        DdlSpec::TypeManage { .. } => "TypeManage",
    }
}

pub(super) fn fulltext_explain_name(spec: &FulltextSpec) -> &'static str {
    match spec {
        FulltextSpec::FulltextManage { .. } => "FulltextManage",
        FulltextSpec::FulltextSearch { .. } => "FulltextSearch",
        FulltextSpec::FulltextLookup { .. } => "FulltextLookup",
        FulltextSpec::MatchFulltext { .. } => "MatchFulltext",
    }
}

pub(super) fn vector_explain_name(spec: &VectorSpec) -> &'static str {
    match spec {
        VectorSpec::VectorManage { .. } => "VectorManage",
        VectorSpec::VectorSearch { .. } => "VectorSearch",
        VectorSpec::VectorLookup { .. } => "VectorLookup",
        VectorSpec::VectorMatch { .. } => "VectorMatch",
    }
}

pub(super) fn txn_explain_name(spec: &TxnSpec) -> &'static str {
    match spec {
        TxnSpec::BeginTransaction => "BeginTransaction",
        TxnSpec::Commit => "Commit",
        TxnSpec::Rollback => "Rollback",
        TxnSpec::RollbackToSavepoint { .. } => "RollbackToSavepoint",
        TxnSpec::Savepoint { .. } => "Savepoint",
        TxnSpec::ReleaseSavepoint { .. } => "ReleaseSavepoint",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::streaming::operators::spec::GraphSpec;
    use linkrs_core::EdgeDirection;

    #[test]
    fn source_output_layout_argument_uses_outer_col_names() {
        let spec = SourceSpec::Argument {
            col_names: vec!["t".to_string(), "t.name".to_string()],
        };
        let layout = source_output_layout(&spec);
        assert_eq!(layout.len(), 2, "argument layout mirrors outer slot count");
        assert_eq!(
            layout.slot_id("t"),
            Some(0),
            "first outer column lands in slot 0"
        );
        assert_eq!(
            layout.slot_id("t.name"),
            Some(1),
            "second outer column lands in slot 1"
        );
        assert_eq!(
            layout.slot_id("unknown"),
            None,
            "unrelated name must not resolve"
        );
    }

    fn expand_all_spec(
        col_names: &[&str],
        edge_props: Option<Vec<String>>,
        dst_props: Option<Vec<String>>,
    ) -> OperatorKindSpec {
        OperatorKindSpec::Graph(GraphSpec::ExpandAll {
            edge_types: vec!["Link".to_string()],
            direction: EdgeDirection::Out,
            filter_expr: None,
            col_names: col_names.iter().map(|s| s.to_string()).collect(),
            src_vids: Vec::new(),
            step_limit: 1,
            step_limits: None,
            count_only: false,
            emit_raw_ids: false,
            lightweight_source: false,
            path_semantic: None,
            dst_tag: "Node".to_string(),
            src_tag: String::new(),
            edge_required_props: edge_props,
            dst_required_props: dst_props,
            packed_key_name: None,
            packed_identity_type: None,
            closed_loop: true,
            skip_rows: true,
            include_empty_paths: false,
        })
    }

    #[test]
    fn expand_layout_appends_sorted_bypass_after_main_slots() {
        let input = SlotLayout::from_names(&["a".to_string()]);
        let spec = expand_all_spec(
            &["a", "r", "b"],
            Some(vec!["weight".to_string()]),
            Some(vec!["name".to_string(), "age".to_string()]),
        );
        let layout = infer_output_layout(&spec, &[input]);
        assert_eq!(
            layout.names(),
            vec!["a", "r", "b", "r.weight", "b.age", "b.name"],
            "edge bypass precedes destination bypass, each sorted"
        );
        assert_eq!(layout.slot_id("r"), Some(1));
        assert_eq!(layout.slot_id("b"), Some(2));
        assert_eq!(layout.slot_id("r.weight"), Some(3));
    }

    #[test]
    fn expand_layout_skips_conflicting_bypass_names() {
        let input = SlotLayout::from_names(&["a".to_string(), "b.name".to_string()]);
        let spec = expand_all_spec(&["a", "r", "b"], None, Some(vec!["name".to_string()]));
        let layout = infer_output_layout(&spec, &[input]);
        assert_eq!(
            layout.names(),
            vec!["a", "b.name", "r", "b"],
            "an upstream bypass column is never overwritten"
        );
    }

    #[test]
    fn expand_layout_without_demands_keeps_three_main_slots() {
        let input = SlotLayout::from_names(&["a".to_string()]);
        let spec = expand_all_spec(&["a", "r", "b"], Some(vec![]), Some(vec![]));
        let layout = infer_output_layout(&spec, &[input]);
        assert_eq!(layout.names(), vec!["a", "r", "b"]);
    }

    fn storage_scan_vertices_spec(limit: Option<usize>) -> SourceSpec {
        SourceSpec::StorageScanVertices {
            space_name: "space".to_string(),
            limit,
            col_names: vec!["v".to_string()],
            projected_properties: Vec::new(),
            identity_only: true,
            skip_rows: false,
            handle_only: false,
            predicate: Vec::new(),
            tag: Some("person".to_string()),
            partition_range: None,
            shard_slice: None,
        }
    }

    #[test]
    fn storage_scan_estimate_without_storage_keeps_limit_heuristic() {
        // No execution context (hand-built plans, tests without storage):
        // the previous limit-or-nothing behavior is unchanged.
        assert_eq!(
            estimate_source_cardinality(&storage_scan_vertices_spec(Some(10)), None),
            Some(10.0)
        );
        assert_eq!(
            estimate_source_cardinality(&storage_scan_vertices_spec(None), None),
            None
        );
    }

    #[test]
    fn global_aggregate_estimates_single_row() {
        use crate::executor::base::ExecutionContext;
        use crate::executor::streaming::plan::arena_builder::PhysicalPlanBuilder;
        use crate::executor::streaming::plan::context::PhysicalPlanBuildContext;
        use crate::planning::plan::core::nodes::base::plan_node_enum::PlanNodeEnum;
        use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
        use crate::planning::plan::core::nodes::ScanVerticesNode;
        use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
        use linkrs_core::types::operators::AggregateFunction;

        let mut scan = ScanVerticesNode::new(1, "space");
        scan.set_tag("person");
        scan.set_col_names(vec!["v".to_string()]);
        let mut agg = AggregateNode::new(
            PlanNodeEnum::ScanVertices(scan),
            vec![],
            vec![AggregateFunction::Count],
        )
        .expect("aggregate plan should build");
        agg.set_col_names(vec!["count(*)".to_string()]);
        let node = PlanNodeEnum::Aggregate(agg);

        let mut ctx = PhysicalPlanBuildContext::new();
        let exec_ctx = ExecutionContext::new(Arc::new(ExpressionAnalysisContext::new()));
        let plan = PhysicalPlanBuilder::build(&node, &mut ctx, &exec_ctx).expect("build");
        let aggregate = plan
            .operators
            .iter()
            .find(|op| {
                matches!(
                    op.spec,
                    OperatorKindSpec::Blocking(BlockingSpec::Aggregate { .. })
                )
            })
            .expect("global aggregate operator");
        // A global aggregation emits exactly one row (the single group
        // row, or the default row on empty input), never input * 0.1.
        assert_eq!(aggregate.estimated_cardinality, Some(1.0));
    }

    #[test]
    fn spillable_properties_carry_working_set() {
        use super::super::super::properties::MemoryPolicy;

        let sort = OperatorKindSpec::Blocking(BlockingSpec::Sort {
            sort_expressions: vec![linkrs_core::types::expr::Expression::variable("k")],
            sort_directions: vec![crate::executor::streaming::executor::SortDirection::Ascending],
        });
        let props = derive_physical_properties(&sort, 8192);
        assert!(
            matches!(props.memory_policy, MemoryPolicy::Spillable { threshold } if threshold == 8192)
        );

        let aggregate = OperatorKindSpec::Blocking(BlockingSpec::Aggregate {
            group_by_expressions: vec![linkrs_core::types::expr::Expression::variable("k")],
            aggregate_functions: Vec::new(),
            aggregate_filters: Vec::new(),
            output_col_names: Vec::new(),
        });
        assert!(matches!(
            derive_physical_properties(&aggregate, 8192).memory_policy,
            MemoryPolicy::Spillable { .. }
        ));
    }
}
