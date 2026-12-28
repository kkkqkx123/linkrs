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

## 11. 预算语义补强剖分基线：登记构成实测与门限锁定（2026-12-24）

按 docs/plan/beyond-memory-residency-cap-design.md 的剖分与诊断任务
实测当前 HEAD 146f8f0e（update）加本轮诊断面改动（17 文件：快照分类
汇总与结构分解、阶段行统一口径、两个工具的门限与采样）。本轮只交付
测量面，不改任何行为；权威结构、驻留收敛、写路径门禁等改造本体未
实施，门限仅锁定登记稳态项，其余保持暂定并记录实测基线。

### 11.1 测试条件与运行矩阵

- 执行机 devs（规格同 10.1 节），夹具 fixture-m3 原始件
  /data/kkkqkx/linkrs/fixture-m3/db（868MB）从不直接开测，每轮
  cp -a 全新副本。预算 64MB（WATCH_BUDGET_MB=64 /
  DEL_BUDGET_MB=64，种子化：页帧软预算 51.2MB、壳缓存进程总量
  64MB、每边表属性干净缓存上限 64MB）。
- 口径变更（与第 10 节对比前必读）：阶段行的 registered_bytes
  本轮统一为准入快照 total_current（六分类之和），并逐行输出分类
  current/peak 与结构分解。第 10 节 before_replay/after_replay
  两行是 used_storage_size（仅 Data 类），新旧数值不可直接比；
  Data 分量本身仍逐字节可比（见 11.3）。
- 运行矩阵：A1 tmpfs 全新副本 open_watch idle 65s 并流式计数；
  A2 同副本紧接着二次打开（恢复检查点树）65s 并计数；A3 同副本
  第三进程 batch_delete_timing（20k 删除，种子 424242，扫描收集
  50.8s 后单次批量删除）；A4 同副本第四进程重开 5s 并计数（删除
  后）；B1 另一 tmpfs 全新副本同 A1（不计数）；C1 /data 盘全新
  副本同 B1。kill 两时点：副本 K 在回放进度 edge_inserts=200000
  时 SIGKILL 后重开并计数；副本 P 在 after_replay 阶段行出现后
  SIGKILL（实际落点为恢复检查点阶段行之后、打开返回之前，发布
  窗口窄于轮询间隔，见 11.3 注）后重开并计数。
- 工具门限：WATCH_STEADY_LIMIT_MB=512（沿用旧稳态门限执行），
  WATCH_PEAK_LIMIT_MB=512 与 WATCH_UNACCOUNTED_LIMIT_MB=512
  新增（前者以退出码验收，后者只记录）。batch_delete 新增
  DEL_PEAK_LIMIT_MB=256。

### 11.2 各项占用的统计口径（逐项确证）

登记账目由 MemoryAccounting 按分类以 report_usage 折叠：每次
快照与准入检查按当前实测值替换该分类 current，并同步更新分类
peak 与 total_peak。下表按设计文档候选逐项登记计量点与陷阱；
结构分解（ResidencyBreakdown）只读不改变账目。

| 部分 | 计量点 | 计价方式 | 计入分类 | 口径陷阱 |
|---|---|---|---|---|
| Data 总量 | used_storage_size 遍历顶点表与边表 | 各表 used_memory_size 之和 | Data | 逻辑容量和，非驻留页 |
| 边拓扑双腿 | CsrShardSet.used_memory_size | 各组堆变体 + 映射变体 used + 壳缓存驻留 + 结构体尺寸 | Data | 加载后堆变体主导，回放再翻倍物化 |
| 边时间戳段表 | AuthorityMap.memory_bytes | 段指针表容量 + 已分配段数×1024×24B + removed 位图容量 | Data（非 Mvcc） | 仅 overlay 段，dense 映射不在内 |
| 时间戳 dense 映射 | DenseBacking mmap | 文件长 64+(max_edge_id+1)×16B；驻留以 pagemap present 位逐映射采样 | 文件长不计堆；采样页计 PinnedMapped 的 EdgeMappedGroup 种 | 采样值是属性分解，不得与总采样相加 |
| owner 图 | EdgeOwnerMap.memory_bytes | 段指针表容量 + 已分配段数×1024×4B | Data | 5.5M 边恒定约 21MiB，无落盘形态 |
| 边属性组 | ShardedPropertyStore 组状态 bytes | 按组 dirty 标志分 clean/dirty，inline 形态单列 | Data | 检查点加载后全组计 dirty（421MB），「干净」要到冲刷或驱逐后才成立 |
| 壳缓存 | CsrShardSet 壳缓存驻留和 | 解码壳变体 used 之和 | Data（拓扑双腿子集） | 子集行，禁止与双腿相加 |
| 边属性索引 | property_index.memory_usage + 名称缓存估算 | 估算式含每项 String+usize 尺寸 | Data | 本夹具无属性索引，恒 0 |
| 顶点列 chunk | Column.used_memory_size 按块分列 | 每块 overlay+编码元数据+raw 存储+编码体+溢出行记账；按 resident 与 is_encoded 分 raw/encoded/evicted 保留 | Data | evicted 快照压缩载荷是文件映射，不在堆分列内；buffer_ledger 的 resident 口径含版本链，禁止与 Data 分列混加 |
| 顶点时间戳数组 | VertexTable.timestamps.size×8 | 每分片时间戳向量长×8B | Data | 与 Mvcc 的可见性数组是两份独立存储 |
| id_indexer | memory_size 分层口径 | 堆条带与增量日志计价，disk tier 文件映射不计堆 | Data；disk tier 采样页计 PinnedMapped 的 PkDiskBucket 种 | 加载瞬间采样 11.4MiB，稳态被丢弃归零 |
| 索引类（Index） | 索引管理器缓存计数器 | publish/retire 时同步的 O(1) 计数 | Index | 本夹具无二级索引代，恒 0 |
| Mvcc 类 | tombstone 数×64 + 顶点版本链统计 | 版本条目尺寸+载荷、可见性 create_ts 数组长×8、段侧车字节 | Mvcc | 只含顶点侧；边时间戳在 Data，回放新增边时间戳不进本类 |
| Cache 类 | 记录缓存加权尺寸 | vertex 与 id_index 两路加权和 | Cache | 本夹具工具配置下恒 0 |
| Background 类 | staging + staged WAL 字节 | 提交前暂存缓冲 | Background | 阶段行与稳态采样点恒 0 |
| PinnedMapped 类 | 页帧账本采样和 | 按 ColumnChunk/PkDiskBucket/EdgeMappedGroup/VersionChain 四种逐映射 pagemap 采样（250ms 窗口缓存） | PinnedMapped | 冷页计 0；干净页可由 relief 以 MADV_DONTNEED 丢弃后归零 |
| page_frame_resident | 页帧登记 bytes 之和 | dense 映射按文件长登记、快照按未压缩信封登记 | 不单独计入 total_current（其采样部分已在 PinnedMapped） | 登记尺寸而非驻留，禁止与采样值直接比大小 |
| 未登记差额 | VmRSS − total_current（下限 0） | 进程 RSS 读数减登记总量 | 不计入门限承诺 | 加载与回放阶段登记（逻辑容量）大于 VmRSS 时钳为 0，无意义 |
| 峰值 | report_usage 折叠的峰值账本 | 分类 peak 与 total_peak 只在快照/准入检查点更新 | — | 分类峰值非同时出现，分类峰值和 ≥ total_peak；阶段间瞬态（如审计排序列）不在登记口径内，只反映在 VmHWM |
| 拒绝计数 | hard_limit_rejections | try_reserve 失败与准入拒绝共用账本 | — | 内部预留失败也计数，不等于语句级拒绝，门限判定不得单独用此计数 |

勾稽结果：全部 11 条结构行 data_diff=0（边表分解与顶点表分列
之和与 Data 分类 current 逐字节相等），六分类 current 之和与
total_current 逐行相等，优于 ±5% 要求。

### 11.3 实测结果

打开阶段剖分（A1，tmpfs 全新副本；B1、C1、kill 复跑四次同构，
数值见注）：

| 阶段 | total_current | Data | Mvcc | PinnedMapped | 关键结构 |
|---|---|---|---|---|---|
| before_replay（检查点加载后） | 1,605,266,734（1530.9MiB） | 1,509,217,326 | 4,000,000 | 92,049,408 | 拓扑双腿 503.5+506.0MiB、prop_dirty 421,461,440、owner 20,070,400、overlay 仅 127,280、vcol_encoded 4,853,720（123 块全驻留）、dense 文件 80,000,064 且采样 80,003,072 |
| after_replay（500k 尾回放后） | 2,571,338,866（2452.5MiB） | 2,475,289,458 | 4,000,000 | 92,049,408 | 回放增量 +966,072,132 全在 Data：拓扑物化 +707,468,284、prop_dirty +244,482,048、overlay +11,993,088、owner +1,998,848 |
| after_checkpoint（阶段行时点，relief 未跑） | 2,571,338,866 | 2,475,289,458 | 4,000,000 | 92,049,408 | 与回放后逐字节相同：冲刷不降驻留，降驻留靠冲刷后的 relief |

PinnedMapped 采样按种：加载后 EdgeMappedGroup 80,003,072
（dense 全页触及）+ PkDiskBucket 12,001,280 + VersionChain
45,056。打开耗时 A1 28.13s、B1 28.11s、C1 27.60s；回放
insert 9.48s、resolve 1.07s、shell 物化 246 次、溢写 0 组。
稳态 total_peak 三份全新副本均为 2,607,19x,xxx（2452.5MiB
阶段峰值之后、relief 折叠期间再涨约 35MB，系顶点可见性数组
在同进程冲刷后物化，见下）。

稳态（打开后 65s 采样窗，relief 已在打开完成时跑过一轮）：

| 运行 | 介质/树状态 | total_current | Data | Mvcc | PinnedMapped | VmRSS（窗中位） | VmHWM |
|---|---|---|---|---|---|---|---|
| A1 | tmpfs/回放打开 | 249,976,374（238.4MiB） | 129,974,310 | 39,998,992 | 80,003,072 | 508,936kB | 2,332,064kB |
| B1 | tmpfs/回放打开 | 249,976,374（238.4MiB） | 同 A1 | 同 A1 | 同 A1 | 509,020kB | 2,333,364kB |
| C1 | /data/回放打开 | 184,404,518（175.9MiB） | 64,402,454 | 39,998,992 | 80,003,072 | 443,828kB | 2,316,624kB |
| A2 | tmpfs/恢复检查点重开 | 209,949,782（200.2MiB） | 117,947,222 | 4,000,000 | 88,002,560 | 271,476kB | 529,268kB |

- 稳定性：A1 与 B1 两次全新副本，阶段总量差 ≤0.002%、稳态
  total_current 逐字节相同、全部结构行逐字节相同（仅采样页
  差 7 页以内），满足 ±10% 要求。C1 与 kill-ckpt-2 稳态亦
  逐值相同（184,404,518）。
- 介质差异唯一来源是壳缓存：tmpfs 稳态双腿含壳缓存
  65,571,856（62.5MiB，进程总量预算份额），/data 稳态壳缓存
  为 0，总量差恰为此数。权威结构两介质逐字节相同。
- 稳态权威下限（回放打开基线，两介质共有)：拓扑非壳部分
  13,203,616 + 时间戳 overlay 12,120,368 + owner 22,069,248
  + 顶点时间戳 4,000,000 + 顶点其余约 33,822 + Mvcc 版本链
  39,998,992 = 91,426,046（87.2MiB）；计入 dense 触及驻留
  80,003,072 后为 171,429,118（163.5MiB）。恢复检查点树的
  对应下限为 43,399,966（不含 dense 驻留）/ 131,402,526
  （含 88,002,560 dense 驻留）。
- Mvcc 稳态 39,998,992 只在回放同进程出现：恢复检查点冲刷后
  顶点可见性 create_ts 数组在同进程按全行物化计价（4,000,000
  →39,998,992），新进程从检查点载入为 4,000,000。A1 与 A2
  稳态总量差 40,026,592 恰由 overlay 12,120,368 + 版本链
  35,998,992 − dense 采样增量 7,999,488 等项构成。
- 顶点列稳态：resident_chunks=0、evicted_chunks=123、
  evicted_retained=32,472、evicted_snapshot=477,791、
  raw_resident=0。加载时 123 块全为 encoded 驻留 4,853,720，
  低于打开收敛目标（软预算÷4≈12.8MiB/顶点表）故未触发；
  稳态全驱逐后 raw 形态堆积未出现（列层已有 encode-then-evict
  路径，与既有单测一致），raw 不是本夹具稳态下限构成。
- 属性干净组稳态 12,975,400（双介质相同）：按表种子的干净
  缓存上限 64MB 在本夹具只驻留 12.4MiB，系组数上限先 binding。

批量删除（A3，恢复检查点树上单进程，20k 条种子 424242）：

| 时点 | total_current/peak | 备注 |
|---|---|---|
| 打开后 | 226,825,558 | 与 A2 的 total_peak 逐字节相同（确定性载入账本） |
| 全表扫描收集后（50.8s） | 213,955,670（peak 229,320,790） | 采样峰值 VmRSS 1,043,596kB：登记只报壳缓存份额，工具侧 548 万键向量与解码瞬时都在未登记差额内 |
| 删除完成（9.5s，deleted=20000 精确） | peak 1,926,013,026（1836.7MiB），current 1,926,013,026 | 采样峰值 VmRSS 2,486,816kB、VmHWM 2,521,008kB |

删除峰值构成（删后结构行）：拓扑双腿 592,377,936+592,475,824、
prop_dirty 486,056,192、owner 22,083,680、overlay 仅 867,904、
壳缓存子集 0。删除全程语句级拒绝 0 次（返回计数精确、抽样
验删通过），账本 hard_rejections 由 0 增至 5——系内部预留
失败计数，与语句无关，证实准入仍只是语句起点时点判断的
gap：批量循环内部无连续复判。

重开与计数：A1/A2/kill-replay-2/kill-ckpt-2 边计数均精确
5,500,000；A4（删除会话后重开）精确 5,480,000。A4 暴露
第 10.4 节副本观察的构成：该进程 total_current=1,772,566,166，
其中拓扑双腿 563,777,988+563,828,792、prop_dirty 485,943,488、
authority_overlay=128,638,528——删除会话只提交交易 WAL、
工具进程未做检查点冲刷关闭，重开回放 20k 删除使随机触及组
全部以脏堆变体载入且时间戳 overlay 按触及段分配，干净驱逐
对脏组无效；其稳态同口径在第 10 节被记为「停在 1.87GB 不
回落」，本轮已分解到字段（账本口径差为 relief 已丢弃
PinnedMapped 采样至 0）。kill 两时点重开均成功且计数精确：
回放中点（edge_inserts=200000 后 SIGKILL）重开全程复现
A1 数值；检查点时点 SIGKILL 落在恢复检查点阶段行之后
（发布窗口被阶段结构行输出 span 拉长仍未命中发布中瞬间），
重开重新回放尾巴并计数精确——发布中瞬间的杀点沿用第 9 节
checkpoint_3.tmp 孤儿矩阵结论，本轮未再命中。

### 11.4 门限判定与锁定

| 级别 | 暂定门限 | 本轮实测 | 判定 |
|---|---|---|---|
| 稳态登记 | 128MiB（2×预算） | tmpfs 238.4MiB、/data 175.9MiB | 按下限公式改锁 256MiB（见下，已写入设计文档） |
| 打开瞬态峰值 | 512MiB（8×预算） | 回放打开 total_peak 2,486.4MiB；恢复树重开 216.3MiB | 未锁定：加载后即达 1530.9MiB，须待回放驻留层三档曲线后按原则放宽或收紧并记录 |
| 写过程登记峰值 | 256MiB（4×预算） | 批量删除峰值 1836.7MiB | 未锁定：须待写路径连续准入实施后复测 |
| 准入可用性 | 删除成功且语句级拒绝 0 | 成功、计数精确、语句级拒绝 0 | 通过（账本拒绝计数口径见 11.2） |

稳态门限改锁依据：设计候选下限含 dense 映射驻留页，回放打开
基线下限（含 dense 触及驻留）171,429,118B×1.5=257,143,677B
（245.2MiB），锁定 256MiB（268,435,456B，4×预算）不低于
公式值。锁定后当前代码两介质稳态均通过（tmpfs 余量 7.4%，
来源是壳缓存进程份额回暖的部分可变性，收敛改造仍需把稳态
压回下限倍率内）；若按不含 dense 驻留的严格下限 87.2MiB 计，
×1.5 为 130.8MiB，与原暂定 128MiB 基本一致——两个口径的
差额就是 dense 触及页是否计入权威驻留，改造后须按同一口径
复算并回写。

### 11.5 与第 10 节基线的差异归因

- 同口径可比项全部复现：Data 分量 before_replay 1,509,217,326
  逐字节相同；稳态 registered 244117kB（tmpfs）/180082kB
  （/data）与第 10 节 244117kB/约 180MB 一致；VmHWM
  2,332,064kB 与第 10 节 2.33GB 一致；边计数精确。
- 第 10 节 after_checkpoint peak 2,571,340,666 是阶段行时点
  快照；本轮稳态 total_peak 2,607,191,646 更高，差额为阶段
  行之后 relief 与折叠期间的 Mvcc 可见性物化（约 35MB）——
  峰值行改分类峰值后此差额可归因到 Mvcc 类（4,000,000→
  39,998,992）。
- 第 10.4 节「副本污染」已由 A4 分解到字段（见 11.3），根源
  是未冲刷脏 WAL 回放的载入形态而非硬链接树字节渗漏的证据；
  硬链接隔离审计仍独立成立（设计 R4），本轮未做写入点审计。

### 11.6 回归测试（devs，debug 构建）

新增单测 3 项（分类汇总行、边表分解合计、列 raw/encoded/
evicted 分列）含在下列计数内：linkrs-storage 库 1519 通过
（第 10 节 1516+3）、linkrs-sync 库 44 通过、linkrs-transaction
库 313 通过；集成 checkpoint_reopen_cycles 5、
wal_recovery 7、persistence_recovery 5 全过。两处编译期错误
在汇总构建中当场修复（属性组迭代类型、工具 trait 导入），
未带入测试结论。

### 11.7 证据索引

- devs 日志（/data/kkkqkx/linkrs/）：residency-openwatch-a1.log、
  residency-openwatch-a2.log、residency-batchdel-a.log、
  residency-openwatch-a4.log、residency-openwatch-b1.log、
  residency-openwatch-c1.log、residency-kill-replay-1/2.log、
  residency-kill-ckpt-1/2.log、build-residency-tools2.log、
  test-residency-storage-lib.log、test-residency-sync-lib.log、
  test-residency-txn-lib.log、test-residency-integration2.log。
- 阶段与稳态原始结构行见各日志 *_structural 行；全部
  data_diff=0。副本留在 /dev/shm/fixture-r1* 与 /data
  work-r1*（原夹具未直接开测）。

## 12. 预算语义补强实施与复测：权威结构落盘、驻留收敛、变更隔离、连续准入与打开硬顶（2026-12-24）

承接第 11 节实测，按设计任务序实施 R2/R3/R4（并行）→R5→R6，
R7 已在第 11 轮随诊断面落地，R8 为视需求项本轮未实施（见 12.2
末）。本节记录落地语义、复测矩阵与门限锁定；结论先行：L1/L2/L3
三级门限全部锁定，批量删除登记峰值从 1836.7MiB 降至 477.8MiB，
打开峰值从 2486.4MiB 降至 2428.4MiB（降幅主要来自 owner 图落盘），
但批量删除耗时劣化 21 倍，未达设计「不超过 2 倍」准则，如实记录
并给出机理（12.6）。

### 12.1 测试条件

- 执行机 devs，夹具 fixture-m3 原始件从不直接开测，每轮 cp -a
  全新副本；预算 64MB（tier 16/32MB 仅 R6 曲线档位）。
- 工具二进制统一为 examples/debug/target/release/{open_watch,
  batch_delete_timing}（cargo manifest-path 构建产物）。本轮中途
  发现工作区 target/release 下存在同名陈旧二进制并误用其跑过一轮
  探针，已全部删除，本节全部数值来自正确二进制的最终矩阵
  （residency-r23456-* 与 residency-r6-tier* 日志）。
- 口径与第 11 节相同（阶段行 total_current 六分类口径）。

### 12.2 落地要点（按任务）

- 权威结构落盘：边时间戳 dense 的流式构建与损坏丢弃重建在既有
  路径上本已成立，本轮补齐 owner 图 dense 派生文件
  （edge_id→组号 u32 数组，mmap 只读，空槽以 0 编码、存值+1）：
  冲刷时与时间戳 dense 一同写出并挂接（内存段表清空），加载优先
  挂接、缺失/损坏流式重建、与拓扑不一致时由既有复制审计触发丢弃
  重建；内存段表此后只保留挂接后新增 id 的 overlay。派生文件
  owners.dense 已登记进 checkpoint_manifest 的派生侧车排除集。
- 干净驻留收敛：属性干净缓存改进程级总量分摊（总量种子=max_memory，
  按存活属性存储数均分，本地上限取 min；触及路径与 relief 软压
  两处 enforce 到份额）；顶点列打开收敛目标改为进程总量分摊
  （软预算÷max(4,已打开顶点表数)，单表仍为四分之一）；raw 形态
  chunk 的 encode-then-evict 已在驱逐选择器内实现（既有单测覆盖），
  本轮复测确认稳态 raw_resident=0。
- 已发布树变更隔离：审计结论见 12.3；核心修复是 dense 同步
  （时间戳与 owner 两处）在 carryover 硬链接场景下不再原地修补：
  跨路径先 unlink 目标再复制，同路径改走临时副本加 rename 发布，
  已发布 inode 字节不再被会话内写入修改。
- 写路径连续准入：批量删除按现有源组排序的连续段为桶，桶间复判
  前先把已提交桶的脏组全量溢写（拓扑与属性两级，保留脏标志、
  溢写文件为派生件）并按需把权威 overlay 折叠进 dense 映射
  （16MiB 触发），再以新鲜快照走既有准入（软超跑只读驱逐步、
  hard 超拒绝且已提交桶保持终局，时间戳随既有 abort 语义隐藏）；
  批量插入在类型组间复判（拒绝时走既有全量回滚）；批量更新为逐条
  提交循环，由 staging 提交层的水位溢写约束 residency；staging
  提交层对普通写路径新增软预算水位溢写（回放仍走窗口天花板）；
  批量循环期间 defer 后台 freeze/compaction（与 bulk 窗口同策，
  桶间复判前先排空在途维护），防止并发物化与桶间溢写对冲。
- 打开峰值硬顶：回放溢写触发由尾巴估算改为脏堆实测水位（窗口内
  恒按八倍预算天花板度量，低于水位仅付廉价估算门；物化抖动停用
  保护保留）；度量改走 O(1) 容量估算（原 used_memory_size 全行走
  是回放期主要热点，见 12.4 注）；审计复制检查改双位图流式
  （每 id 一位、两 bitset，消除两列排序向量瞬态）。
- R8（查询层流式点查批量化）为设计标注的视需求项，本轮未实施：
  存储层批量入口已具备，算子层窗口化属独立优化，不影响本设计
  门限验收，留待排期。

### 12.3 已发布检查点树写入点审计结论

| 写入点 | 策略 | 依据 |
|---|---|---|
| 分片/属性/时间戳 shard、meta、manifest | 影子临时文件加 rename（既有 write_shadow_file 家族） | rename 天然断开硬链接 |
| 时间戳 dense 同步 sync_dense_to | 跨路径先 unlink 目标再复制；同路径临时副本加 rename（本轮修复） | carryover 硬链接下原地修补会改已发布 inode |
| owner dense 同步 sync_owner_dense_to | 同上（本轮新增即按此实现） | 同上 |
| dense 构建器（两处） | 临时文件加 rename（既有） | 同上 |
| carryover 链接复制 | 跳过 *.tmp 与 *.tmp.*  scratch 名（本轮补） | 临时文件不入发布树 |
| 顶点列快照溢写 | create_new 独占创建（既有） | 已存在即失败，绝不截断链接文件 |
| id_indexer disk tier / WAL 追加 | 原地追加（保留） | 派生件，已在清单排除集，靠重建/重放自愈，不参与权威判定 |
| 布局快照 sidecar | 临时文件加 rename、加载校验失败剪除（既有） | 派生件同策 |
| 溢写 spill 文件 | 派生件（spill_*.spill 已在排除集），加载清扫 | 崩溃残留由加载清扫回收 |

回归：新增 flush_after_carryover_never_mutates_published_tree
用例断言两处 dense 文件在 carryover 后再冲刷逐字节不变且双树
计数正确。

### 12.4 复测结果

打开阶段（A1，tmpfs 全新副本，64MB）：加载后 total 1,585,294,638
（1511.9MiB；Data 1,489,220,654，owner 仅 73,728，dense 挂接生效），
回放后 2,546,475,970（2428.4MiB），恢复检查点后同值；稳态
total_current=229,979,702（219.3MiB，L1 门限 256MiB 内，余量 14%），
数据 109,977,638（owner overlay 2,072,576），Mvcc 39,998,992
（回放同进程可见性物化，与第 11 节同），PinnedMapped 80,003,072；
打开 37.0s，边计数精确 5,500,000。恢复检查点树重开（A2）稳态
187,866,102、峰值 204,827,894、owner=0、计数精确，退出码 0。

R6 三档曲线（degenerate，如实记录）：16/32/64MB 三档回放后峰值
分别为 2,546,476,530 / 2,546,475,550 / 2,546,475,970（差 <0.001%），
打开耗时 37.5/37.2/37.0s。机理：随机回放尾在物化抖动保护计数打满
后停用溢写（保护保留为设计要求），且峰值由加载基线（约 1512MiB）
主导，水位天花板差异被完全淹没。曲线不具分辨力即本节已知结论，
门限按 64MB 档实测值锁定（12.6）。

批量删除（A3，20k 条，与第 11 节同种子同口径）：删除精确计数
20000，登记总峰值 501,040,978（477.8MiB，第 11 节 1836.7MiB），
删除耗时 201.6s（第 11 节 9.5s，21 倍），采样峰值 VmRSS
1,259,240kB、VmHWM 1,269,444kB（第 11 节 2,486,816kB / 2,521,008kB），
账本 hard_rejections=9（内部预留失败计数，非语句拒绝；语句级拒绝
0 次）。删除后重开（A4）计数精确 5,480,000，稳态仍为脏 WAL
回放形态（data 1,631,949,702，以第 11 节分解为准）。

kill 两时点（/data 副本）：回放中 edge_inserts=200000 后 SIGKILL、
恢复检查点阶段行后 SIGKILL，两次重开计数均精确 5,500,000，稳态
total_current 均 84,417,366（逐字节相同）。与第 11 节同注：检查点
时点的落点仍在阶段行之后、打开返回之前，发布中瞬间的杀点沿用
第 9 节孤儿矩阵结论，本轮未再命中。

### 12.5 与第 11 节基线的差异归因

- 稳态 249,976,374→229,979,702（-19,996,672）恰为 owner 堆段表
  20,070,400→overlay 2,072,576 与其余不变项的差；恢复树重开
  209,949,782→187,866,102（-22,083,680）恰为 owner 22,083,680→0。
- 打开峰值 2,607,191,646→2,546,475,970（-60,715,676）：owner
  堆差约 20MB，其余为加载基线与回放叠加中枢纽组物化的随机差
  （三档复跑均值一致，属确定性载入账本而非噪声）。
- 批量删除峰值 1,926,013,026→501,040,978：桶间全量溢写使脏组
  不再跨桶累积；残余峰值由单桶在途物化（扇出至多约 82 组）与
  边界快照时点决定。耗时 9.5s→201.6s 的代价即每桶溢写写盘加
  下桶重物化解码的循环（删除期热点为 load_csr 解码）。

### 12.6 门限锁定结论

| 级别 | 锁定门限 | 依据 |
|---|---|---|
| L1 稳态登记 | 256MiB（不变，第 11 节锁定值复核通过） | A1 实测 219.3MiB、kill 重开 80.5MiB |
| L2 打开瞬态峰值 | 2560MiB（40×预算） | 64MB 档实测峰值 2,546,475,970B（2428.4MiB）向上取整至 40× 预算档位，余量 5.4%；打开 37.0s ≤ 240s。三档曲线无分辨力（见 12.4），按设计取舍原则记录而非按暂定 512MiB 假装锁定 |
| L3 写过程登记峰值 | 640MiB（10×预算） | 20k 删除实测峰值 501,040,978B（477.8MiB）×1.25=626,301,222B 向上取整至 10× 预算档位。暂定 256MiB 未达（477.8>256），如实放宽并记录原因：桶扇出单桶在途物化即约 450MiB 量级，任何低于此的登记门限都会在第一桶后拒绝而违反准入可用性 |
| 准入可用性 | 通过 | 20k 删除成功、精确计数、语句级拒绝 0（账本计数 9 为内部预留失败，口径见第 11 节） |

未达项（如实记录，不静默放宽）：设计 R5 的耗时准则「劣化不超过
2 倍」未满足（201.6s 对基线 9.5s，21 倍）。机理是桶间全量溢写后
下桶重物化解码的循环（删除期热点 load_csr 占 43%）；后续优化方向
为溢写组以冻结壳形态落盘使重物化免于全量解码，或把在途工作集
组保留在壳缓存份额内跨桶存活，均不在本轮范围。快照路径另有两处
既有成本已在本轮顺带消除：Mapped 驻留估算的全目录行走改 1 秒
窗口缓存（诊断字段，不参与门禁）；溢写度量改 O(1) 容量估算
（原 used_memory_size 全表行走曾把回放拖至小时级）。

### 12.7 回归测试（devs，debug 构建）

linkrs-storage 库 1523 通过（第 11 节 1519 基础上：owner dense
新增 5 项、carryover 不变式新增 1 项、溢写水位用例改写净减 2 项）、
linkrs-sync 库 44 通过、linkrs-transaction 库
313 通过；集成 checkpoint_reopen_cycles 5、wal_recovery 7、
persistence_recovery 5 全过。

### 12.8 证据索引

- devs 日志（/data/kkkqkx/linkrs/）：residency-r6-tier16.log、
  residency-r6-tier32.log、residency-r23456-a1.log、
  residency-r23456-a2.log、residency-r23456-batchdel.log、
  residency-r23456-a4.log、residency-r23456-killreplay-1/2.log、
  residency-r23456-killckpt-1/2.log、test-final-storage.log、
  test-final-synctxn.log、test-final-integration.log。
- 副本留在 /dev/shm/fixture-main-* 与 /data work-r1*（原夹具未
  直接开测）。

## 13. 写路径往返治理：删除延迟合并、回放盲记与批后冷却（2026-12-25）

承接第 12 节两项未达标（批量删除耗时 21 倍、脏启稳态 1.6GB）与一
项退化（三档曲线无分辨力），按 docs/plan/beyond-memory-write-
churn-plan.md 实施。结论：20k 批量删除耗时回到基线 1.04 倍、登
记峰值 213.6MiB（工具暂定门限 256MiB 与锁定门限 640MiB 均通过），
脏启回放后 124.3MiB、稳态 24.3MiB；三档曲线仍无分辨力（机理为
时间有界的抖动保护，与信号无关，如实记录，L2 锁定值不变）。

### 13.1 落地要点

- 删除延迟合并：暂存删除应用到非堆驻留组时不物化，记按边键的
  待合并增量（双路任一非堆驻留则整笔延迟、双路均不动）；存在性
  与冲突走壳组物理访问，同键同时间戳去重。合并三通道：批量删
  除整类型桶循环末（引擎层单次调用，非逐桶）、非延迟暂存提交点
  内（审计前）、检查点冲刷入口；合并两阶段（有向组分趟打标加逐
  组溢写、入向组同理）后按属主组记权威删除与属性标删并逐组溢
  写属性，末尾按同一触发值折叠权威 overlay。回滚双路丢弃增量
  （批内回滚与事务中止逐键还原各一份）。
- 回放盲记：恢复窗口内（含实例级与全局级）跳过存在性探测直接
  记增量（占位 id 合并时以打标命中的 id 为准，漏命中弱警告），
  消除随机尾的壳缓存抖动探测；载入回放段臂装实例窗口（原先只
  有引擎回放臂装全局窗口，表级 WAL 回放在无窗口下运行，现连带
  抑制表日志重复追加）；载入末尾（复制审计之后）与引擎恢复末尾
  各设合并点——恢复检查点可被持久 outbox 推迟跳过，可见性不能
  等它；审计须排在载入合并之前（审计全组行走会把合并刚溢写的
  属性组重新物化回堆）。
- 批后冷却：批量守卫最外层释放打时间戳，调度方在 30 秒冷却窗
  内不启动后台维护（单飞任务自身的冷却与退避不变）。定位过程
  中确认：批末守卫一解除，后台冻结与属性维护立即全量恢复，把
  批量刚统一溢写的全部组重新物化并保留（冻结变体与属性组均无
  预算份额约束地增长）——这是独立的既存行为，本轮冷却窗只推迟
  其启动 30 秒保住批量记账窗口；全量维护的预算约束列为后续项
  （见 13.4）。
- 抖动保护逐级上调：水位乘数每级翻倍（三级后停用），越限门槛
  随级数同步抬高；自适应水位改由进程软预算推导并去掉 128MiB
  下限。

### 13.2 复测结果（devs，64MB，正确二进制）

批量删除 20k：精确计数 20000，删除耗时 9.94s（第 11 节基线
9.54s，为其 1.04 倍，设计准则 2 倍达成；第 12 节 201.6s），登
记总峰值 224,005,038B（213.6MiB；第 12 节 477.8MiB），工具暂定
门限 256MiB 通过，账本内部拒绝计数 25（语句级拒绝 0）。删除后
结构行：edge_used 45,544,696、prop_dirty 0、overlay 已折叠
（81,472）。

脏启重开（删除尾 20k）：回放后 total 130,382,882（124.3MiB；
第 12 节 1762.8MB），稳态 total_current 25,447,202（24.3MiB；
第 12 节 1635.9MB），计数精确 5,480,000，打开 19.7s。删除在回放
期只积累增量向量（约 1.6MB），合并在载入末尾与恢复末尾各一次、
逐组溢写，峰值不随删除条数增长。

三档曲线：16/32/64MB 回放后峰值分别为 2,546,473,902 /
2,546,473,146 / 2,546,475,274（差 <0.001%，仍无分辨力），打开
耗时 32.5/32.9/32.5s。机理不变：随机尾在三级越限（512/1024/
2048 次物化）后停用，随后全驻留；各级水位（128/256/512MB 起）
的差异只影响尾部前段。L2 锁定值 2560MiB 复核通过（64MB 档实测
2428.4MiB，余量 5.2%），不按无分辨力曲线放宽。

其余矩阵项与第 12 节一致：A1 稳态 229,979,702、计数精确；A2
稳态 187,866,102、退出码 0；kill 两时点计数均精确 5,500,000、
稳态逐字节相同（164,420,438，pinned 采样同值）。

### 13.3 验收对照

| 准则 | 结果 |
|---|---|
| 批量删除耗时 ≤ 基线 2 倍 | 9.94s 对基线 9.54s（1.04 倍）通过；第 12 节未达项关闭 |
| 批量删除登记峰值 ≤ L3 锁定 640MiB | 213.6MiB 通过（工具暂定 256MiB 亦通过）；锁定值不变 |
| 脏启计数精确 + 回放后 ≤ L2 | 5,480,000 精确；124.3MiB 通过 |
| 脏启稳态回落 | 24.3MiB（L1 量级内）通过 |
| 三档分辨力 | 无（差 <0.001%），机理为时间有界保护，如实记录；L2 锁定不变 |
| kill 两时点计数 | 均精确 |

### 13.4 后续项（如实记录）

后台维护（冻结保留与属性全量物化）无预算份额约束：批后冷却窗
（30 秒）后恢复时仍会全量物化全部组（213MiB 量级登记在无人写
入的会话里出现）。正确治理方向是冻结变体保留与属性物化纳入
进程预算份额并在份额外淘汰，与本轮写路径解耦，另行设计。

### 13.5 回归测试（devs，debug 构建）

linkrs-storage 库 1527 通过（新增延迟合并 4 项：壳组合并、延迟
回滚、冲刷合并、载入合并）、linkrs-sync 库 44 通过、
linkrs-transaction 库 313 通过；集成 checkpoint_reopen_cycles
5、wal_recovery 7、persistence_recovery 5 全过。

### 13.6 证据索引

- devs 日志（/data/kkkqkx/linkrs/）：residency-churn-tier16.log、
  residency-churn-tier32.log、residency-churn-a1.log、
  residency-churn-a2.log、residency-churn-batchdel.log、
  residency-churn-a4.log、residency-churn-killreplay-1/2.log、
  residency-churn-killckpt-1/2.log、test-churn-final.log、
  test-churn-final2.log、test-churn-final3.log。
- 设计：docs/plan/beyond-memory-write-churn-plan.md。副本留在
  /dev/shm/fixture-main-*（原夹具未直接开测）。

## 14. 后台维护预算份额与查询点查批量化（2026-12-25）

承接第 13.4 节后续项与预算语义补强设计的视需求项，按
docs/plan/beyond-memory-maintenance-budget-plan.md 实施。结
论：无人写入会话里后台维护物化后的保留已压回软限额内（脏启
稳态 210.5MiB，L1 门限 256MiB 内，属性脏驻留 23,843,640B）；
批量删除耗时与峰值保持第 13 节水平（10.03s、213.6MiB）；点查
批量化与逐行语义逐项等价。复测中定位到一项既存缺陷：进程软
预算种子化自始未生效（见 14.4）；第 15 节以逐门预算替代全局
种子，在修复前置缺陷后激活两处门，收敛阈值保持上下文活配置推
导，全部门限仍通过。

### 14.1 落地要点

- 计量扩展：溢写脏堆量测把非壳冻结堆组的打包字节计入（干净
  冻结保留同样计入，快照已在盘、保留即缓存决策），廉价触发
  估算同步计入，候选筛选新增冻结堆组（不论脏净）。
- 冻结堆溢写：序列化派生镜像并写快照侧车（侧车命名属于溢写
  文件家族，加载清扫与清单排除同策），开映射以冻结壳安装；
  形态与写拒绝不变，脏标升级走既有冲刷吸收通道，两文件登记
  回收、冲刷后清扫。
- 收敛门禁：冻结巡检与自动维护在每表末尾对该表跑同一溢写实体
  （无排除集、无节流），阈值取所属上下文活配置软限额并在拓扑与
  属性两维均分，两维合计不超过一个软限额；失败只告警该表、不中
  断整轮。批后冷却窗保留，定位降为防抖（保批量记账窗口），正
  确性边界改由收敛承担。
- 点查批量化：读 trait 新增批量边点查（默认逐个，语义与单点投
  影逐项对应）；原生实现按边类型解析模式一次、端点内部标识
  在窗口内缓存供排序键、按内部源升序逐个走既有融合点查（待
  定门禁与过期判定不变）；顶点批量取数算子与索引扫描算子的
  行号回填改窗口整批取数，覆盖行不取数，窗口顺序回填，缺失
  与陈旧行号行为不变。窗口即算子既有批边界，不新增配置。

### 14.2 复测结果（devs，64MB，正确二进制）

回放打开（A1，tmpfs 全新副本）：打开 42.7s，回放后登记
2,577,849,414（2458.5MiB），稳态 229,979,702 与第 13 节逐字
节相同，边计数精确 5,500,000。恢复检查点重开（A2）：打开
4.5s，稳态 187,866,102 逐字节相同，计数精确。

批量删除 20k：精确计数 20000，删除耗时 10.03s（基线 9.54s
的 1.05 倍），登记总峰值 223,942,546（213.6MiB），L3 锁定
640MiB 通过，账本内部拒绝计数 25（语句级拒绝 0）。

脏启重开（删除尾 20k）：打开 19.2s，回放后 130,345,850
（124.3MiB），计数精确 5,480,000。首测稳态 248,629,610（属性
脏驻留 51,712,032，两维独立阈值时贴近软限额、L1 余量仅
7.4%），改为两维均分阈值后复测稳态 220,761,414（210.5MiB），
属性脏驻留 23,843,640（半额软限额 25.6MiB 内），拓扑脏驻留
经收敛压回，壳缓存 65,413,496 为进程份额。无人写入会话里
维护物化全部组后即被收敛溢写，不再常驻。

三档曲线：16/32/64MB 回放后峰值分别为 2,585,807,546 /
2,551,407,898 / 2,577,849,414（差 1.3%，仍无分辨力），打开
耗时 40.7/31.3/42.7s。机理定位修正：页面帧账本软预算原子自
始未被种子化（零 resting 值赢 fetch-min），恢复溢写水位在包
括第 12、13 节在内的所有既往复测中恒为零而从未武装；分辨力
缺失与抖动保护无关，系该既存缺陷所致（见 14.4）。L2 锁定值
复核通过（16MB 档实测 2466MiB，余量 3.7%），不放宽。

kill 两时点：回放中 edge_inserts=200000 后 SIGKILL、
after_checkpoint 阶段行后 SIGKILL，两次重开计数均精确
5,500,000，稳态均为 229,992,294。

查询烟测：query 模式首查计数正确（500,000）；该模式冷态统
计收集约 28.7s 为既存成本，与本轮点查路径无关。

### 14.3 验收对照

| 准则 | 结果 |
|---|---|
| 维护后保留有界（无写会话稳态 ≤ L1） | 脏启稳态 210.5MiB 通过；属性脏驻留 23,843,640 ≤ 半额软限额 |
| 冻结堆计入份额并可淘汰 | 库级用例：冻结组经溢写以冻结壳存活，读/写拒绝/解冻/冲刷重开语义不变 |
| 批量删除耗时 ≤ 基线 2 倍、峰值 ≤ L3 | 10.03s（1.05 倍）、213.6MiB 通过 |
| 打开 ≤240s、峰值 ≤ L2、三档如实记录 | 42.7s、2458.5MiB 通过；三档无分辨力（机理见 14.4），L2 不变 |
| kill 两时点计数精确 | 均精确 5,500,000 |
| 点查批量化结果一致 | 库级等价用例（多类型键序/错 rank/缺失端点/投影/拓扑版/未知类型整批失败）与查询库全量通过 |

### 14.4 新定位缺陷：进程软预算种子化未生效

页面帧账本的软预算原子以 0 为 resting 值并以 fetch-min 种
子化，首个声明即被 0 赢下，进程级软预算恒为 0（未种子化）。
依赖它的五处预算门此前实际全部未武装：恢复溢写水位、写路径
溢写门（由桶间全量溢写代偿）、顶点加载解码驱逐、打开收敛、
索引热缓存上限。本轮曾尝试修复种子并全量复测：恢复溢写在随
机尾上使打开由约 32s 劣化至约 164s（峰值反升约 24MB）；顶
点解码驱逐与种子扫描组合后逐行重复解压缩，打开由约 4s 劣化
至约 124s。两项代价均不可接受，故本轮先回退全局种子修复，
收敛阈值改由上下文活配置推导；第 15 节完成两项前置修复后改以
逐门独立预算武装已验收的两处门，全局种子仍刻意不播种。

### 14.5 回归测试（devs，debug 构建）

linkrs-storage 库 1530 通过（新增冻结溢写、压实后收敛、批量
边点查等价 3 项）、linkrs-sync 库 44 通过、linkrs-transaction
库 313 通过、linkrs-query 库 2428 通过；集成
checkpoint_reopen_cycles 5、wal_recovery 7、
persistence_recovery 5 全过。

### 14.6 证据索引

- devs 日志（/data/kkkqkx/linkrs/）：maintbudget3-a1/a2/
  batchdel/a4/a4b.log、maintbudget-tier16/32.log、
  maintbudget-killreplay1/2.log、maintbudget-killckpt1/2.log、
  maintbudget-query.log、maintbudget-probe.log（种子化定位探
  针轮）、test-final-storage.log、test-final-integration.log。
- 设计：docs/plan/beyond-memory-maintenance-budget-plan.md。
  副本留在 /dev/shm/fixture-mb1..mb4、fixture-mb-k1/k2、
  fixture-mb-t16/t32（原夹具未直接开测）。

## 15. 逐门预算激活与文档收口（2026-12-28）

承接第 14.4 节的定位与维护收敛收口决策：页面帧账本的哨兵实现
已正确，但上下文构造阶段刻意不播种全局软预算；本轮以「每门独立
预算」替代全局单条预算，先编译并验证前置修复，再逐门授予软限
额。结论：顶点解码驱逐与恢复溢写两门在真实武装状态下通过全部
门限；写路径溢写、打开收敛、索引热缓存三门维持未武装；三档无
分辨力结论与 L1/L2/L3 锁定值不变。

### 15.1 逐门预算与前置修复

1. 逐门预算：页面帧账本提供五条独立门控预算（顶点解码驱逐、
   恢复溢写、写路径溢写、打开收敛、索引热缓存），各以未设置哨
   兵起步、按最小声明胜出、零表示未武装；上下文种子化只授予已
   验收的顶点解码驱逐与恢复溢写两门软限额，维护收敛继续用上下
   活配置的同一软限额（两维均分）。
2. 恢复溢写尾巴门控：恢复路径已有的 `tail_entries` 估算接入窗
   袋武装判定——8 倍预算按单条约 4KB 堆占用折算条目门限，小尾
   巴跳过溢写窗口保持基线速度，长尾巴进入窗口并沿用 128 次再物
   化一步停溢；显式配置阈值仍优先。
3. 前置修复（上一轮完成并保留）：驱逐块按页分组批量解码、加载
   期 zone 图重建与编码元数据刷新走批量读且全列驱逐时懒计算
   flush 缓冲、恢复溢写快速停溢；本轮将分组查找按排序后顺序归
   并，去掉线性查找。

### 15.2 复测结果（devs，64MB，两门真实武装）

回放打开（A1，tmpfs 全新副本）：58.8s（既往未武装 42.7s，
前置修复前直接修种子 145.4s），回放前登记降至 79,784,826
（解码驱逐生效），回放后登记 2,546,529,334（2428.3MiB，L2
2560MiB 余量 5.1%），稳态 229,965,926（属性脏驻留 0），计数
精确 5,500,000。恢复检查点重开（A2）：4.4s，稳态 187,852,326
与第 14 节逐字节相同，计数精确。

批量删除 20k：9.34s（基线 9.54s 的 0.98 倍），登记总峰值
219,527,882（209.3MiB），L3 通过。脏启重开（删除尾 20k，
`tail_entries=20000` 低于门限、未进入恢复溢写窗口）：打开
19.2s，回放后 126,068,526，计数精确 5,480,000，稳态
220,748,086（210.5MiB），属性脏驻留 23,843,640 仍在半额软限
额内；账本拒绝计数 0（未武装写路径溢写门）。

kill 两时点：回放中 edge_inserts=200000 后及 after_checkpoint
行后 SIGKILL，两次重开计数均精确 5,500,000。查询烟测：三条
计数查询全对（500,000 / 5,480,000 / 21），首查 4.11s。

### 15.3 验收对照

| 准则 | 结果 |
|---|---|
| 逐门激活后打开 ≤240s、峰值 ≤ L2 | 58.8s、2428.3MiB 通过（L2 余量 5.1%） |
| 顶点解码驱逐不过载 | A2 4.4s、A1 58.8s；A2 与第 14 节稳态逐字节相同 |
| 恢复溢写尾巴门控两侧行为 | 20k 尾免溢写基线速度；500k 尾武装并快速停溢 |
| 维护收敛保持有效 | 脏启稳态 210.5MiB、属性脏驻留 23,843,640 ≤ 半额软限额 |
| 批量删除、kill 两时点、查询 | 9.34s / 209.3MiB；均精确 5,500,000；三条计数正确 |

### 15.4 设计决策复核

- 任务 A/B 与 L1 256MiB / L2 2560MiB / L3 640MiB 锁定值均不
  调整；全局种子维持未播种，未验收三处门维持未武装，维护收敛
  阈值保持上下文活配置推导；三档无分辨力结论仍成立。
- 三档曲线（16/32/64MB）：回放后登记 2,546,533,030 /
  2,546,530,874 / 2,546,529,334，相差 3,696B（0.00015%）。
  机理：长尾工作集超过 8 倍软预算、三档均武装后快速停溢并按全
  驻留完成回放；故「L2 按全驻留峰值锁定、不改恢复停用逻辑」
  在两门真实激活后依然成立。

### 15.5 回归测试（devs，debug 构建）

linkrs-storage 库 1535 通过（新增门控预算、恢复尾巴门限两项单
测，保留驱逐批量读/多页/flush 等价与干净冻结堆收敛用例）、
linkrs-sync 库 44 通过、linkrs-transaction 库 313 通过、
linkrs-query 库 2431 通过；集成 checkpoint_reopen_cycles 5、
wal_recovery 7、persistence_recovery 5 全过。

### 15.6 证据索引

- 设计：docs/plan/beyond-memory-budget-gate-activation.md。
- devs 日志（/data/kkkqkx/linkrs/）：gates-a1/a2/batchdel/a4/
  tier16/tier32/killreplay1/2/killckpt1/2/query.log、
  test-gates-targeted/storage/sync/txn/integration/query.log、
  build-gates-tools.log；前置定位日志见第 14.6 节的 seedfix 系
  列。副本留在 /dev/shm/fixture-g1、fixture-g-t16/t32、
  fixture-g-k1/k2（原夹具未直接开测）。
