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
