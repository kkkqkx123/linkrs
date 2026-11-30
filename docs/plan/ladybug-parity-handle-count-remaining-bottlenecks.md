# 句柄直通拓扑计数的剩余瓶颈与收敛方案

**日期**：2026-11-27  
**前置文档**：`docs/plan/ladybug-parity-handle-native-topology-count.md`

## 1. 现状判断

前序改造已经消除了逐边外部身份构造、row view、seed row 克隆，并把 `group_by_count` 安静窗口墙钟压到约 9.7–10.7ms。当前未通过的是 workload 结构门：`expand_topology_read_us` 约 32ms、`parallel_work_us` 约 96–128ms，目标分别是 25ms 和 80ms。墙钟在外部负载或偏斜升高时会回到约 14ms，尚不能宣称稳定 8ms。

前序文档已经完成并行工作量归因，排除了 exchange、分区打开/关闭、逐边可见性主导和哈希分桶聚合。因此本轮不再扩大语义面，也不再重试已回退的批量放大与哈希分桶。

## 2. 剩余瓶颈

按稳定轮次 `work_time≈96165us` 口径：

| 瓶颈 | 累计耗时 | 判断 |
|---|---:|---|
| 句柄拓扑 setup | 11929us | 单线程不足 1us，8 路并发放大到约 12ms。每批重复 schema 判定、边表目录查询、gate 准备和 recorder 触发的外部主键反解，是当前最可疑的可压缩项。 |
| 可见 CSR 遍历 | 14634us | 单线程与裸 degree 读取接近，是必须保留的真实工作量；可压缩的是每批句柄解析与边表选择常量，而不是 MVCC 判定。 |
| 排序聚合 | 5247us | 排序形态已优于哈希分桶。当前 packed key 的高 32 位是常量 label，可以用更窄的整数 key 完成等价排序。 |
| 唯一主键解析 | 约 10ms | 整数主键仍走 40 字节 `VertexId` 构造和哈希去重，属于不必要的宽类型间接层。 |
| PartialAggregate | 约 11ms | 权重路径仍做一次 preflight `HashSet` 再写 `HashMap`，同一批 key 被哈希两次。 |
| 扫描侧 | 约 33ms | row view 已消除，剩余主要是表加载与归并；`scan_visibility_us` 已达标，不应再做可见性证明。 |
| 偏斜与噪声 | 1.2–1.44 | 不是工作量门的首要矛盾；exchange 只有几十微秒。 |

## 3. 修改方案

### 3.1 复用固定快照的每分区读绑定

在每个 expand 算子实例内只创建一次上下文，不再每个输入 batch 重建 `ExpandCtx`。相同快照下把 schema 条目、读时间戳、near/far label 和边表 `Arc` 列表在分区打开时解析一次，后续 batch 复用。仍每批重新构造短生命周期 pending gate，仍逐批持有边表读锁并执行 MVCC 判定；不持有跨批锁，不做跨查询缓存。

### 3.2 消除无效 read recording

自动提交的 mutation recorder 对顶点/schema 读是 no-op，但读取器仍因为 recorder 存在而逐批把内部 handle 反解成外部 `VertexId`。给 recorder 增加读记录能力声明，自动提交返回 false，显式事务保持原行为。只在真正需要记录 read set 时反解外部主键。

### 3.3 借用已验证的 seed handle

当 seed handle 全部存在且 near label 匹配时，直接遍历 handle slice，不再为每个 batch 构造 `Vec<Option<(u32, LabelId)>>`。任一 handle 缺失或 label 不匹配时走原解析路径。

### 3.4 收窄聚合 key

句柄计数快路径已经保证单一边类型和单一远端 label；对其它 label 仍保留回退。此时把排序 key 从 `(label<<32)|endpoint` 的 `u64` 收窄为 endpoint `u32`，排序后补回已知 label。结果与现有排序 handle 顺序逐值一致。

### 3.5 整数主键原生解析

新增按内部 handle 批量解析整数外部主键的存储读取，保持 raw key 优先、按读时间戳回退、单 label 约束和负数拒绝语义。query 侧用 `i64` 完成唯一键合并与加权，再生成目标标量 `Value`；文本主键、多标签、无法解析或 TTL 条件不满足时回退原路径。存在性证明和 dangling-free 守卫不变。

### 3.6 聚合单趟写入

把 packed key 与 typed key 的 preflight `HashSet` 去掉，改为单趟 `HashMap::entry`：已存在直接累加，空位先完成内存预留再插入。保持内存记账失败时不改变状态。

### 3.7 扫描与并行参数

上述改动落地并复测后再判断扫描是否成为主导。只有证据明确时才评估扫描 shard scratch 复用；在 workload 进入目标区间前不增加分区或 worker，不修改扫描顺序契约。

## 4. 护栏

- 不采样、不近似、不截断，不改变 multiplicity。
- 不跳过读时间戳、pending gate、staged write、TTL 与 dangling-free 检查。
- 不恢复逐边外部身份构造、哈希分桶和批量放大。
- 不引入跨调用缓存；读绑定只属于一次执行的一个分区。
- 任何快路径不满足证明时回退现有 packed topology 路径。

## 5. 验收

正确性沿用既有结果门：`group_by_count [14|59]`、`distinct_limit [14]`、`join_two_hop [382018]`、`variable_path_count [400153]`，并要求 `result_stable=true`、`spill_rows=0`、`typed_group_hits=112/112`、零回退。

新增专项门覆盖：整数句柄去重与 `VertexId` 去重逐值一致、重复外部主键的 multiplicity、自动提交与显式事务的 read-set 行为、单类型/单方向/单远端 label 回退、空批与 staged write。

性能门先看 `expand_topology_read_us ≤ 25000us`、`parallel_work_us ≤ 80000us`，再在安静窗口复核墙钟是否稳定进入 8–12ms。高负载窗口只作参考。

## 6. 本轮落地内容

- `StorageReader` 增加 `HandleCountBinding` 与 `prepare_handle_count_binding`。绑定只属于一次执行的一个分区，固定读时间戳、schema 条目、near/far label、方向和边表 `Arc` 列表；每批仍重新构造短生命周期 gate、重新取边表读锁并逐边执行原有 MVCC 判定，不持有跨批锁，也没有跨查询缓存。
- `ExpandCtx` 按算子实例缓存绑定；count-only 路径复用同一个 `ExpandCtx`。绑定准备失败时返回 `None` 并退回既有 packed topology 路径。
- `visit_out_nbrs_by_internal` / `visit_in_nbrs_by_internal` 接收预解析边表，并在 seed handle 全部存在且 label 匹配时直接借用 handle slice；其余情况走原解析路径。
- 句柄聚合的 staged key 从 `((label as u64) << 32) | endpoint` 收窄为 endpoint `u32`，输出时补回固定的 `far_label`；出现其它远端 label 时保留回退。
- `TransactionMutationRecorder` 增加 `records_reads()`，默认返回 `true`；自动提交 recorder 返回 `false`。`record_vertex_read(s)`、`record_edge_read`、`record_schema_read` 和句柄 topology 的反解都先检查该能力，显式事务的 read-set 行为不变。
- `external_i64_ids_by_internal_handles` / `external_i64_ids_by_handles_batch` 只接受全部 handle 存在、单一 label 和非负整数主键；保持 raw key 优先、按读时间戳回退。identity 快路径以 `i64` 做唯一键合并和 multiplicity 累加，再转成目标标量；不满足条件时回退 `VertexId` 路径。
- `TypedGroupCount` 的 typed key 与 packed key 写入改为单趟 `HashMap::entry`。内存预留失败时先恢复已修改的旧计数、移除本批新增 key 并释放预留，再回退通用聚合，避免 spill 路径重复计数。
- 新增 storage 单测覆盖原生 `i64` 句柄解析与固定快照绑定结果一致性；新增 query 单测覆盖 packed key 预算失败时的完全回滚。

## 7. 服务器端预存问题修复

按 `docs/dev/build/devs-sync.md` 同步到 devs 后，先在服务器跑全量 `cargo check --workspace --all-targets` 与 `cargo test --workspace --no-fail-fast`。所有编译和测试均在服务器执行。为收敛全部预存问题，依次修复：

- `crates/vector-client/src/engine/grpc/convert.rs`：`ParamsMap` 补上 `VectorParamsMap`，远端集合配置补上 `kind` / `vectors` / `multi_config`。
- `crates/linkrs-sync/tests/vector_local_backend.rs`：`VectorPointData` 补上 `data: None`。
- `tests/e2e/data_driven.rs`：大文件导入改用已有的分组提交窗口，避免 8553 条逐条 durable 提交导致测试长时间无进展。
- `tests/edge_multirank_checkpoint_repro.rs`：显式 checkpoint 前等待后台 persistence 状态回到 Idle，并在短暂竞争时重试。
- `crates/linkrs-storage/src/engine/graph_storage/bulk_load.rs` / `persistence_coordinator.rs`：区分“从未 checkpoint”和“刚刚 checkpoint”；新库没有真实 checkpoint 时 bulk-load finish 必须执行最终 checkpoint。
- `tests/integration_isolation.rs`：fulltext 索引目录期望同步为带长度前缀的当前格式。
- `crates/linkrs-api/src/embedded/database.rs`：fulltext 初始化失败断言同步为 `CoreError::FulltextError`。
- `crates/linkrs-query/tests/statement_reachability.rs` / `common/test_scenario.rs` / `common/statement_inventory.rs`：feature 合并后为 fulltext/vector 语句挂上真实本地引擎和索引，向量检索语句补齐维度一致的索引。
- `crates/linkrs-storage/src/edge/edge_table/wal.rs`：`sync_file` 在 existence check 与 open 之间遇到 checkpoint 截断 WAL 时视为已完成，消除并发删除造成的偶发 IO 失败。

## 8. 服务器验收

- `cargo check --workspace --all-targets`：通过。
- `cargo fmt --all -- --check`：本轮修改文件无格式差异；工作区其余历史文件仍有既有格式差异，未在本轮改动。
- `cargo test --workspace --no-fail-fast`：174 个测试套件全部通过，0 失败。
- 生产默认 parity（`target/release/linkrs-parity-bench run`，warmup 1 / run 5 / threads 16，NUMA+CPU 绑定，三轮）全部 `status ok`、`result_stable=true`：
  - `group_by_count [14|59]`、`distinct_limit [14]`、`join_two_hop [382018]`、`variable_path_count [400153]`；
  - `typed_group_hits=112/112`、`typed_group_fallbacks=0`、`spill_rows=0`。
- 主日志：`/data/kkkqkx/linkrs/check-all-targets-final3.log`、`/data/kkkqkx/linkrs/test-workspace-final3.log`、`/data/kkkqkx/linkrs/final-parity/r{1,2,3}.log`。

## 9. 性能 A/B 与结论

原基线 `expand_handle_setup_us≈11929us`、`parallel_work_us≈96165us`。固定快照绑定落地后 setup 降到 20–81us，证明每批重复准备已被消除。随后观察到排序聚合仍占 5.8–8.9ms，改为 endpoint 稠密计数后降到 2.0–2.6ms；去掉 expand 输入 typed 列克隆后又省下约 2–2.4ms。最终三轮：

| 指标 | r1 | r2 | r3 | 门 |
|---|---:|---:|---:|---:|
| `expand_topology_read_us` | 19816 | 19886 | 21993 | ≤25000us，通过 |
| `parallel_work_us` | 88605 | 86266 | 101933 | ≤80000us，未通过 |
| `group_by_count` 墙钟 | 8.79ms | 12.65ms | 12.62ms | 8–12ms，未稳定通过 |
| `partition_skew_ratio` | 2.28 | 2.38 | 1.67 | 参考 |

结论：setup 竞争、排序聚合与 typed 克隆三项结构成本已消除，`expand_topology_read_us` 结构门稳定通过；但 `parallel_work_us` 仍在 86–102ms，墙钟受偏斜与外部负载影响在 8.8–12.7ms 波动，因此**不能宣称达到 8ms 或工作量门通过**。

另外三项尝试均未带来收益并已回退：扫描 shard scratch 复用、逐边 label 检查移到表级、seed selection 闭包化。它们分别在三轮中抬高 `parallel_work_us`，说明当前扫描分配与逐边守卫并不是主要矛盾，继续微调这些位置只会增加风险。

后续若要压过 80ms，应围绕剩余明确的 17–19ms CSR 遍历、3–4ms 主键解析和 31–38ms 扫描读取做新设计验证；不得以采样、近似、放宽可见性或增加 worker/partition 换取数字。

## 10. 聚合阶段拆分与瓶颈归因

为解释 `parallel_work_us` 中尚未归属的部分，在 `ColumnarStats` 增加四个聚合阶段计时并通过 EXPLAIN / parity JSON 输出：`aggregate_accumulate_us`（真正处理输入 chunk 的 CPU 时间）、`aggregate_input_wait_us`（阻塞在上游 `advance()` 的墙钟时间）、`aggregate_finish_us`（deopt 与结果批构造）、`aggregate_emit_us`（结果切片的发出）。首版把整段循环墙钟记为 accumulate，得到约 60–65ms 的假象；区分上游等待后确认那不是聚合开销。

服务器两轮生产默认复测（`/data/kkkqkx/linkrs/aggregate-timing-v2/r{1,2}.log`）：

| 阶段 | r1 | r2 |
|---|---:|---:|
| `parallel_work_us` | 76325 | 82612 |
| `aggregate_accumulate_us` | 3768 | 3932 |
| `aggregate_input_wait_us` | 62163 | 66967 |
| `aggregate_finish_us` | 7054 | 8056 |
| `aggregate_emit_us` | 1219 | 1352 |
| `scan_read_us` + `scan_chunk_build_us` | 34577 | 35101 |
| `expand_step_us` | 26777 | 31023 |

扣除等待后的主要 CPU 归属约为：扫描 34–35ms、expand 27–31ms、聚合累计 3.8–3.9ms、结果构造 7–8ms、发出 1.2–1.4ms；合计 73–80ms，与 `parallel_work_us` 基本吻合。

结论：当前主要瓶颈不是聚合去重、不是 read recording，也不是 setup，而是流水线的上游等待/背压；`parallel_work_us` 是 worker 的墙钟工作量，包含 62–67ms 阻塞在聚合输入队列上的时间。上游 CPU 侧最大的单块是扫描（约 35ms），其次是 expand（约 27–31ms）。后续应围绕扫描与 expand 的 CPU 成本或两者之间的流水重叠做设计验证，聚合本身已不是值得继续压缩的热点。
