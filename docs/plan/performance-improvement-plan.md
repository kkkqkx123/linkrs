# 性能瓶颈改进执行计划

依据：`docs/issue/bottleneck-linkrs-vs-ladybug-neug.md`（证据）与
`docs/issue/improvement-design-vs-ladybug-neug.md`（方向）。
本文只排执行顺序、定验收门、划改动边界。不重复证据，不贴完整代码。

参考实现路径：`ref/ladybug`（向量化执行、node group 存储、buffer pool）、
`ref/neug`（三方对照数、单线程 AP 形态）。

## 执行顺序

B2 → B1 → B3 → B4（触发门见第四节）。理由：B2 差两个数量级且是
可用性门槛；B1 差一个数量级但功能可用；B3 只影响宽表；B4 无触发。

跨阶段统一回归门（任何阶段不得退化）：storage 1428、query 2369、
bulk_memory 3、social_network 27，全部在 devs 小规模跑。
跨阶段统一复测基准：LDBC-sf1 导入总时长、LSQB 九问三方比值、
Click q1 编译占比。

## P1：边提交按分片合并（对应 B2，124x–219x）

目标：同一 label 尾块行均成本与头块同量级；LDBC-sf1 导入总时长
减半起步（8.5h → 4h 以内），终点是 1h 量级。

参考机制：

- `ref/ladybug/src/storage` 的 node group：定长水平分区，每列每组
  一个 column chunk；写入进各表 local storage，归并按组进行，
  成本正比于本次提交触及的组数。
- `ref/ladybug/src/storage/local_storage/local_rel_table.cpp`：
  未提交增量与已提交表分离，提交时归并，不存在跨语句累积的
  整表合并。

改动边界：只动提交侧（`apply_txn_staging` 的边分支、延迟索引回放、
checkpoint 边侧路径）。staging 溢出、自适应阈值、准入豁免保持不动，
它们是已验证有效的前置。

分阶段：

1. 按（label × 源顶点分片）切分边提交：每分片独立合并 CSR 区间、
   独立回放本分片索引操作、独立可 undo。分片大小与自适应阈值同源。
   验收：replyof_post 尾块行均降到头块 3 倍以内；LDBC 总时长减半。
2. 边侧增量 checkpoint：只持久化本次提交触及的分片及其 sidecar，
   未触及分片沿用上次 manifest（顶点侧已有，边侧对齐）。
   验收：含 checkpoint 的长导入中 checkpoint 耗时占比不随库增长。

风险：分片划分不当会退化成整表合并。先做只读测量（各 label
按源分片统计行数分布），分布均匀再动手。

## P2：多跳展开按批执行（对应 B1，2–20x）

目标：LSQB q5/q6 与 ladybug 比值先减半（20x→10x 以内），
q2/q8 接近打平；q1/q3/q4/q7/q9 不退化。

参考机制：

- `ref/ladybug/src/processor/operator/scan` + `processor/map`：
  执行单位是 2048 行 DataChunk，算子按批消费；半掩码下推
  （`docs/semi_mask_in_scan.md`）让 build 侧剪掉 probe 侧扫描。
- `ref/ladybug/src/processor/operator/hash_join` + `multiplicity_reducer`：
  连接后压缩重复计数，不展开重复行。
- NeuG 的对照意义：嵌入模式 AP 单线程仍在 SF1 上 Q2/Q3 反超
  ladybug 90x/287x——多跳的胜负手是剪枝与连接顺序，不是线程数。
  所以本阶段不引入查询并行。

改动边界：只动 expand 相关算子与连接顺序。存储层 CSR 接口不动，
先按批 gather 已有接口。

分阶段：

1. 批内 gather：expand 算子内部攒批，对一批源顶点一次性取邻接
   CSR 区间，批内用选择向量过滤。验收：q5/q6 比值减半。
2. 静态谓词下推：expand 后的标签/属性过滤编译成掩码，gather 时
   直接跳过不满足的边。验收：q2/q8 接近 ladybug。
3. 连接重排：多跳链按选择率重排，小集合先行。验收：SF1 规模
   Q2/Q3 类形状不再是数量级差距（用 LJ/大库验证时看）。

## P3：宽表编译税（对应 B3，99.98%）

目标：Click q1 第二次及以后 run 编译时间为 0；首跑编译降到
执行时间的 10% 以内；窄查询不受影响。

改动（两项可并行）：

1. 规划缓存：以查询指纹 + schema 版本为键缓存物理计划。
   parity 固定跑 warmup + 多次 run，缓存命中后非首跑不再付税。
2. 投影前置剪枝：COUNT（*）类在规划早期丢弃未引用列，
   schema 只展开被引用列。

验收直接用 Click 单块冒烟（10 万行，分钟级），不需全量。

## P4：常驻内存预算（对应 B4，观察）

启用判据（任一成立即立项，否则不动）：出现一次堆内账本正常但
RSS 触发 OOM/kill/wedged；或 VmHWM 常态超过机器内存且
`reclaim_failures > 0`。

备选（按推荐度）：混合（堆内沿用预算 + 映射记账 + 冷分片淘汰，
与 P1 的分片同源，是 P1 落地后的增量工作）；mmap 窗口；
RSS 反馈；全量 buffer pool（改动最大，列最后）。

## 与已落地工作的关系

- P1 的分片建立在 P1.1 自适应阈值与 P2.1 分段提交之上：
  分片大小复用阈值公式，逐分片提交复用 AppliedLabel 机制。
- P2 与 P3 都不碰存储，回归面最小，可与 P1 并行设计、串行落地。
- 对手 SF1 导入数（ladybug 139.7s / neug 246.4s）是 P1 的验收锚：
  每阶段在 work 区用同样 149 文件自测，不经过大基准。
