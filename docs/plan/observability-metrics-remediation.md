# 性能监控（Observability）问题清单与治理方案

本文是 `crates/linkrs-metrics` 与相关采集点的治理方案：先列完整问题清单（按严重程度分级），
再给逐项修改方案、验收口径与落地顺序。所有结论均以当前 `main`（`77dcd7b`）代码为准，
行号即该提交下的位置。文中不写"计划编号"以外的历史背景，代码内注释按 `AGENTS.md` 要求保持英文且不带编号。

## 一、结论摘要

监控功能面已具备数据库级骨架：162 个指标、17 个子系统、查询画像、慢查询日志、模式归一化聚合、
Prometheus 导出、8 个 JSON 统计接口、SSE 推送与 12 个前端面板。真正的差距不在"有没有"，
而在**采集口径是否唯一、导出语义是否合法、热点路径是否够便宜**：

| 维度 | 结论 |
|---|---|
| 采集口径 | 同一查询在 HTTP 非流式路径上被记录两次；gRPC 流式路径一次都不记；慢查询日志三个开关是空转 |
| 导出语义 | 无 `# HELP`/`# TYPE`；分位数导出既不是 histogram 也不是 summary；31 个指标用 ms/µs 而非秒；3 个 gauge 叫 `_total`；索引维度不导出 |
| 热点开销 | 单查询约 17 次锁/原子容器访问，其中 5 把全局单锁；Bloom 预检路径上有一把全局 Mutex；每次自增读一次系统时钟，而时间戳无人消费 |
| 采样驱动 | 资源采样挂在 UI 请求上，且单次采集含 100ms `sleep` + 两次全量进程表刷新 + 两次全目录遍历 |

## 二、校验方式与构建现状

复核方式：静态走查 + 调用链交叉验证（`QueryApi` → `pipeline` → transport），并用脚本比对
`MetricType::prometheus_name()` 全量输出与写入语义（`add_value` / `set_value`）。

构建现状（**重要**）：根 `Cargo.toml` 依赖的子模块 `crates/llm-suite` 当前指针为 `0.2.0`，
而根工作区按 `0.1.0` 声明并只补了 3 个 `workspace.dependencies`；实际缺口 20 项
（`bytes`、`base64`、`tokio-tungstenite`、`llm-suite-*` 等），因此 `cargo check` 在解析
workspace manifest 阶段即失败：

```
error inheriting `bytes` from workspace root manifest's `workspace.dependencies.bytes`
```

这是子模块指针前移导致的既有问题，与本次改动无关。为不把仓库构建修复混进监控改造，
本轮验证策略是：

* `crates/linkrs-metrics` 抽出为独立工作区编译并跑单测（该 crate 无 path 依赖，可独立验证）；
* 其他 crate 的改动以 `rustfmt` 语法门 + 全仓引用检索（调用点、字段名、序列名）逐项核对；
* 待子模块指针与根清单对齐后，再跑一次 `cargo check --workspace`。

## 三、完整问题清单

### P0 采集口径缺陷（数字本身不可信）

#### P0-1 同一条查询在 HTTP 非流式路径上被记录两次

`QueryApi::execute_with_operation_storage`（`crates/linkrs-api/src/api_core/query_api.rs:175`）
最终汇入 `execute_query_with_request_scope_profiled`（同文件 `:262`），由
`crates/linkrs-query/src/pipeline/execution.rs:189-190` 记录 `record_query_metrics` +
`record_query_profile`。HTTP 处理函数随后又记一次：

* `crates/linkrs-server/src/http/handlers/query.rs:104`、`:116`、`:135`、`:216`、`:227`、`:245`、`:365`
  调用同文件 `:461-501` 的 `record_success_profile` / `record_failure_profile`。

后者构造的 profile 只填 `execute_us = 总耗时`，并把 `trace_id` 覆盖为 handler 自己生成的 UUID，
于是指标里同时存在一份"真实阶段拆分"和一份"合成拆分"，且两份的 `trace_id` 不同。

实测口径矩阵（**已修正此前报告中的一处误判**：gRPC 一元调用确实经
`graph_service → run_query_plan → QueryApi` 汇入同一 pipeline，因此是 1×）：

| 链路 | 记录次数 | 记录者 |
|---|---|---|
| HTTP 非流式 `/v1/query` | 2× | pipeline + handler |
| HTTP 流式 `/v1/query/stream` | 1× | 仅 `handlers/stream.rs:562-601` |
| gRPC 一元 `ExecuteQuery` | 1× | pipeline |
| gRPC 流式 `ExecuteQueryStream` | **0×** | 无（`grpc/query.rs:177` 起只做转换） |
| 游标拉取 `/v1/cursor/...` | 1×（每次 fetch 一条） | `handlers/cursor.rs:113/145-146` |

后果：`linkrs_queries_total` 对所有 REST 调用翻倍；直方图每查两样本；慢查询表每条两行；
`/v1/statistics/queries` 的 `total_queries`、按类型计数、`error_total` 均为 2 倍。

#### P0-2 三条传输路径三套记录代码，gRPC 流式完全缺失

`handlers/query.rs:461-501`、`handlers/stream.rs:562-601`、`handlers/cursor.rs:100-146`
各自拼装 `QueryMetrics`/`QueryProfile`，字段填充口径互不一致（流式只有 `execute_us`，
游标按 fetch 计次）。`grpc/query.rs:177` 的流式实现没有任何记录调用，因此"用 gRPC 流式跑压测，
监控页全零"。

根因是记录职责放在了 transport 层而不是执行层。修法是把"一次查询一条记录"收敛到唯一入口，
transport 只允许补充自己的维度（协议、端到端耗时）。

#### P0-3 `[monitoring.slow_query_log]` 三个开关全是空转

| 配置 | 文档声明（`docs/release/statements/07_configuration_reference.md:476`） | 实际 |
|---|---|---|
| `enabled` | 是否启用 | 未读取。`SlowQueryLogger::new`（`slow_query_logger.rs:78`）无条件建目录、起线程 |
| `threshold_ms` | 落盘阈值 | 未读取。是否落盘只由顶层 `slow_query_threshold_ms` 决定（`manager/profiles.rs:36-38`） |
| `buffer_size` | 异步缓冲大小 | 未读取。`slow_query_logger.rs:85` 用无界 `std::sync::mpsc::channel` |

无界队列在慢查询风暴下内存无上限且无丢弃计数；`spawn_writer_thread` 打开文件失败时用
`.expect()`（`:305`、`:328`），线程 panic 后 `send` 静默失败，慢日志整体静默消失。
另外 `StatsManager::with_slow_query_logger` 的 `Result` 在 `startup.rs:97` 被 `.expect()`，
日志目录不可写会直接把服务拉起失败。

#### P0-4 资源采样由 UI 请求驱动

`record_resource_sample` 唯一调用点是 `http/handlers/statistics/system.rs:67`；
`resource_sample_interval_secs`（`config/src/monitoring.rs:31`）只做区间校验，无任何消费方。
每次采集的代价：

1. `get_cpu_usage_two_sample()`（`system.rs:105-121`）在请求里 `sleep(100ms)`；
2. `get_process_memory_bytes()` / `get_process_uptime_secs()`（`:123-137`）各做一次
   `System::new_all() + refresh_all()`，两次全进程表扫描；
3. `dir_size()`（`:139-164`，上限 20 万条目）递归遍历 data 与 wal 两个目录。

叠加默认 2s 的 SSE 推送（`statistics/stream.rs`），一个打开的监控页每秒触发 0.5 次上述组合，
5 个页面即 2.5 次/秒；无人开页面时资源曲线完全是空的。

#### P0-5 活跃查询计数被双减，space 级活跃查询永不存在

* `pipeline/execution.rs:106-121`、`:210-223` 用 RAII 守卫 `add/dec NumActiveQueries`（正确）；
* `graph_service/session.rs:292` 的 `kill_query` 成功后又 `dec_value` 一次 → 被 kill 的查询双减
  （当前 clamp 到 0 掩盖了错误）；
* `graph_service/session.rs:192` 在 `signout` 时 `dec_space_metric(space, NumActiveQueries)`，
  但全仓无任何 `add_space_metric(..., NumActiveQueries)` → 该 space 指标从未创建，`dec` 是空操作。

### P1 设计与规范偏差

| 编号 | 问题 | 证据 |
|---|---|---|
| P1-1 | Prometheus 输出不合法：无 `# HELP`/`# TYPE`；`{quantile=...}` + `_count` 但缺 `_sum`，既非 histogram 也非 summary；按索引指标完全不导出 | `http/handlers/metrics.rs:53-141` |
| P1-2 | 命名与单位不合规：31 个指标用 ms/µs；3 个 gauge 叫 `_total`；2 个累计和缺 `_total`；单位全局混用 | `manager/metric_type.rs:212-383` 全量比对 |
| P1-3 | 进程内预计算派生值：`linkrs_aggregated_qps` 是"每秒清零计数器"，15s 抓取间隔下期望值≈0；`*_permille` 同为派生值 | `metrics.rs:133-138`、`aggregated_stats.rs:443-455`、`manager/storage.rs:62-95` |
| P1-4 | 分位数=最近 1 万样本全排序，单次快照 3 次 `sort`；窗口随负载从 100s 漂到 1s，无法跨实例聚合 | `latency_histogram.rs:60-70`、`manager/query_metrics.rs:87-96` |
| P1-5 | 计数器懒注册：首次写入前不存在，`get_all_metrics()` 不返回，Prometheus 序列时有时无，`increase()` 首点丢失 | `manager/counters.rs:10-24`、`manager.rs:50` 的测试把该行为固化为契约 |
| P1-6 | `/statistics/queries` 的 `from`/`to` 只过滤慢查询，总数/分类型/分位全是"启动至今"，同一响应混三种时间语义 | `statistics/query.rs:106-226` |
| P1-7 | `docs/infra/stat/usage_guide.md` 整篇描述一个不存在的 `metrics` 门面 + 9090 telemetry server（全仓无 `mod telemetry`） | 文档与实现脱节 |

### P2 热点路径开销

单条查询（改造前）在指标层的开销：

```
record_query_metrics:  last_query_metrics.write()        #1 全局写锁
                       query_metrics_history.write()     #2 全局写锁（+ clone）
                       query_latency_histogram.write()   #3 全局写锁
                       10 × DashMap::entry(...).add()    #10 次分片写锁 + Arc clone
                       add_value(NumQueries)             #11 次
record_query_profile:  aggregated_stats.record_query     DashMap 写锁 + 3 正则 + 数次分配
                       record_timeseries_query           #4 全局写锁
                       query_profiles.write()            #5 全局写锁
```

| 编号 | 问题 | 证据 |
|---|---|---|
| P2-1 | 162 个编译期已知键用 `DashMap<MetricType, Arc<MetricValue>>`，每次自增拿分片写锁 + `Arc` 计数 | `manager/counters.rs` 全篇 |
| P2-2 | Bloom 预检每次抢全局 `Mutex`，锁内做 2~3 次写 + 一次除法算 permille | `manager/storage.rs:62-95` |
| P2-3 | 每次自增读系统时钟，`get_timestamp()` 全仓无调用方 | `manager/metric_value.rs:31-73` |
| P2-4 | `last_query_metrics` / `query_metrics_history`（1000 条，每查询 clone + 写锁）无任何外部消费方 | `manager/query_metrics.rs:22-35` |
| P2-5 | 写入路径算分位：每次 `update()` 两次 `digest.percentile()`（O(centroids)），`TDigest::add` 也是 O(n) 线性插入；该实现无 k-size 约束，文档声称的 ±0.1% 不成立 | `aggregated_stats.rs:101-129`、`:286-287` |
| P2-6 | `get_query_profile` 在 1000 条 `VecDeque` 上线性查找并持读锁 | `manager/profiles.rs:164-167` |
| P2-7 | 无"开启/关闭监控"的吞吐基准，开销既无基线也无回归防线 | `benches/` |

### P3 能力缺口

| # | 缺口 | 对标 |
|---|---|---|
| 1 | 合法 histogram（`le` 桶 + `_sum` + `_count`），支持跨实例 `histogram_quantile` | TiDB / RocksDB / 各类 exporter |
| 2 | WAL 层指标：`fsync` 延迟直方图、写停顿、memtable 字节 | `rocksdb.wal.synced`、PG `pg_stat_io` |
| 3 | 事务延迟直方图与锁等待时长分布 | TiDB commit 延迟、`pg_locks` |
| 4 | 语句级资源归因：`rows_examined`、读放大、`spill_bytes`、峰值内存 | `shared_blks_read`、`temp_blks_written` |
| 5 | 统计持久化 + `POST /v1/statistics/reset`（`reset_all_metrics` 已有，无 HTTP 暴露） | `pg_stat_statements` + `*_reset()` |
| 6 | 传输层 RED：`linkrs_http_requests_total{route,status}`、时延直方图、in-flight | `tidb_server_handle_query_duration_seconds` |
| 7 | 指标自监控：画像丢弃、慢日志丢弃、时序环溢出、模式淘汰 | `pg_stat_statements_info.dealloc`、MySQL `*_lost` |
| 8 | 基数治理：space/index 标签上限与超限截断计数 | Prometheus cardinality 保护 |
| 9 | `/v1/metrics` 访问控制或独立端口（当前公开在业务端口且暴露 space 名） | TiDB status port |
| 10 | 错误日志限流（每个错误一条 `log::warn!`，风暴时刷爆日志） | 采样 / 令牌桶 |

## 四、修改方案

### 4.1 指标原语：编译期定长数组 + 单位/类型元数据（P1-2、P1-5、P2-1、P2-3）

`MetricType` 加 `#[repr(usize)]`、`const COUNT`、`const ALL: [MetricType; COUNT]`（漏变体编译失败，
保留现有"新增变体必须登记"的约束），并新增两个元数据方法：

```rust
pub enum MetricKind { Counter, Gauge }
pub enum MetricUnit { Count, Bytes, Micros, Millis, Seconds, Permille }

impl MetricType {
    pub fn kind(&self) -> MetricKind;   // add_value 语义 = Counter，set_value 语义 = Gauge
    pub fn unit(&self) -> MetricUnit;   // 存储单位，导出时统一换算
    pub fn prometheus_name(&self) -> &'static str;  // 基本单位名，counter 带 _total
    pub fn help(&self) -> &'static str;             // # HELP 文案
}
```

`CounterStore`（`manager/counters.rs`）换成 `Box<[AtomicU64]>`，索引 `metric as usize`：

* `add/set/dec/get` 全部无锁 `fetch_add`/`store`/`load`，不再有 `DashMap::entry` 与 `Arc`；
* 构造时预注册全部 `MetricType::COUNT` 个槽位，`get_value` 恒返回 `Some(0)` 而非 `None`；
* 删除 `manager/metric_value.rs`（`MetricValue` 及其时间戳）；space/index 维度改用
  `Arc<AtomicU64>` 叶子，仍保留 `DashMap` 作为稀疏容器（基数天然有限、写入频率低）。

单位换算集中在导出侧：`MetricUnit::Micros → /1e6`、`Millis → /1e3`、`Permille → /1e3`，
序列名直接写基本单位（`*_seconds_total`、`*_seconds`、`*_ratio`）。JSON 统计接口继续输出
原始 µs/ms，字段名不变（前端与 `schema.d.ts` 无需改动）。

### 4.2 延迟分布：定长 log-linear 桶（P1-1、P1-4）

`LatencyHistogram` 改为定长桶：

* 1µs–100s 覆盖 8 个数量级（最初为 1µs–1s / 6 个数量级，秒级慢查询会被折进 `+Inf`，
  见 `observability-credibility-and-dimensions.md`），默认每数量级 16 个桶（可配 4..=32，
  上限预留 32 槽），加 `+Inf` 溢出桶，固定 `DECADES * MAX_BUCKETS_PER_DECADE + 1 = 257` 个 `AtomicU64`，
  桶数组按最大槽位一次性分配，改分辨率不需要重新分配（`set_buckets_per_decade` 先清零）；
* 记录 = 一次 `fetch_add`（桶 + `_sum` + `_count`），无锁、无采样、无排序；
* 读取时由桶边界内插出 p50/p95/p99（`le` 桶上界做线性内插），代价 O(桶数)；
* `render_prometheus` 输出 `_bucket{le}`、`_sum`、`_count` 与 `# TYPE ... histogram`，
  删除原来的 `{quantile=...}` 假 summary；`/statistics/*` 的 JSON 继续读 `p50_us` 等字段。

窗口语义明确为"进程启动至今的累计分布"（与计数器一致），需要窗口统计时用
`histogram_quantile(rate(...))`。

### 4.3 单一记录点（P0-1、P0-2）

* 删除 `handlers/query.rs` 中 `record_success_profile` / `record_failure_profile` 的指标写入，
  只保留 `trace_id` 与 `elapsed` 的响应元数据；成功路径的 `trace_id` 改由 profile 回传
  （`linkrs-api` 的 `ExecutionMetadata` 增加 `trace_id`，`attach_metadata` 从 `profile.trace_id` 填充），
  保证"成功响应里的 trace_id 一定能查到画像"。失败路径上引擎已用其自身 `trace_id` 记过失败画像，
  但 `CoreError` 不携带该 id，因此失败响应仍由传输层生成 `trace_id`，仅用于日志关联。
* 新增 `crates/linkrs-server/src/observability/query_record.rs`，把流式/游标的记录拼装收敛为一处
  （`record_query_outcome(...)`），HTTP 流式与 gRPC 流式、游标共用；
  gRPC 流式（`grpc/query.rs:177`）在流结束时调用同一个函数，补齐 0× 缺口。
* 传输维度不塞进查询画像，另记 `Protocol` 标签（见 4.6 的 RED 指标）。

### 4.4 慢查询日志（P0-3）

* `SlowQueryLogger::new`：`enabled = false` 直接返回"停用态"实例（不建目录、不起线程）；
  文件在 `new()` 内打开，失败返回 `io::Error`，由 `StatsManager::with_slow_query_logger` 降级为
  "无文件 logger + `log::error!`"，`startup.rs` 不再 `.expect()`。
* `log()`：先按 `threshold_ms` 二次过滤；`sync_channel(buffer_size.clamp(1, 65536))` +
  `try_send`，`Full`/`Disconnected` 时累加 `dropped: AtomicU64` 并计数，绝不阻塞查询线程。
* 写线程去掉两处 `.expect()`：轮转后重开失败时 `log::error!` 并停写（计数丢弃）。
* 新增 `MetricType::SlowQueryLogDropped`，导出 `linkrs_slow_query_log_dropped_total`。

### 4.5 后台资源采样（P0-4）

新增 `crates/linkrs-server/src/observability/resource_sampler.rs`：

* 单例后台线程，按 `resource_sample_interval_secs` 采样（`0` = 关闭）；
* 持有常驻 `System`，每轮 `refresh_cpu_usage()` 取"自上次刷新以来的均值"，彻底去掉请求内 `sleep(100ms)`；
* 进程内存/运行时长用 `refresh_process(pid)`，不再 `System::new_all()`；
* `dir_size` 单独按 60s 节流（可配置项不变），结果进缓存；
* 采样结果写入 `StatsManager::record_resource_sample` 与 `RwLock<Option<ResourceSnapshot>>` 缓存；
* `statistics/system.rs` 只读缓存；缓存为空（启动后首秒）时做一次无 sleep 的轻量采样兜底。

### 4.6 导出与命名（P1-1、P1-2、P1-3）

`render_prometheus` 重写为"按族导出"：

1. 全局计数器/gauge：`# HELP` + `# TYPE` + 换算到基本单位；
2. space 维度：`space` 标签（保留）；
3. index 维度：新增 `index` 标签导出 `index_metrics`（与 JSON 的 `by_index` 对齐）；
4. 直方图：`_bucket{le}` / `_sum` / `_count`；
5. 删除 `linkrs_aggregated_qps` 与三个 `*_permille`（改由 PromQL 计算）；
6. 保留 `linkrs_query_errors_by_type_total`（加 `# TYPE`）。

派生值改在读侧：`/statistics/queries` 的 `queries_per_second` 用最近 5 个完整秒桶的均值
（`StatsManager::queries_per_second()`），替代"每秒清零计数器"。

### 4.7 窗口语义（P1-6）

`/v1/statistics/queries` 明确两种口径并在响应里标注：

* `window_secs`：`from`/`to` 缺省为最近 1 小时，只影响 `slow_queries`；
* 计数/分位字段一律"启动至今"，新增响应字段 `cumulative: true` 与
  `latency_scope: "since_start"`（`QueryStatsResponse` 增字段，前端无需改动即可忽略）。

若需要真正的窗口计数，走 `/statistics/overview` 的 300s 时序（已有）或 PromQL。

### 4.8 自监控与运维接口（P3-1、P3-5、P3-7）

* 新增计数：`SlowQueryLogDropped`、`ProfilesDropped`（画像环溢出）、`TimeseriesEvicted`、
  `PatternEvicted`，在各自淘汰点自增；
* `POST /v1/statistics/reset`（admin）→ `reset_all_metrics()` + 清画像环 + 清模式聚合；
* `benches/metrics_overhead.rs`：criterion 基准，分别测裸原子自增、`record_query_metrics`、
  `record_query_metrics` + `record_query_profile`、`monitoring_enabled = false`、按 `trace_id` 取画像，
  把"单查询监控开销"钉成回归线（当前实测见附录 B）。

### 4.9 文档

* 重写 `docs/infra/stat/usage_guide.md`：删掉不存在的 `metrics` 门面与 9090 telemetry server，
  改为真实端口/路由、指标命名规范（基本单位、`_total`、`# TYPE`）、PromQL 示例；
* `docs/release/statements/07_configuration_reference.md` 的 `slow_query_log` 段落按实现补齐
  "`enabled` 关闭时不建文件""`threshold_ms` 与顶层阈值取交集"等语义。

### 4.10 P3 能力补齐（第二轮）

P3 表剩余项全部落地，落点都在"数据天然存在、只缺一个记录点"的地方：

| 项 | 实现 |
|---|---|
| WAL/fsync | `WalManager::sync` 与同步提交的 group-commit 等待各测一次耗时；`linkrs_wal_fsync_duration_seconds` + `linkrs_wal_fsync_seconds_total` + `linkrs_wal_slow_fsyncs_total`（>50ms 计数）；`append_*` 累加 `linkrs_wal_appended_bytes_total` |
| 事务延迟 | `Certifier::commit_transaction` 用 RAII 守卫记录，覆盖成功、冲突中止、超时等全部返回路径；`linkrs_txn_commit_duration_seconds` + `linkrs_txn_commit_seconds_total` |
| 锁/快照等待 | MVCC 读时间戳的 condvar 等待（含超时变体）；`linkrs_lock_wait_duration_seconds` + `linkrs_txn_lock_waits_total` |
| 语句级资源归因 | spill 配额预留处（`DiskQuota::try_reserve`，所有 spill 算子的唯一出口）累加 `linkrs_query_spill_bytes_total`；`rows_examined` 与峰值内存**未做**（见下） |
| 传输层 RED | `observability::http_metrics` 中间件：`linkrs_http_requests_total{route,method,status}`、按路由的 `linkrs_http_request_duration_seconds` 直方图、`linkrs_http_inflight_requests`；路由标签取 `MatchedPath` 模板 |
| 统计持久化 | `linkrs-metrics::persistence`：计数 + 错误计数 + 5 个直方图桶快照写入 `<storage>/statistics.json`（临时文件 + rename），启动恢复，退出补写；版本不符/分辨率变化/未知序列名一律跳过 |
| 基数治理 | space/index 维度加 `space_metric_limit`（512）/ `index_metric_limit`（4096），超限不新建 scope 并累加 `linkrs_cardinality_dropped_total`；RED 路由表同规则（128） |
| `/metrics` 鉴权 | `metrics_access = public / admin / token` + `metrics_token`；token 支持 `Authorization: Bearer` 与 `X-Metrics-Token` |
| 错误日志限流 | `ErrorStatsManager` 每秒最多 10 条 `log::warn!`，之后静默并累加 `linkrs_error_logs_suppressed_total`；计数不受影响 |

**未做的两小项及原因**：`rows_examined`（读放大）与查询峰值内存没有统一计量点——扫描行数散落在
各 storage `scan`/`seek` 实现里且多数返回迭代器，峰值内存只在各算子内部可见。用
"输出行数 × 平均宽度"之类的派生值看似精确实则误导，因此不做；接入点是执行器逐算子统计
（`ExecutorStats` 已有 `num_rows`/`memory_peak` 字段，缺的是填充方），列入后续。

## 五、验收口径

| 项 | 验收方法 | 期望 |
|---|---|---|
| 记录唯一 | 客户端连发 N 条 REST 查询 | `linkrs_queries_total == N`，`/statistics/queries.total_queries == N` |
| 流式一致 | 同样 N 条走 gRPC 流式 | 计数同为 N；画像阶段耗时非零 |
| trace 可查 | 成功响应的 `trace_id` 查 `/statistics/queries/{id}` | 200，且 `duration_ms` 与响应一致（该 id 来自引擎画像；失败响应里的 `trace_id` 由传输层生成，仅用于日志关联） |
| 慢日志开关 | `slow_query_log.enabled = false` 启动并制造慢查询 | 目录/文件均不产生 |
| 慢日志有界 | `buffer_size = 8` + 短时大量慢查询 | RSS 稳定，`linkrs_slow_query_log_dropped_total` 增长 |
| 资源曲线 | 不打开任何前端页面，等待 3 个采样周期 | `/statistics/system` 与 overview 时序均有数据，且响应 P99 < 5ms |
| 导出合法 | `promtool check metrics` | 通过；`histogram_quantile` 可算出分位 |
| 热点开销 | `benches/metrics_overhead` | 指标记录 < 200ns（实测 86.5ns）、指标+画像 < 1µs（实测 513ns，含 bench 自带画像构造）、关闭监控 ≈ 原子读（实测 1.6ns） |
| 单元测试 | `cargo test -p linkrs-metrics` | 全绿（67 项） |
| fsync 可见 | 持续写入 + `rate(linkrs_wal_slow_fsyncs_total[5m])` | 设备抖动时该值上升，`histogram_quantile` 给出 p99 |
| 提交分位 | 压测提交 + `histogram_quantile(0.99, …txn_commit_duration_seconds…)` | 有值且与压测观察一致；冲突/超时提交也计入 |
| RED 完整 | 连发 404、401 与正常查询各 10 次 | `linkrs_http_requests_total` 三种 status 都有样本，`route` 是模板不是 URL |
| 持久化 | 跑一批查询 → 重启进程 | `/statistics/queries.total_queries` 从快照继续，不归零；`statistics.json` 存在且可读 |
| 基数保护 | `space_metric_limit = 2` + 建 5 个空间 | 只跟踪 2 个，`linkrs_cardinality_dropped_total` 增长，抓取体积不随空间数增长 |
| 鉴权 | `metrics_access = "token"` 启动，无 token / 错误 token / 正确 token 各抓一次 | 401 / 403 / 200 |
| 日志风暴 | 制造持续错误 | 日志每秒不超过 10 行，`linkrs_error_logs_suppressed_total` 增长，错误计数不受影响 |

## 六、落地顺序

1. 指标原语与导出语义（4.1、4.2、4.6、4.7）——`linkrs-metrics` + `metrics.rs`，可独立验证；
2. 单一记录点与流式补齐（4.3）；
3. 慢查询日志（4.4）、资源采样（4.5）、活跃查询计数（P0-5）；
4. 自监控、reset 接口、bench（4.8）；
5. 文档（4.9）。

## 七、影响面

* **JSON 接口**：字段名与单位全部保持不变（`fragmentation_permille`、`bloom_hit_rate`、
  `queries_per_second` 均改由读侧计算），仅新增 `cumulative` / `latency_scope` 两个字段。
* **Prometheus 序列**：31 个时间类序列改名到 `_seconds*`，3 个 gauge 去掉 `_total`，
  2 个累计和补 `_total`，3 个派生 gauge 删除；新增 `_bucket` 系列与 index 维度。
  完整改名对照见附录 A。
* **配置**：`[monitoring]` 与 `[monitoring.slow_query_log]` 字段不变，语义按 4.4/4.5 生效。

## 八、P3 落地情况

P3 表 10 项中 9 项已实现（见 4.10），只剩两小项因缺少统一计量点未做：
`rows_examined` 读放大与查询峰值内存。这两项需要执行器逐算子埋点（`ExecutorStats` 的
`num_rows`/`memory_peak` 已有字段但没有填充方），属于独立工作项，不做派生替代值。

## 附录 A：Prometheus 序列改名对照

共 43 个序列改名（含单位换算与 `_total` 归位）、2 个派生序列删除；第一轮新增 4 个自监控序列，
第二轮再新增 9 个（见附录 A.2），变体总数 164 → 175。下表由 `metric_type.rs` 全量导出并与
`HEAD` 版本逐项比对生成。

| 变体 | 旧序列名 | 新序列名 | 新类型/单位 |
|---|---|---|---|
| `NumAuthFailedSessions` | `linkrs_auth_failed_sessions` | `linkrs_auth_failed_sessions_total` | Counter, Count |
| `QueryParseTimeUs` | `linkrs_query_parse_time_us_total` | `linkrs_query_parse_time_seconds_total` | Counter, Micros |
| `QueryValidateTimeUs` | `linkrs_query_validate_time_us_total` | `linkrs_query_validate_time_seconds_total` | Counter, Micros |
| `QueryPlanTimeUs` | `linkrs_query_plan_time_us_total` | `linkrs_query_plan_time_seconds_total` | Counter, Micros |
| `QueryOptimizeTimeUs` | `linkrs_query_optimize_time_us_total` | `linkrs_query_optimize_time_seconds_total` | Counter, Micros |
| `QueryExecuteTimeUs` | `linkrs_query_execute_time_us_total` | `linkrs_query_execute_time_seconds_total` | Counter, Micros |
| `QueryStatisticsTimeUs` | `linkrs_query_statistics_time_us_total` | `linkrs_query_statistics_time_seconds_total` | Counter, Micros |
| `QueryTotalTimeUs` | `linkrs_query_total_time_us_total` | `linkrs_query_total_time_seconds_total` | Counter, Micros |
| `QueryPlanNodeCount` | `linkrs_query_plan_node_count` | `linkrs_query_plan_nodes_total` | Counter, Count |
| `QueryResultRowCount` | `linkrs_query_result_rows` | `linkrs_query_result_rows_total` | Counter, Count |
| `SearchLatencyMs` | `linkrs_search_latency_ms_total` | `linkrs_search_latency_seconds_total` | Counter, Millis |
| `IndexLatencyMs` | `linkrs_index_latency_ms_total` | `linkrs_index_latency_seconds_total` | Counter, Millis |
| `DeleteLatencyMs` | `linkrs_delete_latency_ms_total` | `linkrs_delete_latency_seconds_total` | Counter, Millis |
| `SearchResultCount` | `linkrs_search_result_count` | `linkrs_search_result_count_total` | Counter, Count |
| `StorageReadLatencyUs` | `linkrs_storage_read_latency_us_total` | `linkrs_storage_read_latency_seconds_total` | Counter, Micros |
| `StorageWriteLatencyUs` | `linkrs_storage_write_latency_us_total` | `linkrs_storage_write_latency_seconds_total` | Counter, Micros |
| `TxnCheckpointDrainTimeMs` | `linkrs_txn_checkpoint_drain_time_ms_total` | `linkrs_txn_checkpoint_drain_seconds` | Gauge, Millis |
| `CheckpointDurationUs` | `linkrs_checkpoint_duration_us_total` | `linkrs_checkpoint_duration_seconds_total` | Counter, Micros |
| `CheckpointTriggerAgeSecs` | `linkrs_checkpoint_trigger_age_secs` | `linkrs_checkpoint_trigger_age_seconds_total` | Counter, Seconds |
| `SyncLatencyMs` | `linkrs_sync_latency_ms_total` | `linkrs_sync_latency_seconds_total` | Counter, Millis |
| `OutboxRetryCount` | `linkrs_sync_outbox_retries_total` | `linkrs_sync_outbox_pending_retries` | Gauge, Count |
| `OutboxOldestEventAgeMs` | `linkrs_sync_outbox_oldest_event_age_ms` | `linkrs_sync_outbox_oldest_event_age_seconds` | Gauge, Millis |
| `RebuildPhaseLatencyMs` | `linkrs_sync_rebuild_phase_latency_ms_total` | `linkrs_sync_rebuild_phase_latency_seconds_total` | Counter, Millis |
| `TransportLatencyMs` | `linkrs_sync_transport_latency_ms_total` | `linkrs_sync_transport_latency_seconds_total` | Counter, Millis |
| `MaterializerLatencyMs` | `linkrs_sync_materializer_latency_ms_total` | `linkrs_sync_materializer_latency_seconds_total` | Counter, Millis |
| `IndexLookupLatencyUs` | `linkrs_index_lookup_latency_us_total` | `linkrs_index_lookup_latency_seconds_total` | Counter, Micros |
| `IndexWriteLatencyUs` | `linkrs_index_write_latency_us_total` | `linkrs_index_write_latency_seconds_total` | Counter, Micros |
| `VectorSearchLatencyMs` | `linkrs_vector_search_latency_ms_total` | `linkrs_vector_search_latency_seconds_total` | Counter, Millis |
| `VectorUpsertLatencyMs` | `linkrs_vector_upsert_latency_ms_total` | `linkrs_vector_upsert_latency_seconds_total` | Counter, Millis |
| `VectorDeleteLatencyMs` | `linkrs_vector_delete_latency_ms_total` | `linkrs_vector_delete_latency_seconds_total` | Counter, Millis |
| `VectorLockLatencyUs` | `linkrs_vector_lock_latency_us_total` | `linkrs_vector_lock_latency_seconds_total` | Counter, Micros |
| `VectorBufferFlushLatencyMs` | `linkrs_vector_buffer_flush_latency_ms_total` | `linkrs_vector_buffer_flush_latency_seconds_total` | Counter, Millis |
| `VectorEmbeddingLatencyMs` | `linkrs_vector_embedding_latency_ms_total` | `linkrs_vector_embedding_latency_seconds_total` | Counter, Millis |
| `VectorRerankLatencyMs` | `linkrs_vector_rerank_latency_ms_total` | `linkrs_vector_rerank_latency_seconds_total` | Counter, Millis |
| `FragmentationRatioPermille` | `linkrs_fragmentation_ratio_permille` | `linkrs_topology_fragmentation_ratio` | Gauge, Permille |
| `MigrationDurationMs` | `linkrs_migration_duration_ms_total` | `linkrs_migration_duration_seconds_total` | Counter, Millis |
| `DirtyPagesTotal` | `linkrs_dirty_pages_total` | `linkrs_dirty_pages_tracked` | Gauge, Count |
| `DirtyPageRatioPermille` | `linkrs_dirty_page_ratio_permille` | `(删除)` | 派生值，改由 PromQL 计算 |
| `BloomHitRatePermille` | `linkrs_bloom_hit_rate_permille` | `(删除)` | 派生值，改由 PromQL 计算 |
| `EdgeOrphanRows` | `linkrs_edge_orphan_rows` | `linkrs_edge_orphan_rows_total` | Counter, Count |
| `EdgeOrphanMappings` | `linkrs_edge_orphan_mappings` | `linkrs_edge_orphan_mappings_total` | Counter, Count |
| `EdgeLiveAuthorityOrphans` | `linkrs_edge_live_authority_orphans` | `linkrs_edge_live_authority_orphans_total` | Counter, Count |
| `EdgeRelocatedOrphans` | `linkrs_edge_relocated_orphans` | `linkrs_edge_relocated_orphans_total` | Counter, Count |
| `EdgeIndexStaleSecs` | `linkrs_edge_index_stale_secs` | `linkrs_edge_index_stale_seconds` | Gauge, Seconds |
| `CheckpointIncrementalDurationUs` | `linkrs_checkpoint_incremental_duration_us_total` | `linkrs_checkpoint_incremental_duration_seconds_total` | Counter, Micros |
| `SlowQueryLogDropped` | — | `linkrs_slow_query_log_dropped_total` | 新增，Counter, Count |
| `ProfilesDropped` | — | `linkrs_profiles_dropped_total` | 新增，Counter, Count |
| `TimeseriesEvicted` | — | `linkrs_timeseries_evicted_total` | 新增，Counter, Count |
| `PatternEvicted` | — | `linkrs_pattern_evicted_total` | 新增，Counter, Count |

新增的合成族（不属于 `MetricType`）：`linkrs_query_duration_seconds`（histogram）、
`linkrs_query_errors_total`、`linkrs_query_errors_by_type_total`、`linkrs_query_errors_by_phase_total`、
`linkrs_aggregated_queries_total`、`linkrs_aggregated_slow_queries_total`；
删除的合成族：`linkrs_aggregated_qps`、`linkrs_query_latency_seconds{quantile}`。

### 附录 A.2：第二轮新增序列

| 变体 | 序列名 | 类型/单位 | 记录点 |
|---|---|---|---|
| `WalFsyncLatencyUs` | `linkrs_wal_fsync_seconds_total` | Counter, Micros | `WalManager::sync`、同步提交等待 |
| `WalAppendedBytes` | `linkrs_wal_appended_bytes_total` | Counter, Bytes | `WalManager::append_entry` / `append_redo` |
| `WalSlowFsyncs` | `linkrs_wal_slow_fsyncs_total` | Counter, Count | fsync ≥ 50ms |
| `TxnCommitLatencyUs` | `linkrs_txn_commit_seconds_total` | Counter, Micros | `commit_transaction` RAII 守卫 |
| `TxnLockWaitLatencyUs` | `linkrs_txn_lock_wait_seconds_total` | Counter, Micros | MVCC 读时间戳等待 |
| `TxnLockWaitTotal` | `linkrs_txn_lock_waits_total` | Counter, Count | 同上 |
| `QuerySpillBytes` | `linkrs_query_spill_bytes_total` | Counter, Bytes | `DiskQuota::try_reserve` |
| `CardinalityDropped` | `linkrs_cardinality_dropped_total` | Counter, Count | space/index/RED 超限 |
| `ErrorLogsSuppressed` | `linkrs_error_logs_suppressed_total` | Counter, Count | 错误日志限流 |

## 附录 B：实施结果与实测数据

| 项 | 状态 | 说明 |
|---|---|---|
| P0-1 双重记录 | 已修 | 删除 `handlers/query.rs` 两处 record 函数；响应 `trace_id` 改由 `ExecutionMetadata.trace_id` 回传 |
| P0-2 三套记录代码 | 已修 | 新增 `observability::query_record::record_query_outcome`，HTTP 流式 / gRPC 流式 / 游标共用 |
| P0-3 慢日志开关 | 已修 | `enabled`/`threshold_ms`/有界队列 + `SlowQueryLogDropped`；两处 `expect` 清除；启动期 `.expect()` 改为降级 |
| P0-4 资源采样 | 已修 | `observability::resource_sampler` 后台线程 + 快照缓存，去掉请求内 `sleep(100ms)`；目录体积 60s 一次；顺带修正 sysinfo ≥0.26 内存单位为字节却乘以 1024 的 1024 倍误差 |
| P0-5 活跃查询 | 已修 | 删除 `kill_query`/`signout` 的额外递减；pipeline 守卫负责全局与 `space_name:{name}` 两级计数 |
| P1-1/2/3 导出规范 | 已修 | `# HELP`/`# TYPE`、真 histogram、index 维度导出、43 个序列改名到基本单位（另删 2 个派生序列、新增 4 个自监控序列）、删除 QPS 与 permille 派生 gauge |
| P1-4 分位数 | 已修 | 定长 log-linear 桶（默认 16 桶/十进制，覆盖范围后续扩到 1µs–100s），记录一次 `fetch_add`，读取时内插 |
| P1-5 懒注册 | 已修 | `CounterStore` 数组预注册，`get_value` 恒 `Some` |
| P1-6 窗口口径 | 已修 | 响应新增 `cumulative`/`latency_scope`；`queries_per_second` 改读时序环最近 5 个完整秒 |
| P2-1/3/4 | 已修 | 数组化计数器、删除 `MetricValue` 时间戳、删除无消费方的 `last_query_metrics`/`query_metrics_history` |
| P2-2 | 已修 | 删除 Bloom 预检全局 `Mutex` 与锁内除法 |
| P2-5 | 已修 | t-digest 分位改在读侧计算；`normalize_query` 增加按语句文本的记忆缓存（原实现每查询跑 6 次正则） |
| P2-6 | 已修 | 画像环改 `Arc<QueryProfile>` + `trace_id` 索引，详情查询 O(1) |
| P2-7 | 已做 | `crates/linkrs-metrics/benches/metrics_overhead.rs` |
| P3-5/7 | 已做 | `POST /v1/statistics/reset`；`SlowQueryLogDropped`/`ProfilesDropped`/`TimeseriesEvicted`/`PatternEvicted` |
| P3-2/3/6/8/9/10 | 已做 | WAL fsync/append、事务提交与锁等待直方图、传输层 RED、基数上限、`/metrics` 三种鉴权、错误日志限流 |
| P3-4 | 部分 | spill 字节已记（`linkrs_query_spill_bytes_total`）；`rows_examined`/峰值内存需执行器逐算子埋点，未做 |

### 实测开销（`cargo bench -p linkrs-metrics --bench metrics_overhead`，release）

| 场景 | 单次耗时 |
|---|---|
| 裸原子自增（基线） | 5.4 ns |
| `record_query_metrics`（计数器 + 直方图） | 86.5 ns |
| `record_query_metrics`（`monitoring.enabled = false`） | 1.6 ns |
| `record_query_metrics` + `record_query_profile`（含 bench 自带的画像构造 ~45ns） | 513 ns |
| `get_query_profile(trace_id)`（1000 条画像中） | 62.8 ns |

结论：单查询记录约 **0.46µs**（改造前在同口径下含 5 把全局锁、二次记录翻倍），
按 1 核估算约 200 万查询/秒的监控上限，相对查询执行本身（通常毫秒级）可忽略；
关闭监控后记录成本降到一次分支（1.6ns）。原报告"<200ns"的目标在保留画像与模式聚合的前提下不成立，
剩余成本主要在 t-digest 插入与两次全局锁（时序环、画像环），后续可用线程本地聚合消除。

### 验证覆盖

* `crates/linkrs-metrics` 在独立工作区（同名依赖，无 path 依赖）编译并跑通 **62 个单测**，含新增的
  直方图精度、慢日志开关/阈值/有界队列、自监控计数用例；
* `metrics_overhead` bench 编译并产出上述数据；
* 全仓 `cargo check --workspace --all-targets` 通过（见 4.11）；
* 全仓引用检索核对：`MetricValue`、`get_current_qps`、`histogram_max_samples`、
  `BloomHitRatePermille`、`DirtyPageRatioPermille`、`last_query_metrics`、
  `record_success_profile` 等已删除符号零残留；
* `frontend/openapi.json` 与 `frontend/src/lib/api/schema.d.ts` 已按新契约重刷（见 4.11）。

### 4.11 构建闭环与生成物刷新

前两轮的所有验证都受一个问题限制：workspace 在 manifest 阶段就加载失败，
`cargo check` 无法运行。根因有三层，逐层解开后才有完整编译与快照刷新。

**第一层：嵌套 workspace 的继承落到根清单上。**
`crates/llm-suite` 自带 `[workspace]`，但它下面的包被 `linkrs-config` / `linkrs-sync` /
`linkrs-server` 以 path 依赖引入，而 path 依赖一旦落在 workspace 目录内就是隐式成员，
成员身份胜过嵌套根 —— 于是这些包里的每条 `{ workspace = true }` 都到根清单里找键。
子模块一共继承 39 个依赖键，根清单只覆盖其中 15 个（外加 3 个早期登记的
`llm-suite-*`），缺 26 个：`bytes`、`base64`、`eventsource-stream`、`tokio-tungstenite`、
`tokio-socks`、`rustls` 与 20 个 `llm-suite-*`，加载即失败。

补法（`Cargo.toml`）：

* 20 个 `llm-suite-*` 依赖全部登记，且**不写 `version`** ——
  这些包写的是 `version.workspace = true`，现在继承根 `[workspace.package]` 的 `0.1.0`，
  再写 `version = "0.2.0"` 会与它们自己的清单冲突；它们只作 path 依赖、不发布，版本仅元数据。
* 6 个传递依赖补齐，`tokio-tungstenite` / `rustls` 保持 `default-features = false`
  （与子模块一致，避免 TLS provider 冲突）。
* `rand` 改为 `0.10`：子模块用 `rand::rng()`（0.9+ API）。linkrs 自己的 7 处调用点用的是
  0.8 API（`thread_rng`、`distributions`），因此改为显式 `rand = "0.8.5"` 而不是继承，
  两份 rand 并存由 Cargo 正常处理。

**第二层：`crates/simvec` 是第二个 workspace 根。**
它在根 `members` 里，同时自带 `[workspace] members = ["cli"]`，Cargo 直接报
`multiple workspace roots found in the same workspace`。仅从 `members` 移除不够 ——
它仍被 path 依赖，而嵌套的 workspace 根不能同时作为上层 workspace 的成员。
最终把引擎与 CLI 并入根 workspace（删掉三个 `[workspace*]` 表，`version = "0.2.0"`
等元数据改为字面值以保留已发布 crate 的版本号），根 `members` 增加
`crates/simvec`、`crates/simvec/cli`，并在 `[workspace.dependencies]` 登记 `simvec`，
linkrs 侧 5 处依赖改为 `simvec = { workspace = true, ... }`。

**第三层：`simvec` 0.2.0 是一次 API 收窄，linkrs 适配层没跟上。**
子模块指针指向 0.2.0（pgvector 风格），适配层仍按 0.1.0 的 Qdrant 风格写，共 38 处编译错误。
改动遵循"能表达的就表达、不能表达的说出来"：

| 位置 | 变化 |
|---|---|
| `HnswConfig` | 删 `on_disk` / `payload_m` 映射；`CREATE VECTOR INDEX` 仍接受这两个关键字，但改为 `log::warn!` 说明本地引擎忽略它们（放置由 `[vector.local.storage]` 决定） |
| `QuantizationConfig` | `with_always_ram(bool)` → `with_memory(Memory)`：`true` → `Pinned`，`false` → `Cached`；`Cold` 无布尔对应，只经引擎 API 可达 |
| `CollectionConfig` | 删 `shard_number` / `replication_factor` / `write_consistency_factor` / `on_disk_payload` / `vectors_on_disk` / `storage_hints` 六处赋值；DDL 与 HTTP 请求仍校验这些值（`0` 值报错、`write > replication` 报错），通过后统一 `warn` 一次，不再假装写进配置 |
| `RangeCondition` | 端点由 `Option<f64>` 变成 `Option<RangeBound>`（`Num`/`Datetime`/`Uuid`）。查询计划侧新增 `parse_range_bound`（先数字、再时间戳、再 uuid），转换侧对非数值边界返回 `None` —— linkrs 的过滤面只构造数值，因此不会误伤 |
| `PayloadSchemaType` | 引擎新增 `Uuid`，`linkrs-core` 同步补变体与 `as_str`，`linkrs-sync` / `vector-client`（HTTP + gRPC）补映射 |
| `VectorPoint` | `vector` 字段变 `vectors: BTreeMap<String, VectorData>` + `vector()` 访问器（命名向量），测试断言改用 `vector()` |
| `VectorEngineError` | 删 `Remote` 变体（远程失败改由 `VectorError::QdrantError` 承载），映射不再有该分支 |
| `vector-client` | Qdrant 侧仍保留这些概念，但共享模型没有：创建请求一律不填（让服务端用默认值），回读时丢弃。`always_ram` ↔ `Memory` 双向映射保留语义，仅在 `Cold` 时退化为 unset |

**生成物刷新。**
上面打通后：

```
LINKRS_REFRESH_OPENAPI=1 cargo test -p linkrs-server --features vector,fulltext openapi_snapshot_matches
npm run gen --prefix tools/openapi-codegen
```

刷新后 `frontend/openapi.json` 含 `POST /v1/statistics/reset`、`/v1/metrics` 的 401/403
响应，`QueryStatsResponse` 含 `cumulative` / `latency_scope`；`schema.d.ts` 随之更新
（+148 / −2 行）。两个文件都不手工编辑。

**验证。**
注：`vector-client` 的 build script 需要 `protoc`（`apt-get install protobuf-compiler`），
这是环境依赖，仓库未变。

| 命令 | 结果 |
|---|---|
| `cargo metadata` | 通过（此前在 manifest 阶段失败） |
| `cargo check --workspace --all-targets` | 通过，无 error |
| `cargo test -p linkrs-metrics -p linkrs-core` | 486 + 68 + 67 通过 |
| `cargo test -p linkrs-query --features vector --lib` | 2406 通过 |
| `cargo test -p linkrs-sync --features vector --lib` | 52 通过 |
| `cargo test -p linkrs-api --features vector --lib` | 35 通过 |
| `cargo test -p linkrs-server --features vector,fulltext --lib` | 141 通过（含 `openapi_snapshot_matches`、`routes_match_openapi_paths`） |
