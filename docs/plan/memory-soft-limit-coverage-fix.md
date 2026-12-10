# 内存软上限覆盖补齐方案

## 一、背景

`soft-memory-limit-design.md` 已把软限语义落到存储写准入：软限与硬限之间只做可淘汰释放，
不拒绝写入。当前实现可以处理"写入驱动的存储侧压力"，但进一步检查发现软上限的覆盖
并不完整：查询侧压力信号没有数据源、查询内存与实例预算相互独立、只读/后台增长不触发
卸载、部分内存消费者完全在账外。本文先列完整问题清单，再给出本轮可落地的修改方案与
后续架构项。

## 二、完整问题清单

### 2.1 已确认缺陷

1. 进程水位没有数据源
   `memory_watermark` 提供了 `try_reserve/release/pressure`，但生产代码只读取
   `pressure()` 做 columnar 降级判断，从未调用 `try_reserve`。`reserved` 恒为 0，
   水位恒为 `Low`，查询侧降级门槛实际不生效。

2. 查询内存没有全局上限
   每个查询使用独立的 `MemoryBudget`，默认 512MiB，等于实例默认总预算；
   多个并发查询相加可以任意超过实例 soft/hard。`DatabaseMemoryPool` 已实现但未接入
   生产路径，`max_concurrent_queries` 只有配置校验、没有运行期约束。

3. 软压力只在写准入触发
   `relieve_soft_pressure` 只挂在 `check_write_admission*`。只读查询持续填充
   record cache、或后台维护增长内存时，即使超过软限也不会触发卸载。

4. MVCC 版本链内存未计入
   `Mvcc` 分类只按 `tombstone_count * 64` 估算；长事务 pin 住的 version chain
   只在超过 64MiB 时打 warn，不参与总额与软硬判定。

5. 查询侧缓存不在预算内
   plan cache（默认 50MiB）与 CTE cache（默认 64MiB）各自独立，不参与实例记账，
   也不受软压力联动收缩。

6. Embedded 内存模式忽略 `memory_budget_mb`
   `memory_budget_mb` 只在持久化分支应用；`is_memory()` 分支直接使用默认
   512MiB 实例预算。

7. 账外内存种类仍然较多
   spill 暂存、fulltext/vector 索引、checkpoint/WAL 写缓冲、mmap/page cache、
   分配器开销与线程栈均不在逻辑记账内。

### 2.2 设计约束（非缺陷，但会影响"完整"的判断）

8. 硬限不是进程硬保护
   硬限只拒绝新的写准入，不中止已运行查询或后台分配；`report_usage` 仍可把账面
   推过 hard。这与 `memory-control-design.md` 的"不做 RLIMIT/cgroup 硬杀"一致。

9. 各子预算的"上限"不是"预留"
   `cache <= soft`、`freeze < soft` 只是各自上限，叠加后仍可能超过 soft。

## 三、本轮修改方案

### 3.1 把查询预算接入进程水位（对应问题 1、2）

- `MemoryBudget` 增加可选的 `watermark_tracked` 标记。
  - `MemoryBudget::new` 保持不跟踪，避免影响库内单测与工具场景。
  - 新增 `MemoryBudget::new_tracked` / `default_budget_tracked`。
  - `try_reserve` 成功占用本地预算后，向 `memory_watermark::try_reserve` 申请；
    申请失败则回滚本地占用并返回执行错误，从而给所有查询内存一个进程级上限。
  - `release` 计算实际释放量后，对称调用 `memory_watermark::release`。
- 生产执行路径改用跟踪构造：
  - `crates/linkrs-query/src/pipeline/execution.rs` 的请求预算构造。
  - `ExecutionContext::with_memory_limit`。
- 保持 `DatabaseMemoryPool` 为后续统一内存域的实现基础；本轮的全局上限由 watermark 提供。

### 3.2 空闲驱动补一次软压力卸载（对应问题 3）

- 在 `IdleMaintenanceDriver` 的周期回调中，先做一次软压力检查与卸载，再调度 CSR 维护。
- 卸载复用现有的 `relieve_soft_pressure_throttled`（沿用 `soft_relief_min_interval`
  节流），因此读负载/后台增长也能在空闲周期把总占用拉回软限以下。
- 批量导入语句间隙仍沿用既有抑制逻辑，避免导入期间做全表维护。

### 3.3 把版本链内存计入 Mvcc（对应问题 4）

- 快照刷新时把所有顶点表的 `version_chain_memory_bytes()` 累加进 `Mvcc` 分类，
  与 tombstone 估算合并上报。
- 软/硬判定与 `ResourceSnapshot` 总量随之包含版本链；tombstone 专用上限与字段保持不变。

### 3.4 修复 Embedded 内存模式预算（对应问题 6）

- `is_memory()` 分支在 `memory_budget_mb` 存在时构造
  `PropertyGraphConfig::default().with_memory_budget(...)`，再走 `new_with_config`，
  使内存模式与持久化模式使用同一预算入口。

### 3.5 后续项（本轮不修改代码）

- 查询缓存接入统一预算：需要把 plan cache/CTE cache 的加权大小转为可释放的预算域，
  与 `MemoryDomain` 一并为后续工作。
- `max_concurrent_queries` 运行期执行：属于请求准入层，放在内存域统一实现，
  避免与 watermark 双重限流。
- spill 暂存、fulltext/vector、checkpoint/WAL 缓冲记账：随 `memory-control-design.md`
  的 MemoryDomain 分期落地。
- 硬限语义与子预算预留规则：保持现有文档化约束，不在软上限范围内扩张。

## 四、实施顺序

1. 查询预算接入进程水位 + 单测。
2. 空闲驱动软压力卸载 + 单测。
3. 版本链计入 Mvcc + 快照测试补充。
4. Embedded 内存模式预算修复 + 单测。

## 五、验收

- `cargo test -p linkrs-query --lib` 中 `MemoryBudget` 相关用例通过。
- 新增测试证明：跟踪预算的占用/释放与 `memory_watermark::reserved` 同步；
  空闲驱动在软压力下记录一次软卸载。
- 存储快照测试证明：版本链字节进入 `Mvcc` 分类。
- Embedded 内存模式在给定预算下使用非默认 `max_memory_bytes`。
- 现有存储软带测试（`soft_relief_tests.rs`）保持全绿。

## 六、实施记录

已完成：

| 修改 | 位置 | 验证 |
|---|---|---|
| 查询预算接入进程水位（可选跟踪构造 + 预留/释放镜像 + 最后一个句柄释放兜底） | `linkrs-query/src/executor/base/memory_budget.rs`、`pipeline/execution.rs`、`execution_context.rs` | `budget_watermark_tracking_is_opt_in` 通过 |
| 空闲驱动软/硬压力卸载 | `resource_admission.rs` 新增 `idle_soft_relief`，`freeze.rs` 空闲回调调用 | `idle_relief_sheds_soft_pressure_without_write_admission` 通过 |
| 版本链计入 Mvcc | `resource_admission.rs` 快照与刷新路径 | `version_chain_bytes_are_reported_in_mvcc_category` 通过 |
| Embedded 内存模式应用预算 | `linkrs-api/src/embedded/database.rs` | `memory_database_applies_configured_memory_budget` 通过 |

回归结果：存储软带 9 项、查询预算 7 项、版本链 1 项、Embedded 预算 1 项全部通过；
受影响三个 crate 在 nightly 工具链下 `cargo check` 通过。仓库当前依赖 nightly
（`linkrs-metrics` 使用 `atomic_try_update`），验证使用 `cargo +nightly`。

## 七、剩余覆盖项实施记录（本轮）

### 7.1 设计决策

1. **查询缓存按“可选加速内存”接入水位，而不是硬保证。**
   plan cache 与 CTE cache 只镜像常驻字节到 `memory_watermark`；预留失败时缓存让路
   （清空自身并归还全部预留），不阻塞查询。达到 `Critical` 时先清空缓存再重新同步。
   记账默认关闭，由 API 层在真实数据库装配时开启，避免库级单测扰动全局水位。

2. **`max_concurrent_queries` 采用非阻塞准入（满则拒绝），不排队。**
   执行入口运行在 async 传输线程上，阻塞等待会占用 worker；因此用原子计数 + RAII
   许可实现有界准入。物化查询在执行期间持有许可；流式查询把许可挂到
   `StreamingQueryResult` 的 `on_drop`，直到最后一个句柄释放（消费完成或客户端断开）。

3. **事务暂存与 staged WAL 记入 `Background`。**
   两者在提交/回滚前一直驻留堆内存，且不经过表统计；按现有估算口径
   （staging 实际字节、redo 每条约 256B）在资源快照与软/硬卸载刷新时上报，
   使软限能感知这部分增长。

4. **不做假记账。**
   全文/向量索引（tantivy 主要为磁盘索引）、checkpoint/WAL 写缓冲、mmap/page cache
   缺少可信的堆字节口径，本轮不强行估算；它们与 `MemoryDomain` 统一预算域一并，
   留待后续架构项。当前仍以“存储账本 + 查询水位”两本账运行。

### 7.2 修改清单

| 修改 | 位置 |
|---|---|
| 计划缓存可开启水位镜像，`Critical` 清空、预留失败让路、Drop 归还 | `linkrs-query/src/cache/plan_cache.rs` |
| CTE 缓存同上 | `linkrs-query/src/cache/cte_cache/manager.rs` |
| 并发准入器与 RAII 许可；物化/流式入口接入 | `linkrs-api/src/api_core/query_api.rs` |
| `with_query_resources` 装配并发上限并开启两类缓存记账 | `linkrs-api/src/api_core/query_api_builder.rs` |
| 事务暂存与 staged WAL 总量查询 | `linkrs-storage/src/engine/graph_storage/context/txn_staging.rs` |
| `Background` 分类上报（快照与卸载刷新两条路径） | `linkrs-storage/src/engine/graph_storage/context/resource_admission.rs` |
| 并发准入单测 | `linkrs-api/src/api_core/query_api.rs` 测试模块 |

### 7.3 验证

- `cargo +nightly check -p linkrs-query -p linkrs-api -p linkrs-storage` 通过。
- `cargo +nightly test -p linkrs-api --lib concurrency_limiter` 2 项通过。
- `cargo +nightly test -p linkrs-query --lib cache::` 29 项通过。
- `cargo +nightly test -p linkrs-query --lib memory_budget` 7 项通过。
- `cargo +nightly test -p linkrs-storage --lib soft_relief` 9 项通过。
