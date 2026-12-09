# Untyped Schema 下 Count-Frontier 设计

## 背景与证据

olap Q1（无锚定 2 跳计数，边类型无 endpoint 标签）在新计划形状下 78ms → 606ms。
EXPLAIN 显示 `partition_mode=count_frontier` 但
`count_fallback=[count frontier: storage schema proof failed]`：
快速路径举证失败，回退逐行 walk + 按 chunk 取回种子顶点，主开销在
`partition_advance`。回归门（完成性）已恢复，速度未恢复。

## 现状分析

快速路径成立的前提是闭环证明：遍历触及的边全部落在被计数的域内，
才能用度数代替逐行 walk。有 endpoint 标签的 schema 可从标签直接证明；
untyped schema 下模式标签只约束查询、不约束数据，凭计划证明闭环会在
混合数据上多计数——错数比慢不可接受，这是不可逾越的正确性边界。
因此“用 src_tag 强行启用快速路径”是不成立的方向。

回退路径慢在两处：一是分区行走本身的固定开销（见小查询分区盈利性设计）；
二是 identity 种子每 chunk 取回一次全顶点。两者都是正确但昂贵的选择。

## 设计方向

* 第一步（唯一 sound 的加速方向）：数据证明替代 schema 证明。
  由统计模块对边类型做端点普查（该边类型的存量端点是否全部落在单一标签），
  形成带版本号的闭环证书；count-frontier 门只接受有效期内的证书。
  证书必须随该边类型的任何写入失效（版本号与存储 layout/epoch 绑定），
  失效即回退逐行路径。先做普查与失效机制，再接门。
* 第二步：小图单分区旁路。总量很小的图连 Exchange 都不值得起，
  与分区盈利门共用同一套盈利账本（见小查询分区盈利性设计，先做那边的门）。
  小图数据已有（`small_graph_bench`，见 `docs/archive/perf/gate-calibration-bench.md` §2 与 §4）：
  `C0` 放行即亏（`S1 0.12x/S2 0.33~0.47x/S3 0.77~0.85x`），`C1` 全拒正确；
  `C0s`（base 全零 + scan 16k）下 `S1/S3` 拒分（接线证明），`S2` 因遍历形
  继承 base 放行——`C1` 下 `S2` 本就正确拒分，无需第三旋钮。
  默认阈值下小图走行数门，不建独立旁路模块。
* 只列为调研、不承诺：seed 列需求分析（下游不读 seed 值时跳过取回）。
  该方向触及正确性证明链（需求分析错一次即错数），在证书机制落地并稳定前不动。

## 改动边界

只动证明与门的决策，不管 walk 执行本身。分区 vs 串行计数一致性测试
（`count_partition_boundary`）与 untyped 回归测试是硬约束；
任何情况下错数都比慢速不可接受，门默认关闭（fail-closed）。

## 验证与验收

* bench 数据集（全 Person）上 Q1 回到 100ms 内，且 EXPLAIN 显示证书生效。
* 构造混合标签数据集：必须走回退路径且计数正确（正确性优先于速度的铁证）。
* olap Q1~Q5 全绿；证书失效路径单测（写入后证书即失效）。

## 1f45e656 证书结论（已落地：存储单标签证明，`Q1 608→28ms`）

详见 `docs/archive/perf/1f45e656-decision-data.md` 证书一节与实现节。
执行侧 `closed_loop_dst_tag` 纯无类型边集走快照内单标签证明，多标签/
混杂/编目失败一律回退；类型化路径不动。`FinalAggregate` 空输入全局
计数补默认行（串行 `[[0]]` vs 分区 `[]` 分歧已修）。
`olap Q1 608.24→28.06ms`（`21.7x`），`Q3 114.84→19.42ms`（单步列式同步接通，
分组/实体蛮力对照锁定），混合标签仍回退且计数一致。
多标签闭合子集的普查全接线是后续项（需规划器→执行版本绑定，另案）。

详见 `docs/archive/perf/1f45e656-decision-data.md` 证书一节，原文照录。

* 类型化 `2` 跳：`via=schema`，无 `count_fallback`，`advance 19.5ms`（快路径候选）。
* 无类型 `2` 跳：`via=survey`，恒见 `storage schema proof failed`，
  `advance 240ms/wait 240ms`（放行+回退两头付费，`Q1 608ms` 微缩复现）。
* 混合标签：`src={Person} dst={Org} via=survey`，仍回退——普查不误判闭环。
* 失效：单条边写入后重收 `cached=false 136ms`，任何写入即失效。
* 接门顺序：小前沿经济门已能拒分，大前沿放行后仍会回退，
  经济门补不上证明缺口，证书必须接门。

## 风险

证书是新增的正确性关键件：失效逻辑漏一种写入路径即全局错数。
普查口径、失效点、版本号绑定三处需逐一单测覆盖；先以最保守的失效策略
（该边类型任何写入即失效）上线，精确失效是后续优化。
