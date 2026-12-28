# Linkrs 配置参考手册

## 概述

本文档详细说明 Linkrs 的所有配置项，包括默认值、实际效果和配置建议。配置项与 `linkrs-config` crate 中的定义一一对应。

---

## 配置文件结构

Linkrs 使用 TOML 格式的配置文件，默认配置文件为 `config.toml`。配置文件包含以下主要部分：

- `[database]` - 数据库基础配置
- `[transaction]` - 事务管理配置
- `[log]` - 日志配置
- `[auth]` - 认证授权配置
- `[bootstrap]` - 初始化配置
- `[grpc]` - gRPC 服务配置
- `[optimizer]` / `[optimizer.rules]` - 查询优化器配置
- `[parallel]` - 查询内并行执行配置
- `[storage]` - 存储引擎配置
- `[query_resource]` - 查询资源限制配置
- `[columnar]` - 列式快速路径配置
- `[monitoring]` - 监控与慢查询日志配置
- `[vector]` - 向量检索配置（含 local / qdrant 两种引擎）
- `[fulltext]` - 全文检索配置
- `[embedded.runtime]` - 嵌入式运行时配置

> **注意：** 旧版本中的 `[vector.connection]`、`[vector.timeout]`、`[vector.retry]`、`[vector.embedding]` 已迁移至 `[vector.qdrant.*]` 子节；事务文件配置中的 `enable_2pc`、`cleanup_interval` 已移除。`auto_cleanup` 不在文件配置中，但事务管理器内部默认为开启并由服务启动后台清理任务。

---

## 1. 数据库配置 [database]

### 1.1 host
- **类型**: String
- **默认值**: `"127.0.0.1"`
- **说明**: 客户端访问本实例的主机地址（信息性字段）
- **实际效果**: **不驱动任何监听绑定**；实际绑定由 `[http].bind_address` 与 `[grpc].bind_address` 决定
- **配置建议**: 
  - 本地开发: `127.0.0.1`
  - 局域网访问: `0.0.0.0` 或具体内网 IP（需同步修改 `[http].bind_address` / `[grpc].bind_address`）

### 1.2 port
- **类型**: u16
- **默认值**: `9758`
- **说明**: 客户端访问本实例的 HTTP 端口（信息性字段，默认与 `[http].port` 一致）
- **实际效果**: 不驱动监听绑定；HTTP 服务默认启用并绑定 `127.0.0.1`，可用 `[http].bind_address` / `[http].port` 覆盖。非回环绑定时强制严格 CORS 白名单且禁止 `single_user_mode`
- **配置建议**: 确保端口未被其他服务占用

### 1.3 storage_path
- **类型**: String
- **默认值**: `"data/linkrs"`
- **说明**: 数据存储路径
- **实际效果**: 
  - 相对路径: 相对于配置文件所在目录解析
  - 绝对路径: 直接使用指定路径
- **配置建议**: 
  - 确保目录有足够的磁盘空间
  - 生产环境建议使用独立的数据盘

### 1.4 max_sessions
- **类型**: usize
- **默认值**: `100`
- **说明**: 最大客户端会话数
- **实际效果**: 限制同时连接到数据库的客户端会话数量（大于 0）
- **配置建议**: 
  - 根据服务器资源和并发需求调整
  - 建议值: 10-100

---

## 2. 事务配置 [transaction]

### 2.1 default_timeout
- **类型**: u64
- **默认值**: `30`（秒）
- **说明**: 默认事务超时时间
- **实际效果**: 事务超过此时间未提交将自动中止
- **配置建议**: 
  - 短事务场景: 10-30 秒
  - 复杂查询场景: 60-300 秒

### 2.2 max_concurrent_transactions
- **类型**: usize
- **默认值**: `1000`
- **说明**: 最大并发事务数
- **实际效果**: 限制同时执行的事务数量，超出限制将返回错误（不允许为 0）
- **配置建议**: 
  - 根据服务器内存和 CPU 资源调整
  - 建议值: 100-5000

### 2.3 auto_commit
- **类型**: bool
- **默认值**: `false`
- **说明**: 每条成功语句是否自动提交
- **实际效果**: 
  - `true`: 单语句自动提交，无需显式 BEGIN/COMMIT
  - `false`: 需要显式事务控制
- **配置建议**: 交互式/嵌入式场景可开启，批量导入场景保持 `false`

> **注意：** 文件配置中没有 `enable_2pc`、`cleanup_interval` 配置项。`auto_cleanup` 同样不在文件配置中，但事务管理器内部默认为开启（服务启动后台过期事务清理任务）。

---

## 3. 日志配置 [log]

### 3.1 level
- **类型**: String
- **默认值**: `"info"`
- **可选值**: `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"`
- **说明**: 日志输出级别
- **实际效果**: 只输出该级别及以上的日志
- **配置建议**: 
  - 开发环境: `debug`
  - 生产环境: `info` 或 `warn`

### 3.2 dir
- **类型**: String
- **默认值**: `"logs"`
- **说明**: 日志文件存储目录
- **实际效果**: 日志文件将存储在此目录下
- **配置建议**: 确保目录有写入权限和足够空间

### 3.3 basename
- **类型**: String
- **默认值**: `"linkrs"`
- **说明**: 日志文件基础名称（不含扩展名）
- **实际效果**: 生成的日志文件名为 `linkrs.YYYY-MM-DD.N.log`
- **配置建议**: 根据部署环境自定义

### 3.4 max_file_size_mb
- **类型**: u64
- **默认值**: `100`（MB）
- **说明**: 单个日志文件最大大小（MB）
- **实际效果**: 超过此大小将自动创建新日志文件
- **配置建议**: 
  - 磁盘充足: 100-500
  - 磁盘紧张: 10-50

### 3.5 max_files
- **类型**: usize
- **默认值**: `5`
- **说明**: 保留的日志文件最大数量
- **实际效果**: 超过此数量的旧日志文件将被删除
- **配置建议**: 
  - 高流量场景: 10-30
  - 低流量场景: 3-5

### 3.6 stdout
- **类型**: bool
- **默认值**: `false`
- **说明**: 是否同时向标准输出镜像日志记录

### 3.7 json_format
- **类型**: bool
- **默认值**: `false`
- **说明**: 是否以 JSON 单行格式输出日志（替代纯文本格式）

---

## 4. 认证授权配置 [auth]

### 4.1 enable_authorize
- **类型**: bool
- **默认值**: `true`
- **说明**: 是否启用授权检查
- **实际效果**: 
  - `true`: 所有操作需要权限验证
  - `false`: 跳过所有权限检查（不安全）
- **配置建议**: 
  - 生产环境: `true`
  - 本地开发: 可设为 `false` 方便测试

### 4.2 failed_login_attempts
- **类型**: u32
- **默认值**: `5`
- **说明**: 登录失败次数限制（0表示不限制）
- **实际效果**: 超过此次数将锁定账户
- **配置建议**: 
  - 安全要求高: 3-5
  - 宽松环境: 0（不限制）或 10

### 4.3 session_idle_timeout_secs
- **类型**: u64
- **默认值**: `3600`（1小时）
- **说明**: 会话空闲超时时间（秒）
- **实际效果**: 超过此时间未活动的会话将被关闭；`0` 禁用空闲回收
- **配置建议**: 
  - 交互式使用: 1800-3600 秒
  - 批处理场景: 86400 秒（1天）或更长

### 4.4 default_username
- **类型**: String
- **默认值**: `"root"`
- **说明**: 默认管理员用户名
- **实际效果**: 首次启动时创建的默认用户
- **配置建议**: 生产环境建议修改

### 4.5 默认管理员口令（bootstrap_password）
- **类型**: String（不入配置文件）
- **来源**: 启动时按以下优先级解析：
  1. 环境变量 `LINKRS_PASSWORD`（显式注入）
  2. 秘密文件 `<storage_path>/bootstrap_password`（owner-only 权限；首次启动自动生成 24 位随机口令并写入，后续启动复用）
- **说明**: `default_username` 对应的引导口令
- **实际效果**: 首次启动创建默认用户时使用；`serde(skip)`，永不写入/读出配置文件，Debug 输出脱敏
- **配置建议**: 生产环境通过 `LINKRS_PASSWORD` 注入后立即修改；本地开发可直接使用生成口令

### 4.6 force_change_default_password
- **类型**: bool
- **默认值**: `true`
- **说明**: 是否强制修改默认密码
- **实际效果**: 
  - `true`: 首次登录必须修改密码
  - `false`: 允许使用默认密码
- **配置建议**: 生产环境建议启用

### 4.7 bcrypt_cost
- **类型**: u32
- **默认值**: `12`
- **说明**: bcrypt 密码哈希成本因子（范围 4-12），修改后对后续哈希实时生效，无需重启
- **实际效果**: 
  - 成本越高，密码哈希越安全，但每次创建用户/修改密码耗时越长（成本 12 约 200-300ms）
  - 成本 4-6 约 1ms 级别，适合本地开发与低配置机器
- **配置建议**: 
  - 生产环境: `12`（默认值）
  - 本地开发/低配置机器: `4` 或 `6` 可显著降低延迟

---

## 5. 初始化配置 [bootstrap]

### 5.1 auto_create_default_space
- **类型**: bool
- **默认值**: `true`
- **说明**: 是否自动创建默认图空间
- **实际效果**: 
  - `true`: 启动时自动创建默认 Space
  - `false`: 需要手动创建
- **配置建议**: 首次部署建议启用

### 5.2 default_space_name
- **类型**: String
- **默认值**: `"default"`
- **说明**: 默认图空间名称
- **实际效果**: 自动创建的 Space 的名称
- **配置建议**: 根据业务需求命名

### 5.3 single_user_mode
- **类型**: bool
- **默认值**: `false`
- **说明**: 单用户模式
- **实际效果**: 
  - `true`: 跳过认证，始终使用默认用户
  - `false`: 正常认证流程
- **配置建议**: 
  - 个人使用: `true`
  - 多用户环境: `false`

---

## 6. gRPC 服务配置 [grpc]

### 6.1 enabled
- **类型**: bool
- **默认值**: `true`
- **说明**: 是否启用 gRPC 服务

### 6.2 port
- **类型**: u16
- **默认值**: `9669`
- **说明**: gRPC 服务端口（不允许为 0；与 `[http].port` 不得相同）

### 6.2a bind_address
- **类型**: String
- **默认值**: `"127.0.0.1"`
- **说明**: gRPC 监听绑定的接口地址（loopback 之外的绑定需配置 TLS）

### 6.2b tls
- **类型**: 子节 `[grpc.tls]`
- **默认值**: `enabled = false`
- **说明**: gRPC 监听的 TLS 配置（`enabled` / `cert_file` / `key_file`）；`enabled = true` 时证书与私钥路径必须齐全，否则启动失败
- **配置建议**: 回环部署可关闭；对外监听必须提供证书与私钥

### 6.3 max_connections
- **类型**: usize
- **默认值**: `100`
- **说明**: gRPC 最大并发连接数

### 6.4 max_request_size / max_response_size
- **类型**: usize
- **默认值**: `10485760`（10MB）
- **说明**: 最大请求/响应消息大小（字节）

### 6.5 keepalive_interval_secs / keepalive_timeout_secs
- **类型**: u64
- **默认值**: `30` / `10`
- **说明**: Keepalive 间隔与超时（秒，0 表示禁用）

### 6.6 connection_timeout_secs
- **类型**: u64
- **默认值**: `10`
- **说明**: 连接超时时间（秒）

### 6.7 request_timeout_secs
- **类型**: u64
- **默认值**: `60`
- **说明**: 请求超时时间（秒，0 表示禁用）

---

## 7. 优化器配置 [optimizer]

### 7.1 参数列表

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| max_iteration_rounds | usize | 5 | 查询优化最大迭代轮数（>0） |
| max_exploration_rounds | usize | 128 | 查询计划最大探索轮数（>0） |
| enable_cost_model | bool | true | 是否启用代价模型 |
| enable_multi_plan | bool | true | 是否启用多计划候选 |
| enable_property_pruning | bool | true | 是否启用属性剪枝 |
| enable_adaptive_iteration | bool | true | 是否启用自适应迭代 |
| stable_threshold | usize | 2 | 连续多轮无改进时停止优化 |
| min_iteration_rounds | usize | 1 | 最小迭代轮数（不得大于 max_iteration_rounds） |
| statistics_sample_limit | usize | 10000 | 统计信息采样上限（>0） |
| statistics_min_epoch_delta | u64 | 100 | 统计信息最小 epoch 间隔 |
| ordered_existence_batch_limit | usize | 16 | 有序存在扫描候选批次上限（>0）；有效批次为 `limit.clamp(1, 本值)`，越大每次游标步进读取越多主键候选 |
| storage_cost_profile | String | 默认画像 | 存储代价画像 |
| space_cost_profiles | Map | `{}` | 分空间代价画像 |

> **注意：** `[optimizer.rules]` 的 `disabled_rules` / `enabled_rules` 不在查询配置词汇内，仅能通过配置文件与管理接口维护。

### 7.2 优化器规则配置 [optimizer.rules]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| disabled_rules | Vec\<String\> | `[]` | 禁用的优化规则列表 |
| enabled_rules | Vec\<String\> | `[]` | 显式启用的规则列表（优先级高于默认规则集） |

**可用规则列表**（实际规则名，按类别分组；`disabled_rules` / `enabled_rules` 在启动装配时过滤物理启发式规则集，名称带或不带 `Rule` 后缀均可匹配，未知规则名启动时告警）:
- 谓词下推（predicate_pushdown）: `PushFilterDownInnerJoinRule`、`PushFilterDownLeftJoinRule`、`PushFilterDownCrossJoinRule`、`PushFilterDownTraverseRule`、`PushFilterDownGetNbrsRule`、`PushFilterDownScanVerticesRule`、`PushFilterDownScanEdgesRule`、`PushFilterDownExpandAllRule`、`PushFilterDownNodeRule`、`PushFilterDownAllPathsRule`、`PushVFilterDownScanVerticesRule`、`PushEFilterDownRule`、`EliminateRedundantTagFilterRule`
- 投影下推（projection_pushdown）: `PushProjectDownJoinRule`、`PushProjectDownGetNeighborsRule`、`PushProjectDownGetVerticesRule`、`PushProjectDownGetEdgesRule`、`PushProjectDownScanVerticesRule`、`PushProjectDownScanEdgesRule`、`PushProjectDownAppendVerticesRule`
- LIMIT 下推（limit_pushdown）: `PushLimitDownScanVerticesRule`、`PushLimitDownScanEdgesRule`、`PushLimitDownGetVerticesRule`、`PushLimitDownGetEdgesRule`、`PushLimitDownIndexScanRule`、`PushTopNDownIndexScanRule`、`ConvertSortLimitToTopNRule`
- 合并（merge）: `CombineFilterRule`、`CollapseProjectRule`、`CollapseConsecutiveProjectRule`、`MergeGetNbrsAndDedupRule`、`MergeGetNbrsAndProjectRule`、`MergeGetVerticesAndDedupRule`、`MergeGetVerticesAndProjectRule`
- 消除（elimination）: `EliminateFilterRule`、`EliminateSortRule`、`EliminateAppendVerticesRule`、`EliminateEmptySetOperationRule`、`EliminateRowCollectRule`、`RemoveNoopProjectRule`、`RemoveAppendVerticesBelowJoinRule`、`DedupEliminationRule`
- Join 优化（join_optimization）: `LeftJoinToInnerJoinRule`、`JoinToExpandRule`、`JoinToAppendVerticesRule`、`JoinEliminationRule`、`JoinReorderRule`、`JoinConditionSimplifyRule`、`MergeConsecutiveExpandRule`
- 聚合（aggregate）: `PushFilterDownAggregateRule`

---

## 8. 并行执行配置 [parallel]

查询内并行分区采用总开关关闭、按形状灰度放行。`enabled` 保持 false；只有 `allow_ordered_parallel_expand` 默认打开，放行已证明等价的 rowless 单跳分组计数与有序去重，纯计数和通用聚合仍走串行。

`allow_*` 系列是形状级灰度白名单，**仅在 `enabled=false` 时生效**：每个开关只额外放行一类形状。若把 `enabled` 设为 true，白名单会被整体短路（所有形状都通过总开关），此时任何 `allow_*` 取值都不再产生差别；其余门槛（存储自证域、行数阈值、结构检查）在两种情况下都照常生效。因此不要期望单独打开某个 `allow_*` 就能在总开关受控的前提下放行单一形状。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | false | 查询内并行分区总开关 |
| workers | usize | 8 | 共享调度器的工作线程数（>0） |
| min_rows_per_partition | u64 | 100000 | 每个分区的最小行数（低于阈值拒绝分区） |
| max_partitions | usize | 8 | 单个扫描的最大分区数 |
| max_buffered_chunks | usize | 10 | 每个分区 worker 的最大缓冲块数（背压） |
| fixed_overhead_rows | u64 | 0 | 经济门：启动固定开销（行当量）。三项全 0 时经济门关闭，仅保留行数阈值；按硬件标定 |
| per_partition_rows | u64 | 0 | 经济门：每分区固定开销（行当量） |
| exchange_row_per_mille | u32 | 0 | 经济门：每行跨 gather 的交换成本（行当量，千分比；50 = 0.05 行当量/行） |
| vertex_id_start | Option\<i64\> | null | 可选顶点 ID 范围下界（与 end 同时设置才生效） |
| vertex_id_end | Option\<i64\> | null | 可选顶点 ID 范围上界（开区间） |
| allow_pure_count_chain | bool | false | 总开关关闭时仍放行纯计数链；默认关闭以保持微查询串行 |
| allow_global_aggregate | bool | false | 总开关关闭时仍放行其他聚合根形状 |
| allow_ordered_parallel_expand | bool | true | 放行 rowless 单跳展开的分组计数与有序去重 |
| allow_parallel_count_frontier | bool | false | 放行计数前沿分区；收益未稳定，保持关闭 |

生产默认只改变执行形状，不改变查询数值。回滚时将 `allow_ordered_parallel_expand` 设回 false、`workers` 与 `max_partitions` 设回 1 即可；无需数据迁移。

---

## 9. 存储引擎配置 [storage]

### 9.1 基础参数

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| engine | String | propertygraph | 存储引擎类型 |
| compression | String | none | 压缩算法（none/lz4/zstd/snappy） |
| compression_level | u32 | 3 | 压缩级别（0-9） |
| checkpoint_interval_secs | u64 | 300 | Checkpoint 间隔（秒，0 禁用） |
| sync_mode | String | full | WAL 同步策略：`full` / `normal` / `off`（映射 WAL SyncPolicy） |
| max_db_size | u64 | 0 | 最大数据库大小（字节，0 不限制） |
| auto_statistics | bool | true | 是否自动收集统计信息 |
| statistics_interval_secs | u64 | 60 | 统计信息收集间隔（秒） |
| ttl_purge_enabled | bool | false | 是否启用 TTL 过期行后台自动清理（默认关闭，过期行仅由 `PURGE EXPIRED` 显式回收） |
| ttl_purge_interval_secs | u64 | 3600 | TTL 后台清理执行间隔（秒）；开关关闭或该值为 0 均不启动清理任务 |

### 9.2 内存预算

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| max_memory_bytes | u64 | 536870912（512MB） | 存储总内存预算（字节） |
| index_memory_bytes | u64 | 134217728（128MB） | 原生索引独立内存预算（不得超过总预算） |
| memory_soft_ratio | f64 | 0.80 | 软内存压力水位（0 < soft < hard <= 1） |
| memory_hard_ratio | f64 | 0.95 | 硬内存准入水位 |

### 9.3 快照与墓碑

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| max_active_snapshots | usize | 1000 | 最大活跃快照数 |
| max_snapshot_age_secs | u64 | 300 | 快照最大存活时间（秒） |
| max_tombstones | usize | 1000000 | 保留墓碑数量上限 |
| max_tombstone_bytes | u64 | 268435456（256MB） | 墓碑估算内存上限（字节） |
| index_gc_batch | usize | 10000 | 每次 GC 最多压缩的索引数量 |
| operation_timeout_secs | u64 | 30 | 维护操作最大时长（秒） |
| dirty_flush_operations | u64 | 50000 | 触发 flush 的脏操作数阈值 |
| dirty_flush_bytes | u64 | 67108864（64MB） | 触发 flush 的脏数据量阈值（字节） |

### 9.4 缓存与编码

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| cache_ttl_secs | u64 | 60 | 记录缓存 TTL（秒，0 禁用） |
| cache_tti_secs | u64 | 300 | 记录缓存 TTI（秒，0 禁用） |
| string_min_rows | usize | 50 | 字符串编码分析所需最小行数 |
| avg_length_threshold | usize | 16 | 考虑 FSST 编码的最小平均字符串长度 |
| cardinality_ratio_threshold | f64 | 0.5 | 低于该基数比（distinct/total）优先字典编码 |
| fsst_rebuild_threshold | f64 | 0.2 | 触发 FSST 重建的新旧数据比 |
| index_pool_capacity_bytes | u64 | 134217728（128MB） | 每 shard 索引缓冲池容量（字节） |
| index_eviction_enabled | bool | true | 内存压力下是否启用 chunk 级驱逐 |
| index_eviction_high_ratio | f64 | 0.85 | 驱逐触发高水位（usage/capacity） |
| index_eviction_low_ratio | f64 | 0.65 | 驱逐目标低水位（须小于高水位） |

---

## 10. 查询资源限制 [query_resource]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| max_memory_per_query | u64 | 0 | 单查询阻塞算子内存上限（字节，0 使用引擎默认 512 MiB） |
| spill_dir | string | 空 | 查询 spill 目录；空表示系统临时目录 |
| spill_max_files | usize | 256 | 单查询 spill run 文件数上限（必须 >0） |
| spill_disk_bytes | u64 | 2147483648 | 单查询 spill 字节上限（字节，0 不限制） |
| spill_collector_rows | Option\<u64\> | null | 终端 collector 落盘行数阈值；0 表示禁用 |
| max_concurrent_queries | usize | 100 | 最大并发查询数（0 不允许，必须 >0） |
| query_timeout_secs | u64 | 0 | 查询超时（秒，0 不限制） |
| max_result_size | u64 | 0 | 最大结果集大小（字节，0 不限制） |
| max_vertex_scan | usize | 1000000 | 单查询最大顶点扫描数 |
| max_edge_scan | usize | 10000000 | 单查询最大边扫描数 |

---

## 11. 列式快速路径配置 [columnar]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| column_block_enabled | bool | true | 是否启用存储列块扫描路径（默认开启，行式路径保留为回退；输出与行式路径逐位一致，开启后 PROFILE/EXPLAIN ANALYZE 中可观察 `column_block_hits`；回滚通过修改本配置项，行式路径为唯一回退） |

---

## 12. 监控配置 [monitoring]

### 12.1 顶层参数

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | true | 是否启用监控 |
| memory_cache_size | usize | 1000 | 内存缓存大小（保留最近N条查询，>0） |
| slow_query_threshold_ms | u64 | 1000 | 内存执行画像慢查询阈值（毫秒）：控制内存查询画像保留与聚合统计的过滤口径，不控制文件落盘 |
| progress_report_rows_interval | u64 | 0 | 查询进度通知的行间隔（0 禁用进度上报） |
| histogram_buckets_per_decade | usize | 16 | 延迟直方图精度：每个十进制区间内的桶数（校验区间 4..=32，每桶一个原子计数） |
| timeseries_retention_secs | usize | 3600 | 时序环形缓冲保留时长（秒，校验区间 60..=86400） |
| resource_sample_interval_secs | u64 | 60 | 资源采样间隔（秒，校验区间 1..=3600） |
| metrics_access | String | `"public"` | `/v1/metrics` 访问策略：`public` / `token` / `admin`；`space` 标签值即空间名，端口暴露在共享网络时应改用 `token` 或 `admin` |
| metrics_token | String | `""` | `metrics_access = "token"` 时的 Bearer token；可用 `Authorization: Bearer <token>` 或 `X-Metrics-Token` 传入，设为 token 模式但留空会在校验阶段报错 |
| stats_persistence_interval_secs | u64 | 30 | 累计统计快照写入间隔（秒，校验区间 0..=3600）；写 `<storage>/statistics.json`，0 表示不持久化（重启归零） |
| space_metric_limit | usize | 512 | 按空间维度跟踪的计数器上限（>0）；超限不再新建 scope，计入 `linkrs_cardinality_dropped_total` |
| index_metric_limit | usize | 4096 | 按索引维度跟踪的计数器上限（>0）；同上 |

### 12.2 慢查询日志 [monitoring.slow_query_log]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | true | 是否启用慢查询日志 |
| threshold_ms | u64 | 1000 | 文件慢查询阈值（毫秒，>0）：控制落盘到 `log_file_path` 的口径，与顶层内存阈值独立配置 |
| log_file_path | String | `"slow_query.log"` | 慢查询日志文件名或绝对路径；裸文件名解析到 `[log].dir` 下，含目录的相对路径会被拒绝，绝对路径原样使用 |
| max_file_size_mb | u64 | 100 | 单文件轮转大小（MB） |
| max_files | u32 | 5 | 保留的日志文件数 |
| verbose_format | bool | false | 是否使用详细格式 |
| buffer_size | usize | 1024 | 有界异步写队列长度（校验区间 1..=65536）；队列满时丢弃并累加 `linkrs_slow_query_log_dropped_total`，查询线程永不阻塞 |
| json_format | bool | false | 是否使用 JSON 格式 |
| sample_rate | u32 | 1 | 落盘采样比例（>0）：`1` 表示每条慢查询都写，`N` 表示每 N 条写 1 条；被跳过的记录不计入 `linkrs_slow_query_log_dropped_total` |

> **注意：** 旧版文档中的 `slow_query_log_dir`、`slow_query_log_retention_days` 已被 `[monitoring.slow_query_log]` 子节取代。
>
> **慢查询三阈值适用范围：** 顶层 `slow_query_threshold_ms` 用于内存执行画像与聚合统计过滤；
> `[monitoring.slow_query_log].threshold_ms` 用于文件落盘过滤；`QueryManager` 会话事件阈值用于
> `SlowQueryDetected` 事件触发。三者独立配置，暂不合并。
>
> **分位引擎适用范围：** 全局延迟分布使用定长 log-linear 桶（1µs–100s，每十进制 `histogram_buckets_per_decade` 个桶），
> `avg/p50/p95/p99` 由桶计数内插得到，Prometheus 侧导出 `_bucket{le}`/`_sum`/`_count`；
> 按模式聚合的分位（`AggregatedQueryStats p95/p99`）由 t-digest 在读取时估算，写入路径不再计算分位。
>
> **开关语义：** `[monitoring.slow_query_log].enabled = false` 时不创建目录、不建文件、不起写线程；
> `threshold_ms` 与顶层 `slow_query_threshold_ms` 同时生效（两者取更严者才落盘）。
> 资源采样由后台任务按 `resource_sample_interval_secs` 驱动，与是否有监控页面打开无关。
>
> **数字字符串已知限制：** 范围谓词与快照包络对数字字符串按字典序比较，可能与数值顺序不一致；
> 为控制剪枝风险暂不改变该语义。
>
> **去重口径：** 采样去重与快照去重均不含空值；空值单独由空值数统计。

---

## 13. 向量检索配置 [vector]

向量检索支持两种引擎：`local`（内置，默认）与 `qdrant`（外部服务，需启用 `vector-qdrant` feature）。

整个 `[vector]` 段参与启动期校验（`Config::validate`）：`engine = "qdrant"` 但未启用后端、HNSW `ef_construct < max(2*m, 4)`、量化的类型/参数组合非法、存储阈值越界，都会在启动时报错退出，不再静默关闭向量检索。

### 13.1 顶层参数

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | false | 是否启用向量检索（二级索引默认关闭，需显式开启） |
| engine | String | `"local"` | 引擎类型：`local` 或 `qdrant` |
| collection.granularity | String | `"space"` | 向量集合粒度：`space`（单空间单集合，按`group_id`隔离）或 `field`（单字段单集合，物理隔离） |
| limits.default_max_points | u64 | 0 | 新集合的活跃点上限（0 不限制）；本地引擎强制执行，远程后端忽略 |
| embedding | 子节（可选） | 无 | 后端无关嵌入端点（feature `embedding`），本地与远程引擎共享；存在 `[vector.qdrant.embedding]` 时被其覆盖。结构同 §13.3 的 `[vector.qdrant.embedding]` |
| embedding_query_preprocessor | 子节（可选） | 无 | 读侧预处理器覆盖（feature `embedding`）；共享 `embedding` 配置携带写侧（document）预处理器 |
| rerank | 子节（可选） | 无 | 召回后重排（feature `rerank`）：`base_url` / `model` / `max_candidates`（1..=100，默认 20）/ `fusion` / `text_field`；缺省禁用零开销，配置非法仅告警并禁用，不阻断启动 |
| retention.* | - | 见下 | Outbox 保留策略 |

### 13.2 本地引擎 [vector.local]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| data_dir | Option\<PathBuf\> | null | 数据目录（缺省为 `<storage_path>/vector`） |
| hnsw.m | usize | 16 | HNSW 每层最大连接数 |
| hnsw.ef_construct | usize | 100 | HNSW 构建动态列表大小 |
| hnsw.full_scan_threshold | usize | 0 | 全量扫描阈值（0 禁用） |
| hnsw.ef_search | usize | 0 | 搜索动态列表大小（0 用引擎默认） |
| hnsw.iterative_max_rounds | usize | 0 | 迭代搜索最大轮数 |
| hnsw.max_scan_tuples | u64 | 0 | 最大扫描元组数 |
| ivf.lists | u32 | 0 | IVF 聚类中心数（0 自动） |
| ivf.auto_promotion | bool | false | 是否自动从全量扫描晋升为 IVF |
| ivf.min_build_points | u64 | 100000 | 构建 IVF 所需最小点数 |
| ivf.sample_limit | usize | 65536 | 训练采样上限 |
| ivf.kmeans_max_iter | u32 | 10 | K-means 最大迭代次数 |
| ivf.drift_threshold | f64 | 0.10 | 质心漂移阈值 |
| ivf.drift_check_interval | u64 | 25000 | 漂移检查间隔（点数） |
| ivf.default_nprobe | usize | 8 | 默认探测中心数 |
| ivf.max_probes | usize | 0 | 最大探测中心数（0 不限制） |
| quantization.quantization_type | Option\<String\> | null | 量化类型（scalar/binary/product） |
| quantization.quantile | Option\<f32\> | null | 量化分位数 |
| quantization.compression | Option\<String\> | null | 压缩比（x4/x8/x16/x32/x64） |
| quantization.always_ram | Option\<bool\> | null | 量化数据是否常驻内存 |
| quantization.enabled | bool | false | 是否启用量化 |
| hnsw.max_indexing_threads | usize | 0 | 图构建并行度（0 引擎默认、1 串行、n≥2 并发） |
| hnsw.on_disk | Option\<bool\> | null | 图是否落盘（本地引擎仅记录，不落盘） |
| hnsw.payload_m | usize | 0 | 过滤图每层连接上限（0 由 `m` 推导） |
| hnsw.stale_rebuild_ratio | Option\<f64\> | null | 覆写比例超过该值触发重建（null 关闭） |

#### [vector.local.storage]

引擎级存储调优，作用于该引擎根目录下的**所有**集合（非单集合布局）。缺省字段保持引擎默认。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| wal_checkpoint_bytes | Option\<u64\> | 67108864 | WAL 累计字节达到该值触发后台检查点 |
| compaction_threshold | Option\<f64\> | 0.20 | 墓碑比例触发物理回收，须在 (0,1) |
| meta_save_interval | Option\<u64\> | 64 | 每 N 个事务落一次 meta.bin |
| payload_block_size | Option\<usize\> | 128 | payload 块字节数 |
| payload_page_size_bytes | Option\<usize\> | 33554432 | payload 页字节数，须为块大小的整数倍 |

### 13.3 Qdrant 引擎 [vector.qdrant]

> 仅当 `engine = "qdrant"` 时生效。旧版 `[vector.connection]` / `[vector.timeout]` / `[vector.embedding]` 均已迁移至此；`retry` 重试配置已移除。

#### [vector.qdrant] 顶层
| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | false | 是否启用 qdrant 客户端（需与顶层`enabled`同时开启） |
| engine | String | `"qdrant"` | 客户端引擎类型标识（当前固定 qdrant） |

#### [vector.qdrant.connection]
| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| host | String | `"localhost"` | Qdrant 服务地址 |
| port | u16 | 6334 | gRPC 端口（默认传输） |
| http_port | Option\<u16\> | null | HTTP 端口（HTTP 传输或健康检查用） |
| transport | String | `"grpc"` | 传输方式：`grpc` 或 `http` |
| use_tls | bool | false | 是否使用 TLS |
| api_key | Option\<String\> | null | API Key |
| connect_timeout_secs | u64 | 5 | 连接超时（秒） |

#### [vector.qdrant.collection]

新建集合时的默认布局，仅在 linkrs 创建集合时生效；已存在集合以服务端为准。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| shard_number | Option\<u32\> | null | 分片数（≥1） |
| replication_factor | Option\<u32\> | null | 副本数（≥1） |
| write_consistency_factor | Option\<u32\> | null | 每写需确认的副本数（≥1，且不超过副本数） |
| on_disk_payload | Option\<bool\> | null | payload 是否落盘 |
| vectors_on_disk | Option\<bool\> | null | 向量本体是否落盘 |
| strict_mode_enabled | Option\<bool\> | null | 是否启用严格模式查询限制 |
| max_points | Option\<u64\> | null | 活跃点上限（本地引擎执行，远程忽略） |
| hnsw.m / ef_construct / full_scan_threshold / max_indexing_threads / on_disk / payload_m | Option | null | HNSW 默认值，未设字段由服务端默认 |
| quantization.* | 子节（可选） | 无 | 结构与 §13.2 的 `quantization` 一致 |
| optimizers.deleted_threshold / vacuum_min_vector_number / default_segment_number / max_segment_size / memmap_threshold / indexing_threshold / flush_interval_sec / max_optimization_threads | Option | null | 段优化器默认值，映射为 Qdrant `optimizers_config` |
| wal.wal_capacity_mb / wal_segments_ahead | Option\<u64\> | null | 写前日志默认值，映射为 Qdrant `wal_config` |

#### [vector.qdrant.timeout]
| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| request_timeout_secs | u64 | 30 | 通用请求超时（秒） |
| search_timeout_secs | u64 | 60 | 搜索超时（秒） |
| upsert_timeout_secs | u64 | 30 | 写入超时（秒） |

#### [vector.qdrant.embedding]（可选）

未配置时仅支持显式向量读写，`TEXT`向量查询返回明确错误；离线单机部署请保持未配置。已配置时仅支持**读时**文本查询（写入仍需显式向量列）；写时自动向量化未实现，`vector.auto_embed_text` 已移除。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| base_url | String | `"http://localhost:11434/api/embeddings"` | 嵌入 API 端点 |
| api_key | Option\<String\> | null | 嵌入 API 密钥（OpenAI 等需要） |
| model | String | `"all-minilm"` | 嵌入模型名称 |
| timeout_secs | u64 | 30 | 嵌入请求超时（秒） |
| dimension | usize | 必填 | 期望向量维度（启动期校验，缺失则启动失败；须与索引`vector_size`一致） |

文本预处理器 `[vector.qdrant.embedding.preprocessor]`（可选）：

| 类型 | 说明 | 额外字段 |
|------|------|---------|
| `none` | 无预处理（默认） | 无 |
| `prefix` | 为文本添加固定前缀 | `prefix` (String) |
| `template` | 使用模板替换 `{{text}}` 占位符 | `template` (String) |
| `nomic` | Nomic-Embed 任务类型前缀 | `task_type` (String) |
| `stella` | Stella 任务类型前缀 | `task_type` (String) |

**Nomic task_type**: `search_query` / `search_document` / `classification` / `clustering`
**Stella task_type**: `s2p_query` / `s2s_document` / `p2p_query` / `p2p_document`

### 13.4 Outbox 保留策略 [vector.retention]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | true | 是否启用保留清理 |
| prune_interval_secs | u64 | 3600 | 清理执行间隔（秒） |
| grace_lsn_distance | u64 | 10000 | LSN 滞后宽限距离 |
| max_applied_age_ms | u64 | 86400000 | 已应用记录最大保留时间（毫秒） |
| max_archive_rows | u64 | 100000 | 归档行数上限 |

---

## 14. 全文检索配置 [fulltext]

全文索引基于 BM25（tantivy 引擎）。全文与向量同为默认关闭的二级索引，需显式开启；全文按字段建独立目录，向量按`space`/`field`粒度建集合，物理结构不强制统一。

全文支持点与边文本，向量仅支持点；边变更永不产生向量点。混合检索首期仅提供应用层`rrf_fuse`/`weighted_fuse`辅助，调用前需将向量点 ID（`{vid}#tag#field`）归一化为全文文档 ID（点为`{vid}`，边为`{src}->{dst}#{ranking}`）。

### 14.1 顶层参数

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | false | 是否启用全文检索 |
| default_engine | String | `"bm25"` | 默认引擎（当前仅 bm25） |
| index_path | PathBuf | `"data/fulltext"` | 全文索引存储目录 |
| cache_size | usize | 100 | 索引缓存大小 |
| max_result_cache | usize | 1000 | 结果缓存条数上限 |
| result_cache_ttl_secs | u64 | 60 | 结果缓存 TTL（秒） |

### 14.2 同步配置 [fulltext.sync]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| queue_size | usize | 10000 | 同步队列大小 |
| commit_interval_ms | u64 | 1000 | 提交间隔（毫秒） |
| batch_size | usize | 100 | 批量大小 |
| failure_policy | String | `"fail_open"` | 同步失败策略：`fail_open` / `fail_closed` |

### 14.3 Tantivy 引擎配置 [fulltext.tantivy]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| writer_memory_budget | usize | 50000000 | 写入器内存预算（字节） |
| tokenizer | String | `"default"` | 分词器：`default` / `jieba` / `raw` / `whitespace` |
| doc_store_cache_num_blocks | usize | 100 | 文档存储缓存块数 |
| bm25_params.k1 | f32 | 1.2 | BM25 词频调节参数 |
| bm25_params.b | f32 | 0.75 | BM25 文档长度调节参数 |

---

## 15. 嵌入式运行时配置 [embedded.runtime]

用于嵌入式场景（`#[cfg(feature = "embedded")]`）的数据库实例运行参数。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| path | Option\<PathBuf\> | null | 数据库路径；`null` 表示纯内存模式 |
| cache_size_mb | usize | 64 | 页缓存大小（MB） |
| default_timeout_secs | u64 | 30 | 默认操作超时（秒） |
| enable_wal | bool | true | 是否启用 WAL（写前日志） |
| read_only | bool | false | 是否以只读方式打开 |
| create_if_missing | bool | true | 数据库不存在时是否自动创建 |
| max_open_files | usize | 100 | 最大打开文件数 |
| worker_threads | usize | 0 | 后台工作线程数（0 = 自动检测） |

### 示例

```toml
[embedded.runtime]
path = "data/embedded"      # 省略则为纯内存模式
cache_size_mb = 128
enable_wal = true
read_only = false
create_if_missing = true
max_open_files = 200
worker_threads = 4
```

---

## 16. HTTP 跨域配置 [http]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | true | 是否启用 HTTP 服务（与 `[grpc].enabled` 至少一个为 true） |
| bind_address | String | `127.0.0.1` | HTTP 监听绑定的接口地址；非回环绑定时强制严格 CORS 白名单且禁止 `single_user_mode` |
| port | u16 | 9758 | HTTP 监听端口（不允许为 0；与 `[grpc].port` 不得相同） |
| request_timeout_secs | u64 | 60 | 请求超时时间（秒） |
| max_request_size | usize | 10485760 | 最大请求体大小（字节，>0） |
| cors_enabled | bool | true | 是否挂载跨域层；关闭则不处理任何跨域头 |
| cors_allowed_origins | Vec\<String\> | [] | 来源白名单；为空时保持开发宽松模式（任意来源）并输出警告日志 |
| static_dir | Option\<String\> | null | 静态文件服务目录（相对配置文件目录解析）；为空时不托管，保持纯 API 行为 |
| static_index | String | `index.html` | 无扩展名未知路径的回退页文件名（单页应用） |
| static_fallback | bool | true | 是否把无扩展名未知路径重写到回退页；缺失指纹资产恒为 404 |
| static_immutable_max_age_secs | u64 | 31556952 | `/_app/immutable/` 指纹资产的长缓存秒数 |
| https_enabled | bool | false | 是否启用 HTTPS |
| https_cert_file | Option\<String\> | null | HTTPS 证书路径（`https_enabled = true` 时必填） |
| https_key_file | Option\<String\> | null | HTTPS 私钥路径（`https_enabled = true` 时必填） |

来源条目格式为 `http(s)://host[:port]`，不带路径；非法条目启动失败。
会话标识走 `X-Session-ID` 请求头而非 Cookie，默认不开启凭证模式。

### 示例（生产严格模式）

```toml
[http]
cors_enabled = true
cors_allowed_origins = ["https://console.example.com"]
```

生产四项清单：关闭宽松模式、填写精确来源、启用加密传输、前后端来源对齐。

## 17. 口令策略配置 [security.password_policy]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| min_length | usize | 8 | 最小口令长度（校验下限为 8） |
| require_uppercase | bool | true | 要求大写字母 |
| require_lowercase | bool | true | 要求小写字母 |
| require_digit | bool | true | 要求数字 |
| require_special | bool | false | 要求特殊字符（`!@#$%^&*()-_=+[]{}|;:',.<>?/`~"\` 常见可打印符号子集） |
| max_age_days | u64 | 0 | 口令最长存活天数；0 表示不过期，超期后登录标记并阻断非改密请求 |
| history_size | usize | 0 | 历史口令保留条数；0 表示不检查复用 |

校验收敛在执行路径统一钩子：管理面建用户/重置口令与查询通道建用户/改用户（含新口令）/改密共用同一套规则，前端仅做强度提示。
种子账号（默认 `root/root`）豁免一次策略校验，靠强制改密流程补偿。

## 18. 审计日志配置 [security.audit]

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| enabled | bool | false | 是否启用审计日志 |
| log_file | String | `"audit.log"` | 审计日志文件名或绝对路径；解析规则同 `[monitoring.slow_query_log].log_file_path`（裸文件名解析到 `[log].dir` 下，含目录的相对路径被拒绝） |

## 19. 迁移配置 [migration]

目录字段缺省时派生自 `<storage_path>/migration/`（`checkpoints`、`backups`、`migration.lock`）；无数据目录时对应能力禁用。相对路径相对配置文件目录解析。

| 参数 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| batch_size | usize | 1000 | 迁移批大小（>0） |
| checkpoint_dir | Option\<PathBuf\> | null | Checkpoint 目录（缺省 `<storage_path>/migration/checkpoints`） |
| backup_dir | Option\<PathBuf\> | null | 备份目录（缺省 `<storage_path>/migration/backups`） |
| lock_path | Option\<PathBuf\> | null | 迁移锁文件路径（缺省 `<storage_path>/migration.lock`） |
| drain_timeout_ms | u64 | 5000 | 排空超时（毫秒，>0） |
| min_free_bytes | u64 | 0 | 目标盘最小剩余空间（字节，0 不检查） |

### 示例

```toml
[security.password_policy]
min_length = 8
require_uppercase = true
require_lowercase = true
require_digit = true
require_special = false
max_age_days = 90
history_size = 5
```

---

## 配置示例

### 开发环境配置

```toml
[database]
host = "127.0.0.1"
port = 9758
storage_path = "data/linkrs"
max_sessions = 100

[transaction]
default_timeout = 60
max_concurrent_transactions = 100
auto_commit = false

[log]
level = "debug"
dir = "logs"
basename = "linkrs"
max_file_size_mb = 50
max_files = 3

[auth]
enable_authorize = false
failed_login_attempts = 0
session_idle_timeout_secs = 7200
default_username = "root"
force_change_default_password = false
bcrypt_cost = 6  # 本地开发可调低，生产建议 12

[bootstrap]
auto_create_default_space = true
default_space_name = "default"
single_user_mode = true

[grpc]
enabled = true
port = 9669

[parallel]
enabled = false
workers = 8
max_partitions = 8
allow_ordered_parallel_expand = true

[vector]
enabled = true
engine = "local"

[fulltext]
enabled = false

[optimizer]
max_iteration_rounds = 3
max_exploration_rounds = 64
enable_cost_model = true
enable_multi_plan = true
enable_property_pruning = true
enable_adaptive_iteration = true
stable_threshold = 2
min_iteration_rounds = 1

[monitoring]
enabled = true
memory_cache_size = 500
slow_query_threshold_ms = 500
```

### 生产环境配置（Qdrant 向量后端）

```toml
[database]
host = "0.0.0.0"
port = 9758
storage_path = "/var/lib/linkrs/data"
max_sessions = 100

[transaction]
default_timeout = 30
max_concurrent_transactions = 2000
auto_commit = false

[log]
level = "info"
dir = "/var/log/linkrs"
basename = "linkrs"
max_file_size_mb = 500
max_files = 20

[auth]
enable_authorize = true
failed_login_attempts = 5
session_idle_timeout_secs = 3600
default_username = "admin"
force_change_default_password = true
bcrypt_cost = 12
# 引导口令不入配置文件：通过环境变量 LINKRS_PASSWORD 注入，
# 或使用首次启动自动生成并写入 <storage_path>/bootstrap_password 的随机口令

[bootstrap]
auto_create_default_space = true
default_space_name = "production"
single_user_mode = false

[http]
cors_enabled = true
cors_allowed_origins = ["https://console.example.com"]

[security.password_policy]
min_length = 8
require_uppercase = true
require_lowercase = true
require_digit = true
require_special = false
max_age_days = 90
history_size = 5

[query_resource]
max_concurrent_queries = 100
query_timeout_secs = 60

[storage]
max_memory_bytes = 1073741824   # 1GB
index_memory_bytes = 268435456  # 256MB

[vector]
enabled = true
engine = "qdrant"

[vector.qdrant]
enabled = true

[vector.qdrant.connection]
host = "qdrant.example.com"
port = 6334
http_port = 6333
use_tls = true
# api_key = "your-api-key"

[vector.qdrant.timeout]
request_timeout_secs = 30
search_timeout_secs = 60
upsert_timeout_secs = 30

# 嵌入服务配置（可选）
# 使用 OpenAI 嵌入模型
[vector.qdrant.embedding]
base_url = "https://api.openai.com/v1/embeddings"
api_key = "sk-xxx"
model = "text-embedding-3-small"
dimension = 1536
timeout_secs = 60

[fulltext]
enabled = true
index_path = "/var/lib/linkrs/fulltext"

[fulltext.tantivy]
writer_memory_budget = 100000000
tokenizer = "jieba"

[optimizer]
max_iteration_rounds = 10
max_exploration_rounds = 256
enable_cost_model = true
enable_multi_plan = true
enable_property_pruning = true
enable_adaptive_iteration = true
stable_threshold = 2
min_iteration_rounds = 1

[monitoring]
enabled = true
memory_cache_size = 5000
slow_query_threshold_ms = 1000

[monitoring.slow_query_log]
enabled = true
threshold_ms = 1000
log_file_path = "/var/log/linkrs/slow_query.log"
max_file_size_mb = 500
max_files = 10
```

---

## 配置加载优先级

1. 配置文件中的显式配置
2. 配置文件中省略的字段使用默认值（默认值与用户文件做**深合并**：表逐键覆盖，数组为整体替换——要改动数组项须整组重新赋值）
3. **环境变量覆盖**（高于文件配置）：`LINKRS_STORAGE_PATH`、`LINKRS_LOG_DIR`、`LINKRS_LOG_LEVEL`、`LINKRS_HTTP_PORT`、`LINKRS_GRPC_PORT`、`LINKRS_HTTP_BIND`、`LINKRS_GRPC_BIND`、`LINKRS_PASSWORD`（引导口令）、`LINKRS_CONFIG_DIR`（用户配置目录）；空字符串视为未设置（端口变量除外，空串会解析失败）
4. 路径类配置相对于配置文件所在目录解析；`~` 开头的路径展开为用户主目录；慢查询/审计日志文件名解析到 `[log].dir` 下（见 §12.2）
5. 运行时可通过查询语句查看/修改部分配置（`SHOW CONFIGS` / `UPDATE CONFIGS`，
   详见《05_other_statements.md》配置管理节）

## 配置 feature 门控

以下配置节依赖编译期 feature，未启用对应 feature 时该节属于未知节、配置文件含它将启动失败：

| 配置节 | 依赖 feature |
|--------|--------------|
| `[grpc]` / `[http]` / `[auth]` / `[bootstrap]` / `[security]` | `server` |
| `[vector]` | `vector` |
| `[vector.qdrant]` | `vector-qdrant` |
| `[vector.embedding]` / `embedding_query_preprocessor` | `embedding` |
| `[vector.rerank]` | `rerank` |
| `[embedded.runtime]` | `embedded` |

查询可访问的模块为 database、transaction、log、auth、bootstrap、
http、security、optimizer、monitoring 九个节；grpc、parallel、storage、
query_resource、columnar、monitoring 慢查询子节与 `progress_report_rows_interval`、
vector、fulltext、embedded 等其余节，以及 `migration` 节，
仅能通过配置文件与管理接口维护，不在查询配置词汇内。
`security` 节经查询访问时使用 `password_` 前缀的扁平键名
（如 `password_min_length` 对应 `[security.password_policy]` 的 `min_length`）；
`auth` 的口令秘密键不可经查询读写。

---

## 配置验证

启动时会自动验证配置：
- 检查必需的配置项
- 验证配置值的合法性（端口非 0、并发数大于 0、内存比率满足 0 < soft < hard <= 1 等）
- HTTPS 启用时必须提供证书与私钥路径

配置错误将导致启动失败并输出错误信息。
