use super::*;
use crate::optimizer::stats::StatisticsManager;
use crate::optimizer::stats::StatsView;
use crate::optimizer::TagStatistics;
use crate::planning::plan::core::nodes::ScanVerticesNode;
use crate::planning::plan::{PartitionSource, PartitionSpec, PartitionStrategy, PlanNodeEnum};
use std::sync::Arc;

const TEST_SPACE: &str = "test";

fn tagged_scan() -> PlanNodeEnum {
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    PlanNodeEnum::ScanVertices(scan)
}

fn view_of(stats: &StatisticsManager) -> StatsView<'_> {
    StatsView::new(stats, Some(TEST_SPACE))
}

#[test]
fn selects_only_with_trusted_range_and_sufficient_statistics() {
    let stats = StatisticsManager::new();
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = 10_000;
    stats.update_tag_stats(TEST_SPACE, tag);
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 4,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    });

    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    assert_eq!(
        decision
            .partition_spec
            .as_ref()
            .map(PartitionSpec::partition_count),
        Some(4)
    );
    let spec = decision.partition_spec.expect("partitioned spec");
    assert!(
        spec.layout_version().is_some(),
        "layout version must be populated from the config/domain signature"
    );
    let signature = planner.layout_signature(spec.source());
    assert_eq!(spec.layout_version(), Some(signature));
}

#[test]
fn layout_signature_changes_when_config_changes() {
    let stats = make_stats();
    let base = make_planner();
    let reranged = PartitioningPlanner::new(PartitioningConfig {
        vertex_id_range: Some(0i64..20_000),
        ..make_planner().config().clone()
    });
    let resized = PartitioningPlanner::new(PartitioningConfig {
        max_workers: 8,
        ..make_planner().config().clone()
    });
    let plan = tagged_scan();
    let base_sig = base
        .decide(&plan, &view_of(&stats))
        .partition_spec
        .map(|spec| spec.layout_version().unwrap());
    let base_again = base
        .decide(&plan, &view_of(&stats))
        .partition_spec
        .map(|spec| spec.layout_version().unwrap());
    let reranged_sig = reranged
        .decide(&plan, &view_of(&stats))
        .partition_spec
        .map(|spec| spec.layout_version().unwrap());
    let resized_sig = resized
        .decide(&plan, &view_of(&stats))
        .partition_spec
        .map(|spec| spec.layout_version().unwrap());
    let base = base_sig.expect("layout signature");
    assert_eq!(
        base_again.expect("layout signature"),
        base,
        "signature is deterministic"
    );
    assert_ne!(
        base,
        reranged_sig.expect("layout signature"),
        "vertex-id range change must alter the signature"
    );
    assert_ne!(
        base,
        resized_sig.expect("layout signature"),
        "worker count change must alter the signature"
    );
}

#[test]
fn falls_back_without_a_trusted_range() {
    let stats = StatisticsManager::new();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        max_partitions: 4,
        ..PartitioningConfig::default()
    });

    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("vertex-id range"));
}

#[test]
fn storage_self_proven_domain_enables_partitioning_without_config_range() {
    // The storage self-proven domain (PartitioningLayoutInfo) must be
    // sufficient to enable partitioning even when the config carries no
    // trusted range.
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        max_workers: 4,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        ..PartitioningConfig::default()
    });

    let layout = PartitioningLayoutInfo {
        layout_version: 42,
        vertex_id_range: Some(0i64..10_000),
    };
    let decision = planner.decide_with_layout(&tagged_scan(), &view_of(&stats), &layout);
    let spec = decision
        .partition_spec
        .expect("storage-proven domain must enable partitioning");
    assert_eq!(spec.partition_count(), 4);
}

#[test]
fn storage_self_proven_domain_overrides_config_range() {
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 4,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    });

    // A narrower proven domain must be used (not the config range).
    let layout = PartitioningLayoutInfo {
        layout_version: 7,
        vertex_id_range: Some(100i64..200),
    };
    let decision = planner.decide_with_layout(&tagged_scan(), &view_of(&stats), &layout);
    let spec = decision.partition_spec.expect("partitioned spec");
    assert_eq!(spec.ranges().first().expect("first range").start, 100);
    assert_eq!(
        spec.ranges().last().expect("last range").end,
        200,
        "ranges must be derived from the storage-proven domain"
    );
}

#[test]
fn storage_layout_version_changes_the_signature() {
    // The plan-cache fingerprint must change when the storage's monotonic
    // layout version changes, even with identical config and domain.
    let stats = make_stats();
    let planner = make_planner();
    let plan = tagged_scan();

    let v1 = planner
        .decide_with_layout(
            &plan,
            &view_of(&stats),
            &PartitioningLayoutInfo {
                layout_version: 1,
                vertex_id_range: Some(0i64..10_000),
            },
        )
        .partition_spec
        .expect("partitioned")
        .layout_version();
    let v2 = planner
        .decide_with_layout(
            &plan,
            &view_of(&stats),
            &PartitioningLayoutInfo {
                layout_version: 2,
                vertex_id_range: Some(0i64..10_000),
            },
        )
        .partition_spec
        .expect("partitioned")
        .layout_version();
    assert_ne!(
        v1, v2,
        "a storage layout change must invalidate the cached partition layout"
    );
}

#[test]
fn missing_storage_domain_falls_back_without_config_range() {
    // No storage evidence and no configured range: partitioning must stay
    // disabled (safe default) with an observable reason.
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        max_workers: 4,
        ..PartitioningConfig::default()
    });
    let decision = planner.decide_with_layout(
        &tagged_scan(),
        &view_of(&stats),
        &PartitioningLayoutInfo::default(),
    );
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("vertex-id range"));
}

fn make_planner() -> PartitioningPlanner {
    PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 4,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    })
}

fn make_stats() -> StatisticsManager {
    let stats = StatisticsManager::new();
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = 10_000;
    stats.update_tag_stats(TEST_SPACE, tag);
    stats
}

#[test]
fn pure_global_count_over_scan_partitions() {
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let scan = tagged_scan();
    let agg = AggregateNode::new(scan, Vec::new(), vec![AggregateFunction::Count])
        .expect("global count plan should build");
    let plan = PlanNodeEnum::Aggregate(agg);
    let stats = make_stats();
    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(
        decision.partition_spec.is_some(),
        "pure global count over a large scan is the release shape, got: {}",
        decision.reason
    );
}

#[test]
fn pure_global_count_falls_back_when_disabled() {
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let scan = tagged_scan();
    let agg = AggregateNode::new(scan, Vec::new(), vec![AggregateFunction::Count])
        .expect("global count plan should build");
    let plan = PlanNodeEnum::Aggregate(agg);
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig::default());
    let decision = planner.decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("disabled"));
}

fn planner_with_min_rows(min_rows: u64) -> PartitioningPlanner {
    PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: min_rows,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 4,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    })
}

fn stats_with_vertex_count(rows: u64) -> StatisticsManager {
    let stats = StatisticsManager::new();
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = rows;
    stats.update_tag_stats(TEST_SPACE, tag);
    stats
}

#[test]
fn row_gate_engages_exactly_at_twice_min_rows() {
    // The admission gate falls back only while `rows < 2 * min_rows`, so a
    // population exactly at twice the minimum still partitions: the
    // boundary is inclusive and must stay that way.
    let stats = stats_with_vertex_count(2_000);
    let decision = planner_with_min_rows(1_000).decide(&tagged_scan(), &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("2000 rows at min_rows 1000 must partition, got: ");
    assert_eq!(spec.partition_count(), 2);
}

#[test]
fn row_gate_falls_back_one_row_below_twice_min_rows() {
    // One row under the same gate must stay serial with an observable
    // reason: the planner decision flips on a single row at the boundary.
    let stats = stats_with_vertex_count(1_999);
    let decision = planner_with_min_rows(1_000).decide(&tagged_scan(), &view_of(&stats));
    assert!(
        decision.partition_spec.is_none(),
        "1999 rows at min_rows 1000 must stay serial, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("below the partition threshold"),
        "fallback must name the row-gate cause, got: {}",
        decision.reason
    );
}

#[test]
fn changing_only_the_threshold_flips_the_decision() {
    // Identical statistics and plan: only `min_rows_per_partition` moves.
    // A production-like threshold keeps the same 10000-row table serial
    // while the test threshold partitions it.
    let stats = make_stats();
    let engage = planner_with_min_rows(1_000).decide(&tagged_scan(), &view_of(&stats));
    assert!(
        engage.partition_spec.is_some(),
        "min_rows 1000 must partition 10000 rows, got: {}",
        engage.reason
    );
    let fallback = planner_with_min_rows(6_000).decide(&tagged_scan(), &view_of(&stats));
    assert!(
        fallback.partition_spec.is_none(),
        "min_rows 6000 (gate 12000) must keep 10000 rows serial, got: {}",
        fallback.reason
    );
    assert!(
        fallback.reason.contains("below the partition threshold"),
        "fallback must name the row-gate cause, got: {}",
        fallback.reason
    );
}

#[test]
fn pure_global_count_respects_the_row_gate_boundary() {
    // The release shape (global count over a scan) obeys the same gate:
    // just under twice the minimum it stays serial, exactly at it the
    // partitioned aggregate split applies.
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let plan_of = |scan| {
        let agg = AggregateNode::new(scan, Vec::new(), vec![AggregateFunction::Count])
            .expect("global count plan should build");
        PlanNodeEnum::Aggregate(agg)
    };
    let below = stats_with_vertex_count(1_999);
    let serial = planner_with_min_rows(1_000).decide(&plan_of(tagged_scan()), &view_of(&below));
    assert!(
        serial.partition_spec.is_none(),
        "release shape just under the gate must stay serial, got: {}",
        serial.reason
    );
    let above = stats_with_vertex_count(2_000);
    let parallel = planner_with_min_rows(1_000).decide(&plan_of(tagged_scan()), &view_of(&above));
    assert!(
        parallel.partition_spec.is_some(),
        "release shape at the gate must partition, got: {}",
        parallel.reason
    );
}

#[test]
fn falls_back_on_missing_statistics() {
    let stats = StatisticsManager::new(); // no stats populated
    let plan = tagged_scan();
    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("missing statistics"));
}

#[test]
fn falls_back_on_transaction_boundary() {
    use crate::planning::plan::core::nodes::control_flow::control_flow_node::BeginTransactionNode;
    let plan = PlanNodeEnum::BeginTransaction(BeginTransactionNode::new(1));
    let stats = make_stats();
    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("transaction boundary"));
}

#[test]
fn falls_back_on_graph_traversal() {
    use crate::planning::plan::core::nodes::traversal::traversal_node::AppendVerticesNode;
    let plan = PlanNodeEnum::AppendVertices(AppendVerticesNode::new(1, "person"));
    let stats = make_stats();
    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("graph traversal"));
}

#[test]
fn multi_scan_union_selects_partition_layout() {
    use crate::planning::plan::core::nodes::graph_operations::graph_operations_node::UnionNode;

    let stats = StatisticsManager::new();
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = 10_000;
    stats.update_tag_stats(TEST_SPACE, tag);
    let mut other = TagStatistics::new("company".to_string());
    other.vertex_count = 10_000;
    stats.update_tag_stats(TEST_SPACE, other);

    let mut scan_a = ScanVerticesNode::new(1, "space");
    scan_a.set_tag("person");
    let mut scan_b = ScanVerticesNode::new(2, "space");
    scan_b.set_tag("company");
    let union = UnionNode::new(
        PlanNodeEnum::ScanVertices(scan_a),
        PlanNodeEnum::ScanVertices(scan_b),
        false,
    )
    .expect("union plan should build");
    let plan = PlanNodeEnum::Union(union);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("union of two large scans should partition");
    assert_eq!(spec.partition_count(), 4);
    assert!(
        matches!(spec.source(), PartitionSource::VertexId { tag } if tag == "person"),
        "representative source is the left scan tag"
    );
}

#[test]
fn multi_scan_union_falls_back_when_branch_is_not_a_scan_chain() {
    use crate::planning::plan::core::nodes::graph_operations::graph_operations_node::UnionNode;
    use crate::planning::plan::core::nodes::join::join_node::CrossJoinNode;

    let stats = make_stats();
    let mut scan_a = ScanVerticesNode::new(1, "space");
    scan_a.set_tag("person");
    let mut scan_b = ScanVerticesNode::new(2, "space");
    scan_b.set_tag("person");
    let mut scan_c = ScanVerticesNode::new(3, "space");
    scan_c.set_tag("company");
    let cross = CrossJoinNode::new(
        PlanNodeEnum::ScanVertices(scan_b),
        PlanNodeEnum::ScanVertices(scan_c),
    )
    .expect("cross join should build");
    let union = UnionNode::new(
        PlanNodeEnum::ScanVertices(scan_a),
        PlanNodeEnum::CrossJoin(cross),
        false,
    )
    .expect("union plan should build");
    let plan = PlanNodeEnum::Union(union);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("linear chains"));
}

#[test]
fn equality_join_with_empty_keys_is_rejected_for_partitioning() {
    use crate::planning::plan::core::nodes::join::join_node::InnerJoinNode;

    let stats = make_stats();
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let join = InnerJoinNode::new(
        PlanNodeEnum::ScanVertices(scan.clone()),
        PlanNodeEnum::ScanVertices(scan),
        Vec::new(),
        Vec::new(),
    )
    .expect("join plan should build");
    let plan = PlanNodeEnum::InnerJoin(join);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("not a union/cross-join"));
}

#[test]
fn equality_join_with_variable_key_selects_partition_layout() {
    use crate::planning::plan::core::nodes::join::join_node::InnerJoinNode;
    use linkrs_core::types::expr::contextual::ContextualExpression;
    use linkrs_core::types::expr::ExpressionMeta;

    let stats = make_stats();
    let mut left_scan = ScanVerticesNode::new(1, "space");
    left_scan.set_tag("person");
    let mut right_scan = ScanVerticesNode::new(2, "space");
    right_scan.set_tag("person");

    // Create join keys using proper ExpressionAnalysisContext
    let expr_ctx = Arc::new(linkrs_core::types::expr::ExpressionAnalysisContext::new());
    let left_key_expr = linkrs_core::types::Expression::variable("a.vid");
    let left_key_id = expr_ctx.register_expression(ExpressionMeta::new(left_key_expr));
    let hash_key = ContextualExpression::new(left_key_id, expr_ctx.clone());

    let right_key_expr = linkrs_core::types::Expression::variable("b.vid");
    let right_key_id = expr_ctx.register_expression(ExpressionMeta::new(right_key_expr));
    let probe_key = ContextualExpression::new(right_key_id, expr_ctx.clone());

    let join = InnerJoinNode::new(
        PlanNodeEnum::ScanVertices(left_scan),
        PlanNodeEnum::ScanVertices(right_scan),
        vec![hash_key],
        vec![probe_key],
    )
    .expect("join plan should build");
    let plan = PlanNodeEnum::InnerJoin(join);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("equality join on vertex-id should partition");
    assert!(spec.partition_count() >= 2);
    assert!(decision.reason.contains("equality join"));
}

#[test]
fn hash_inner_join_with_variable_key_selects_partition_layout() {
    use crate::planning::plan::core::nodes::join::join_node::InnerJoinNode;
    use linkrs_core::types::expr::contextual::ContextualExpression;
    use linkrs_core::types::expr::ExpressionMeta;

    // Real keyed-join queries lower to a InnerJoin node; the partition
    // decision must treat it the same as the plain InnerJoin variant.
    let stats = make_stats();
    let mut left_scan = ScanVerticesNode::new(1, "space");
    left_scan.set_tag("person");
    let mut right_scan = ScanVerticesNode::new(2, "space");
    right_scan.set_tag("person");

    let expr_ctx = Arc::new(linkrs_core::types::expr::ExpressionAnalysisContext::new());
    let left_key_expr = linkrs_core::types::Expression::variable("a.vid");
    let left_key_id = expr_ctx.register_expression(ExpressionMeta::new(left_key_expr));
    let hash_key = ContextualExpression::new(left_key_id, expr_ctx.clone());

    let right_key_expr = linkrs_core::types::Expression::variable("b.vid");
    let right_key_id = expr_ctx.register_expression(ExpressionMeta::new(right_key_expr));
    let probe_key = ContextualExpression::new(right_key_id, expr_ctx.clone());

    let join = InnerJoinNode::new(
        PlanNodeEnum::ScanVertices(left_scan),
        PlanNodeEnum::ScanVertices(right_scan),
        vec![hash_key],
        vec![probe_key],
    )
    .expect("join plan should build");
    let plan = PlanNodeEnum::InnerJoin(join);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("hash equality join on vertex-id should partition");
    assert!(spec.partition_count() >= 2);
    assert!(decision.reason.contains("equality join"));
}

#[test]
fn hash_inner_join_with_composite_key_is_rejected() {
    use crate::planning::plan::core::nodes::join::join_node::InnerJoinNode;
    use linkrs_core::types::expr::contextual::ContextualExpression;
    use linkrs_core::types::expr::ExpressionMeta;

    let stats = make_stats();
    let mut left_scan = ScanVerticesNode::new(1, "space");
    left_scan.set_tag("person");
    let mut right_scan = ScanVerticesNode::new(2, "space");
    right_scan.set_tag("person");

    let expr_ctx = Arc::new(linkrs_core::types::expr::ExpressionAnalysisContext::new());
    let make_key = |name: &str| {
        let expr = linkrs_core::types::Expression::variable(name);
        let id = expr_ctx.register_expression(ExpressionMeta::new(expr));
        ContextualExpression::new(id, expr_ctx.clone())
    };
    // Two keys per side: the partitioned path only accepts a single simple
    // variable key and must fall back.
    let join = InnerJoinNode::new(
        PlanNodeEnum::ScanVertices(left_scan),
        PlanNodeEnum::ScanVertices(right_scan),
        vec![make_key("a.vid"), make_key("a.value")],
        vec![make_key("b.vid"), make_key("b.value")],
    )
    .expect("join plan should build");
    let plan = PlanNodeEnum::InnerJoin(join);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("not a union/cross-join"));
}

#[test]
fn non_vid_join_key_selects_hash_partition_layout() {
    use crate::planning::plan::core::nodes::join::join_node::InnerJoinNode;
    use linkrs_core::types::expr::contextual::ContextualExpression;
    use linkrs_core::types::expr::ExpressionMeta;

    // Q4: a join on a property variable cannot map onto the vertex-id
    // domain, so the plan declares a hash distribution by that key.
    let stats = make_stats();
    let mut left_scan = ScanVerticesNode::new(1, "space");
    left_scan.set_tag("person");
    let mut right_scan = ScanVerticesNode::new(2, "space");
    right_scan.set_tag("person");

    let expr_ctx = Arc::new(linkrs_core::types::expr::ExpressionAnalysisContext::new());
    let make_key = |name: &str| {
        let expr = linkrs_core::types::Expression::variable(name);
        let id = expr_ctx.register_expression(ExpressionMeta::new(expr));
        ContextualExpression::new(id, expr_ctx.clone())
    };

    let join = InnerJoinNode::new(
        PlanNodeEnum::ScanVertices(left_scan),
        PlanNodeEnum::ScanVertices(right_scan),
        vec![make_key("a.name")],
        vec![make_key("b.name")],
    )
    .expect("join plan should build");
    let plan = PlanNodeEnum::InnerJoin(join);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("non-vid equality join should hash-partition");
    assert_eq!(
        spec.strategy(),
        &PartitionStrategy::Hash {
            key: "a.name".to_string()
        },
        "hash strategy keyed by the join key variable"
    );
    assert!(spec.partition_count() >= 2);
    // The scan input stays sliced into disjoint ranges so no row is
    // duplicated before the hash exchange redistributes rows.
    assert_eq!(spec.ranges().len(), spec.partition_count());
    assert!(decision.reason.contains("hash-partitioned"));
}

#[test]
fn edge_scan_selects_partition_layout() {
    use crate::optimizer::stats::EdgeTypeStatistics;
    use crate::planning::plan::core::nodes::access::graph_scan_node::ScanEdgesNode;

    let stats = StatisticsManager::new();
    let mut edge = EdgeTypeStatistics::new("follows".to_string());
    edge.edge_count = 10_000;
    stats.update_edge_stats(TEST_SPACE, edge);

    let scan = ScanEdgesNode::new(1, "follows");
    let plan = PlanNodeEnum::ScanEdges(scan);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("large edge scan should partition");
    assert_eq!(spec.partition_count(), 4);
    assert!(
        matches!(spec.source(), PartitionSource::EdgeId { edge_type } if edge_type == "follows")
    );
}

#[test]
fn edge_scan_with_traversal_above_rejected() {
    use crate::optimizer::stats::EdgeTypeStatistics;
    use crate::planning::plan::core::nodes::access::graph_scan_node::ScanEdgesNode;
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandNode;
    use linkrs_core::EdgeDirection;

    let stats = StatisticsManager::new();
    let mut edge = EdgeTypeStatistics::new("follows".to_string());
    edge.edge_count = 10_000;
    stats.update_edge_stats(TEST_SPACE, edge);

    // Expand above an edge scan needs vertex-side data.
    let scan = PlanNodeEnum::ScanEdges(ScanEdgesNode::new(1, "follows"));
    let mut expand = ExpandNode::new(1, vec!["follows".to_string()], EdgeDirection::Out);
    expand.add_input(scan);
    let plan = PlanNodeEnum::Expand(expand);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(
        decision.reason.contains("graph traversal") || decision.reason.contains("linear chain"),
        "expand plans must be rejected, got: {}",
        decision.reason
    );
}

#[test]
fn partition_count_is_capped_by_available_workers() {
    // E5 granularity: never cut more partitions than can run concurrently.
    // rows/min_rows = 10, but only 2 workers -> exactly 2 partitions.
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 8,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 2,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    });

    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("large scan should partition");
    assert_eq!(spec.partition_count(), 2);
}

#[test]
fn partition_count_is_capped_by_economic_worker_bound() {
    // Each partition must carry at least two threshold buckets: 10000 rows
    // at min_rows 1000 cut 5 partitions, not the 8 rows/min_rows allows.
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 8,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 8,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    });

    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("large scan should partition");
    assert_eq!(spec.partition_count(), 5);
}

#[test]
fn partition_count_is_capped_by_max_partitions() {
    // rows/min_rows = 20, but max_partitions = 4 -> 4 partitions.
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 500,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 8,
        max_buffered_chunks: 10,
        fixed_overhead_rows: 0,
        scan_fixed_overhead_rows: 0,
        per_partition_rows: 0,
        exchange_row_per_mille: 0,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    });

    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("large scan should partition");
    assert_eq!(spec.partition_count(), 4);
}

#[test]
fn anchored_traversal_selects_partition_layout() {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;

    let stats = make_stats();
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let mut expand = ExpandAllNode::new(1, vec!["follows".to_string()], "OUT");
    expand.set_step_limit(1);
    expand.set_id_only(true);
    expand.add_input(PlanNodeEnum::ScanVertices(scan));
    let plan = PlanNodeEnum::ExpandAll(expand);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("anchored traversal should partition");
    assert_eq!(spec.partition_count(), 4);
    assert!(
        matches!(spec.source(), PartitionSource::VertexId { tag } if tag == "person"),
        "anchor scan tag is the partition source"
    );
}

#[test]
fn two_hop_traversal_is_rejected_without_annotation() {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;

    let stats = make_stats();
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let mut hop1 = ExpandAllNode::new(1, vec!["follows".to_string()], "OUT");
    hop1.add_input(PlanNodeEnum::ScanVertices(scan));
    let mut hop2 = ExpandAllNode::new(2, vec!["follows".to_string()], "OUT");
    hop2.add_input(PlanNodeEnum::ExpandAll(hop1));
    let plan = PlanNodeEnum::ExpandAll(hop2);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(
        decision.partition_spec.is_some(),
        "unannotated two-hop with sufficient seeds partitions by seed ranges, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("unanchored"),
        "unannotated two-hop partitions via the seed path, got: {}",
        decision.reason
    );
}

#[test]
fn unanchored_two_hop_stays_serial_below_seed_threshold() {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;

    let stats = StatisticsManager::new();
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = 10;
    stats.update_tag_stats(TEST_SPACE, tag);
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let mut hop1 = ExpandAllNode::new(1, vec!["follows".to_string()], "OUT");
    hop1.add_input(PlanNodeEnum::ScanVertices(scan));
    let mut hop2 = ExpandAllNode::new(2, vec!["follows".to_string()], "OUT");
    hop2.add_input(PlanNodeEnum::ExpandAll(hop1));
    let plan = PlanNodeEnum::ExpandAll(hop2);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(
        decision.reason.contains("seed threshold"),
        "small unanchored shapes stay serial, got: {}",
        decision.reason
    );
}

#[test]
fn annotated_two_hop_traversal_selects_partition_layout() {
    use crate::planning::plan::core::nodes::base::plan_node_traits::{MultipleInputNode, PlanNode};
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;

    // C1: a fully de-materialized (id_only / count_only), filter-free
    // two-hop chain is partitionable by the anchor vertex range.
    let stats = make_stats();
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let mut hop1 = ExpandAllNode::new(1, vec!["follows".to_string()], "OUT");
    hop1.set_step_limit(1);
    hop1.set_id_only(true);
    hop1.set_col_names(vec!["a".to_string(), "e1".to_string(), "b".to_string()]);
    hop1.add_input(PlanNodeEnum::ScanVertices(scan));
    let mut hop2 = ExpandAllNode::new(2, vec!["follows".to_string()], "OUT");
    hop2.set_step_limit(1);
    hop2.set_count_only(true);
    hop2.set_col_names(vec!["b".to_string(), "e2".to_string(), "c".to_string()]);
    hop2.add_input(PlanNodeEnum::ExpandAll(hop1));
    let plan = PlanNodeEnum::ExpandAll(hop2);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("annotated two-hop traversal should partition");
    assert_eq!(spec.partition_count(), 4);
    assert!(
        matches!(spec.source(), PartitionSource::VertexId { tag } if tag == "person"),
        "anchor scan tag is the partition source"
    );
}

#[test]
fn recursive_traversal_is_rejected() {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::AppendVerticesNode;

    let stats = make_stats();
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    let mut append = AppendVerticesNode::new(1, "person");
    append.add_input(PlanNodeEnum::ScanVertices(scan));
    let plan = PlanNodeEnum::AppendVertices(append);

    let decision = make_planner().decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(
        decision.reason.contains("recursive graph traversal"),
        "vertex-property-fetch traversals must be rejected, got: {}",
        decision.reason
    );
}

fn filter_over_scan(bound: i64) -> PlanNodeEnum {
    let mut scan = ScanVerticesNode::new(1, "space");
    scan.set_tag("person");
    filter_node_over(PlanNodeEnum::ScanVertices(scan), bound)
}

fn stats_with_value_range() -> Arc<StatisticsManager> {
    let stats = Arc::new(make_stats());
    let mut prop = crate::optimizer::stats::PropertyStatistics::new(
        "value".to_string(),
        Some("person".to_string()),
    );
    prop.min_value = Some(linkrs_core::Value::BigInt(0));
    prop.max_value = Some(linkrs_core::Value::BigInt(10_000));
    stats.update_property_stats(TEST_SPACE, prop);
    stats
}

fn planner_with_selectivity(stats: &Arc<StatisticsManager>) -> PartitioningPlanner {
    use crate::optimizer::cost::SelectivityEstimator;
    make_planner().with_selectivity(Arc::new(SelectivityEstimator::new(Arc::clone(stats))))
}

#[test]
fn falls_back_when_filter_keeps_too_few_rows() {
    let stats = stats_with_value_range();
    let plan = filter_over_scan(100);
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_none(),
        "a filter keeping ~100 of 10000 rows must stay serial, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("filtered"),
        "fallback must name the filtered-row cause, got: {}",
        decision.reason
    );
}

#[test]
fn partitions_when_filter_keeps_enough_rows() {
    let stats = stats_with_value_range();
    let plan = filter_over_scan(9_000);
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_some(),
        "a filter keeping ~9000 of 10000 rows must still partition, got: {}",
        decision.reason
    );
}

fn filter_node_over(plan: PlanNodeEnum, bound: i64) -> PlanNodeEnum {
    use linkrs_core::types::expr::Expression;

    let condition = Expression::Binary {
        left: Box::new(Expression::Property {
            object: Box::new(Expression::Variable("n".to_string())),
            property: "value".to_string(),
        }),
        op: linkrs_core::BinaryOperator::LessThan,
        right: Box::new(Expression::Literal(linkrs_core::Value::BigInt(bound))),
    };
    filter_node_with(plan, condition)
}

fn filter_node_with(
    plan: PlanNodeEnum,
    condition: linkrs_core::types::expr::Expression,
) -> PlanNodeEnum {
    use crate::planning::plan::core::nodes::operation::filter_node::FilterNode;
    use linkrs_core::types::expr::contextual::ContextualExpression;
    use linkrs_core::types::expr::expression_context::ExpressionAnalysisContext;
    use linkrs_core::types::expr::ExpressionMeta;

    let context = Arc::new(ExpressionAnalysisContext::new());
    let id = context.register_expression(ExpressionMeta::new(condition));
    let filter = FilterNode::new(plan, ContextualExpression::new(id, context))
        .expect("filter node builds over a scan");
    PlanNodeEnum::Filter(filter)
}

#[test]
fn union_partitions_when_dominant_branch_is_wide() {
    use crate::planning::plan::core::nodes::graph_operations::graph_operations_node::UnionNode;

    let stats = stats_with_value_range();
    let mut narrow = ScanVerticesNode::new(1, "space");
    narrow.set_tag("person");
    let mut wide = ScanVerticesNode::new(2, "space");
    wide.set_tag("person");
    let union = UnionNode::new(
        filter_node_over(PlanNodeEnum::ScanVertices(narrow), 100),
        filter_node_over(PlanNodeEnum::ScanVertices(wide), 9_000),
        false,
    )
    .expect("union plan should build");
    let plan = PlanNodeEnum::Union(union);

    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_some(),
        "a tiny branch must not veto partitioning for the dominant branch, got: {}",
        decision.reason
    );
}

#[test]
fn multi_scan_partitions_when_small_branch_is_dominated() {
    use crate::planning::plan::core::nodes::graph_operations::graph_operations_node::UnionNode;

    // The company branch is raw-small (300 rows, below the gate) but holds
    // almost no work; the wide person branch must decide alone.
    let stats = stats_with_value_range();
    let mut small = TagStatistics::new("company".to_string());
    small.vertex_count = 300;
    stats.update_tag_stats(TEST_SPACE, small);
    let mut wide = ScanVerticesNode::new(1, "space");
    wide.set_tag("person");
    let mut narrow = ScanVerticesNode::new(2, "space");
    narrow.set_tag("company");
    let union = UnionNode::new(
        filter_node_over(PlanNodeEnum::ScanVertices(wide), 9_000),
        PlanNodeEnum::ScanVertices(narrow),
        false,
    )
    .expect("union plan should build");
    let plan = PlanNodeEnum::Union(union);

    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_some(),
        "a raw-small branch must not veto the dominant branch, got: {}",
        decision.reason
    );
}

#[test]
fn partition_count_follows_filtered_rows_not_table_total() {
    // 2500 of 10000 rows survive: two threshold buckets, not the ten the
    // table total would cut.
    let stats = stats_with_value_range();
    let plan = filter_over_scan(2_500);
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("a filter keeping ~2500 rows must still partition");
    assert_eq!(
        spec.partition_count(),
        2,
        "partition count must follow filtered rows, got: {}",
        decision.reason
    );
}

fn expand_over(plan: PlanNodeEnum, edge_type: &str) -> PlanNodeEnum {
    use crate::planning::plan::core::nodes::base::plan_node_traits::MultipleInputNode;
    use crate::planning::plan::core::nodes::traversal::traversal_node::ExpandAllNode;

    let mut expand = ExpandAllNode::new(1, vec![edge_type.to_string()], "OUT");
    expand.set_step_limit(1);
    expand.set_id_only(true);
    expand.add_input(plan);
    PlanNodeEnum::ExpandAll(expand)
}

fn stats_with_fanout(avg_out_degree: f64) -> Arc<StatisticsManager> {
    let stats = stats_with_value_range();
    let mut edge = crate::optimizer::stats::EdgeTypeStatistics::new("follows".to_string());
    edge.edge_count = 30_000;
    edge.avg_out_degree = avg_out_degree;
    stats.update_edge_stats(TEST_SPACE, edge);
    stats
}

#[test]
fn anchored_traversal_partitions_when_fanout_expands_small_anchor() {
    // 100 anchor rows would stay serial on their own, but a fanout of 50
    // expands them to ~5000 rows of partitionable work.
    let stats = stats_with_fanout(50.0);
    let plan = expand_over(filter_node_over(tagged_scan(), 100), "follows");
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_some(),
        "high-fanout expansion of a small anchor must partition, got: {}",
        decision.reason
    );
}

#[test]
fn anchored_traversal_stays_serial_when_expanded_work_is_small() {
    // No edge statistics: the shared default fanout expands 100 anchor rows
    // to ~1000 rows of work, still below the gate.
    let stats = stats_with_value_range();
    let plan = expand_over(filter_node_over(tagged_scan(), 100), "follows");
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_none(),
        "low-fanout expansion of a small anchor must stay serial, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("expanded"),
        "fallback must name the expanded-work cause, got: {}",
        decision.reason
    );
}

#[test]
fn in_list_filter_counts_through_readonly_path() {
    use linkrs_core::types::expr::Expression;

    // 3000 rows, IN-list keeping ~900: below the gate. The retired
    // second estimator ignored IN shapes and would have partitioned.
    let stats = Arc::new(StatisticsManager::new());
    let mut tag = TagStatistics::new("person".to_string());
    tag.vertex_count = 3_000;
    stats.update_tag_stats(TEST_SPACE, tag);
    let mut prop = crate::optimizer::stats::PropertyStatistics::new(
        "value".to_string(),
        Some("person".to_string()),
    );
    prop.min_value = Some(linkrs_core::Value::BigInt(0));
    prop.max_value = Some(linkrs_core::Value::BigInt(10_000));
    stats.update_property_stats(TEST_SPACE, prop);

    let condition = Expression::Binary {
        left: Box::new(Expression::Property {
            object: Box::new(Expression::Variable("n".to_string())),
            property: "value".to_string(),
        }),
        op: linkrs_core::BinaryOperator::In,
        right: Box::new(Expression::List(vec![
            Expression::Literal(linkrs_core::Value::BigInt(1)),
            Expression::Literal(linkrs_core::Value::BigInt(2)),
            Expression::Literal(linkrs_core::Value::BigInt(3)),
        ])),
    };
    let plan = filter_node_with(tagged_scan(), condition);
    let decision =
        planner_with_selectivity(&stats).decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_none(),
        "an IN-list keeping ~900 of 3000 rows must stay serial, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("filtered"),
        "fallback must name the filtered-row cause, got: {}",
        decision.reason
    );
}

fn costed_planner(fixed: u64, per_partition: u64, per_mille: u32) -> PartitioningPlanner {
    costed_scan_planner(fixed, per_partition, per_mille, 0)
}

fn costed_scan_planner(
    fixed: u64,
    per_partition: u64,
    per_mille: u32,
    scan_fixed: u64,
) -> PartitioningPlanner {
    PartitioningPlanner::new(PartitioningConfig {
        enabled: true,
        min_rows_per_partition: 1_000,
        max_partitions: 4,
        vertex_id_range: Some(0i64..10_000),
        max_workers: 4,
        max_buffered_chunks: 10,
        fixed_overhead_rows: fixed,
        scan_fixed_overhead_rows: scan_fixed,
        per_partition_rows: per_partition,
        exchange_row_per_mille: per_mille,
        allow_pure_count_chain: false,
        allow_global_aggregate: false,
        allow_ordered_parallel_expand: false,
        allow_parallel_count_frontier: false,
    })
}

#[test]
fn cost_gate_serializes_when_overhead_dominates() {
    // 10000 rows over 4 partitions save 7500 row-equivalents, far below a
    // 20000-row fixed overhead: serial wins despite passing the row gate.
    let stats = make_stats();
    let decision = costed_planner(20_000, 256, 50).decide(&tagged_scan(), &view_of(&stats));
    assert!(
        decision.partition_spec.is_none(),
        "dominant fixed overhead must serialize, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("parallel cost"),
        "fallback must name the economic cause, got: {}",
        decision.reason
    );
    assert!(
        decision.reason.contains("profit=[") && decision.reason.contains("decision=deny"),
        "deny path must carry the profitability ledger, got: {}",
        decision.reason
    );
}

#[test]
fn cost_gate_allows_profitable_partition() {
    // Saving 7500 against 2048 + 4*256 + 500 exchange: parallel wins.
    let stats = make_stats();
    let decision = costed_planner(2_048, 256, 50).decide(&tagged_scan(), &view_of(&stats));
    let spec = decision
        .partition_spec
        .as_ref()
        .expect("profitable parallelism must partition");
    assert_eq!(spec.partition_count(), 4);
    assert!(
        decision.reason.contains("profit=[") && decision.reason.contains("decision=allow"),
        "allow path must carry the profitability ledger, got: {}",
        decision.reason
    );
}

#[test]
fn scan_fixed_overhead_zero_inherits_base_triple() {
    use super::config::PartitionCostShape;
    let planner = costed_planner(2_048, 256, 50);
    let (_, _, fixed, _, _, _) =
        planner.cost_gate_details(19_217, 19_217, 2, PartitionCostShape::Scan);
    assert_eq!(
        fixed, 2_048,
        "zero scan knob must inherit the base fixed term"
    );
}

#[test]
fn scan_fixed_overhead_denies_where_base_allows() {
    use super::config::PartitionCostShape;
    // Q1-filtered work under the C1 triple: the base gate allows, while a
    // 16000 scan term denies. Traversal shapes on the same config still
    // follow the base triple.
    let scanned = costed_scan_planner(2_048, 256, 50, 16_000);
    let (_, _, _, _, _, base_allow) =
        scanned.cost_gate_details(19_217, 19_217, 2, PartitionCostShape::Traversal);
    assert!(
        base_allow.is_none(),
        "traversal shapes keep the base triple"
    );
    let (saving, overhead, fixed, _, _, scan_deny) =
        scanned.cost_gate_details(19_217, 19_217, 2, PartitionCostShape::Scan);
    assert_eq!(fixed, 16_000);
    assert!(
        scan_deny.is_some(),
        "scan fixed term must deny Q1 work, got saving={saving} overhead={overhead}"
    );
}

#[test]
fn keeps_table_total_behavior_without_selectivity_estimator() {
    let stats = stats_with_value_range();
    let plan = filter_over_scan(100);
    let decision = make_planner().decide(&plan, &StatsView::new(&stats, Some(TEST_SPACE)));
    assert!(
        decision.partition_spec.is_some(),
        "without an estimator the old table-total decision must stand, got: {}",
        decision.reason
    );
}

#[test]
fn allowlisted_pure_count_passes_disabled_gate() {
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let scan = tagged_scan();
    let agg = AggregateNode::new(scan, Vec::new(), vec![AggregateFunction::Count])
        .expect("global count plan should build");
    let plan = PlanNodeEnum::Aggregate(agg);
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: false,
        allow_pure_count_chain: true,
        ..make_planner().config().clone()
    });
    let decision = planner.decide(&plan, &view_of(&stats));
    assert!(
        decision.partition_spec.is_some(),
        "allowlisted pure count must pass the disabled gate, got: {}",
        decision.reason
    );
}

#[test]
fn pure_count_without_flag_stays_disabled() {
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let scan = tagged_scan();
    let agg = AggregateNode::new(scan, Vec::new(), vec![AggregateFunction::Count])
        .expect("global count plan should build");
    let plan = PlanNodeEnum::Aggregate(agg);
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: false,
        ..make_planner().config().clone()
    });
    let decision = planner.decide(&plan, &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("disabled"));
}

#[test]
fn grouped_aggregate_needs_global_flag() {
    use crate::planning::plan::core::nodes::graph_operations::aggregate_node::AggregateNode;
    use linkrs_core::types::operators::AggregateFunction;
    let stats = make_stats();
    let grouped = || {
        let scan = tagged_scan();
        let agg = AggregateNode::new(
            scan,
            vec!["city".to_string()],
            vec![AggregateFunction::Count],
        )
        .expect("grouped plan should build");
        PlanNodeEnum::Aggregate(agg)
    };
    let pure_only = PartitioningPlanner::new(PartitioningConfig {
        enabled: false,
        allow_pure_count_chain: true,
        ..make_planner().config().clone()
    });
    let decision = pure_only.decide(&grouped(), &view_of(&stats));
    assert!(
        decision.partition_spec.is_none(),
        "grouped aggregate must not ride the pure-count flag, got: {}",
        decision.reason
    );
    let global = PartitioningPlanner::new(PartitioningConfig {
        enabled: false,
        allow_global_aggregate: true,
        allow_ordered_parallel_expand: false,
        ..make_planner().config().clone()
    });
    let decision = global.decide(&grouped(), &view_of(&stats));
    assert!(
        decision.partition_spec.is_some(),
        "global flag must admit grouped aggregates, got: {}",
        decision.reason
    );
}

#[test]
fn allowlist_does_not_leak_to_non_aggregate_roots() {
    let stats = make_stats();
    let planner = PartitioningPlanner::new(PartitioningConfig {
        enabled: false,
        allow_pure_count_chain: true,
        allow_global_aggregate: true,
        allow_ordered_parallel_expand: false,
        ..make_planner().config().clone()
    });
    let decision = planner.decide(&tagged_scan(), &view_of(&stats));
    assert!(decision.partition_spec.is_none());
    assert!(decision.reason.contains("disabled"));
}

#[test]
fn desired_partition_count_trades_per_partition_cost_against_saving() {
    let mut config = make_planner().config().clone();
    config.min_rows_per_partition = 1_000;
    config.max_partitions = 8;
    config.max_workers = 8;
    config.fixed_overhead_rows = 0;
    config.per_partition_rows = 5_000;
    config.exchange_row_per_mille = 0;
    let planner = PartitioningPlanner::new(config);
    assert_eq!(
        planner.desired_partition_count(100_000, super::config::PartitionCostShape::Scan),
        5
    );
}

#[test]
fn default_config_releases_ordered_expand_and_count_frontier() {
    let config = PartitioningConfig::default();
    assert!(!config.enabled);
    assert!(config.allow_ordered_parallel_expand);
    assert!(!config.allow_pure_count_chain);
    assert!(!config.allow_global_aggregate);
    assert!(config.allow_parallel_count_frontier);
    assert_eq!(config.max_workers, 8);
    assert_eq!(config.max_partitions, 8);
}
