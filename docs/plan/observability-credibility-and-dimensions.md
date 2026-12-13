# 性能监控可信度与维度补齐：任务清单与修改方案

本文是 `crates/linkrs-metrics` 与 `linkrs-server` 观测层的第三轮改造清单。前两轮
（见 `observability-metrics-remediation.md`）解决了"采集口径是否唯一、导出是否合法、热点是否够便宜"；
本轮要解决的是**结论是否可信**与**维度是否齐全**：延迟分布的上限、进程侧数据的出口、
以及若干"字段已就位但没有填充方/没有导出"的断链。

所有结论以当前 `docs/plan` 同级的代码为准，文中给出文件与函数名，不引用历史计划编号
（代码注释同样不写编号，只写意图）。

## 一、结论摘要

| 维度 | 现状 | 本轮处置 |
|---|---|---|
| 延迟分布 | 桶只覆盖 1µs–1s，>1s 全进 `+Inf`；分位命中溢出桶直接返回全局 `max` | 覆盖扩到 100s，溢出桶按对数插值 |
| 分桶分辨率配置 | `histogram_buckets_per_decade` 只作用于 2/5 个直方图 | 5 个全部生效 |
| 延迟直方图导出 | `search_latency_histogram` 采集并持久化，但未导出 | 新增 `linkrs_search_duration_seconds` |
| 进程/主机 | 内存、CPU、目录体积只进 JSON 与 SSE，Prometheus 侧为零 | 新增 `process_*` 与 `linkrs_storage_dir_bytes` |
| 语句级维度 | 延迟只有全局一条曲线 | 新增 `statement_type` 标签的延迟直方图 |
| 缓存命中 | plan cache 命中标记已采，只进画像 | 新增 3 个 cache 计数 |
| IO 分布 | 存储读写、checkpoint 只有累计和 | 各补一个直方图 |
| 会话 | 会话数只在 JSON，Prometheus 侧看不到 | 新增 `linkrs_active_sessions` |
| 版本与重启 | 版本只在 `/health`；计数器持久化但不暴露重启边界 | `linkrs_build_info` + `process_start_time_seconds` |
| 可读性 | 桶边界输出 `le="0.0000011547819846894582"` | 统一格式化为 6 位有效数字 |
| 慢日志风暴 | 只有队列满丢弃，无采样 | 新增 `sample_rate` 按比例落盘 |

## 二、任务清单

状态列：**本次完成** / **后续**。

| 任务 | 内容 | 主要落点 | 状态 |
|---|---|---|---|
| T1 | 延迟直方图覆盖 1µs–100s，溢出桶内插值 | `crates/linkrs-metrics/src/latency_histogram.rs` | 本次完成 |
| T2 | 分桶分辨率对 5 个直方图全部生效 | `crates/linkrs-metrics/src/manager/core.rs` | 本次完成 |
| T3 | 导出 search 延迟直方图 | `crates/linkrs-server/src/http/handlers/metrics.rs` | 本次完成 |
| T4 | 进程/主机维度导出（RSS/CPU/目录体积/uptime） | 新增 `crates/linkrs-server/src/observability/process_metrics.rs` | 本次完成 |
| T5 | 画像环与 trace 索引合并为一次写锁 | `crates/linkrs-metrics/src/manager/profiles.rs` | 本次完成 |
| T6 | plan cache 命中率计数 | `metric_type.rs`、`manager/metrics.rs`、`manager/profiles.rs` | 本次完成 |
| T7 | 存储读写、checkpoint 时长直方图 | `manager/storage.rs`、`manager/checkpoint.rs`、`persistence.rs` | 本次完成 |
| T8 | 按语句类型的延迟直方图 | `aggregated_stats.rs`、`manager/core.rs`、`manager/profiles.rs` | 本次完成 |
| T9 | 活跃会话数 gauge | `metric_type.rs`、`handlers/metrics.rs` | 本次完成 |
| T10 | `build_info` 与进程启动时间 | `manager/core.rs`、`handlers/metrics.rs` | 本次完成 |
| T11 | 桶边界可读格式化 | `handlers/metrics.rs` | 本次完成 |
| T12 | 慢查询日志采样率 | `slow_query_logger.rs`、`linkrs-config` | 本次完成 |
| T13 | `rows_examined` 与查询峰值内存 | 执行器逐算子埋点 | 后续 |
| T14 | 阶段耗时改为每阶段一个直方图 | 7 个序列改名，前端契约同步 | 后续 |
| T15 | 时序环写入分片 | `manager/core.rs` | 后续 |
| T16 | `SHOW STATISTICS` / 嵌入式快照出口 | `linkrs-query` parser、`linkrs-api` | 后续 |

T13–T16 不做本轮的原因见第七节。

## 三、逐项方案

### T1 延迟直方图的取值范围与溢出语义

现状：`latency_histogram.rs` 的 `DECADES = 6`、`MAX_US = 1_000_000`，所有 ≥1s 的样本进最后一个
槽；`percentile()` 命中该槽时直接返回 `max_us`。实测（10 个样本：1µs…1s 各一条，外加 3s、60s）：

```
le=1        count=8
le=+Inf     count=10
p50=1154µs  p95=60000000µs  p99=60000000µs  max=60000000µs
```

真实 p95 约 1s，报出 60s。只要慢查询占比超过 `100-p`，p95/p99 都会退化成"最大单次延迟"。
Prometheus 侧更严重：`histogram_quantile` 无法在 `+Inf` 桶内插值，跨实例聚合后的分位被钳在 1s。

修改：

* `DECADES: 6 → 8`，`MAX_US: 1_000_000 → 100_000_000`（1µs–100s），槽位上限 `8 × 32 + 1 = 257`
  （每个直方图约 2KB，5 个全局直方图加每路由直方图仍在百 KB 量级）；
* `percentile()` 命中溢出桶时，用「最后一个有限桶的上界」与「实际 `max_us`」做对数插值，
  而不是直接返回 `max_us`。慢查询之间的相对大小仍可分辨，且不会把 p95 抬到最大值；
* `buckets()` 的 `+Inf` 累积口径不变（Prometheus 侧仍无法插值，但有限桶的上界抬到 100s 后，
  落在 `+Inf` 的只剩极端异常值）；
* `import_counts` 的 `max_us` 兜底改按新上界计算，导入快照后语义一致。

验收：同样 10 个样本，`p95` 落在 1s–3s 之间而非等于 `max`；`p99 ≤ max` 且 `p95 ≤ p99` 仍成立。

### T2 分桶分辨率对全部直方图生效

现状：`StatsManager::set_histogram_buckets_per_decade` 只设置 `query_latency_histogram` 与
`search_latency_histogram`；`wal_fsync`、`txn_commit`、`lock_wait` 与新增的两个（T7）仍是默认值。
配置项写进文档却不生效，属于典型的"配置撒谎"。

修改：把 5+2 个直方图集中到一个 `Vec<&LatencyHistogram>` 或逐一列出，分辨率设置一次覆盖全部。

### T3 导出 search 延迟直方图

现状：`search_latency_histogram` 有采集、有持久化，`render_prometheus` 只 push 了 query、wal_fsync、
txn_commit、lock_wait 四个族。

修改：新增 `linkrs_search_duration_seconds` 族，`# HELP` 说明为全文检索耗时。

### T4 进程/主机维度导出

现状：`resource_sampler.rs` 的后台线程采到内存、CPU、进程 RSS、运行时长、data/wal 目录体积，
只写 `StatsManager::record_resource_sample`（进时序环）与本地快照；`/v1/metrics` 完全看不到。
根因是指标存储只有 `u64`，且 `linkrs-metrics` 位于依赖 DAG 底部、不能引用 `sysinfo`。

修改：新增 `observability/process_metrics.rs`，从 `ResourceSampler::global()` 的最近快照直接渲染
（不经过 `StatsManager`，不破坏 DAG），导出：

| 序列 | 类型 | 来源 |
|---|---|---|
| `process_resident_memory_bytes` | gauge | 进程 RSS |
| `process_uptime_seconds` | gauge | 进程运行时长 |
| `linkrs_host_memory_used_bytes` / `linkrs_host_memory_total_bytes` | gauge | 主机内存 |
| `linkrs_host_cpu_usage_ratio` | gauge | 主机 CPU 百分比 / 100 |
| `linkrs_storage_dir_bytes{kind="data"\|"wal"}` | gauge | 目录体积 |
| `linkrs_resource_sample_age_seconds` | gauge | 采样新鲜度，用作"监控自身是否停摆" |

进程自身的 CPU 时间需要累计值，`sysinfo` 只给区间均值，因此不伪造
`process_cpu_seconds_total`；主机 CPU 与进程 RSS 已能回答"是不是这台机器/这个进程出了问题"。

采样器未启动（`interval_secs = 0` 且从未被请求过）时，`process_*` 系列整族不输出，
避免用 0 冒充"内存为 0"。

### T5 画像环的锁结构

现状：`record_query_profile` 每查询两次全局写锁（`profile_index`、`query_profiles`），
且淘汰循环内每淘汰一条再取一次 `profile_index` 写锁。

修改：把两个容器合并为 `PortraitRing { profiles: VecDeque<Arc<QueryProfile>>, index: HashMap<String, Arc<QueryProfile>> }`，
放在同一把 `RwLock` 之后；淘汰时先在锁内收集被淘汰的 `trace_id`，出循环后一次批量删除，
锁获取次数从 `2 + n` 降到 1。

### T6 plan cache 命中率

现状：`StageMetrics` 的 `plan_cache_hit`、`compiled_plan_memo_hit`、`dml_plan_memo_hit`
与 `cache_probe_us` 已由 `pipeline/execution.rs` 填充，但只进画像，没有累计指标。

修改：

* `MetricType` 新增 `PlanCacheHits`、`CompiledPlanMemoHits`、`DmlPlanMemoHits`（均 Counter/Count）；
* `record_query_profile` 读取 `profile.stages` 的布尔标记并累加；
* 命中率由 PromQL `rate(hits)/rate(queries)` 计算，不新增派生 gauge（派生值违背抓取间隔无关原则）。

### T7 存储 IO 与 checkpoint 的延迟分布

现状：`record_storage_read/write` 只累加 `*_LatencyUs` 计数和，`record_checkpoint_success`
同样只有累计时长；而 WAL fsync、事务提交、锁等待三个已有直方图，属于项目内部不一致。

修改：新增 `storage_read_histogram`、`storage_write_histogram`、`checkpoint_histogram`，
在对应记录点各记一次；导出三个族（`linkrs_storage_read_duration_seconds`、
`linkrs_storage_write_duration_seconds`、`linkrs_checkpoint_duration_seconds`）；
持久化快照同步扩展（版本号不变，缺字段时按缺省处理，旧文件仍可加载）。

### T8 按语句类型的延迟

现状：延迟只有全局一条曲线，无法回答"写入变慢还是查询变慢"。

修改：

* `aggregated_stats` 暴露 `statement_type_of(query_text)`（复用已有的类型提取逻辑）；
* `StatsManager` 持有 `query_latency_by_statement: [LatencyHistogram; 12]`，在 `record_query_profile`
  里按类型各记一次（只有 profile 路径有语句文本，流式与一元路径都经过它，因此每条查询恰好一次）；
* 导出为 `linkrs_query_duration_by_statement_seconds{statement_type="match|create|..."}`；
* 语句类型是有限的 12 个枚举值，基数可控，无需额外上限保护。

### T9 活跃会话数

现状：`session_manager.active_session_count()` 只在 `/statistics/system` 的 JSON 里出现，
Prometheus 侧看不到"当前多少会话在线"。

修改：

* `MetricType` 新增 `ActiveSessions`（Gauge）；
* `/v1/metrics` 渲染前用 `AppState` 的会话管理器取一次活跃会话数，通过
  `render_prometheus_with_sessions` 传入（渲染函数多一个可选参数，避免把 async 拉进
  `StatsManager`）；
* 通用族渲染时跳过这个 gauge，否则同一族会被输出两次（一次为存储值 0，一次为实时值）。

死锁没有做：`ErrorCode::Deadlock` 在全仓只有定义、没有构造点，引擎当前没有死锁检测，
事务等待超时走的仍是 `linkrs_txn_timeouts_total` 与锁等待直方图。挂一个永远为 0 的
`*_deadlocks_total` 只会误导排查，等引擎引入死锁检测后再加。

### T10 版本与重启边界

修改：`StatsManager` 记录进程启动的 Unix 秒（构造时取值）；`/v1/metrics` 输出
`process_start_time_seconds` 与 `linkrs_build_info{version="..."} 1`（版本号在 server 侧用
`env!("CARGO_PKG_VERSION")` 取得，不进入 metrics crate）。这样抓取端能识别重启，
也就解释了计数器持久化带来的"回退"为什么不是异常。

### T11 桶边界格式化

现状：`push_histogram` 直接 `format!("{le}")`，产生 `le="0.0000011547819846894582"`。

修改：新增 `format_bucket_bound(le)`：`0`、`≥1` 用整数或定点，`<1e-3` 用 3 位有效数字的科学计数，
其余用 6 位有效数字。仅影响输出文本，不影响桶边界计算与 `histogram_quantile`。

### T12 慢查询日志采样率

现状：慢查询风暴下只有"队列满丢弃"一种保护，落盘量仍与慢查询数线性相关。

修改：`SlowQueryConfig` 新增 `sample_rate: u32`（默认 1 = 全量；`N` = 每 N 条落 1 条），
`log()` 用一个 `AtomicU64` 计数器取模决定是否落盘；被采样跳过的不计入 `dropped`
（`dropped` 只表示"写不进去"，语义不混）。配套 `linkrs-config` 字段与配置参考文档。

## 四、影响面

| 面 | 影响 |
|---|---|
| Prometheus 序列 | 新增 8 个直方图族（含 search、storage 读写、checkpoint）、3 个 cache 计数、1 个语句类型直方图族、1 个会话 gauge、6 个进程/主机序列、2 个元信息序列；既有序列名不变 |
| JSON 接口 | 不变（新增指标不影响既有字段） |
| 配置 | `[monitoring.slow_query_log]` 增加 `sample_rate`，缺省 1 与旧行为一致 |
| 持久化文件 | `statistics.json` 增加 3 个直方图键；旧文件缺键时按空处理，版本号不变 |
| 前端 | 不变（不消费新增序列） |
| 性能 | 单查询多 3 次计数、1 次 per-type 直方图写入，预期 <50ns；画像环少一次写锁 |

## 五、验收口径

| 项 | 方法 | 期望 |
|---|---|---|
| 慢查询分位 | 构造 3s 与 60s 样本 | `p95` 落在 1s–3s，`p99 ≤ max` |
| 溢出插值 | 全部样本 ≥10s | `p50 < p99 ≤ max`，不退化为 `max` |
| 分辨率一致 | `buckets_per_decade = 8` 启动 | 5+2 个直方图的 `_bucket` 数量一致变化 |
| search 导出 | `GET /v1/metrics` | 出现 `linkrs_search_duration_seconds_bucket` |
| 进程维度 | 同上 | 出现 `process_resident_memory_bytes`、`linkrs_storage_dir_bytes{kind=...}` |
| 采样率 | `sample_rate = 10` + 100 条慢查询 | 文件约 10 行，`dropped` 不增长 |
| 会话数 | 登录 3 个会话后抓取 `/v1/metrics` | `linkrs_active_sessions 3`，退出后随之下降；该族只出现一次 |
| 单测 | `cargo test -p linkrs-metrics --lib` | 全绿 |
| 导出合法 | `promtool check metrics`（有则跑） | 通过 |

## 六、实施顺序

1. T1、T2、T5（`linkrs-metrics` 内部，可独立编译验证）；
2. T6、T7、T8、T9、T10、T12（指标注册与记录点）；
3. T3、T4、T11（server 侧导出）；
4. 文档同步（`docs/infra/stat/usage_guide.md` 的序列名与配置说明）。

## 七、本轮不做的事项与原因

| 项 | 原因 |
|---|---|
| T13 `rows_examined` / 峰值内存 | `ExecutorStats` 的 `num_rows`/`memory_peak` 字段已存在，但执行器没有统一的"产出/占用"上报点：扫描行数散落在各 storage `scan`/`seek` 实现里且多数返回迭代器，峰值内存只在各算子内部可见。用"输出行数 × 平均宽度"这类派生值看似精确实则误导，因此不做——需要先在执行器框架里加一层包装（产出计数 + 内存记账），属于独立工作项 |
| T14 阶段耗时直方图化 | 要把 7 个累计 counter 换成每阶段一个 histogram，涉及序列改名、`/statistics/queries` 的 `latency_percentiles_us` 语义、前端 SLO 面板三处同步。收益是"能看阶段分位"，但当前全局分位已够定位到阶段（counter 比值可看均值），先不引入跨层改名 |
| T15 时序环分片 | 收益在 100ns 量级，而正确性风险（跨分片读取的时间序）需要用压测证明；当前每查询一次全局写锁在 60ns 量级，尚不构成瓶颈 |
| 死锁计数 | `ErrorCode::Deadlock` 在全仓只有定义、没有构造点，引擎当前没有死锁检测。挂一个恒为 0 的 `linkrs_txn_deadlocks_total` 会把"没有死锁"和"没有检测"混为一谈，等引擎引入死锁检测后再加 |
| T16 `SHOW STATISTICS` | 需要改 `linkrs-grammar` 的语句定义、`linkrs-query` 的 plan/executor、`linkrs-api` 的结果封装，跨三个 crate 且会改动 SQL 契约；本轮先把"数据都在快照结构里"这一前提保住，接口留待单独一轮 |

## 八、验证记录

编译与测试（本地 x86_64 / 5 核，`crates/tantivy`、`crates/simvec`、`crates/llm-suite` 三个子模块已初始化，
`protoc 3.21` 已安装，`vector-client` 的构建脚本需要它）：

| 命令 | 结果 |
|---|---|
| `cargo test -p linkrs-metrics --lib` | 75 passed（改造前 67，新增 8 项覆盖直方图溢出、分辨率、存储/checkpoint 直方图、语句类型、plan cache、画像环索引、采样率） |
| `cargo test -p linkrs-config --lib` | 63 passed |
| `cargo test -p linkrs-server --features vector,fulltext --lib` | 146 passed（含导出层 12 项） |
| `cargo check --workspace --all-targets` | 通过，无 error；warning 均为既有项（`linkrs-query` 的未使用 import 等） |

直方图行为对比（同一探针：94 条 5ms + 5 条 3s + 1 条 60s，慢查询占 6%）：

| | 改造前（1µs–1s，97 槽） | 改造后（1µs–100s，129 槽） |
|---|---|---|
| p50 | 5,270 µs | 5,270 µs |
| p95 | **60,000,000 µs（= max）** | **2,823,191 µs** |
| p99 | 60,000,000 µs | 3,162,277 µs |
| max | 60,000,000 µs | 60,000,000 µs |

改造前只要慢查询占比超过 5%，p95 就等于"最大单次延迟"；改造后 p95 落在秒级桶内并由桶边界内插，
与真实的 3s 量级吻合。分位在读取侧统一 clamp 到实测最大值，桶上界大于实际样本时不会报出超过 max 的值。

单测覆盖了三个此前没有断言的边界：`multi_second_samples_stay_ordered`（p95 不塌到 max）、
`tail_only_samples_are_interpolated_not_clamped`（全部溢出时仍保持 p50 < p95 < max）、
`bucket_bounds_are_readable`（`1.155e-6` 形式的 `le` 文本）。
