# 内存占用控制与超内存处理设计方案

## 一、目标与非目标

目标：单进程常驻内存（RSS）可预测、可解释。给定 `--max-memory-mb N`，
任何语句执行期间 RSS 不超过 `N × (1 + ε)`，其中 ε = 0.25 为账外开销
（分配器碎片、线程栈、不可记账的零头）上限；超过即视为缺陷而非“正常波动”。

非目标：

- 不做硬性上限（RLIMIT_AS / cgroup kill）。mmap 常驻统计与硬上限不兼容，
  硬杀会误伤正常缓冲，且把可恢复的语句错误变成进程死亡。
- 不追求字节级精确。记账粒度为页/批（4KB 或整批行），误差方向只允许高估。
- 不跨进程协调。整机层面的互斥由工具层承担（`linkrs-bench copy` 已持有
  全局目录锁），引擎只保证单进程内的预算语义。

## 二、现状与缺口

### 2.1 已有的三件套

- 合作式记账：`MemoryAccounting` 按 Data/Index/Mvcc/Cache/Background 五类
  记录，软硬两档（soft/hard ratio），超硬档返回 `capacity_exceeded`。
- 查询侧溢出：`SpillManager` 让阻塞算子（join build、聚集、排序物化）
  把 run 写到磁盘并受磁盘配额约束。
- 导入侧节流：COPY 语句内每 50 万行提交一次，暂存有界（2.5M 行 / 1024MB
  实测：旧二进制整句回滚落 0 行，新二进制落 3 块共 150 万行）。

### 2.2 账外的四块（devs 31GB 被 wedged 的直接原因）

| 账外项 | 规模 | 归属 |
|---|---|---|
| mmap 文件与 OS page cache（CSR 容器、列存） | GB 级，随库大小涨 | 存储引擎 |
| WAL 落盘与 checkpoint 全量重写的 dirty 页 | 导入时 GB 级突发 | 持久化层 |
| 分配器开销、线程栈、碎片 | 常数 + ε | 运行时 |
| 多进程叠加（两个 copy 的 cap 相加） | 线性叠加 | 工具层，已用全局锁堵住 |

记账本身还是自愿申报制：调用方不申报就不在账上，且 `release` 用饱和减法，
漏报只会让账面比实际小。`capacity_exceeded` 只在账内触发，护不住整机。
之前 LDBC 在 51/115 处被 OOM-killer 杀死、LDBC-final 与 Click-smoke
并发 wedged，都是同一机制的不同表现。

### 2.3 参考架构的共同点

Ladybug 与 Neug（ref/ladybug、ref/neug）的做法收敛到同一形状，与我们的
差异正好标出缺口：

- 固定大小缓冲池是内存的“锚”。Ladybug 的 BufferManager 以页为单位管理
  所有表数据，默认池大小取物理内存比例并设上限；Neug 的 BufferManager
  加 MemoryManager 把 256KB 中间页也纳入池管理。常驻 ≈ 池大小 + 计算零头，
  可预测。我们没有统一的池：mmap 直读让 page cache 成为无上限的隐形池。
- 溢出是第一公民而非兜底。Ladybug 的 Spiller 把中间结果写 `<db>.tmp`，
  脏页淘汰（eviction queue + second chance）是常规路径；Neug 的临时页
  本就以后端文件为 backing。我们查询侧有 SpillManager，但存储侧暂存
  （TxnStaging）是纯内存、无溢出，`MAX_TXN_STAGING_KEYS = 1M` 是行数墙
  不是内存墙。
- 虚拟与常驻分离。Ladybug 用 mmap 加 MAP_NORESERVE 拿地址空间而不占
  常驻，预算只管常驻部分。我们尚未区分这两者，一律按堆内存记账。

## 三、设计

### 3.1 一个预算域（MemoryDomain）

把现在分散的预算（MemoryBudget、buffer_pool_bytes、SpillConfig、
`--max-memory-mb`）收敛为单个进程级预算域。默认大小为物理内存的 80%
与启动参数的较小值；域内划分三块配额：缓冲池、计算（执行算子 + 暂存）、
系统预留（WAL 写缓冲、碎片零头，固定 15% 不参与分配）。

关键规则：任何常驻内存的分配者必须属于三块之一，没有第四类。mmap 触碰
（缺页读入）计入缓冲池：通过分段窗口映射限制同时常驻的段数，超出即
`madvise(DONTNEED)` 最久未用段，而不是依赖内核自行回收。

### 3.2 存储侧：暂存溢出与提交分段

- 暂存（TxnStaging）超过配额时不再直接报错，而是把有序的键值 run 写到
  溢出文件（复用查询侧 SpillManager 的 run 格式与磁盘配额），读路径做
  多路归并。行数墙改为内存墙：按字节触发，与行宽无关。
- 提交合并（commit）是当前最大的尖峰源：合并全库版本需要新旧两份同时
  常驻。改为按 tag/分片逐段提交，每段提交后释放再进行下一段；段大小由
  剩余预算自适应决定，而非固定行数。COPY 的语句内分段提交保持为其特例
  （语义：已提交块不回滚），普通查询语句仍保持全句原子。
- Checkpoint 全量重写改为增量：只写自上次 checkpoint 后变更的段。
  在增量落地前，保留现有“语句间显式 CHECKPOINT 截断 WAL 生长”的用法，
  作为过渡期的操作规范。

### 3.3 执行侧：自适应分块

- 现有 SpillManager 保持不变，补齐两处缺口：join build 侧在软限即开始
  溢出（现在偏向硬限才动），以及算子输入批大小按剩余预算收缩（大宽行
  如 Click 105 列时自动用小批）。
- COPY 的 50 万行阈值改为自适应：`min(50万, 剩余预算 / 采样行宽)`，
  采样行宽每提交一块更新一次。2.5M/1024MB 实验中新二进制倒在第 4 块，
  正是因为固定阈值在库变大、行变宽时不再合适。

### 3.4 超内存处理（三级）

- 软限（soft）：触发 relief 链——过期 trim、索引冷段淘汰、缓存收缩、
  compaction（现有 `ReliefStep` 顺序保留，补上“暂存溢出”作为第一步）。
  只降常驻，不报错，查询无感知。
- 硬限（hard）：语句级中止，错误为 `capacity_exceeded` 并附带当时的
  域快照（哪一块超的、Top 算子）。COPY 保留已提交块并报告进度
  （已具备）；查询语句整体回滚。进程不死，连接不断。
- 进程守护（工具层）：`copy` 全局锁已落地；`run` 增加 `--max-memory-mb`
  与库大小的启动前检查（库常驻估计超过预算即拒绝并提示加内存，而非
  跑到一半被杀）。这是把“LDBC-final 被杀”这类事故前移到启动时。

### 3.5 可观测

- 现有 `ResourceSnapshot` 与 `VmHWM` 日志保留，新增两项：每条 COPY/查询
  语句结束时记录其内存峰值归属（哪一块、多少），写入 copy_log 与 run JSON；
  域快照支持按查询 id 查询，慢查询日志自动附带。
- 验收口径固定为：小规模 A/B（2.5M 行 / 1024MB、新旧二进制对照落行数）、
  全量回归（LSQB 数值不变、LDBC 一次跑通、LJ 一次跑通）。任何内存相关
  修改必须先过小规模 A/B 再谈全量。

## 四、分期

- P0（已落地）：`copy` 全局互斥锁；COPY 语句内分段提交；FSST 转义修复。
- P1（先做，解测试阻塞）：自适应分块阈值；暂存溢出到磁盘 run；`run` 的
  启动前预算检查。做完后 LDBC 全量与 Click 单块冒烟可常规执行。
- P2（根治尖峰）：提交合并按分片逐段提交；checkpoint 增量化。
- P3（长期）：mmap 窗口化 + 常驻/虚拟分离记账；统一 MemoryDomain 收口。

## 五、修改进度台账

| 时间 | 修改 | 状态 | 证据 |
|---|---|---|---|
| 本轮 | FSST 字面字节与编码冲突（高基数列损坏） | 已修 | 15 个 fsst 单测 + e2e 高基数回归；LSQB q1–q9 零回归 |
| 本轮 | COPY 语句内分段提交（50 万行一块） | 已修 | 2.5M/1024MB：旧库 0 行，新库 150 万行 |
| 本轮 | 投影求值缺 storage 句柄（pagerank/wcc 全不可达） | 已修 | 2369 单测全过；三节点环各得 1/3；mini 库 pr/wcc 出结果 |
| 本轮 | weighted 基准引用了不存在的 knows_weighted | 归 skip | mini 库 SHOW EDGES 只有 knows；裸 id 机制经小库验证正常 |
| 本轮 | Click schema 缺前导 RowId（首属性须镜像 vid） | 已修 | 单块冒烟脚本就绪（110 行） |
| 本轮 | `linkrs-bench copy` 全局互斥锁 | 已修 | 单测：stale 回收 + 存活拒绝；防并发导入 wedged |
| 本轮 P1.1 | 自适应提交阈值（hard/4 ÷ 采样行宽，钳制 1 万–50 万） | 已修 | 纯函数单测 4 断言；2.5M 实验的固定阈值问题被该式覆盖 |
| 本轮 P1.2 | 暂存溢出到磁盘 run（仅 insert-only label，整数键范围守卫） | 已修 | 单测 4 个（分段 take/回滚/溢出/文本键墙）；集成 30K 宽行精确恢复 |
| 本轮 P2.1 | 提交按 label 分段合并（piece = hard/8， AppliedLabel 逐段可 undo） | 已修 | 随溢出集成测试覆盖；storage 1428 单测全过 |
| 本轮 P1.3 | `run` 启动预算检查（库目录超 cap 直接拒绝） | 已修 | 单测 3 断言 |
| 本轮 | 小预算配置收敛（`with_memory_budget` 缩放 cache/index/freeze） | 已修 | 32MB 预算下验证链全过；生产 bench 同 path |
| 本轮 | 写准入 bulk 豁免（已提交表大小不再卡 bulk 导入）+ 全裸 capacity 错误补上下文 | 已修 | 集成 1M 行 @32MB：库超 hard 仍全量落库（268s）；资源账本错误自带 current/requested/limit |
| 本轮 | 补充单测/集成/小 e2e（bulk_memory 3 个 + 锁/预算/阈值单测） | 已修 | devs：storage 1428 + query 2369 + e2e 3 + social 27 全过 |
| 待验证 | LDBC-sf1 全量重跑（新二进制 + FSST 后数据） | 复测中 | 8192MB 后台执行中（parity-ldbc-final.log） |
| 已验证 | Click 单块冒烟（10 万宽行 ×106 列） | 通过 | 57s 落库；q1=100000 精确，q3 ok，q4 按 INT128 skip；另修 schema 首属性须叫 `id`（引擎镜像惯例） |
| 已验证 | 边中规模二分（3×500K 独立语句 @1024MB） | 通过 | 16s/83s/49s 全落库；排除按批合并尖峰 |
| 已验证 | 边单句 2.5M @1024MB（准入豁免回归） | 通过 | 347s 全落库，COUNT=2500000；旧二进制 0 行、豁免前 150 万行止步 |
| 待验证 | LJ 全量（64M 边） | 未开始 | 2.5M 单句已通；64M 需整夜窗口，待排期 |
| 永久 skip | k-core/SCC/Louvain、INT128、zonemap | 不做 | 引擎无对应能力，近似查询被禁止 |

## 六、devs 使用规范（本次纠正）

- 测试数据库、临时 CSV、脚本只进 `/data/kkkqkx/linkrs/work/`，不再使用 `/tmp`。
  已清理本轮散落在 `/tmp` 的 ab*/e*.csv/chunk 文件。
- 锁目录仍在系统临时目录（字节级协调点，非数据）。
- 大包同步补 BUILD_INFO；日常小文件 scp 直传。
