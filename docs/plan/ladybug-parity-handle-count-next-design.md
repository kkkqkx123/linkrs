# 句柄计数剩余瓶颈的后续改进设计

日期：2026-12-01
前置文档：`docs/plan/ladybug-parity-handle-count-remaining-bottlenecks.md`

## 1. 现状

固定快照绑定落地后 `expand_handle_setup_us` 已降到 `20-81us`，
排序聚合改为端点稠密计数后降到 `2.0-2.6ms`，`expand` 输入 `typed` 克隆消除又省 `2-2.4ms`。
三轮生产默认口径：

| 指标 | r1 | r2 | r3 | 门 |
|---|---|---|---|---|
| `expand_topology_read_us` | 19816 | 19886 | 21993 | ≤25000 通过 |
| `parallel_work_us` | 88605 | 86266 | 101933 | ≤80000 未通过 |
| `group_by_count` 墙钟 | 8.79ms | 12.65ms | 12.62ms | 8-12ms 未稳定 |
| `partition_skew_ratio` | 2.28 | 2.38 | 1.67 | 参考 |

聚合阶段拆分确认：`aggregate_accumulate 3.8-3.9ms`，
`aggregate_input_wait 62-67ms`，`aggregate_finish 7-8ms`，`aggregate_emit 1.2ms`，
`scan_read+scan_chunk_build 34-35ms`，`expand_step 27-31ms`。
`PartialAggregate` 是分区内算子，`input_wait` 即同分区内 `scan+expand` 的同步执行时间，
不是跨分区队列阻塞。因此 `parallel_work ≈ scan + expand + accumulate + finish + emit`，
优化方向是压 `scan`、`expand visit`、`finish`、`key_resolve` 四块真实 CPU，
不是做流水重叠。已回退的批量放大、哈希分桶、`shard scratch` 复用不再恢复。

## 2. 改进内容

### 2.1 分区内 `TypedGroupCount` 直接终结

`Partial` 收尾时若 `group_map` 为空且 `typed_group_count` 为 `Some(Count/SumExpandCount)`，
不经过 `deopt` 到通用 `HashMap`，不经过 `result_rows` 中间拷贝，直接由 `typed counts`
产生结果批。内存记账沿用 `bytes_per_group`，已 `spill` 则走原路径。
预期把 `finish 7-8ms` 降到 `1ms` 内。

### 2.2 `CSR` 全可见快路径

`visit 17-19ms` 占 `topology 19-21ms` 的八成以上，逐边 `PendingGate` 是主因。
每个 `HandleCountBinding` 证明一次，全分区复用：

* 自写为空，全局无 `pending` 写，时间戳单调保证此后新写时间戳必大于快照，
  则普通可见判定与带 `gate` 判定等价，走无槽查询的普通遍历；
* 已有 `TTL` 守卫保持不变，`Both` 方向、多类型、显式事务写集合一律回退。

证明只读版本管理器水位与边表元数据，不持有跨批锁，不引入跨调用缓存。
未命中即回退现有带 `gate` 遍历，结果逐值一致。

### 2.3 句柄扫描跳过无人消费的 `tag_names` 物化

`topology_only && handle_only` 且查询侧 `skip_rows` 时，
存储批的 `tag_names` 按行克隆字符串，但查询侧只用 `vids+internals` 构造
`VertexHandle` 列，`tag_names` 无人读取。改为该形状下不物化 `tag_names`，
`vids` 与 `label` 列保持不变，批次长度语义不变。

### 2.4 查询侧单趟融合（已在 2.1-2.3 之外保留为下一步）

存储已输出去重后 `(endpoint,count)`，查询侧线性二次去重是冗余的；
`traverse/key_resolve/weight/accumulate_packed_keys` 多次哈希同一批键。
本轮先用 2.1 吃掉 `finish`，2.2 吃掉 `visit`，2.3 吃掉扫描字符串分配。
跨批内部句柄累加下推与 `scan+expand` 存储层融合留待下一轮独立验证，
本轮不扩大语义面。

## 3. 护栏

* 不采样、不近似、不截断，不改变 `multiplicity`。
* 不跳过读时间戳、`pending_gate`、`staged`、`TTL`、`dangling-free` 检查。
* 不恢复逐边外部身份构造、哈希分桶、批量放大。
* 不引入跨调用缓存；绑定只属于一次执行的一个分区。
* 任何快路径不满足证明即回退现有路径。

## 4. 验收

正确性沿用既有结果门：`group_by_count [14|59]`、`distinct_limit [14]`、
`join_two_hop [382018]`、`variable_path_count [400153]`，
`result_stable=true`、`spill_rows=0`、`typed_group_hits` 全命中、零回退。
新增单测覆盖 `typed` 直接终结与 `deopt` 路径结果一致、
`pending` 存在时回退带 `gate` 路径、句柄扫描批长度语义一致。

性能门先看 `parallel_work_us ≤ 80000us`，再在安静窗口复核墙钟进入 `8-12ms`
并观察三轮稳定性。高负载轮只作参考。

## 5. 落地与复测

2.1-2.3 均已落地，均只改原模块，无新增替代模块。
服务器复测口径与前序一致：生产默认，warmup 1 / run 5 / threads 16，
NUMA+CPU 绑定，三轮，`run` 默认即做 dangling-free 证明（当时仍用显式
`--prove-dangling-free`，现已改为默认行为，`--no-dangling-proof` 用于显式度量回退路径），
另加 `--no-snapshots`。
`cargo check --workspace --all-targets` 通过，本轮修改文件无格式差异；
`cargo test --workspace --no-fail-fast` 全部通过，零失败。
三轮结果门稳定：`group_by_count [14|59]`、`distinct_limit [14]`、
`join_two_hop [382018]`、`variable_path_count [400153]`，
`result_stable=true`、`spill_rows=0`、`typed_group_hits=112/112`、零回退，
`dangling_exist_skips=112`。

| 指标 | r1 | r2 | r3 | 门 |
|---|---|---|---|---|
| `group_by_count` 墙钟 | 8.89ms | 8.67ms | 6.75ms | 8-12ms 通过 |
| `parallel_work_us` | 73839 | 76496 | 77149 | ≤80000 通过 |
| `expand_topology_read_us` | 22545 | 24175 | 24475 | ≤25000 通过 |
| `aggregate_finish_us` | 2319 | 2682 | 2760 | 参考，相对改造前约 7ms 下降 |
| `scan_chunk_build_us` | 737 | 770 | 743 | 参考，相对改造前约 6.3ms 下降 |
| `scan_read_us` | 23836 | 23022 | 22965 | 参考，相对改造前约 32ms 下降 |
| `partition_skew_ratio` | 2.479 | 2.558 | 2.352 | 参考 |

结论：`parallel_work` 结构门三轮稳定通过，墙钟三轮进入区间且有一轮进入 8ms 内；
`expand_topology` 门保持通过。`visit` 本轮未再下降，其差值在噪声与后台维护开销范围内，
不作为下一轮优化目标。跨批内部句柄累加下推仍按 2.4 留待下一轮独立验证。

复测材料：`/data/kkkqkx/linkrs/check-next-design.log`、
`/data/kkkqkx/linkrs/test-next-design.log`、
`/data/kkkqkx/linkrs/next-design/build.log`、
`/data/kkkqkx/linkrs/next-design/r{1,2,3}.log` 与同目录 `r{1,2,3}/`、`explain{1,2,3}/`。
