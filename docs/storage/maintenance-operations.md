# 存储引擎维护操作说明

本文整理 `crates/linkrs-storage` 现有维护操作的职责、触发方式与对外契约，
只描述行为与入口，不展开实现细节。问题分析见 `docs/analysis/`，修改方案见
`docs/plan/storage-maintenance-remediation.md`。

## 统一调度基础设施

维护任务统一通过 `maintenance_scheduler.rs` 的 `MaintenanceTask` 调度，
具备单飞、完成时间冷却、无进展指数退避、panic 安全与超时告警；循环唤醒
由 `thread_pool.rs` 的周期任务承担，checkpoint 另有专用执行通道。
超时只告警不取消：维护 pass 持有表锁，必须运行到安全点。

调度词汇区分两类时间：`interval` 是循环最大唤醒周期，`min_cooldown`
是两次完成之间的最小间隔（乘以无进展退避倍数）；被节流的 pass 直接跳过，
不排队。

## 后台与事件驱动维护

### 后台维护主通道

入口为 `context/freeze.rs` 的 `schedule_background_maintenance` 与
`trigger_background_maintenance`。由写路径mutable-CSR 压力与
`IdleMaintenanceDriver` 空闲兜底触发。一次 pass 顺序执行：

1. 按标签洞率阈值执行自动顶点稳定压缩（仅回收空洞，不移动活行）；
2. 共享一次水位捕获，执行增量 freeze：按阈值对脏边表做 CSR 与属性压实；
3. 边表自动维护：属性版本 GC、属性槽压缩、有界行回收、权威墓碑回收、
   可选 record-form 自动迁移、二级索引滞后重建；
4. 释放 allocator 空闲页。

批量写与 bulk-load 窗口会抑制后台维护，批量写结束后还有一段全局冷却；
空闲驱动在 bulk-load 语句间隙同样抑制派发，避免把刚溢写的组重新拉回堆。

### 检查点、刷新与快照保留

`engine/persistence_coordinator.rs` 与其 `persistence/` 子模块承担：
WAL 刷新、检查点（阈值/时间/WAL 大小触发，bulk-load 期间仅保留硬上限安全阀）、
临时与未发布检查点清理、已发布检查点及增量祖先保留、快照创建/校验/清理、
WAL 截断与回收。异步检查点由 `checkpoint_scheduler.rs` 去重后交给专用线程池，
慢检查点不占用共享维护池。检查点创新增索引束导出：活跃自包含代封存后整树
（reflink 优先、拷贝回退，未变化代从上一检查点硬链接结转）进检查点树的
`data/indexes`，原生清单分片路径相对化，使检查点与快照脱离实时索引根可恢复；
束文件随检查点清单登记校验，束不完整时选点回退更旧检查点。

### 索引 GC

`index/index_gc_manager.rs` 负责二级索引墓碑回收，包含写路径机会式触发与
可启停的周期循环。墓碑以 Delta 代形式存在，实际回收依赖代压缩
（按最新代遮蔽语义合并生成自包含新代）与代退休：只有自包含代之下的祖先代，
在安全时间戳越过其写入点且无读者钉子时才可退休并回收文件，稀疏增量代本身
不可单独退休。每轮按索引数上限逐个在重建写门分段内压缩，空载 pass 不再做
全量计数扫描，计数缓存由发布路径增量维护。后台循环在墓碑超过阈值时选激进
路径，否则执行常规 pass 并检查是否需要按墓碑比例触发代压缩。
`index/index_data_manager/memory_management.rs` 在索引内存超限时执行冷 chunk
驱逐；检查点落盘时发布 pending 增量并把稀疏活跃代物化为自包含代，再封存
活跃代并导出束（代最大时间戳取实际承载记录时间戳，与合并判定界分离）。
恢复时先对实时根做分裂崩溃恢复，再把检查点束采纳进实时根后注册；实时代
回收只删实时根，不再影响已发布检查点。升级前无束检查点的实时代引用由
清单扫描钉子过渡保护，钉子在每轮索引 GC 与检查点刷盘前刷新。

### 顶点 GC

`vertex/gc_manager.rs` 可启停，默认周期扫描顶点表：
按水位折叠属性版本链、吸收已删除顶点（稳定 ID 语义，仅把键推回自由栈）、
失效受影响的记录缓存；长快照钉死水位时，对冷 chunk 做有界驱逐以缓解
版本链增长，不越过水位回收历史。

### TTL 清理

`engine/graph_storage/ttl_purge.rs` 提供可选周期 sweep，逐空间调用
`purge_expired`，与 `PURGE EXPIRED` 共用同一入口。顶点删除走普通写路径并
按批冲刷，边删除先完整游标扫描并把过期键落盘暂存、游标结束后按批删除，
避免删除压紧行使物理位置游标漂移，峰值内存与批大小同阶；删除均记 WAL，
可崩溃恢复。

### 内存压力缓解

`context/resource_admission.rs` 的固定优先级链在硬/软限时依次执行：
缓存过期项清理、顶点列冷 chunk 驱逐、只读映射干净页丢弃、索引冷 chunk
驱逐、缓存收缩（经 `spiller.rs`）、边表干净壳与属性组驱逐、代退休与
allocator trim。软路径只做可驱逐步骤；硬路径还会拒绝写入。

## 显式与离线维护

| 操作 | 入口 | 行为与约束 |
|---|---|---|
| 刷新 / 落盘 | `flush`、`save_data_to_dir` | 按 epoch 刷新顶点/边表与检查点元数据 |
| 检查点 | `create_checkpoint`、`auto_checkpoint_if_needed` | 先冻结脏数据再发布清单，以清单可见为提交点 |
| 快照维护 | `verify_snapshot`、`cleanup_snapshots`、`cleanup_old_checkpoints` | 保留最新恢复点与增量祖先链，快照引用的检查点不被回收 |
| 全量压缩 | `compact`、`compact_maintenance` | 统一水位捕获后做顶点压缩、版本链折叠、边 CSR 与属性压缩、索引清理、缓存清空与冻结 |
| 顶点 ID 重映射 | `compact_vertex_remap` | 离线工具，仅重映射高于洞率水位线的分片，并把旧到新 ID 传播到边表 |
| 增量冻结 | `trigger_background_freeze` | 对达到阈值的边表压紧 CSR 与属性，收敛驻留到软预算份额 |
| 索引分裂 | `split_native_index`、`split_native_index_at_value` | 持重建写门从快照与 WAL 追赶构建新分片布局 |
| 存储方向迁移 | `migrate_storage_direction` | 仅支持双向窄化为单向，丢弃未使用腿，反向读返回空 |
| TTL 清理 | `purge_expired` | 按空间/目标 schema 物理删除过期行，走普通写路径 |
| 悬空边诊断修复 | `find_dangling_edges`、`repair_dangling_edges` | 流式扫全图并缓存端点存在性，逐条删除悬空边 |
| GC 循环开关 | `start_index_gc`、`start_vertex_gc`、`start_ttl_purge` 及对应 stop | 默认关闭，由服务端启动配置决定是否开启 |
| 文件级清理 | `remove_orphan_group_files`、`cleanup_stale_files`、`cleanup_stale_spill_dirs` | 装载/启动时清理残留组文件与溢出临时文件 |

## 数据结构层物理维护

- **边 CSR**：按行、区域、组三档密度选择压实范围；冻结组采用先收集后批量
  合并；属性槽按有效边集合回收；权威时间戳仅在拓扑与属性双投影均无引用
  且低于水位时回收。装载、显式压缩、权威回收共享跨副本漂移审计门，任一
  孤儿计数非零即 fail-closed；后台冻结跳过漂移报告，单表失败仅跳过该表。
- **顶点表**：稳定 ID 语义下只把自由键推回自由栈，活行不移动；属性列按
  水位折叠 MVCC 版本链并按需精确重建 zone map；冷 chunk 可外溢到 sidecar。
- **索引**：Delta 代链支撑 MVCC 读取，压缩合并可见项，退休移除旧代并删
  对应实时代目录（检查点束独立副本不受影响）；按内存压力驱逐冷 chunk。
  分片封存后拒绝一切写入口。代号由分配器产生，扫盘下界确保回退分支不与
  残留未来代目录同号。持久化目录清单的束不完整在注册时失败关闭。
- **水位协调**：`engine/gc_coordinator.rs` 每 pass 捕获一次水位并施加
  安全边距，供顶点、边、索引共享；首轮重启后可从最新检查点清单自愈
  取得检查点边界。
