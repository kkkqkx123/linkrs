# Beyond-Memory 残余问题归档：LJ 64MB 预算打开复验

## 1. 背景与原始问题

LiveJournal（4847572 顶点，63643773 边，数据库约 9.4GB）在 64MB 内存预算下打开时被 OOM 杀死。
定位结论：进程打开路径在 WAL writer 打开与恢复阶段把整段 WAL 全量解析进内存
（7.1GB WAL 物化），与检查点拓扑本身无关；检查点 34 可正常加载。

## 2. 已完成修复（主体已提交至 HEAD 6a9310de）

- 流式列打开与写回（列 chunk 按需驻留、encode-then-evict 落盘后释放快照）。
- 版本链分段 sidecar v2 持久化（仅接受 LINKVC02，格式不符大声失败）。
- 惰性边组壳：加载时只登记组文件，读穿映射快照，写时物化，flush 后降级回壳；
  增量代同样以壳打开加 append sidecar。壳缓存改用 RwLock 保证 Sync。
- 页帧采样定价：以 pagemap present 位计量锁定 mmap 的真实驻留（非页缓存存在性），
  分类采样（PinnedMapped 等）进入准入快照与 relief 链；clean 页可用 MADV_DONTNEED 丢弃。
- WAL 流式恢复：writer 打开改为头部流式探测末端 LSN（不再全量解析）；
  恢复改为两遍流式（第一遍折叠校验批量与 intent 计数，第二遍只回放一致前缀中
  高于检查点水位的条目）；outbox projection 恢复改流式批量扫描；
  批量扫描器 intent 保留默认关闭，仅 projection 路径开启。
- 单语句自动提交的崩溃耐久修复：finalize 前同步提交暂存 WAL redo，
  已加“无检查点重开”回归测试；10 轮 kill -9 崩溃矩阵通过（q1=1700，q4=18135）。

关键实测（devs，release bench）：

- writer 探测阶段 VmHWM 123MB（修复前为数 GB 至 OOM）。
- bootstrap 完成点 VmRSS 约 5.26GB，VmHWM 约 7.07GB（其中常驻构成见第 5 节）。

## 3. 未提交增量（devs 源码与 HEAD 的实际差异，供确认）

devs 树与 HEAD 仅三文件不同，transaction 侧与 HEAD 完全一致，临时探针标记已基本清除：

| 文件 | 实际改动 | 状态 |
|---|---|---|
| `edge/edge_table/checkpoint/load.rs` | 组时间戳分片缺失时保留拓扑并告警，不再清空组（避免静默丢已提交边） | 保留 |
| `edge/edge_table/checkpoint/timestamps.rs` | 三行 DEBUG eprintln 残留 | 已删（恢复 HEAD 版覆盖） |
| `engine/graph_storage/persistence.rs` | stage11 定位专用 rss_mark 与四处阶段标记 | 运行结束后删 |
| `edge/node_group/shell.rs` | 壳路径发布形态规范化 + 加载多候选解析（修复 tmp 路径 ENOENT panic） | 保留，targeted 测试通过 |

## 4. 未解决问题 A：bootstrap 后 RSS 增长至 OOM

现象：needs_recovery 探测（post-bootstrap）期间 RSS 由 5.26GB 涨至约 20GB，
api 层 projection 快速路径再涨，最终 anon-rss 31.7GB 被 OOM 杀死，
日志停在 needs_recovery:probe-done（last_lsn 等于检查点 LSN，恢复已跳过）。

已排除假设：

- 扫描器保留 intents（已改为 opt-in 并默认关，仍涨）。
- glibc arena 碎片（MALLOC_ARENA_MAX=1 仍涨至 20GB）。
- mmap 阈值强制直通（仍涨）。
- io::copy 每记录缓冲分配（已改栈缓冲循环读取，最终运行仍 OOM）。

隔离结果（stage11，lj-run-stage11.log）：seed_serial_allocators 前后
VmRSS 均为 5181712 kB，ensure_checkpoint_scheduler 前后均为 5181976 kB，
纹丝不动；open 在 api 层被调用两次，两遍均平坦。open 返回后进程仍存活，
VmHWM 维持 7068108 kB 未再增长。故死亡点在 open 返回之后，
open 内部（bootstrap、seed_serial、scheduler 启动）无罪。

小规模确证（G 夹具 20 万顶点/100 万边，examples/debug open_watch 四变体，
与受控 probe 实验合看，详见 docs/plan/beyond-memory-next-phase-design.md 第 1、2 节）：
流式 probe 零保留（三种堆状态均持平）；idle 维护每 30s 突发抬升瞬时峰值；
dangling repair 一次性滞留抬升（138→297MB 不归还）；query 循环稳步滞留、
relief 时部分拉回；干净库 checkpoint 持平。机制确认：活内存有界，RSS 为
分配器滞留已释放页，LJ 死亡系三类瞬时源在 63 倍规模跨约 10 分钟叠加越限。
scheduler（24h 周期+基线重锚）与 freeze（无自有线程）排除。

## 5. 未解决问题 B：时间戳、属性与顶点列的急切加载（语义问题）

### 5.1 是否正确

结果语义正确（查询结果与惰性加载一致），常驻语义错误。它明确违背本设计的不变量：
“打开时常驻有界、数据按需 fault、准入按采样驻留定价”。实测打开后常驻 5.26GB，
64MB 预算在打开瞬间即被击穿，且这 5.26GB 全部位于堆内（非登记 mmap），
Task 4 的采样定价对最大常驻部分完全失明，relief（驱逐、discard）无从下手。
这不是性能瑕疵，是模型错误：其余任务（壳、采样、流式恢复）修的都是“打开有界”，
唯独这三类数据在打开时仍全量进堆。

### 5.2 证据（devs 运行标记，final 运行）

- 边组登记后 VmRSS 0.77GB；时间戳分片加载后 2.51GB（增量约 1.74GB）；
  属性加载后 5.25GB（增量约 2.74GB）；owner 重建瞬时峰值 7.07GB；
  顶点表加载完成后落到 5.26GB。
- 代码对应点：
  - 时间戳：`load_timestamp_shards` 逐组读分片并把全部条目插入
    `mvcc.edge_timestamps` 堆映射（63643773 边全量）。
  - 边属性：组物化时属性文件全量读入堆（bundled values）。
  - 顶点列：`read_pages_from_file` 先把整文件读入 Vec 再解析；
    id_indexer 有 disk tier 快速路径，但堆 fallback 仍全量读入后
    spill_baseline_to_disk（打开瞬时峰值不受益）。
  - seed_serial_allocators：逐 serial 属性全表扫描（live_ids 先物化
    顶点 id Vec，再投影批解析），LJ 规模下为数十 MB 级瞬时占用，
    非主因，但同属急切模式。

### 5.3 改进方案（按独立任务实施，验收为打开后采样常驻不超预算量级）

- 边时间戳改为壳化：加载时只登记分片路径，首次时间戳查询/可见性判断时
  物化该组分片并进入有界缓存（沿用边组壳的单组缓存与淘汰模式）；
  长期目标为分片内按 edge_id 区间读，避免整组物化。
- 边属性与顶点列打开时只登记 ChunkDirEntry 与 mmap 句柄
  （chunk 驻留已有 from_mapped 入口），读路径 decode_row 按需 fault；
  基线文件禁止 read_pages_from_file 全量读入，改为 mmap 切片解析；
  堆内 chunk 仅写入/物化时产生。
- id_indexer 堆 fallback 改 mmap 解析，打开后直接转 disk tier 常驻，
  不再先全量读入再 spill。
- seed_serial 改流式：逐 chunk 解码求 max，不物化 live_ids；
  若 schema 已持久化 serial_next 则直接采用免扫描。

验收：LJ 在 64MB 预算打开后，采样常驻（mapped + 堆内登记）≤ 预算量级；
查询计数（dangling proof、q1、q4）与改造前一致；VmHWM 不再随记录数线性增长。

## 6. 剩余任务清单

1. 死亡机制已确认（见第 4 节小规模确证）：probe 与 open 内部无罪，
   滞留来自维护突发、repair 全扫与查询 churn 的瞬时峰值叠加。
   修复方案与验收见 docs/plan/beyond-memory-next-phase-design.md 第 2.3 节（下一阶段 T4）。
2. 删除 timestamps.rs 的 DEBUG 残留与 persistence.rs 的诊断标记并全仓复扫。
3. linkrs-storage 全量测试与 targeted（recovery/edge/checkpoint/resource-budget）复跑。
4. LSQB 重建与打开峰值复验；崩溃点矩阵复验（仅完整旧/新检查点可见）。
5. 急切加载改造（第 5.3 节），独立任务、独立验收。

## 7. 证据索引

- devs 日志：`/data/kkkqkx/linkrs/lj-run-final.log`（最终运行，OOM 于 probe-done 后）、
  `lj-run-stage11.log`（隔离运行中）、`lj-rss6.log`（RSS 采样曲线）。
- 构建与测试日志：`/data/kkkqkx/linkrs/build-bench-stage*.log`、
  `test-txn-scratch.log`（transaction 311 测试通过）。
- 数据库：`/data/kkkqkx/linkrs/work/t1234-lj/db`，检查点 34，WAL 段 1..20。
- 小规模确证：devs `/data/kkkqkx/linkrs/watch-{idle,dangling,dangling-trim,query2,checkpoint}.log`、
  `rssprobe-run4.log`；夹具 `/tmp/fixture-g/db`（20 万顶点/100 万边，导入 23.7s）。

## 8. 剩余修复轮次实施记录（beyond-memory-remaining-fixes）

按 docs/plan/beyond-memory-remaining-fixes.md 逐项实施，devs 实测如下。
夹具 fixture-m（500 万顶点/500 万边，双向）与 fixture-m3（同基加 50 万尾边 WAL）。

- 工具侧 wal_tail：改为 `scan_edges_by_type_paginated` 流式枚举后内存 HashSet
  过滤，不再逐边 `get_edge` 随机探针。50 万尾边生成：扫描 500 万边约 72s，
  过滤集合构建 <1s，COPY 落库约 10s，总计约 85s。尾边计数经新进程复验 550 万。
- 恢复诊断：`LINKRS_RECOVERY_PHASES` 开关新增 resolve/insert 耗时分段、shell
  物化耗时与缓存命中、进度行（每 5 万插）与阶段汇总；`LINKRS_PROBE_PHASES`
  保持既有。解析单调时钟自动跳过已过条目，`resolve_ms` 与 `insert_ms` 分列。
- 写背压节流：估算行数计算改为每 1024 插执行一次（此前每插全表扫描，
  占恢复插入耗时约 98%）；500 万边重放打开从约 670s 降至约 35s（无尾巴基线）。
- 恢复溢写：配置项 `recovery_spill_threshold_bytes`（种子为
  max(2×预算, 64MB)），恢复窗口内脏组超过阈值时按写计数冷热顺序溢写为
  派生 spill 文件（检查点清单排除、加载与冲刷时清扫），冲刷时吸收回退。
  廉价触发（脏边数×160 或脏组数≥16）每 8 插检查，溢写量按组容量估算出清。
  单测覆盖溢写保留性（插入后读回、重启读回、溢写文件清理）。
  实测（64MB 预算、50 万尾边）：首次溢写前脏估算已达约 199MB，溢写将脏
  估算压回约 130MB；但组堆约 7MB/组、单入口 shell 缓存导致随机尾巴
  反复物化，打开耗时远超 240s，HWM 约 900MB 以上仍在爬升；
  不溢写时打开 35s、HWM 2.16GB。加载期溢写更慢（>12 分钟未完成，
  HWM 639MB），已回退为仅恢复窗口溢写。结论：512MB 与 240s 两门限在
  当前组堆形态下不可兼得，按计划记录实测值、不改门限；溢写机制保留，
  阈值种子待后续按组堆实际大小复议。
- 批量删除/更新：删除与更新汇聚行在汇聚点经存储批量入口
  （`batch_delete_edges`/`batch_update_vertices`/`batch_update_edges`）一次提交，
  不再逐行提交（每行一次 fsync）。20k 边 DELETE EDGE 对照：旧二进制
  19m31s 未完成（终止），新二进制 10m52s 完成；剩余耗时主要在存储层
  按键前置探针（shell 组逐组解码），与执行器批处理无关。
- 快照间隔配置：嵌入式 `DatabaseConfig.snapshot_interval`（含 builder）
  贯通至持久化配置种子，默认与既有行为一致。
- 解析链路：`resolve_target` 单点解析（别名分支与普通分支同语义），
  `recover_with_applier` 严格两遍（1 遍解析/编号，2 遍仅应用）。

回归（devs，debug）：linkrs-storage 库 1504 通过；linkrs-transaction 库
313 通过；linkrs-query 全量 4122 通过（dml 235）；linkrs-api embedded
快照配置 1 通过；崩溃套件 generation_rebuild 1、split_crash_safe 3 通过。

回归中另发现并修复既有缺陷：列式 expand 路径在 OPTIONAL MATCH 下
丢弃无存活边的种子行（混合命中/未命中时）。修复为覆盖不全或全空时
回退行路径补 NULL 行，dql 中 2 个 OPTIONAL MATCH 用例复绿。

## 9. 决策实施与复测（恢复溢写与探针解码决策分析）

按决策分析第 7 节顺序实施，devs 实测如下。验收口径按第 6 节修正：
VmHWM 只记录不设门限，门限为打开完成后稳态登记常驻（heap 类别总和
与 mapped 采样取大）≤ 512MB（64MB 预算量级），打开 ≤ 240s。

- 批量探针分组（B2）：批量删除 previous 预取按边类型与源端点升序分桶，
  类型内删除应用按源端点排序，批量更新按边类型与源端点稳定排序后逐条，
  表级批量删除暂存前按源端点排序；插入预检出/入两腿分两趟按端点升序访
  问行。20k 随机边批量删除（全表抽样乱序，8GB 预算，fixture-m 副本）：
  删除本身 1.59s（基线 10m52s），验证抽样边已消失。64MB 预算下删除被写
  准入拒绝（引导加载登记 1.94GB 超硬限），与探针成本无关，未测。
- 恢复溢写默认关加尾巴自适应（A3+A6）：引擎种子阈值改为 0（禁用）；
  恢复编排按检查点之上 WAL 字节估算尾巴，估算堆占用超过八倍预算
  （下限 128MB）才启用自适应溢写；显式配置阈值仍最高优先。溢写组被
  再次物化超过 256 次判定抖动，窗口内自动停用自适应。溢写机制与
  既有单测保留。fixture-m3（64MB）：尾巴 500k 插，估算未触发启用，
  spill_groups=0，shell 物化 246 次（每组一次），打开 44.9s。
- 检查点保留悬挂 manifest（C）：确证 load_latest 已安全回退（校验失败
  跳过悬挂清单取更老有效清单），保留顺序本身为发布后删目录。修复为
  保留清理同步删除被删目录对应 manifest；加载期新增悬挂清单清扫
  （目录已失的 manifest 删除并告警计数）。fixture-m3 现场（manifest_2
  悬挂、checkpoint_2 缺失）副本实测：打开回退 checkpoint_1 并重放 WAL，
  manifest_2 加载期被清，计数边总数恰 5,500,000。kill 时机矩阵
  （副本）：20s（重放中）与 41s（checkpoint_3.tmp 孤儿）两次 kill -9 后
  重开均成功、计数 5,500,000、临时树清扫。
- 统一组驻留层（A4/B1）：单入口壳缓存改为多入口字节预算 LRU（预算
  按方向种子化为内存预算，干净组淘汰回壳，脏组不进缓存、只经检查点
  冲刷与恢复溢写离开驻留）。随机探针解码次数按命中下降，与 B2 叠加。
- 审计流式化（D）：copy_audit 改为 CSR 行集与时间戳键集排序后归并，
  漂移报告孤儿行同样排序去重，消除两处全量 HashSet。
- 复测数值（fixture-m3，64MB 预算，副本在 tmpfs；sdb 同步延迟 26ms/
  次使逐行回放的表 WAL 同步成为与代码无关的墙钟下限，故用 tmpfs 测
  代码路径，量级与归档基线同环境）：打开 44.9s（≤240s 门限通过），
  VmHWM 2.33GB（记录），稳态登记常驻 307MB（≤512MB 通过，
  VmRSS 稳态 572MB 含分配器滞留 266MB），边计数 5,500,000 核验一致。
- 回归（devs，debug）：linkrs-storage 库 1509 通过（含新增壳缓存 LRU、
  溢写自适应阈值纯函数、悬挂清单回退与清扫集成用例）；linkrs-sync 库
  43 通过；linkrs-query 与 linkrs-api 编译检查通过。
- 观察到一处与本次无关的既有脆弱点（未修，仅记录）：进程被杀时若恰在
  顶点列派生快照 id.snapshot 重写中，published 检查点树缺该派生文件，
  下次打开在快照加载处以 ENOENT 失败（load_evict_snapshots 本应缺失
  静默，但存在竞态或清单钉住路径），与清单悬挂问题同类，建议单独立项。
  该脆弱点本轮已确证根因并修复，见第 10.5 节。

## 10. 跟进轮次基线复测（当前基线，2026-12-24）

按 docs/plan/beyond-memory-followup-analysis.md（P0-1 至 P3、N5）实施
后的当前基线。代码身份：HEAD 6656944f（update beyond mem 4）加工作区
未提交跟进改动 36 文件（1618 增 / 274 删，含本文档与计划文档第 7 节
实施记录）；经 scp 同步至 devs 源码树编译（cargo -j4、离线），本地与
devs 的 rustc 均为 1.100.1（20ddd0171 2026-11-25）。

### 10.1 测试条件

- 执行机 devs：Ubuntu 18.04.5、内核 4.15、2×Xeon E5-2667 v3（32 逻辑
  CPU，支持 AVX2）、31GB 内存、/data 9.1TB（机器规格详见
  docs/dev/devs/README.md）。该机为共享机（常驻他人服务，构建与基准
  互斥），墙钟含环境噪声，CPU 界指标（insert/resolve 毫秒）优先用于
  归因。
- 夹具 fixture-m3：5,000,000 顶点、检查点 5,000,000 边、WAL 尾
  500,000 边（探针实测条目 500,006），整库 868MB。每轮以 cp -a 全新
  副本开测（开测会发布恢复检查点并改写树结构，原夹具从不直接开测）：
  一份在 /dev/shm（tmpfs 16GB），一份在 /data 磁盘。基线环境 sdb
  单次同步 26ms 在 devs 无同类盘，故两类介质各测一次打开墙钟；/data
  盘同步延迟未单独测量，以回放 insert_ms 的 CPU 界证明无逐行同步。
- 预算与门限：内存预算 64MB；打开 ≤240s；稳态登记（heap 类别总和
  与 mapped 采样取大）≤512MB；打开后立即写可用；边计数精确；
  VmHWM 只记录。稳态采样窗为打开完成后 ≥50s（open_watch 口径）。
- 工具：examples/debug 的 open_watch（release 构建，WATCH_MODE=idle、
  WATCH_SECS=65~70、WATCH_BUDGET_MB=64、WATCH_STEADY_LIMIT_MB=512，
  LINKRS_RECOVERY_PHASES=1 开阶段剖分）与 batch_delete_timing
  （DEL_COUNT=20000、DEL_BUDGET_MB=64、DEL_SEED=424242；全表扫描
  收集后确定性乱序，一次批量删除并验证抽样键消失）。

### 10.2 实测结果

| 指标 | tmpfs 副本 | /data 盘副本 | 第 9 节基线对照 |
|---|---|---|---|
| 打开耗时（含回放与恢复检查点） | 27.8s | 28.5s | 44.9s（tmpfs） |
| 回放分段 | insert 8.95s，resolve 1.08s | insert 8.63s，resolve 1.07s | insert 20.0s，resolve 1.3s |
| shell 物化 / 缓存命中 | 246 / 131 | 246 / 131 | 246 / — |
| 溢写组数 | 0 | 0 | 0 |
| 阶段登记 | 加载后 1.51GB，回放后 2.48GB，恢复检查点后 2.57GB（峰值入账同值） | 1.51GB / 2.48GB / 2.57GB | 无阶段数据 |
| 稳态登记常驻 | 244MB，通过 | 180MB，通过 | 307MB，通过 |
| 稳态 VmRSS | 509MB | 443MB | 572MB |
| 未登记差额（分配器滞留等） | 约 266MB | 约 265MB | 266MB |
| VmHWM（只记录） | 2.33GB | 2.32GB | 2.33GB |
| 打开后立即 20k 批量删除（64MB） | 成功，10.6s，拒绝计数 0 | 未测（同副本已用于打开复测） | 64MB 下被准入拒绝，未测 |
| 连续二次打开 | 均成功（9.2s、9.2s） | 均成功 | — |

说明：批量删除 10.6s 的条件是打开后立即执行且壳缓存为冷（此前刚做
5,000,000 边全表扫描收集，耗时 50.3s），与第 9 节 1.59s（8GB 预算、
稳态后执行）条件不同，不可直接比；本轮关键结论是 64MB 紧预算下删除
不再被准入拒绝（第 9 节该项为被拒）。全量边计数 5,500,000 本轮未在
夹具上重跑计数查询，精确性由尾巴条目数（500,006）、回放插入计数
（500,000）与新增集成测试 wal_tail_edge_replay_restores_exact_counts
覆盖；进程级 kill 中点矩阵沿用第 9 节结论（本轮未重跑杀进程矩阵）。

### 10.3 回归测试（devs，debug 构建）

- linkrs-storage 库 1516 通过，含新增：回放窗口跳过表 WAL 追加、批量
  存在性、壳缓存按需驱逐、溢写阈值校准翻转点、pinned 侧车缺失仍打开、
  checkpoint.meta 派生侧车缺失容忍与收集排除。
- linkrs-sync 库 44 通过，含整库重定位迁移用例；悬挂清单用例期望随
  load_latest 内联清扫更新。
- linkrs-transaction 库 313 通过。
- 集成：checkpoint_reopen_cycles 5（含新增 wal_tail 尾巴重开计数）、
  wal_recovery 7、persistence_recovery 5 全过。
- cargo check 通过：根 crate linkrs、linkrs-query、linkrs-api、
  linkrs-storage、linkrs-sync。

### 10.4 本轮确证与处置（N7 及两处新教训）

- N7 根因确证：第 9 节记录的 id.snapshot ENOENT 砖化并非 stat-then-open
  竞态，而是 checkpoint.meta 清单登记了派生文件
  data/vertices/label_1/shard_0/id.snapshot（499,982 字节）；上一开的
  分片加载中 prune_tampered_sidecars 删除该文件后，下一开的
  verify_checkpoint_files 以 fs::read 的 ? 直接传播 ENOENT 拒绝打开
  （strace 唯一失败点：columns.bin 读取后打开 id.snapshot）。修复：
  派生侧车在 checkpoint.meta 收集时不再入清单，在校验时缺失或漂移只
  告警丢弃（权威文件仍严格失败）；分片侧快照/版本链侧车的
  stat-then-open 竞态亦改为缺失静默。修复后连续二次打开通过。
- 共享探针缓存教训：needs_recovery 与溢写估算共享尾巴探针缓存若跨
  同进程开/闭周期存活，会返回陈旧 last_lsn 使整库不恢复（由
  hard_band_still_rejects_after_budget_shrink 用例精确定位）；改为
  单次使用语义（估算消费、负判定清除）。
- 副本污染观察（未修，仅记录）：tmpfs 副本经一轮批量删除会话后，
  再开测稳态登记停在 1.87GB 不回落，而全新副本同口径为 244MB 通过。
  疑与检查点树同活树硬链接文件在会话内被改写、或版本链 sidecar
  恢复后列 chunk 不可驱逐有关；原夹具未受影响（所有开测均在副本）。
  复测副本已删除释放空间，该观察建议后续单独立项核查硬链接树的
  变更隔离。

### 10.5 证据索引

- devs 日志：openwatch-followup-tmpfs.log、openwatch-followup-data.log、
  batchdel-followup-tmpfs.log、test-followup2.log、test-followup3.log、
  test-followup4.log、check-followup-final.log、build-tools-followup.log，
  均在 /data/kkkqkx/linkrs/ 下。
- 阶段剖分原始行（tmpfs 全新副本）：before_replay
  tail_entries=500006 registered_bytes=1509217326；after_replay
  registered_bytes=2475287162；after_checkpoint
  registered_bytes=2571340666 peak_bytes=2571340666；稳态
  registered=244117kB（门限 524288kB，PASS）。
- 夹具：/data/kkkqkx/linkrs/fixture-m3/db（原始件，本轮未直接开测）。
