# 分区盈利账本与闭环证书：实现设计

依据：`docs/archive/benchmark.md` e2eef988 轮、`verify-59af4be0*.log`
系列远端复测（三份诊断文档的全部数据已在服务器收齐）。
本文只写本轮要落地的改动，不重复诊断结论。

## 验证结论摘要（实现的前提）

- 锚定 1 跳三档 7/7/7ms 稳定复现；同配置探针证明三档全部回退
  （串行档“partitioning is disabled”、4 worker 档“expanded rows (300)
  below threshold”）。7ms 是串行计划本身的成本，不是分区开销，
  盈利门救不了它，它需要更便宜的串行计数路径。
- 非锚定 2 跳“串行”档实际已是 2 分区（默认配置下 count-frontier
  灰度放行，种子门 20000≥256 通过），4 worker 档 4 分区且
  advance 占主导。盈利门必须按形状区分单行成本。
- olap Q1 593.7ms，`count_fallback=[count frontier: storage schema
  proof failed]` 原文复现；混合标签数据集串行=分区=蛮力值，正确性成立。
- dense 28.73Kelem/s 回到基线，single 边写 2.0ms 无变化。

## 本轮目标与非目标

目标：只加观测、默认关闭开关，不改任何执行行为。

- 分区决策输出盈利账本（估计收益、固定开销分项、放行或回退），落到
  现有 reason 字符串与 EXPLAIN 可见位置。
- 统计模块对边类型做端点普查，形成闭环证书并展示；门保持关闭
  （执行仍走现有回退路径，错数风险为零）。
- 写路径两项逐语句成本做默认关闭的开关（准入降频、内存用量窗口缓存），
  供服务器 A/B 翻转验证；时间戳共享本轮不动，只留论证结论位置。

非目标：盈利门（第二步）、证书接门、小图旁路、种子列分析、
时间戳共享实现。这些等账本与证书数据稳定后再立项。

## 改动设计

### 盈利账本

账本数字复用现有经济门同一套算式（并行节省、固定开销、
逐分摊、按输出行的 exchange），只把原来只进 fallback 文案的数字
同时打到放行与回退两条路径的 reason 上。实现上把经济门拆成
“算数字”与“组文案”两层，原函数保留为薄封装，行为不变。
展示位置不变（CBO 决策行与 fallback_reason），计划缓存指纹不受影响
（只动输出字符串，不动配置哈希）。

### 闭环证书普查

普查放在统计收集里，与标签、边类型、属性同一节拍：
时间戳（schema_version，data_epoch）任一变化即全量重做，
时间戳不变直接沿用，保证过期证书不可能被展示。
有端点标签的边类型直接取 schema 结论，不扫描；
无标签边类型做精确普查（全量顶点扫描定源端、邻居批量读定目的端、
按标签批量取回定目的标签），分块进行，不采样（采样不能证明闭环）。
结果按边类型存入统计管理器，规划器经统计视图读取，
只在 count-frontier 相关决策的 reason 上展示证书摘要或 unknown，
不参与放行判断。

### 写路径开关

两个开关都收敛到资源配置，默认值等于现有行为：

- 准入检查按语句计数降频，间隔为 1 即逐语句（现状）；大于 1 时
  按间隔抽查，计数器收敛到执行上下文内。
- 内存用量按窗口缓存，窗口为 0 即每次重算（现状）；大于 0 时在窗口
  内复用上次读数，窗口耗尽重算。缓存只影响准入快照中的 Data 类别，
  其他类别每次仍新鲜读取。

两个开关的 enabled 语义由各自的“ companion 单元测试”锁定：
默认值路径与改前逐行一致，翻转路径只在服务器 A/B 中使用。

## 正确性边界（硬约束，一字不改语义）

- `count_partition_boundary` 三用例、`untyped_seed_domain` 两用例、
  storage 边表全量单测：只增断言（账本与证书子串），不改既有断言。
- 证书展示 unknown 时与无证书等价；执行侧回退路径一字不动。
- 开关默认值等于现状：全量现有测试在不翻转开关时必须逐字通过，
  即“默认关闭”等价性由回归套件本身证明。

## 验证与验收（全部服务器执行）

- 正确性门：storage 边表单测、count_partition_boundary、
  untyped_seed_domain（含新增子串断言）全绿。
- 账本可见：等比探针在回退与放行两条路径均打出账本行；
  bench EXPLAIN 保持原有行不变，只多账本片段。
- 证书可见：untyped 探针打出原文回退串与证书摘要行；
  混合标签计数仍三方一致。
- 写路径：默认开关下 dense/sparse/single 与基线一致；
  翻转开关的 A/B 只在 dense 子集上跑，动不到 2% 的项不上。
- 性能基线：traversal 三档、parallel_scale 加速比、olap Q1~Q5
  相对本轮验证值无退化（噪声带内）。

## 1f45e656 验证结论（已落地，可直接进入实现）

决策数据见 `docs/archive/perf/1f45e656-decision-data.md`，原始日志在
`/data/kkkqkx/linkrs/verify-1f45e656.log`、`decision-query*.log`、`decision-storage.log`。

* 正确性门全绿：`storage resource_admission 3/3`、`partitioning 49/49`、
  `count_boundary 3/3`、`untyped 2/2`（账本/证书子串断言均过）。
* 账本可见：`B1 EXPLAIN` 打出 `profit=[saving=15000 ... decision=allow]`；
  拒分路径打出 `profit=[saving=500 overhead=2610 ... decision=deny]` 及原文原因。
* 证书可见：`schema`（类型化 `Person`）、`survey`（无类型全 `Person`）、
  `survey Person/Org`（混合）三串均已打出；混合集执行仍回退且计数正确。
* 时间戳失效：`force` 收集后重收 `cached=true 0us`，单条边写入后重收
  `cached=false 136ms`（`500` 顶点量级），任何写入即失效得证。
* 写路径：默认开关下 `dense 28.89K/sparse 40.61K/single 1.76ms` 全 `No change`；
  `A/B`（`debug` 口径）准入降频 `+42%`、内存窗口 `+1~3%`，改默认值前需 `release` 复测。
* 基线：`traversal QUICK 4ms/10-6-4ms`、`olap Q1 608ms/Q2 9.45ms/Q3 114.84ms` 守住；
  `Q4/Q5` 与 `parallel_scale 8w` 偏软判为负载污染（`load 4.4`），需安静窗口重测。

## 风险

- 普查是新增的精确扫描，只在统计收集时间戳变化时跑；
  超大图的首次收集会慢，属一次性成本，收集本身是显式操作。
- 证书展示不参与决策，展示错不错数；接门是下一阶段的事，
  本轮任何情况下不提前接门。
- 开关翻转只允许在服务器 A/B 中做，本地不翻转、不下结论。
