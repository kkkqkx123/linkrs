# 分组计数回退修复：mutable 壳组读路径改造方案

日期：2026-12-30。独立任务（下一阶段），基线为父方案
`perf-remaining-bottlenecks-measurement-plan.md` 第六节确证的既存回归。
本文只定方案与量测门，不含实现代码。

## 一、问题规模

- 形状：`lsqb/operators/group_by_count`，查询为
  `MATCH (:Comment_)-[h:HASCREATOR_COMMENT]->(p:Person) RETURN p.id, count(h) ORDER BY p.id LIMIT 10`。
- 回退量级：27a06b5c 为 8.64ms（中位数，两轮 8.75/8.64），当前
  （5de3309a + 父方案第一档改动）为 78.7ms，约 9 倍。
- 画像分布（EXPLAIN ANALYZE，devs `impl1-out/exp-groupby/` 存档）：
  8 分区并行，每分区墙钟约 93ms；累计 `expand_handle_visit_us`
  689,654µs、`expand_topology_read_us` 694,240µs，而扫描、聚合、
  键解析合计不足 40ms。`expand_parents`/`expand_events` 均为
  215,488（每条 Comment 恰一条出边），父批 112（每分区 14 批）。
- 同形状时间在 bench 三轮间稳定（中位数 78.66ms），即进程内缓存
  跨轮也不保持工作集。

## 二、根因确证（证据链）

1. 执行路径：句柄计数计划走存储层 plain 遍历
   （`visit_out_nbrs_by_internal_plain` → `visit_out_plain` →
   `CsrShardSet::visit_hot`，每种子一次）。该函数对冻结组走映射
   直读，对 mutable 组走 `with_effective_variant` 解码缓存
   （`crates/linkrs-storage/src/edge/node_group/read.rs`）。
2. 库形态实测：对 devs `db-default`（checkpoint_2）逐组清单解析
   （`groups_manifest.bin` 版本 2 目录条目），HASCREATOR_COMMENT
   表（目录 `2_1_2`）：出组 53 个、边 215,488、组容量 4096，
   **冻结标记全 0（全 mutable）**；`data/edges` 下 `.snapshot`
   侧车文件数为 0。
3. 开库分流（`edge_table/checkpoint/topology.rs`）：冻结且无增量
   侧车 → 转码或挂接映射快照；mutable → 仅安装定位符
   （`install_mutable_shell`）。此后首次触碰才在
   `effective_variant_inner` 中整组解码（读页文件、解压全部页、
   全量行构建、`used_memory_size` 估算入缓存、按预算驱逐并析构）。
4. 预算模型：单组有效预算 = min（组本地种子， 全局份额），全局
   总额为 `max_memory_bytes`（默认 512MB），份额按存活分片集数
   均分（`shell.rs` 的全局份额）。53 组工作集与份额容量同量级，
   8 分区交错访问构成经典循环扫描抖动：LRU 在容量不足以覆盖
   工作集时整轮全失配。
5. 账目数量级：累计句柄访问 689ms ÷ （8 分区 × 14 批 × 每批约
   7 组）≈ 每组解码约 0.9ms（20KB 压缩基文件的读页解压 + 全组
   4096 行构建 + 入缓存估算 + 驱逐析构）。解码、锁触摸、析构的
   精确拆分待阶段零计数器闭合，不影响结构判断：**mutable 组
   没有零解码的读形态**。
6. 回归窗口：27a06b5c 开库逐组 `load_csr` 常驻堆，mutable 读即
   堆行走；97872698（beyond memory 1）引入壳优先开库后，mutable
   改惰性解码缓存。冻结组同期获得映射快照零解码路径，mutable
   组无对应物 — 不对称即根因。

同源受影响形状：`join_two_hop`、`variable_path_count`（打包头
批量同走 `visit_hot`）、`undirected_count`（Both 入腿）。修复时
一并回归，预期同向改善。

## 三、设计决策

主方案（结构项）：为 mutable 组补齐与冻结组同构的映射读形态。

- 检查点侧：冲刷写组基文件时同步写映射快照侧车（复用
  `freeze_group` 产出的不可变视图与 `write_snapshot_file`）；
  侧车与基文件同 epoch 目录发布，增量携带规则须含侧车
  （携带文件清单为阶段一核查项）。
- 开库侧：mutable 且无 append 增量侧车、且侧车存在并通过头
  校验（行数/条目数/边数与目录条目一致，CRC 兜底）→ 挂接映射
  只读源，壳定位符保留；写触碰时沿用既有物化语义丢弃映射。
- 时效成立条件：epoch 目录内基文件不改写（增量只走 append
  侧车，有增量即不挂接），侧车与基文件同源同 epoch 即构造成立；
  若核查发现同名覆盖发布路径存在，则目录条目增加侧车校验值
  （清单格式升级；按项目纪律不做旧库兼容，测试库直接重建）。
- 存量库覆盖：无侧车的 mutable 组在开库转码（复用冻结组现有
  的开库转码逻辑并扩到 mutable）或首触转码，使既有库一轮后
  即走映射；转码失败回退现行解码缓存路径并计数
  （`SnapshotFallbackCount` 口径已有）。
- 收益：读成本与冻结形态同构（路由 + 分片查 + 映射行窗 +
  权威可见性查），零解码、零解码缓存预算占用；常驻由映射页
  缓存承载，与超内存主线的页帧记账一致。
- 代价：检查点每组多写一份列式侧车（约 36B/边，4096 边组约
  146KB）。设门槛：阶段二量测检查点墙钟增量，超过冲刷总写
  的一成时回头收窄（仅为读组写侧车，跳过纯写组）。

互补批（有条件实施，按阶段零/二量测定）：

- 批量运行 API：`visit_hot` 批量形按组分运行（仿
  `fill_physical_batch_into` 既有运行分组），一批一组一次挂接
  或解码，消除逐种子缓存查找。覆盖有增量侧车、暂不能挂接的组。
- 缓存固定与单飞：批量期固定所触组（驱逐跳过固定项，预算
  溢出延至解固定），同组并发解码合并为一次。覆盖多分区边界
  组重复解码与写物化复用。

不采用：单纯调大缓存预算（依赖部署内存且违背预算界）；开库
全量解码 mutable（回退壳优先的内存目标）；查询侧种子重排
（批内种子已近连续，收益次量级）。

## 四、分阶段执行与验收门

阶段零（devs 量测，先行）：

- 补齐稀疏计数：壳解码次数/累计微秒、缓存命中/未命中/驱逐、
  有效预算与消费者数、单组入缓存字节估算（出口沿用既有
  recovery 进度行或指标，不新增观测面）。
- 对照矩阵（tmpfs 副本）：`--max-memory-mb 4096 --over-memory`
  与默认预算对照，`--parallel-workers 1` 与 8 对照，形状取
  group_by_count 及同源三形状。
- 门槛：解码累计微秒与句柄访问累计量级闭合（同数量级且占比
  过半），且大预算下时间塌陷至 15ms 级 — 两条同时成立才进
  阶段一；若不成立，逐种子路径（写锁触摸、路由查、权威查）
  另行隔离，互补批优先级前置。

阶段一（检查点侧车与开库挂接）：

- 内容：冲刷写侧车、携带规则补侧车、开库挂接与头校验、
  无侧车转码、失败回退计数。
- 单测：mutable 组重开断言走映射读、有增量不挂接、侧车缺失/
  损坏回退解码、写物化丢弃映射后读写正确；扩展既有
  checkpoint 重开周期测试。
- 门槛：linkrs-storage 库测全绿，检查点重开周期绿。

阶段二（端到端验证）：

- devs tmpfs 上以存量 db-default 直接重开（验证转码覆盖）后
  全轮 LSQB；目标：group_by_count ≤ 15ms（27a06b 的两倍内），
  join_two_hop、variable_path_count、undirected_count 不劣化
  于父方案轮次，q1–q9 不变。
- 检查点墙钟增量量测（一成门槛，见上）；开库时长与峰值常驻
  不劣化于改前（转码只增侧车写，不增常驻解码）。

阶段三（条件项）：按阶段二残余画像决定批量运行 API 与固定/
单飞是否实施；残余低于句柄访问总量一成即关闭并记录。

## 五、风险与纪律

- 正确性红线：映射挂接仅在无增量、头校验通过时成立；任何
  疑点回退现行解码路径（正常分支，非静默降级 — 回退计数落盘）。
- 写路径不变：映射只读，写必先物化；与删改写路径的交互由
  阶段一单测覆盖（写后读、删后读、增量后重开）。
- 内存界核查：映射页按既有页帧口径记账，禁止预算外常驻；
  阶段二以 open_watch 同口径量测登记字节。
- 无旧格式兼容：清单若升版，存量测试库重建，不写兼容分支。
- 工作树身份：实现时同步 devs 集中编译验证，数字只认中位数。

## 六、阶段零实测记录与设计决策确认（2026-12-30，devs）

量测落盘：devs `/data/kkkqkx/linkrs/gb-stage0-out/`（四组合矩阵、
全量对照、去 group_by 对照、单查画像）。库为 db-default 的 tmpfs
副本（checkpoint_2，53 组全 mutable、无 append 侧车），代码为
当前 HEAD 加本节稀疏计数（壳解码次数/累计微秒、缓存命中/未命中/
驱逐、入缓存字节、预算总额与消费者数，出口沿用 recovery 进度行
并在 bench 结束行打印，不新增观测面）。

结果（每进程 warmup 1 + run 3，计数含进程内一次性统计收集）：

- 解码计数在全部组合中恒为 350 次、驱逐 0、入缓存字节恒定，且
  跳过 group_by 的对照进程计数完全相同：该形状新增解码为零。
  350 次解码是开库后后台统计收集对全库 mutable 壳组的一次性
  全量解码（累计约 451ms 进程级），与查询循环无关。
- 大预算（4096MB + over-memory）不塌陷：8 worker 中位数
  160ms → 173ms；1 worker 345ms；单查串行回退 333ms。工作集
  （53 组）本就装得下默认份额（512MB ÷ 12 消费者 ≈ 42MB/集），
  预算从未绑定。
- 并行画像（统计就绪后）：8 分区墙钟 174ms，`expand_handle_visit_us`
  累计 1.31s（215,488 次访问，约 6.1µs/次），占 expand_step 的
  94%；串行同访问约 0.6µs/次。逐次访问成本在并行下放大一个
  量级，与缓存写触摸锁串行化一致：分区交错访问使当前组很少
  处于最近四项内，几乎次次走写锁触摸并在锁内做顺序扫描。

门槛判定：阶段零两条（解码微秒闭合、大预算塌陷）均不成立，
按本文第三节回退条款隔离逐种子路径，确证瓶颈为解码缓存的
写触摸锁与逐次缓存查找，而非反复解码。设计决策确认如下：

- 主方案照常实施（mutable 组挂接映射读形态）：映射分支在缓存
  查找之前命中，同时消除解码、写触摸锁与逐次查找三项成本，
  对两条分支同构成立，且与冻结组既有读形态完全同构。
- 互补批（批量运行 API 面向有增量侧车组、缓存固定/单飞）由
  阶段三按残余画像决定，阶段零证据不预支其优先级：有增量组
  的残余成本以阶段二后画像为准。
- 校验门收窄：清单目录条目只有存活边数一项计数，行数/条目数
  一致性由映射文件头自带 CRC 与布局校验覆盖；挂接额外核对
  映射边数与目录边数（均为存活数，墓碑不计），不符回退解码
  路径并计 SnapshotFallbackCount。
- 转码写侧车失败面与冻结组一致（开库转码、警告加回退计数），
  不改变 mutable 惰性读的失效语义；转码不动原基文件。

## 七、证据索引

- 27a06b5c 基线：`docs/archive/perf/ladybug-remaining-gaps-results.md`
  R4 节（8.64ms 及画像关闭记录）。
- 阶段零量测：devs `/data/kkkqkx/linkrs/gb-stage0-out/`（矩阵、
  对照与单查画像日志）。
- 阶段二量测：同目录 stage2-def8、stage2-def8-run2、
  stage2-def1、copy-new2、copy2-run、final-def8 日志。

## 八、阶段二验证与阶段三关闭记录（2026-12-30，devs）

实施（阶段一，本轮落地）：冲刷重写基文件时同步写映射侧车
（全形态打包，冻结直写、多形态经冻结打包）；代际携带补侧车；
开库对 mutable 无增量组先挂接校验过的侧车（头校验加边数与
目录一致），缺失或损坏转码重建，失败回退解码并计
SnapshotFallbackCount；冲刷 demote 后即刻挂接新侧车；写物化
丢弃映射。单测新增 mutable 挂接、缺失转码、损坏转码、墓碑
时序读、写后丢映射五例，并更新三处旧不变量断言（mutable 不
带侧车、解冻后删侧车、换宽删侧车）。

验证（devs，tmpfs 存量库副本直接重开 + 全轮 LSQB，中位数）：

- group_by_count：转码轮 12.51ms、挂接轮 13.37ms、收尾复测
  11.64ms（阶段零并行 160ms，父方案轮次 78.7ms，27a06b 为
  8.64ms 的 1.4 倍内）；以全新导入库（/data 直读）重开 14.50ms。
  目标 ≤15ms 达成。
- 同源三形状不劣化且改善：join_two_hop 3.77ms（父方案 3.49ms
  同档，阶段零 5.43ms）、variable_path_count 3.76ms（父方案
  4.37ms）、undirected_count 2.13ms（父方案 3.89ms）。q1–q9
  0.17–0.35ms 与父方案轮次同档不变。
- 壳读计数全零（解码、命中、未命中、驱逐均为 0）：统计收集与
  全部查询都走映射形态；`expand_handle_visit_us` 累计
  1.31s → 23ms（单次约 107ns）。存量库一轮开库生成 350 个
  边组侧车（56MB），重开走侧车挂接。
- 检查点墙钟：一成门槛以导入复制总墙钟对照——改前同形状
  ≤43s，改后复跑 ≤47s（逐语句总 12.44s/12.33s 与改前 12.51s
  一致）；曾测得一次 215s 为当时 /data 的 IO 争用异常
  （语句内墙钟不变），复跑即回同档。侧车写在单次重写量级上
  未见可辨识增量，不收窄。
- 开库与常驻：转码只增侧车落盘、不增常驻解码（逐组瞬时一+
  析构，峰值 VmHWM 753MB 与阶段零 755MB 同档）。
- 库测：linkrs-storage 全量 1566 绿、检查点模块 136 绿、
  linkrs-query 2431 绿。

阶段三关闭：映射覆盖后残余句柄访问不含任何壳缓存成本（计数
全零），互补批（批量运行 API、缓存固定/单飞）的目标组只剩
有增量侧车组，本轮工作负载中不存在且无残余证据，按本文门槛
不实施、记录关闭。串行单 worker 形状（284ms）残余在扫描分块
与行路径，壳计数同样为零，不归本项。
- 当前画像：devs `impl1-out/exp-groupby/lsqb_operators_group_by_count_r1.txt`。
- 库形态：devs `work/perfstage0/db-default/db/checkpoint/checkpoint_2/data/edges/2_1_2/groups_manifest.bin`（版本 2 条目解析：53 组全 mutable、215,488 边、组容量 4096）。
- 代码锚点：`crates/linkrs-storage/src/edge/node_group/read.rs::visit_hot`、
  `crates/linkrs-storage/src/edge/node_group/shell.rs::effective_variant_inner`、
  `crates/linkrs-storage/src/edge/edge_table/checkpoint/topology.rs` 开库分流、
  `crates/linkrs-storage/src/edge/node_group.rs::ShellCache`。
