# Linkrs 改进设计：对照 Ladybug / NeuG 参考实现

日期：2026-12-05。输入是《bottleneck-linkrs-vs-ladybug-neug.md》的四个结论。
参考实现只取机制，不抄代码；每个改进分阶段、可独立验收。
自然语言描述，不贴完整代码。

## B1 多跳展开 2–20x：从逐行流式到按批展开

参考实现（`ref/ladybug`）：

- 执行单位是 2048 行的 DataChunk（多个 ValueVector + 选择向量），
  算子按批消费，不是逐行拉取。
- 中间结果用因子化表（factorized table）承载，避免多跳连接的
  行数爆炸先物化再过滤。
- 半掩码（semi mask）下推进扫描：`semi_mask_in_scan.md` 证明 hash join
  的 build 侧可以直接剪掉 probe 侧扫描的页，q5/q6 类查询少读一个
  数量级。
- `multiplicity_reducer` 在连接后压缩重复计数，不展开重复行。

NeuG 的对照意义：嵌入模式 AP 查询单线程，仍能在 SF1 上 Q2/Q3 反超
Ladybug 90x/287x，说明多跳查询的胜负手是连接规划与剪枝，不是线程数。
我们的 q5（20x）、q6（16x）正好落在这个形状上。

改进（三阶段，每阶段独立验收）：

1. 按批展开：保持现有 streaming 算子接口不变，expand 算子内部攒批
   （固定行数一批），对一批源顶点一次性 gather 邻接 CSR 区间，
   批内用选择向量做过滤。验收：q5/q6 与 ladybug 比值减半，
   且 q1–q4、q7–q9 不退化。
2. 谓词下推：把 expand 之后的过滤条件（如标签、属性谓词）编译成
   掩码，在 gather 邻接时直接跳过不满足的边，思想同半掩码，
   但先只做单跳内的静态谓词。验收：q2/q8 接近 ladybug。
3. 连接顺序：多跳链按选择率重排（小集合先行），配合阶段 2 的掩码。
   验收：SF1 规模验证时 Q2/Q3 类形状不再是数量级差距。

不抄的部分：Ladybug 的连接并行与分区路由（我们的执行模型是
单机嵌入，按批 + 剪枝已能收敛主要差距）。

## B2 边提交合并超线性：按分片提交

参考实现（`ref/ladybug`）：存储按定长 node group 水平分区，每列每组
一个 column chunk；写入先进各表的本地暂存（local storage），提交或
checkpoint 时按组归并。归并成本正比于本次提交的组数，不是全表大小，
所以不存在"尾块比头块贵一个数量级"。

我们的现状：提交侧按 label 整表合并 + 延迟索引全局回放，成本随表
大小增长（replyof_post 头块 6ms/行、尾块 87ms/行；LDBC 导入 670 行/s）。

改进（两阶段）：

1. 按分片提交：edge 提交按（label × 源顶点分片）切分，每个分片独立
   合并自己的 CSR 区间、独立回放本分片的索引操作、独立可 undo。
   分片大小与自适应阈值同源（hard/4 ÷ 采样行宽），超限分片再切。
   验收：同一 label 的尾块行均成本与头块同量级；LDBC-sf1 导入时间
   减半以上。
2. 边侧增量 checkpoint：顶点侧已实现脏页 + 元数据增量，边侧对齐：
   checkpoint 只持久化本次提交触及的分片 + 其 sidecar，
   未触及分片沿用上次 manifest。验收：含 checkpoint 的长导入中，
   checkpoint 耗时占比不再随库增大而上升。

两阶段共用分片划分，阶段 1 是阶段 2 的前置。不碰 staging 溢出与
准入豁免（已验证有效）。

## B3 宽表编译税：规划缓存 + 投影前置剪枝

现状：Click q1（106 列 COUNT）12s 里编译占 11.977s；pr 编译占 22%。
Ladybug 主套件把 compiling time 单独上报，说明宽表规划贵是共性，
但 99.98% 的比例说明我们的规划里有与列数超线性相关的部分
（schema 展开、属性解析逐列进行）。

改进（两项，可并行）：

1. 规划缓存：以（查询指纹 + schema 版本）为键缓存物理计划。
   parity 跑的是同一查询多次（warmup + run×3/5），缓存命中后
   warmup 之外的 run 不再付编译税。验收：Click q1 的第 2 次及以后
   run 编译时间为 0。
2. 投影前置剪枝：COUNT（*）/ COUNT（n）类查询在规划早期就丢弃
   未被引用的列，schema 只展开被引用的列。验收：Click q1 编译
   时间降到执行时间的 10% 以内；窄查询不受影响。

## B4 常驻内存无预算：备选方案（暂不实施）

现状：8192MB 预算下 LDBC 导入 VmHWM 31GB，无 OOM 靠的是机器内存大。
账本只管堆内，mmap 表、WAL、快照的常驻部分在账本外。
触发条件未满足（无一次失败与常驻相关），以下只做方案储备：

- 方案一（Ladybug 模型）：表页纳入显式 buffer pool，固定池大小 +
  时钟淘汰，未命中走文件 IO。常驻天然有界；代价是替换整套表访问
  路径，回归面最大。
- 方案二（mmap 窗口）：保留 mmap，按分片限制同时映射的分片数，
  冷分片 madvise DONTNEED，记账常驻估算值。改动集中在分片装卸层，
  与 B2 的分片划分同源，是四个方案里与现有架构最顺的。
- 方案三（RSS 反馈）：定期采样 VmHWM/RSS，超标时触发 relief 链
  （已具备）+ 拒绝非 bulk 写（已具备）。不控制映射，只做事后止损，
  实现成本最低，但治标。
- 方案四（混合，推荐候选）：堆内沿用现有预算；映射部分只记账
  （常驻估算进 total）+ 冷分片淘汰。B2 落地后分片天然存在，
  方案四是增量工作。

启用判据：出现一次"堆内账本正常但 RSS 触发 OOM/kill 或 wedged"。
判据未出现之前，B4 不进入实施。

## 实施顺序与验收门

B2 → B1 → B3 →（B4 按判据）。每阶段验收用已有基准直接衡量，
不新增大测试：B2 看 LDBC-sf1 导入总时长与尾块行均；B1 看 LSQB
三方比值；B3 看 Click q1 编译占比。跨阶段回归门是现有四套：
storage 1428、query 2369、bulk_memory 3、social_network 27。

## 对手 SF1 导入对照（已完成，2026-12-05）

- NeuG SF1 导入：246.4s，180 语句零失败（`work/sf1-neug.json`），
  同一份 staging 数据，8 线程，逐语句 wall-clock。
- Ladybug SF1 导入：139.7s，180 语句零失败（`work/sf1-lbug.json`），
  buffer pool 8GB，8 线程。工具链问题已解决：
  `source bench-env.sh`（自带 openssl3/brotli）+
  `LBUG_C_API_LIB_PATH` 指向下载的预编译 lib
  （0.23.1 配 0.22.3 包已验证）。详见
  `docs/dev/devs/competitor-libs.md`。
  另修了 staging 的三个坑：文件名不可靠（以 full_clean.cypher
  的映射为准）、big 文件 header 行宽度错乱（驱动自动修正重写）。
  在拿到数字之前，导入侧只有 linkrs 自身数据可用。
