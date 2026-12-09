# 1f45e656 决策数据：盈利账本 / 闭环证书 / 写路径实现输入

本文件是 `1f45e656 update perf p1 4 temp` 之后、下一轮代码实现开始之前所需的全部决策数据。
结论数字全部来自 `devs` 实测，原始日志在 `/data/kkkqkx/linkrs/` 下：

* `verify-1f45e656.log`：正确性门 + `QUICK` + `parallel_scale` + `olap`（`tail` 截断了 `Q1/Q2`，均值以 `target/criterion` 为准）
* `decision-query.log`：纯账本数学（三种成本配置 × 四种行数 × 三种分区数）
* `decision-query-explain2.log`：四种存储 × 两种成本配置的 `EXPLAIN ANALYZE` 关键行 + 混合标签计数 + 时间戳失效
* `decision-storage.log`：写路径开关 `A/B`（`debug` 口径，只看相对值）

代码版本：远端 `repo` 已同步到 `1f45e656`（增量包 `sync-1f45e656-changed.tar.gz`，19 文件）。
工具链：远端 `rustc 1.100.1`，`RUST_TEST_THREADS=1`，`TMPDIR=/data/kkkqkx/linkrs/tmp`，
`numactl --cpunodebind=1 --membind=1`。验证窗口 `load 1.4→4.4`，
`Q4/Q5` 与 `parallel_scale 8w` 的偏软与负载爬升同步，只认安静窗口数。

## 正确性门（全绿，默认关闭等价性成立）

* `storage --lib resource_admission` 3/3，`query --lib partitioning` 49/49（含账本断言），
  `count_partition_boundary` 3/3（含账本断言），`untyped_seed_domain` 2/2（含账本/证书断言）。

## 性能基线（实现后的回归锚）

traversal `QUICK`：锚定 `4ms`（`PASS`），非锚定 `10/6/4ms`（基线 `8/6/5`，`4w` 更优）。

`parallel_scale`（20k 顶点/60k 边，串行档对齐基线）：

| 查询 | 串行 | 2w | 4w | 8w |
|---|---|---|---|---|
| Q1 | 10825 | 11007 回退 | 16086 0.67x | 14653 0.74x |
| Q2 | 10414 | 14151 0.74x | 14702 0.71x | 10165 1.02x |
| Q3 | 7908 | 全回退 | 全回退 | 全回退 |
| E1 | 31645 | 32062 回退 | 28268 1.12x | 26344 1.20x |
| E2 | 60971 | 61676 0.99x | 42426 1.44x | 38669 1.58x |

`8w` 加速比偏软（`E2 1.58x` vs 基线 `1.88x`）与 `load 4.4` 同步，需安静窗口重测后再做门限判决。

存储 `QUICK`：`sparse 40.61Kelem/s`、`dense 28.89Kelem/s`（基线 `28.70K`，`+0.6%`）、
`single` 顶点 `184us`、边 `1.76ms`，一律 `No change`。

`olap`（`criterion` 均值）：`Q1 608.24ms`（基线 `594~615`，守住）、`Q2 9.45ms`、
`Q3 114.84ms No change`；`Q4 49.67ms +12.9%`、`Q5 3.66ms +6.5%` 判为负载污染
（`outliers 33%`），`wash out` 项，不采信。

## 盈利账本校准数据

账本公式（`core.rs cost_gate_details`）：`saving = work - work/parts`，
`overhead = fixed + parts*per_part + work*per_mille/1000`。
三种配置：`C0_zero=(0,0,0)`（门关闭，`traversal` 在用）、
`C1=(2048,256,50)`（`parallel_scale` 在用，注释称约 `100us` 量级）、
`C2=(8192,1024,50)`（候选收紧）。

代表行数：`3000`（`Q3` 锚定展开行）、`19217`（`Q1` 过滤行）、
`30000`（锚定账本基线）、`90000`（非锚定前沿）：

* `work=3000`：`C1` 三档全拒（`saving 1500~2625` vs `overhead 2710~4246`），
  `C2` 全拒。tiny 形状两边一致，无分歧。
* `work=19217`（关键分歧）：`C1` 三档全放
 （`2w 9609 vs 3520`、`4w 14413 vs 4032`、`8w 16815 vs 5056`），
  但实测 `Q1 4w 0.67x`（`16086us` vs 串行 `10825us`）是亏本放行，
  证明 `C1` 对 `scan+filter+agg` 形状过于乐观；
  `C2` 则 `2w` 拒（`9609 vs 11200`）、`4w` 放（`14413 vs 13248`，余量仅 `1165` 行）、
  `8w` 拒（`16815 vs 17344`）。`C2 4w` 余量太薄，换一台机器或一批数据就可能翻转。
* `work=30000/90000`：`C1/C2` 全放，无分歧。

`DESIRED` 上界（`rows/min_rows`，`min_rows=2500/5000`）：
`3000→2`，`19217→7/3`，`30000→8/6`，`90000→8/8`。行数门先把小表拦住，
经济门只对过行数门的形状生效。

实现含义：

* 不能用单一全局 `(fixed, per_part)` 同时管住 `count-only` 单跳（单行廉价）
  与 `expand` 重形状（单行昂贵）。`C1` 在 `Q1` 上已证伪，`C2` 余量太薄。
  盈利门必须按形状区分单行成本（`count-only` 单独更高放行线），或把固定项按实测
  `wall/work` 换算成行当量后再定。`Q1 4w` 的 `0.67x` 就是校准集的反例锚。
* 锚定小表（`2000` 行，`min_rows=2500`）连行数门都过不了，
  `fallback="estimated anchor rows (2000) are below the partition threshold"`，
  `C0/C1` 输出一字不差。行数门先于经济门触发是符合预期的，经济门救不了它；
  锚定 `1` 跳 `7ms` 需更便宜的串行计数路径，另案处理。

## 证书与回退数据（原文照录关键行）

`count-frontier` 形状判定（`count.rs`）：纯计数聚合 + `count_only` 无过滤单边类型
`ExpandAll` + 步数 `[2]`/`[1,2]`。单跳计数不在前沿内，所以锚定 `1` 跳永不带证书，
这是符合设计的。

* 类型化 `2` 跳（`2000` 顶点，`schema` 直证）：
  `closure-cert=[Knows: src={Person} dst={Person} via=schema]`，
  执行无 `count_fallback`（快路径候选），`advance 19.5ms`，
  前沿分相 `first_hop 10ms/sort 1.3ms/tail 1.8ms`，`wall 10.5ms`。
* 无类型 `2` 跳（`500` 顶点，全 `Person`，普查）：
  `closure-cert=[Knows: src={Person} dst={Person} via=survey]`，
  但执行恒见 `count_fallback=[count frontier: storage schema proof failed]`，
  `advance 240ms`、`aggregate_input_wait 240ms`、`wall 120ms`。
  分区放行了却走逐行回退，是 `Q1 608ms` 的微缩复现。
  同形状切 `C1` 时直接拒分：
  `fallback_reason="profit=[saving=500 overhead=2610(fixed=2048 per-part=256x2 exchange=50) decision=deny]; parallel cost (2610) exceeds the serial saving (500) for 1000 rows over 2 partitions"`，
  且拒分路径仍带 `count_fallback`（串行同样回退，但比放行后的回退便宜）。
  结论：小前沿靠经济门已能拒分；大前沿（如 `9` 万行，`C1` 必放）即使放行，
  执行仍会回退——这正是证书必须接门的原因，经济门补不上证明缺口。
* 混合标签（`Person 200 + Org 100`，共享无类型 `Knows`，边全是 `Person->Org`）：
  `closure-cert=[Knows: src={Person} dst={Org} via=survey]`，
  执行仍 `count_fallback=[count frontier: storage schema proof failed]`，
  `advance 31.6ms`。普查正确找全两端标签，且没有把 `Person->Org` 误判成
  `Person` 闭环—— survey 不会过度声称，这是正确性铁证。
* 普查成本：类型化 `2000` 顶点 `224~258ms`，无类型 `500` 顶点 `103~106ms`，
  混合 `300` 顶点 `74ms`。与顶点/边规模同量级，一次性成本。
* 时间戳失效：`force` 收集后 `cached=false`，立即非强制重收 `cached=true 0us`；
  单条边写入后非强制重收 `cached=false 136ms`（`500` 顶点量级重普查耗时）。
  任何写入即失效得证，失效即回退逐行路径，错数风险为零。

## 写路径 `A/B`（`debug` 口径，只看相对值）

`200` 语句 × `50` 边 = `1` 万边，`12000` 顶点预置，`PropertyGraphConfig::test()`，
各配置 `2` 次重复：

| 配置 | wall | 相对基线 |
|---|---|---|
| `(1,0)` 基线 | `25.58/26.71 Kelem/s` | — |
| `(8,0)` 准入降频 | `36.91/37.22` | `+42%` |
| `(16,0)` 准入降频 | `38.28/38.04` | `+46%`（`8→16` 几乎无增益） |
| `(1,8)` 内存窗口 | `26.58/26.20` | `+1%` |
| `(1,16)` 内存窗口 | `26.78/26.93` | `+3%` |
| `(8,8)` 两者 | `37.72/35.86` | `+41%`（不叠加） |

结论：`debug` 口径下准入降频主导（`+42%`），内存窗口可忽略（`1~3%`，噪声带内），
两者不叠加，`16` 相对 `8` 无增益。`debug` 会放大检查占比，绝对值不可与 `release`
基线（`dense 28.89K`）对比；改默认值之前必须在 `release` 跑同样 `A/B`，
动不到 `2%` 的项不上。候选：`interval=8` 进 `A/B`，`window` 保持 `0`。

## 实现入口（按收益排序）

1. 证书接门（`Q1 608ms→100ms` 量级，唯一正确加速方向）：
   执行侧 `expand_count_only` 的 `storage_closed` 判定目前只认 schema 证明，
   改为同时接受有效期内普查证书（`schema_version/data_epoch` 绑定，
   任一变化即失效，`None/unknown` 视为无证书 fail-closed）。
   规划侧在 `count-frontier` 决策行已展示证书，下一步是把同一证书接进放行判断。
   验收：全 `Person` 集走快路径且 `EXPLAIN` 见证书生效，混合集仍回退且三方计数一致，
   单条写入后即失效（本文件时间戳数据为回归锚）。
   风险：失效逻辑漏一种写入即全局错数，先最保守（该边类型任何写入即失效）。
2. 盈利门（防小查询亏本）：
   `C1` 在 `Q1 4w` 已证伪，`C2` 余量仅 `1165` 行。
   把固定项按实测 `wall/work` 换算后，`count-only` 单跳单独更高放行线，
   阈值走配置。验收：`tiny` 查询走回退并给出盈利原因，
   `parallel_scale Q2/E1/E2` 加速比不退化（安静窗口重测）。
3. 小图旁路：与盈利门共用账本，总量极小连 `Exchange` 都不起。
4. 写路径：`release` 复测 `(8,0)` vs `(1,0)` 的 `dense` 子集，`>2%` 才动默认值；
   `timestamp` 共享只留论证，不实现；种子列分析在证书稳定前不动。

普查超大图首次收集慢是一次性显式操作成本；证书展示不参与决策的现状保持到接门落地；
开关翻转只许服务器 `A/B`。

## 证书接门实现与复测（follow-up，本轮已落地）

实现（`devs` 编译复测，日志见 `/data/kkkqkx/linkrs/certgate-*.log`）：
执行侧 `closed_loop_dst_tag` 在 schema 无端点标签时不再直接判死，
纯无类型边集走存储观测的单标签证明——空间恰好只有一个顶点标签且与计划
`dst_tag` 相容时才闭环。快照内读取、按算子缓存、编目失败/多标签/类型
混杂一律回退行路径；类型化 schema 路径一字不动。
附带修复分区空输入全局计数：`FinalAggregate` 无键无行时补一行默认值
（与串行 `Aggregate` 同语义，`count = 0`），此前串行 `[[0]]` vs 分区 `[]` 分歧。

复测（`load` 低窗口，远端 `rustc 1.100.1`）：

* 正确性门：`query --lib 2371` 全绿；`untyped_seed_domain 4/4`（新增单步
  分组/实体对蛮力 + 混合失败关闭 + 快路径断言），`count_boundary 3/3`。
* `olap`：`Q1 608.24ms → 28.06ms`（`21.7x`，超 `100ms` 目标），
  `Q2 9.45 → 8.51ms`，`Q3 114.84 → 19.42ms`（单步列式路径同步接通，
  已用分组/实体蛮力对照锁定），`Q4 → 44.80ms`（回基线，负载污染洗清）、
  `Q5 → 3.45ms`（持平）。
* `traversal QUICK`：锚定 `4/3/3ms`，非锚定 `12/6/5ms`，全 `PASS`（目标 `100/2000ms`）。
* 存储 `lib` 未动（本轮只改 `linkrs-query` 执行侧），沿用 `1f45e656` 绿色结论。

未动项：盈利门按形状单行成本（`C1` 证伪结论不变，仍待 `release A/B` 定阈值）、
小图旁路（行数门已覆盖小表，独立旁路待盈利门同批）、写路径默认值
（`interval=1/window=0` 保持，需 `release` 复测 `+2%` 才动）。
