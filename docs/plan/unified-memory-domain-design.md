# 统一内存预算域设计方案

## 背景与目标

当前项目在单节点部署下已经建立了较完整的内存观测与压力控制体系，但存在三个账务口径各自以相同数值作为上限、分类账本并发更新可能漂移、写准入缓解后仍沿用旧快照判定等问题。本方案在不改变对外配置键与 API 的前提下，分阶段收敛为**一个统一的进程预算域**，保证：

- 存储引擎分类账本与查询执行预留共同计入同一个进程上限，不再各自逼近同一预算；
- 分类计数与总量严格守恒，并发上报与临时预留不会造成账本漂移；
- 写准入在缓解后基于最新快照做最终判定，缓解目标与使用中的压力水位一致；
- 在受限 Linux 环境（无法读取 `/proc/self/pagemap`）下不因内存采样而崩溃，且代码符合项目工程规范。

## 现状梳理

### 统计口径

| 口径 | 代码位置 | 作用 |
| --- | --- | --- |
| 主机/进程 RSS 采样 | `crates/linkrs-server/src/observability/resource_sampler.rs`、`process_metrics.rs`、`http/handlers/statistics/system.rs` | 后台线程按 `resource_sample_interval_secs` 采样，输出 JSON 与 Prometheus；不参与准入 |
| 存储分类账本 | `crates/linkrs-storage/src/engine/resource_budget.rs` | `Data / Index / Mvcc / Cache / Background / PinnedMapped` 六类 current/peak、软硬跨越计数与缓解归因；写准入核心依据 |
| 映射页驻留采样 | `crates/linkrs-storage/src/engine/page_frames.rs` | 优先 `/proc/self/pagemap` present 位、回退 `mincore`，250ms 缓存；计入 `PinnedMapped` |
| 进程 RSS 直读 | `crates/linkrs-storage/src/engine/allocator.rs` | 读 `/proc/self/status` 的 `VmRSS`，用于计算未归因驻留与 allocator trim 效果 |
| 查询侧预算 | `crates/linkrs-query/src/executor/base/memory_budget.rs`、`crates/linkrs-storage/src/memory_watermark.rs` | 阻塞算子按估算行宽预留，镜像到全局水位；plan/CTE 缓存参与压力降级 |

### 限制逻辑

- 实例预算：`[storage].max_memory_bytes`（默认 512 MiB）、`index_memory_bytes`（128 MiB）、`memory_soft_ratio`（0.80）、`memory_hard_ratio`（0.95）；`PropertyGraphConfig::validate()` 与 `StorageConfig::validate()` 校验 cache ≤ soft、freeze < soft 等关系。
- 写准入：`check_write_admission_inner()` 先走固定优先级缓解链（过期缓存 trim、列冷块淘汰、干净映射页丢弃、索引冷段淘汰、缓存收缩、边干净缓存清空、compaction/代际退休、allocator trim），仍超硬限才返回 `CapacityExceeded`；软限缓解按 `soft_relief_min_interval` 节流。
- 分类子预算：索引池 `index_pool_capacity_bytes` 与冷段淘汰滞回 0.85/0.65；记录缓存 `cache_memory_bytes` 与 TTL/TTI；冻结阈值 `freeze_delta_memory_threshold_bytes`；墓碑数量/字节上限与快照数量/存活期上限。
- 查询侧：`max_memory_per_query`（0 表示默认 512 MiB）、`spill_max_files`、`spill_disk_bytes`、`spill_collector_rows`、`max_concurrent_queries`、`max_result_size`；`memory_watermark` 的 70%/90% 压力水位由实例软硬比例派生（soft−10pp、hard−5pp）。

### 已确认问题

1. **预算域不合并**：`persistent.rs` 启动时将 `memory_watermark` 的预算设为 `max_memory_bytes`，但查询侧的 `memory_watermark::reserved` 与存储侧的 `MemoryAccounting::total_current` 是两套独立计数器，彼此不计入；两者可同时逼近 512 MiB，实际 RSS 可能显著超出预算。`memory_watermark.rs` 中的默认 2 GiB 仅作为未初始化时的编译期常量，阈值注册表却仍把它登记为实时默认值。
2. **账本非守恒**：`MemoryAccounting::report_usage()` 先 `slot.swap(bytes)` 再按差额加减 `total_current`；同一类别并发上报，或上报与 `try_reserve`/`release` 交错时，分类之和与总量会产生漂移。
3. **缓解后判定滞后**：`check_write_admission_inner()` 在硬限缓解后已得到 `relieved` 快照，但墓碑限制和软限缓解仍读取缓解前的 `snapshot`；`relief_step_cache_shrink()` 以 `max_memory_bytes` 为 overage 基准，在软硬之间只能保证 1 MiB 起步的收缩，目标与硬限不完全对齐。
4. **平台健壮性与口径漂移**：`page_frames.rs` 首次打开 `/proc/self/pagemap` 使用 `expect`，在权限受限环境会 panic，且违反项目禁止生产代码使用 `expect`/`unwrap` 的约定；同文件注释称主用 `mincore` 而实现优先 `pagemap`。`config.toml` 对 `spill_collector_rows` 的默认值注释与 `QueryResourceConfig::default()` 不一致；阈值注册表对进程预算的描述未反映运行时注入。

## 分阶段改造

### 阶段一：统一进程预算域

修改 `crates/linkrs-storage/src/memory_watermark.rs` 与 `engine/resource_budget.rs`：

- 在全局水印中新增 `storage_bytes: AtomicU64`，保留 `reserved_bytes` 表示查询侧预留，使 `total_reserved()` 返回两者之和；
- `try_reserve()` 与 `pressure()` 一律基于 `total_reserved()`，使查询预留与存储账本共同受同一 `budget_bytes` 约束；
- 提供 `set_storage_usage(bytes)` 与 `storage_usage()`，由 `MemoryAccounting` 在总量变化时发布当前存储份额（发布绝对值，幂等）；
- `reserved()` 保持查询侧语义，避免既有查询测试与 `BudgetState::drop()` 的释放逻辑失衡；
- 单元测试覆盖：存储份额占用后查询预留被拒绝、压力水位同时反映两边、释放后预算恢复。

### 阶段二：分类账本守恒

修改 `crates/linkrs-storage/src/engine/resource_budget.rs`：

- `report_usage()` 直接 `slot.store(bytes)`，不再计算差额增减 `total_current`；
- 总量读取改为对六个分类 `current_bytes` 求和，`snapshot()` 中的 `total_current_bytes` 与分类和天然一致；
- `try_reserve()` 的总量检查基于当前分类和，成功提交时对目标分类做 `fetch_add`；`release()` 对分类与总量做等额饱和扣减；
- `update_peak()` 与软限跨越统计继续基于求得的实时总量；
- 单元测试覆盖：多类别交替上报后总量等于分类和、并发上报后仍守恒、并发预留与释放不漂移。

### 阶段三：写准入判定与缓解目标校准

修改 `crates/linkrs-storage/src/engine/graph_storage/context/resource_admission.rs`：

- `check_write_admission_inner()` 将 `snapshot` 视为初始读数，硬限缓解后若仍超硬限则直接拒绝；通过硬限后墓碑检查与软限缓解均使用最新快照（有缓解动作时取 `relieved`，否则取 `snapshot`），避免以旧读数重复触发缓解或误判；
- `relief_step_cache_shrink()` 的 overage 基准改为 `hard_limit_bytes`，在软硬区间与硬限超限时都以降到硬限以下为目标；
- 单元测试覆盖缓解后快照参与判定的纯逻辑（如 `overage_for_hard_relief()` 与判定函数）。

### 阶段四：平台健壮性与口径对齐

- `crates/linkrs-storage/src/engine/page_frames.rs`：将 `/proc/self/pagemap` 打开失败改为 `None` 回退 `mincore`，消除 panic；修正文件头与字段注释，准确描述优先 pagemap、回退 mincore 的实现；
- `crates/linkrs-storage/src/engine/allocator.rs`：补充 glibc `mallopt`/`malloc_trim` 底层 unsafe 调用的说明注释；
- `crates/linkrs-storage/src/threshold_registry/entries/memory.rs`：更新过程级预算条目说明，明确运行时由实例 `max_memory_bytes` 与软硬比例注入，并补充统一预算域条目；
- `config.toml`：修正 `spill_collector_rows` 注释，说明省略时默认禁用、示例显式开启。

## 配置与兼容性影响

- 不新增或重命名配置键；默认行为保持一致。
- 查询侧可用预算从"独立于存储账本的 512 MiB"收紧为"与存储账本共享 512 MiB"，在存储已接近上限时会更早触发查询侧 `Pressure::High`/`Critical` 降级，符合"查询加速先于存储拒绝"的既定设计意图。
- 缓解链路与缓存淘汰顺序不变，仅校准最终判定读数与缓存收缩目标。

## 验收标准

1. `cargo test -p linkrs-storage --lib` 与 `cargo test -p linkrs-query --lib` 通过（含新增单测）。
2. `cargo fmt --all -- --check` 通过；代码、注释、日志与错误信息均为英文，且不包含外部计划编号引用。
3. 无新增 `unwrap` 或非测试用途的 `expect`；`unsafe` 调用均有说明。
4. 基于主仓库 `git diff` 生成的补丁可干净应用到同提交的上游工作区。
