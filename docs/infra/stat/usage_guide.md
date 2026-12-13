# Linkrs 指标使用指南

本文描述 Linkrs 真实的指标管线：`linkrs-metrics` 负责采集与聚合，HTTP 层把它导出为
Prometheus 文本与 JSON 统计接口。文中所有路径、序列名与配置项都能在当前代码里找到对应实现
（`crates/linkrs-metrics`、`crates/linkrs-server/src/http/handlers/metrics.rs`）。

## 一、采集入口（Rust 侧）

`StatsManager` 是唯一的采集门面，所有子系统通过它记录：

```rust
use linkrs_metrics::{MetricType, StatsManager};

// 计数器：一次无锁 fetch_add
stats.add_value(MetricType::NumQueries);
stats.add_value_with_amount(MetricType::QueryExecuteTimeUs, elapsed_us);

// 仪表：直接 store 当前值
stats.set_value(MetricType::TxnActiveCount, active);

// 带维度：space / index 维度是稀疏的 DashMap，写入频率低
stats.add_space_metric(&StatsManager::space_key(space_id), MetricType::NumQueries);
stats.add_index_metric(
    &StatsManager::index_key(space_id, "person_name"),
    MetricType::NumIndexOperations,
);
```

约定：

* 全局指标是**编译期定长数组**（`MetricType::ALL`），构造时全部预注册，因此任何指标在进程
  启动后立即存在，`get_value` 恒返回 `Some`；
* `MetricType` 同时声明 Prometheus 类型（`MetricKind`）与存储单位（`MetricUnit`），
  新增变体不写名字/类型/单位会编译失败；
* 存储单位是内部口径（查询/存储用微秒，搜索/同步用毫秒），**导出时统一换算为秒/字节/比率**，
  JSON 接口保持原始微秒/毫秒字段不变。

## 二、命名规范

**格式**：`linkrs_<模块>_<操作>_<单位或类型>`

| 后缀 | 含义 | 示例 |
|------|------|------|
| `_total` | 单调计数器 | `linkrs_queries_total` |
| `_seconds` / `_seconds_total` | 时间（秒） | `linkrs_query_execute_time_seconds_total` |
| `_bytes` | 字节 | `linkrs_checkpoint_flushed_bytes_total` |
| `_ratio` | 0..=1 比率 | `linkrs_topology_fragmentation_ratio` |
| 无后缀 | 仪表（可增减） | `linkrs_active_queries` |

禁止：

* 用毫秒/微秒作为导出单位（`*_ms_total`、`*_us`）；
* 给仪表加 `_total`；
* 在进程内预计算 QPS、命中率、比率再当仪表暴露（这些交给 PromQL）。

## 三、延迟分布

全局查询延迟用定长 log-linear 桶（默认每十进制 16 个桶，覆盖 **1µs–100s**，另有 `+Inf` 桶）：

* 记录 = 一次桶计数自增 + `_sum`/`_count` 自增，无锁、无采样、无排序；
* `p50/p95/p99` 由桶边界内插得到，供 `/v1/statistics/*` 的 `latency_percentiles_us` 使用；
* 落在 `+Inf` 桶的样本按「最后一个有限桶上界 → 实测最大值」对数内插，因此出现秒级慢查询时
  `p95` 不会退化成"最大单次延迟"；
* Prometheus 导出 `linkrs_query_duration_seconds_bucket{le}`、`_sum`、`_count`，
  `le` 标签统一按 6 位有效数字输出（如 `1.155e-6`、`0.001`、`100`）。

同样形状的直方图还有七个，覆盖查询之外的等待与落盘：

| 族 | 含义 | 记录点 |
|---|---|---|
| `linkrs_query_duration_seconds` | 查询墙钟 | pipeline 记录点 |
| `linkrs_query_duration_by_statement_seconds{statement_type}` | 按语句类型拆分的查询墙钟 | 查询画像记录点（每条查询一次） |
| `linkrs_search_duration_seconds` | 全文检索耗时 | 全文检索入口 |
| `linkrs_wal_fsync_duration_seconds` | 一次 WAL fsync 的耗时 | `WalManager::sync` 与同步提交的 group-commit 等待 |
| `linkrs_txn_commit_duration_seconds` | 一次事务提交（含 fsync）的墙钟 | `Certifier::commit_transaction` 全路径（RAII 守卫，失败也记） |
| `linkrs_lock_wait_duration_seconds` | 语句等待快照槽位/并发许可的时间 | MVCC 读时间戳获取的 condvar 等待 |
| `linkrs_storage_read_duration_seconds` / `linkrs_storage_write_duration_seconds` | 存储层单次读写耗时 | 存储指标装饰器 |
| `linkrs_checkpoint_duration_seconds` | 一次 checkpoint 的墙钟 | checkpoint 成功返回处 |

`histogram_buckets_per_decade` 对这一组直方图**全部生效**（改分辨率会清空既有样本，因为桶边界移动）。

语句类型标签取值固定为 `match`、`create`、`merge`、`delete`、`update`、`insert`、`go`、`fetch`、
`lookup`、`show`、`find`、`other`，基数可控；无样本的类型不输出，避免 12×桶数 的空行。

`linkrs_wal_slow_fsyncs_total` 统计**超过 50ms** 的 fsync 次数：平均值会把一次 2s 的
抖动摊平，计数不会。

按模式聚合的分位（`top_patterns` / 慢模式 TopN）使用 t-digest，在**读取时**估算，
写入路径只做一次 centroid 插入。

## 四、Prometheus 导出

```
GET /v1/metrics          # text/plain; version=0.0.4，与业务端口同端口
```

访问控制由 `[monitoring] metrics_access` 决定：

| 取值 | 行为 |
|---|---|
| `public`（默认） | 任何能连到端口的人都能抓 |
| `token` | 需要 `Authorization: Bearer <metrics_token>` 或 `X-Metrics-Token: <metrics_token>` |
| `admin` | 需要管理员会话（`X-Session-ID`），用于端口暴露在共享网络时 |

因为 `space` 标签值就是空间名，把端口暴露给不可信网络时至少切换到 `token`。

* 每个族只出现一次 `# HELP` / `# TYPE`，样本按名字排序；
* `space` 与 `index` 两个维度分别用同名族的不同标签导出；
* **不导出派生值**：QPS 用 `rate(linkrs_queries_total[1m])`，命中率用
  `rate(hits)/rate(queries)`，脏页比率用 `dirty/tracked`；
* 传输层另有一组 RED 指标（`linkrs_http_requests_total{route,method,status}`、
  `linkrs_http_request_duration_seconds`、`linkrs_http_inflight_requests`），
  由中间件记录，因此鉴权失败、404、超时这些**没有进入引擎**的请求也在内；
* `space` / `index` 维度有基数上限（`space_metric_limit` / `index_metric_limit`），
  超限的 scope 不再新建，计入 `linkrs_cardinality_dropped_total`；
* 进程与主机维度由后台采样线程提供，**不在抓取路径上采样**：
  `process_resident_memory_bytes`、`process_uptime_seconds`、`linkrs_host_memory_used_bytes`、
  `linkrs_host_memory_total_bytes`、`linkrs_host_cpu_usage_ratio`、
  `linkrs_storage_dir_bytes{kind="data"|"wal"}`；`linkrs_resource_sample_age_seconds` 表示最近一次
  采样的年龄，持续增长说明采样线程已停摆；
* 元信息：`linkrs_build_info{version}` 与 `process_start_time_seconds`。后者让抓取端能识别重启边界——
  统计快照会把计数器恢复到重启前的值，只有在重启点上看 `process_start_time_seconds` 才能判断
  "计数回退是重启"还是"真的下降"；跨重启的 `rate()` 仍以重启点为界分段计算；
* 会话数 `linkrs_active_sessions` 由会话管理器实时提供（渲染时读取），不是指标存储里的存量值。

常用查询：

```promql
# 每秒查询数
sum(rate(linkrs_queries_total[1m]))

# 查询 p99（跨实例可聚合）
histogram_quantile(0.99,
  sum by (le) (rate(linkrs_query_duration_seconds_bucket[5m])))

# Bloom 命中率
sum(rate(linkrs_bloom_hits_total[5m])) / sum(rate(linkrs_bloom_queries_total[5m]))

# 慢查询日志丢弃速率（队列打满说明落盘跟不上）
rate(linkrs_slow_query_log_dropped_total[5m])

# 按索引的搜索 QPS
sum by (index) (rate(linkrs_search_ops_total[5m]))

# 提交 p99（分组提交让 fsync 变快时会先体现在这里）
histogram_quantile(0.99,
  sum by (le) (rate(linkrs_txn_commit_duration_seconds_bucket[5m])))

# WAL 是否在拖慢写入：慢 fsync 速率
rate(linkrs_wal_slow_fsyncs_total[5m])

# HTTP 5xx 比例（传输层 RED，路由标签是模板而非 URL）
sum by (route) (rate(linkrs_http_requests_total{status=~"5.."}[5m]))

# 语句等待锁/快照的 p99
histogram_quantile(0.99,
  sum by (le) (rate(linkrs_lock_wait_duration_seconds_bucket[5m])))

# 查询溢出到磁盘的速率（spill 说明内存预算不够）
rate(linkrs_query_spill_bytes_total[5m])

# 标签基数保护是否触发（持续增长说明 space/index 名不可控）
rate(linkrs_cardinality_dropped_total[5m])
```

## 五、JSON 统计接口

| 接口 | 说明 |
|------|------|
| `GET /v1/statistics/overview` | 系统 + 库 + 查询分位 + 错误 + 存储 + 事务 + 同步 + 近 300s 时序 |
| `GET /v1/statistics/queries` | 总数、按类型、错误分布、Top10 慢查询、Top10 模式、executor 汇总、分位 |
| `GET /v1/statistics/queries/{trace_id}` | 单条查询画像（阶段耗时 + executor 明细） |
| `GET /v1/statistics/search` | 全文/索引/删除/缓存/向量/嵌入/rerank 分段与按索引拆分 |
| `GET /v1/statistics/sessions/{id}` / `/database` / `/system` / `/freeze` | 会话、库、主机资源、冻结状态 |
| `GET /v1/statistics/stream` | SSE，按 0.5–30s（默认 2s）推送 overview 快照 |
| `POST /v1/statistics/reset` | 管理员清空累计统计（计数、画像、模式、错误、直方图） |

口径说明：`/v1/statistics/queries` 的 `from`/`to` **只过滤 `slow_queries`**，计数、错误与分位是
进程启动至今的累计值；响应里 `cumulative: true`、`latency_scope: "since_start"` 显式标注这一点。
需要窗口统计时用 `/statistics/overview` 的时序或 PromQL。

`/v1/statistics/system` 的资源数字来自后台采样任务（`resource_sample_interval_secs`），
与是否有监控页面打开无关；目录体积每 60s 重算一次。

累计计数默认每 `stats_persistence_interval_secs`（默认 30s）写入
`<storage>/statistics.json`，启动时恢复；设为 0 则关闭，重启后计数从零开始。
快照只含计数、错误计数与直方图桶，不含画像环/模式表/时序环——那些是分钟级就会失真的窗口数据。

## 六、慢查询日志

配置见 `[monitoring.slow_query_log]`：

* `enabled = false` 时不创建目录、不建文件、不起写线程；
* `threshold_ms` 是文件落盘阈值，落盘还需满足顶层 `slow_query_threshold_ms`；
* `buffer_size` 是有界队列长度，队列满时丢弃并累加 `linkrs_slow_query_log_dropped_total`；
* `sample_rate` 控制落盘比例（`1` = 全量，`N` = 每 N 条写 1 条）。被采样跳过的不计入
  `dropped`——那个计数只表示"已接受但写不进去"，采样是队列之前的有意限流；
* 写线程在文件打开/轮转失败时降级为停写并记录错误，不会 panic，也不会阻塞查询线程。

## 七、一次查询记录在哪里

* 物化执行（HTTP 一元、批量、gRPC 一元）在 `QueryApi` 内记录一次：阶段耗时、画像、直方图；
* 流式执行（HTTP `/v1/query/stream`、gRPC `ExecuteQueryStream`）与游标翻页由传输层通过
  `observability::query_record::record_query_outcome` 记录一次，共享同一份拼装逻辑；
* 传输层不再重复记录，响应里的 `trace_id` 直接取自画像，因此
  `/v1/statistics/queries/{trace_id}` 一定能查到对应画像。

## 八、性能预算

`cargo bench -p linkrs-metrics --bench metrics_overhead` 给出单查询记录开销
（`record_query_metrics_and_profile`）与关闭监控的对照值。当前实测（release，单核）：

| 场景 | 耗时 |
|---|---|
| 裸原子自增（基线） | 5.4 ns |
| `record_query_metrics`（计数 + 直方图） | 86 ns |
| 指标 + 画像 | 503 ns |
| 关闭监控 | 1.6 ns |
| 按 `trace_id` 取画像（1000 条中） | 64 ns |

画像环与 `trace_id` 索引合并到一把读写下，每查询只取一次写锁（原先两次，且淘汰循环内还会
重复取锁）；直方图记录是三次 `fetch_add`，与桶数无关。
