# PPR / 三路融合 / freshness 性能基准说明

对应代码：`crates/linkrs-query/benches/ppr_fusion_bench.rs`
对应设计：`docs/plan/p2-ppr-fusion-freshness.md`

本基准只测查询侧图扩散与融合后处理内核，不依赖存储引擎、全文索引和向量索引后端；
目的是在调参或改造 PPR / 融合 / 衰减实现时提供可重复的同口径对照。数据均为内存合成，
不涉及落盘与网络，所有结果只代表本机 CPU 单线程开销。

## 运行方式

```bash
# 冒烟（小图、少迭代，秒级）
QUICK=1 cargo bench -p linkrs-query --bench ppr_fusion_bench

# 全量（默认参数，见下表）
cargo bench -p linkrs-query --bench ppr_fusion_bench
```

运行后会在终端打印每个分组的 `median=<N> us`，并写入
`crates/linkrs-query/benches/results/ppr_fusion_bench/results.txt`。
`QUICK=1` 与全量共用同一套口径，区别仅在规模与迭代次数。

## 数据规模

| 参数 | QUICK=1 | 默认 |
| :--- | :---: | :---: |
| 图顶点数 | 1,000 | 10,000 |
| 每顶点出度 | 4（两跳关系：`knows` / `likes` 交替） | 同左 |
| 种子数 | 2（顶点 0 与 17） | 同左 |
| 召回分支长度 | 20 | 50 |
| freshness 命中数 | 500 | 5,000 |
| 每组迭代次数 | 2 | 5 |

图结构为环形均匀度图：顶点 `i` 连向 `i+1..=i+4`（取模），每条边按偏移奇偶取边类型。
种子推导与融合使用带重叠的合成命中列表（向量 id 带 `#Person#embedding` 后缀并归一化），
freshness 使用 1/2/3/5 分布的日期样本（无日期、120 天前、5 天前）。

## 分组与观察点

| 分组 | 测什么 | 关键解释 |
| :--- | :--- | :--- |
| `ppr_1hop` / `ppr_2hop` / `ppr_3hop` | `run_ppr` 的 BFS 物化 + 功率迭代 | 随 `max_hops` 增长应体现子图规模增长；默认 `restart=0.15`、`limit=list_len()`。用于评估 hop 预算与度分布对延迟的影响 |
| `seed_derivation` | `derive_graph_seeds` | 双路召回的排名权重合并与排序，规模随召回深度线性增长 |
| `fusion_3way_rrf` | `HybridFusionRequest::execute_with_graph`（RRF k=60） | 三路列表的哈希聚合与原因链去重合并 |
| `fusion_3way_weighted_minmax` | 同上（Weighted alpha=0.5, MinMax） | 每路独立归一化后再加权，含 `alpha` 固定为向量权重的顺序约束 |
| `freshness_decay_sort` | `apply_freshness` | 含 `verified_at` 缺失跳过、因子乘法与整体重排；输入每次复制，复制成本计入该组 |
| `post_retrieval_pipeline` | `fuse_hybrid_branches` 全链路 | 种子推导 → 2 跳 PPR（种子排除）→ 三路融合 → freshness 过量取数 → 衰减重排 → 截断 |

## 解读与验收建议

- 记录基线时同时记录运行机器的 CPU 型号、`rustc -V`、负载（建议安静窗口单次运行）；
  改动前后用 `QUICK=1` 先做冒烟对比，确认无数量级回归后再跑默认全量。
- PPR 分组关注 `ppr_3hop` 相对 `ppr_1hop` 的放大倍数；若子图物化导致倍数异常，
  优先检查 `max_vertices` 预算与邻接构建路径，而不是只看单次总耗时。
- 三路融合分组对比 RRF 与 Weighted：两者应处于同一量级；若 Weighted 明显更慢，
  检查归一化策略是否引入了额外的整表拷贝。
- `post_retrieval_pipeline` 是服务面请求的主要增量成本；应与 `ppr_2hop`、
  `fusion_3way_*`、`freshness_decay_sort` 三组之和同量级。
- 本基准不做正确性断言（正确性由 `cargo test -p linkrs-query --lib 'ppr::'` 与
  `'fusion::'` 覆盖），只用于性能回归和预算校准。

## 与调参参数的关系

- PPR 预算：`max_hops`、`max_vertices`、`max_iterations`、`tolerance`、`limit`；
- 融合：`strategy`（`rrf` / `weighted`）、`alpha`、`normalize`、`per_branch_limit`、
  `fused_limit`；
- freshness：`half_life_days`、`floor`、`stale_days`、`date_property`。

上述参数在 HTTP 请求、`CALL hybrid.search` options、嵌入式
`HybridFusionRequest::with_graph / with_freshness` 中均可覆盖；服务端策略
`[recall.freshness]` 仅控制是否对某个 `(tag, field)` 启用衰减及其曲线。
