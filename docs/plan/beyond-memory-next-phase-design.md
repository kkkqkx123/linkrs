# 下一阶段设计：超内存打开的剩余问题（RSS 增长与急切加载）

承接归档 `docs/archive/beyond-memory-residuals-archive.md`。本方案只处理剩余两项，
验证一律使用生成数据集（见第 4 节），LiveJournal 退出例行验证。

## 1. 已确认事实（实测，非推测）

- WAL 流式探测/恢复已修复最初 OOM：writer 探测 VmHWM 123MB，恢复两遍流式不保留条目。
- 进程内受控实验（`examples/debug` 诊断包，devs 实测，300 万条记录 WAL）：
  - retain=false 探测在新鲜堆、碎片堆（1.25GB 存活+空洞）、碎片堆+4 个并发
    churn 线程三种状态下，VmRSS 全程纹丝不动（2496 kB / 1255524 kB /
    1270292→1271220 kB 一次线程栈后持平）。retain=true 同样持平。
  - 结论：流式 probe 代码每条零保留，与堆状态无关。LJ 现象中 probe 代码无罪。
- stage11 隔离：seed_serial_allocators 与 scheduler 启动前后 VmRSS 均为 5181712 kB，
  open 内部无罪；死亡在 open 返回之后。
- 已证伪的修法方向：扫描器 intent 保留（已 opt-in）、MALLOC_ARENA_MAX=1、
  MALLOC_MMAP_THRESHOLD 强制、io::copy 换栈缓冲（已换，仍见 LJ 死亡）。
- 打开后堆内常驻 5.26GB（时间戳约 +1.74GB、边属性约 +2.74GB、顶点列）。
- 小夹具实测（G=20 万顶点/100 万边，`examples/debug` open_watch，devs）：
  - idle：每 30s 一次维护突发（单 storage 线程约 1.3s CPU），瞬时 +43MB 后回落；
    relief 动作可见（query 变体 t=90s RSS 239MB→208MB）。
  - dangling repair：一次性瞬时把滞留 RSS 从 138MB 抬到 297MB，完成后不归还。
  - query 循环：满 CPU 下滞留以约 4MB/5s 速率累积，维护突发时 relief 拉回，振荡有界。
  - checkpoint-on-close（干净库）：RSS 持平，无瞬时峰值。
  - MALLOC_TRIM_THRESHOLD/MMAP_THRESHOLD 环境参数仅边际改善（289 vs 297MB）。
- 机制确认：活内存有界，RSS = 活内存 + 分配器滞留的已释放页。
  LJ 死亡 = 上述三类瞬时源（维护突发、repair 全扫、查询 churn）在 63 倍边数、
  590 组、33 线程碎片堆上跨约 10 分钟窗口叠加，峰值互相抬升越过 31GB。
- 夹具生成时另发现并修复真实 bug：flush 降级的边组壳 base_path 记为未发布的
  `checkpoint_N.tmp`，发布 rename 后触摸即 ENOENT panic。已在 shell.rs 做
  发布形态规范化与多候选解析；targeted 测试 shell 3 + checkpoint 112 通过，
  小夹具导入恢复正常（23.7s）。

## 2. 问题 A：open 返回后的 RSS 增长至 OOM

### 2.1 嫌疑判定（已实测）

| 嫌疑 | 判定 | 证据 |
|---|---|---|
| checkpoint scheduler 首周期 | 排除 | bench 配置周期 24h 且基线重锚；干净库 checkpoint-on-close RSS 持平 |
| freeze manager 周期线程 | 不存在 | 仅统计与决策，无自有线程；由维护路径调用 |
| idle 维护突发（relief 采样+compact 扫描） | 确认，次要源 | 30s 周期单线程 1.3s CPU，瞬时 +43MB（夹具规模） |
| dangling repair 全扫 | 确认，主源之一 | 一次性滞留 +160MB（百万边），完成不归还 |
| 查询路径逐行分配 | 确认，主源之一 | 满 CPU 下滞留速率累积，relief 时部分拉回 |
| page-frame sampler | 并入 idle 突发 | snapshot 每派发全量 pagemap 采样，逐帧 Vec 分配 |

### 2.2 小规模验证（替代 LJ，目标分钟级、≤1GB 磁盘）——已执行先行版

执行记录：G 先行版（20 万顶点/100 万边，devs `/tmp/fixture-g/db`）四变体
（idle/dangling/query/checkpoint）全部跑完，结论即第 1 节实测与 2.1 判定，
日志在 devs `/data/kkkqkx/linkrs/watch-*.log`。50 万/500 万放大版在 T4 修复后复验。

生成数据集 G：50 万顶点、500 万边、随机种子固定，导入后检查点，WAL 尾部
保留约 50 万条未检查点写入。生成与导入在本机/WSL 侧脚本完成或 devs 上用
linkrs-bench 的 import 子命令单次生成后冻结为夹具（不再每次重生成）。

验证矩阵（每次单独进程，timeout 300s，记录 VmRSS/VmHWM 与 per-tid CPU）：

| 变体 | 阶段 | 判据 |
|---|---|---|
| 打开即退出 | bootstrap+probes | HWM 应 ≤ 打开后常驻×1.5 |
| 打开+等待 120s | scheduler 空转 | RSS 增长率 ≈ 0 |
| 打开+dangling proof | 查询 churn | HWM 有界 |
| 打开+scheduler 强制首周期 | flush 物化 | 物化组数×组大小有界回落 |

per-tid CPU 采样定位烧 CPU 的线程（comm+utime），与 RSS 曲线对齐到秒级，
区分“主线程查询”与“后台线程物化”。结果回填本节后才进入修复（第 2.3 节分支）。

### 2.3 修复方案（由 2.2/2.1 结论收敛）

1. 削减瞬时峰值（治本）：
   - 采样缓冲复用：`sample_range_pagemap/mincore` 的逐帧 Vec 改为复用缓冲；
     idle 路径不得绕过采样 TTL 强制全量采样。
   - compact_maintenance 早期退出：无 delta/删除债时跳过全表扫描与 freeze 决策输入计算。
   - repair 与查询执行器：逐组缓冲跨组复用，禁止逐行 Vec 物化（审计记录构造与投影路径）。
2. 归还滞留页：每次维护派发结束、repair 结束、checkpoint 结束调用 `malloc_trim(0)`；
   进程启动设置 mallopt 初始参数（TRIM_THRESHOLD 64KB、MMAP_THRESHOLD 256KB）
   作为辅助（实测仅边际收益，不单独依赖）。
3. 滞留入账：资源快照增加未入账滞留量＝VmRSS − 采样驻留 − 已知活内存类别，
   超预算时 relief 链追加 malloc_trim 步骤（现有 discard/evict 之外）。
   注：devs glibc 的 mallinfo 整数 saturate，不用它计量。
4. 验收：G 夹具四变体复跑，repair 后 RSS 回落至打开基线 +10% 内；
   维护突发瞬时增量 ≤ 5MB；query 循环 180s 无单调增长（relief 拉回后持平）。

## 3. 问题 B：急切加载改造（语义修复）

### 3.1 边时间戳壳化

现状：`load_timestamp_shards` 全量读入 `mvcc.edge_timestamps` 堆映射。
改造：加载只登记组分片路径与文件大小；边可见性判断点（MVCC 读路径）
首次触及某组时物化该组分片入有界缓存（沿用边组壳的单组缓存与淘汰模式，
按组计价并登记 page-frame 若走 mmap）。分片文件有序时直接按 edge_id
区间读（mmap 切片二分），不整组物化，作为第二步优化。
检查点格式不变，仅加载路径变化；WAL 回放写入时间戳仍走现有写路径。

### 3.2 边属性与顶点列 mmap 打开

现状：组属性全量入堆；顶点列 `read_pages_from_file` 整文件入 Vec。
改造：打开时只建 ChunkDirEntry 并登记映射句柄（驻留已有 from_mapped 入口），
读走 decode_row 按需 fault；基线解析改为映射切片游标，禁止整文件读入；
堆内 chunk 只在写入/物化时产生。flush 写回优先从映射切片直写。

### 3.3 id_indexer 与 seed_serial

- id_indexer 堆 fallback：改为映射解析后直接转 disk tier，不再“全量读入再 spill”。
- seed_serial_allocators：schema 已持久化 serial_next 时直接采用；
  缺失时逐 chunk 流式解码求 max，不再物化 live_ids 与投影批。

### 3.4 验收

- G 数据集 64MB 预算打开：采样常驻（登记映射 + 堆内豁免清单）≤ 预算×2 量级；
  VmHWM 不随边数线性增长；dangling proof、计数（q1/q4 形）与改造前一致。
- LJ 仅在全部小规模验收通过后做一次终局冒烟，不再作为迭代验证。

## 4. 验证策略改造（资源纪律）

- 夹具分级：S（1 万顶点/10 万边，单元与回归）、M（50 万/500 万，预算打开与
  恢复矩阵）、L（LJ，仅终局冒烟）。例行验证只跑 S/M。
- 每项验证命令自带 timeout 与 VmHWM 上限断言（`/usr/bin/time -v` 解析），
  超限即失败退出，杜绝数GB分钟级空转。
- 临时诊断只放 `examples/debug/`（独立包，随用随删）；`tests/` 只放
  git 跟踪的正式用例（本次已清理 5 个临时 repro 文件）。

## 5. 任务分解

| 编号 | 任务 | 涉及文件 | 验证 |
|---|---|---|---|
| T1 | 清理残留 DEBUG 与诊断标记 | timestamps.rs、persistence.rs | 全仓扫描无输出 |
| T2 | G 夹具生成脚本与冻结 | examples/debug/gen-fixture | 夹具大小/计数校验 |
| T3 | 问题 A 验证矩阵与 per-tid 采样 | examples/debug open_watch | 已完成，结论见第 1、2.1 节 |
| T4 | 问题 A 修复（2.3 三项） | page_frames 采样、maintenance、repair/执行器、resource_admission | G 夹具四变体复跑达标（2.3 验收） |
| T5 | 边时间戳壳化 | edge mvcc 读路径、checkpoint timestamps | targeted 测试 + M 验收 |
| T6 | 列 mmap 打开（边属性/顶点列） | vertex load、node_group 属性加载 | targeted 测试 + M 验收 |
| T7 | id_indexer 映射解析、seed_serial 流式 | vertex load、serial.rs | targeted 测试 |
| T8 | 全量测试与崩溃矩阵（M 夹具） | linkrs-storage --lib | 测试绿、矩阵通过 |

## 6. 风险与回退

- 壳化改变可见性判断的错误面：组未物化时的默认可见性必须与全量加载一致，
  由 targeted 测试覆盖“未触及组不可见误判”场景。
- mmap 切片解析需保留越界即错的严格校验，禁止截断容忍。
- 每步以文件为单位提交前先在 devs 跑 targeted 测试；大面积失败即回退该步，
  不跨步累积。

## 7. 复审结论与落地修正

### 7.1 设计合理性评估

- 方向正确：问题 A 的峰值治理（采样缓冲复用、无债提前退出、逐行物化消除、
  allocator 归还）都是低语义风险、可独立验收的改动；问题 B 的壳化方向能解决
  打开期常驻随数据量线性增长，但改造成本集中在可见性/属性读取路径。
- 需修正的三处设计细节：

1. **seed_serial 不能“有持久化 serial_next 就跳过扫描”**。SERIAL 分配只在
   基线落盘时持久化到 schema，WAL 重放不携带 SERIAL 分配重做；崩溃恢复后
   WAL 中可能存在大于基线 serial_next 的显式/自动值，直接采用会撞号。
   修正：保留列扫描，但改为按有界 chunk 流式解码求 max，并与持久化值取大，
   仅消除整表 `live_ids`/投影批物化，不跳过正确性校验。
2. **未入账滞留量不应直接计入准入总量**。`VmRSS − 已知活内存` 含进程基线
   （代码页、线程栈、只读段、分配器元数据），小预算/64MB 预算会被基线永久
   顶超，导致正常写入被拒。修正：作为快照观测字段与 `malloc_trim` 触发依据，
   准入仍按可回收的活内存类别计价；trim 收益用 VmRSS 前后差值记账。
3. **T5/T6 不能与 T4 混在一个提交内“顺手改”**。边时间戳与边属性堆映射是
   读路径的核心权威状态（写路径、可见性掩码、checkpoint 分组都直接访问），
   壳化需要同时引入组缓存与逐组检查点续写；建议在 T4 稳定后按 T5→T6 分步，
   每步单独通过 M 夹具验收与崩溃矩阵，避免把内存修复与可见性重写耦合。

- 采样 TTL 修正：`discard_clean_pages` 的前置读数改用窗口缓存，不再为了
  “丢弃前精确值”强制走一遍全量页表；丢弃后仍清空缓存，后续快照重新采样。
- id_indexer 直接“映射解析转 disk tier”需要按 key 重排，流式解析无法在不
  保留键集合的情况下直接生成有序 by-key 段；当前拆为：打开期只读文件头
  （有 tier 时不再解压整份基线）+ 堆回退走 `PageWindowCursor` 流式反序列化 +
  安装 tier 时 free list 延迟到首次分配重建。

### 7.2 本轮已落地（T1 + T4 + T7 可独立部分）

- T1：移除 `persistence.rs` 残留 `rss_mark` 与调试输出。
- T4：采样缓冲复用、`discard_clean_pages` 遵守采样 TTL；`compact_maintenance`
  无债提前退出；`reclaim_authority` 无墓碑跳过审计/拓扑扫描；freeze 输入
  在使用前才计算；`deletion_stats` 使用缓存的墓碑计数；属性压缩统计仅在
  表有墓碑时执行；dangling proof 使用空投影与无属性存在性探测；新增
  `engine::allocator`（mallopt 启动调优、维护/repair/checkpoint 后
  `malloc_trim`）；资源快照新增未入账滞留量与 allocator trim relief 记录。
- T7：SERIAL 种子改为 chunk 流式 max；id_indexer 流式反序列化与 tier
  快速打开、free list 延迟重建；边时间戳/属性分片加载避免整分片二次缓冲。
- T5（边时间戳组壳化）与 T6（边属性/顶点列 mmap 全面壳化）保持原设计，
  留作后续独立步骤，其验收标准不变。
