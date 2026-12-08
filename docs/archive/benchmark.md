# Benchmark 归档（单文档；每轮追加一节）

约定：基准测试归档只用这一个文档。每轮测试最多占一节，包含该轮全部数据列表与总结；
同类后续轮次直接向本文档追加新节，不建新目录、不拆多文件。
原始日志不出库：devs `/data/kkkqkx/linkrs/raw-<sha>/`，本地镜像 `sync-pkgs/raw-<sha>/`（gitignore）。
冒烟量级数据集，数字为防回归口径，非权威吞吐。

## 机器基线（各轮通用，差异在轮次节内注明）

- devs（itc），2 × Xeon E5-2667 v3 @ 3.20GHz（32 逻辑 CPU，AVX2），内存 31GB（node0/node1 各约 16GB）
- 磁盘皆 HDD（sdb 9.1T /data；sda 1.8T / 与 /tmp），无 SSD
- 运行绑定 NUMA node1（`numactl --cpunodebind=1 --membind=1`），编译在 node0
- release 口径（无 `[profile.bench]` 覆写，strip symbols），基线 x86-64 + 运行时分发
- criterion 二进制直接运行时必须带单个隐藏参数 `--bench`（经由 `cargo bench` 会带双份，触发 clap 冲突）
- `RUST_TEST_THREADS=1`，`TMPDIR=/data/kkkqkx/linkrs/tmp`，`ulimit -n 65536`，单套件超时 2400s（rollback 5400s）
- plain-main 套件跑自身中位数逻辑；criterion 取中位数 + 离群剔除

## 轮次 2c9b92f8（旧布局遗留，不迁移）

完整数据在 `docs/archive/perf/`（README/environment/storage/query/transaction/vector/fulltext，共 7 文件，
属本约定之前的布局，保持原样不再拆改）。结论摘要：32 套件 31 通过；
rollback B4 的 25000 边行超时未完成；olap Q1~Q5 全部 PASS（Q1 约 78ms，Q2 约 15ms，
Q3 约 182ms，Q4 约 46ms，Q5 约 3.1ms）；hnsw 在 `ulimit -n 65536` 下全过。
后文与该轮的对比数字均出自该目录。

## 轮次 e2eef988（分区锁重构后首轮全量；工具链 rustc 1.100.1，上轮 1.99.1）

- 代码：e2eef988（以 7b09ef27 启动；vector-client 的 simvec-API 适配 + maintenance 重导出修复
  在首套件结束前已提交为 e2eef988，远端树与 e2eef988 一致）。
- 范围：linkrs 自有 27 套件（存储 16、查询 7、事务 2、全文 1、序列化 1）。
  simvec 13 套件属第三方 crate，不由本轮执行与分析（原始日志保留，其中 3 套中途停滞超时，未重跑、不归因）。
- 结果：26 通过，1 失败→已修复（olap，见本节末）。
- 本轮未做全程 load 监控；“存疑”类结论引用前需安静窗口复核。

### 存储层（16 套件，全绿）

storage_bench（criterion 中位数；括号内为上轮）：bulk_insert 1000/10000 约 152.9/127.9 Kelem/s（146/146）；
indexed_bulk_load 1000/2000/5000/10000 约 18.8/17.0/13.2/9.0 Kelem/s（18.3→8.9，索引成本随规模显现）；
edge_insert_density sparse 约 38.0（40.1，-5%，复测证伪为噪声）、dense 轮次约 25.5 Kelem/s
（28.7，-11%，已定位修复：单成员预检组恢复点查，修复后 28.42Kelem/s，见遗留项）；
single 持久单边写 1.96ms/edge（1.94ms）；cursor 扫描约 1.46ms/1.63Melem/s，投影扫描约 1.30ms；
顶点扫描约 1.64~1.71Melem/s（1.66~1.76）；point_lookup 2000 点 26.3µs（38.0Melem/s）、10000 点 135µs；
churn delete_reinsert_10k 约 9.71 Kelem/s（9.7）；checkpoint 2000 行约 2.39、10000 行约 10.2 Kelem/s
（固定开销主导）；count_vertices 1k/10k 约 445/454ns，count_edges 约 119µs/1.02ms。

storage_read_baseline：宽表 2000 行全扫描 5068µs（394k 行/s）对投影 1089µs（1.84M 行/s），比值 4.65x，
10000 行 4.80x；窄表 2000 行扫描比 1.66x（正常），但 10000 行全扫描 9122µs（1.10M 行/s）
对投影 10401µs，比值 0.88x（上轮 1.69x，反转，存疑）；随机点查 get_projected/get_vertex
在 2000/10000 行均为 0.89x/0.90x（投影反而慢约 10%，存疑）；随机点查约 1.55~1.77µs/op（上轮约 1.6µs）。

storage_workflow_bench：点查 1.4~1.6µs，路径查询 238ns，批量段 164ms~1.25s（规模相关），
并发读 2.9µs，写事务段 3.5ms。全绿。

ingest_bench（median-of-2）：batch_insert_vertices 50k 行 CPU 225ms vs WAL 326ms（CPU 占比 69.0%，
上轮 249ms vs 272ms 即 91.6%）；batch_insert_edges 50k 行 CPU 453ms vs WAL 1034ms（占比 43.8%，
上轮 208ms vs 219ms 即 94.9%——WAL 侧增长约 4.7x，超出常规 HDD 波动，需安静窗口复核）；
单提交 vs 批量：batch/wal 每边 13.4µs，single/wal 每边 87.9µs（6.56x）。调用方批量结论不变。

commit_gate_bench（分片门生效）：uniform/1000~5000 commit 4.86~21.44ms，groups 恒 49，skewed/5000 单组。
写路径门竞争（每线程 500 语句）：1 线程 36.17ms/13823 stmts/s/门等待 0.05ms/占比 0.13%；
2 线程 61.21ms/16337/0.13ms/0.11%；4 线程 81.04ms/24680/12.48ms/3.85%。
上轮串行门为 39908/20543/10784 stmts/s、门等待 0.3%/30%/50%：吞吐随线程数反转上升，
4 线程门等待 50%→3.85%（bench 内指导线 20%）。两点说明：分片扩展性成立；
单线程绝对值 39908→13823 下降归因未定（分片哈希开销 vs 窗口干扰），复用为基线前需安静窗口确认。
bench 内 “serial commit retained / sharding not justified” 结论句已过时（写于分片前），只看数字。

csr_perf_bench：插入 uniform d=16 约 2.95M（上轮 3.0M）、power-law 约 7.07M（6.2M）、
batch put 约 18.0M edges/s（15.9M，单条约 5.0M）；扫描 alloc-collect 8.5~9.6、caller-buffer 3.9、
filtered 6.2~7.8、visitor 2.3~2.9 ns/edge（上轮 3~12ns/edge）；路由宽索引 43.8（49.5）、
窄扫描 21.7ns/lookup（24.6）；宽表 point-lookup 命中约 19.5M ops/s、未命中约 1.7M；
tombstone/overflow/freeze/属性列（2 列 735/413/205ns，8 列 2773/439/723ns）与 followup 各段见原始日志。

wal_bench：append+sync 每操作约 51.6ms（HDD fsync-bound），纯 append 约 1.5µs；
sync 策略 ingest batch_512 约 6.6ms（上轮 7.9ms），never/every_write/batch_64 同量级；
5000 条目顺序重放约 52µs（上轮 50.6µs）。

crash_recovery_bench（全绿，方差大）：clean_checkpoint reopen 261ms（上轮安静窗口 109.6ms），
wal_tail_replay reopen 1522ms（上轮 1143ms；本轮置信区间 [856ms, 2207ms]，跨度 2.6x）。
绝对值回升 + 区间宽，倾向窗口干扰而非回归；引用前需安静窗口复核。

rollback_bench（B4 全量三行首次全部完成，上轮 25000 边行 90 分钟超时未完成）：
5000 边写入 4220.08ms/commit 93.30ms/abort 0.27ms（abort/write 0.00，commit/write 0.02）；
10000 边 6601.44ms/79.82ms/0.42ms（0.00/0.01）；25000 边 6572.92ms/1709.41ms/1.49ms（0.00/0.26）。
5000 边行写入由修复前的 362.8s 降至 4.22s（约 86x，eager apply 逐边 fsync 修复在全量规模验证通过）；
abort 相对写入仍可忽略；25000 行 commit 占比升至 0.26（绝对值 1.71s，批量提交尾部成本，后续专项看）。

neighbor_batch_bench：neighbor 批量 1149ns/vertex（3.6x，目标 ≥3x 达成；上轮 1088ns/3.6x），
out-degree 批量 172ns（23.7x；上轮 341ns/11.5x）。

edge_read_alloc_bench：单边读取约 1.98µs（上轮 2.0µs，含离群；持平）。

edge_scan_speedup_bench（本轮改版为 partitions × workers，只能看本轮）：
10 万边 median-of-5，N=1 时 E(n)≈1.1（单表串行回退，符合预期）；
N=4 时 2 worker 1.52x、8 worker 1.89x；N=16 时 2/4/8 worker 分别 2.78x/3.10x/3.24x。
上轮旧格式单行（1.00/1.17/1.35/1.50）不可直接对比。

edge_property_tables_bench（本轮改版，只能看本轮）：B1 冷热 penalty 0.4%（门限 >5% 才 persist），
8B flag vs 59kB dump 占 0.013%，维持现状；B2 冷启动 tombstone 复用退化 153.9%
（0.155ms→0.394ms，reuse 4000→0），超 10% 门限，hint 持久化（表级 cutoff，8 字节）值得做，记为后续项；
B3 默认扫描 14.6ms/峰值 ~4.98MB vs 显式分页 16.9ms/峰值 ~0.76MB，分页开销 15.4%，内存比 6.55x
（>2x 门保持分页工作集有界）；B4 dual-write 等后续段见原始日志。

scan_division_bench（20k 顶点/10 分区）：全扫描 3551µs（177ns/行）；
shard_slice 215µs（107ns/行）vs external_id_range 2444µs（1222ns/行），分片切片快一个数量级；
512/2048/4096 三档 batch 趋势一致；D_predicate 953µs（1000 行），E_range 2429µs。本轮新基线。

visibility_decode_bench：recheck 225µs（270B/行），一列/全列解码各 683µs（359B/行），
枚举开销中 table 段主导，predicate 段为 0。本轮新基线。

topology_read_bench（20k 顶点 ×16 边）：F1 packed batch=512 约 757µs（193B/edge），
spread 约 1974µs（414B/edge）；F1h handle 计数约 11~58B/edge；F2 both 方向约 36~38ms
（1380B/edge，全量双向物化最贵）；F3 去重 10% 唯一约 262µs；F4 existence/列/全实体
649/1231/1607µs。本轮新基线。

### 查询层（7 套件；olap 失败→已修复，见本节末）

query_bench（criterion；括号内为上轮）：path_traversal 2-hop 1.73µs（1.55µs，+12%）、
3-hop 1.94µs（1.65µs，+18%）；data_access scan_100/1000 约 1.74/1.81µs；
large_vertex_scan 2000 点 1.93ms（3.25ms，-41%）、10000 点 9.87ms（8.92ms，+11%）；
large_count count_vertices 2000/10000 点 504/516ns，count_edges 229µs/1.02ms；
large_edge_density sparse 扫描约 2.34ms（1.27Melem/s）、dense 约 49.6ms（1.01Melem/s），
点查邻居 sparse 2.78µs（1.08Gelem/s）、dense 27.2µs（1.84Gelem/s）；
B 组探针本轮新基线：B1 scan_filter_20k 12.63ms，B2 point_lookup_neighbors 29.3ms，
B3 aggregate_count 547µs / aggregate_sum 10.3ms，B4 sort_limit_10 17.6ms，
B5 two_hop_count 30.4ms，B6 edge_scan_count 11.4ms，B7 dml_cycle 16.0ms。
微基准涨跌互现（±10~40%），工具链与同期查询 perf 提交共同作用，不宜单点定性。

query_stage_bench：parse 点查/过滤/一跳/两跳/聚合约 5.6~8.3µs（上轮 point parse 6.2µs，持平）；
bind 约 4.7~12.6µs（上轮 point 5.6µs）；e2e_profiled point 988µs、filter 561µs、
one-hop 1.40ms、two-hop 1.39ms、aggregate 867µs。
plan+optimize 在小查询上占主导的结论在 e2e 口径下依然成立（parse+bind 仅约 10µs，e2e 百微秒~毫秒级）。

traversal_perf_bench（回归门，PASS）：锚定 1 跳串行/2/4 worker 中位数均为 7ms（门限 100ms；
上轮 3ms，慢约 2x，存疑点之一）；非锚定 2 跳串行 18ms、2 worker 13ms、4 worker 6ms
（门限 2000ms；上轮 83/66/46ms，加速约 4~7x，随 worker 单调下降，并行有效）。
锚定变慢与非锚定变快并存，指向不同 plan 路径（同期 expand_topology_read / parallel_work /
group-by 系列提交嫌疑最大），需专项看。

parallel_scale_bench（20k 顶点 / 60k 边）：Q1 scan+filter+agg 11.2ms（上轮 9.3ms），
2/4 worker 因行数低于分区阈值保持串行，8 worker 12.5ms；
Q2 scan+groupby 11.7ms→8.9ms（4 worker 实际，1.32x；上轮 24.4ms→11.1ms 即 2.2x@8w）；
Q3 2-hop 7.0ms，各档持平（展开行数低于阈值，维持串行，正确；上轮 5.6ms）；
E1 union 31.8ms→28.4ms（1.12x；上轮 53.8ms→33.0ms@4w）；E2 edge scan 61.0ms→38.7ms
（8 worker 实际，1.58x；上轮 66.8ms→57.6ms@2w 后持平）。
分区阈值策略符合预期；Q2/E1/E2 基线绝对值相对上轮快约 1.1~2x，但高 worker 加速比收敛
（分子分母同时变化，不能读成“并行退化”）。

executor_bench（约 108 个微基准，全绿）：expr_eval 128 行 8.9~16.7µs、512 行 41~63µs、
1024 行 81~129µs、4096 行 331~521µs（上轮 128→1024 约 8~55µs，随行数近线性）；
filter_throughput / column_materialize / hash_join_build / group_by（1 key 10000 行约
2.4ms rows / 1.1ms accumulator）等全量明细见原始日志。无回归信号。

columnar_probe_bench（全绿）：seed_count 551µs，flat_projection 3.87ms，
edge_count_narrow 542µs，edge_count_wide 26.9ms，two_hop 4.0ms
（上轮 narrow 72.7ms、wide 27.1ms、two_hop 35.6ms：wide 持平，narrow 约 134x、
two_hop 约 9x，远超噪声与工具链差异，与 traversal 非锚定加速同向，
指向同期列式/topology 读取优化；bench 源码两轮无变动。记为改进，不拆分归因）。

olap_e2e_bench（回归门：本轮 FAIL → 轮后已修复，恢复绿色）：
现象为 Q1 基线查询 `MATCH (a:Person)-[:Knows]->(b:Person)-[:Knows]->(c:Person) RETURN count(c)`
在首个 `next_chunk` 即 panic（exit=101，同一二进制重跑同错，确定性复现）：
`Morsel partition 1 failed: [execution] Traversal from a bare id requires exactly one seed label`。
根因：bench 建的 `Knows` 边类型无 endpoint 标签（合法 untyped schema）；
新 planner 把该形状审计为 seed-tolerant，扫描改发 bare-id 行；
执行器对 bare-id seed 重建必须依赖边 schema 定出唯一标签，untyped 下无解；
上轮计划形状不同，从未进该分支。
修复（轮后提交）：把源模式标签 `src_tag` 从模式规划一路带进执行
（Expand(All)Node 物理/逻辑 → 双向转换 → GraphSpec → GraphOperatorKind → ExpandCtx），
执行器 bare-id 重建时计划标签优先（并顺带修正了字面 seed 误用目的标签查表的潜伏错域）。
验证：原 bench 二进制重建后 Q1~Q5 全绿（exit=0）：Q1 606ms、Q2 9.5ms、Q3 114ms、
Q4 44ms、Q5 3.5ms（上轮 78/15/182/46/3.1ms；Q2~Q5 持平或更快）；
新增回归测试 `crates/linkrs-query/tests/untyped_seed_domain.rs`（2 用例：untyped 2 跳 count
与蛮力值一致，串行 + 分区双跑，分区 engagement 硬断言；锚定 1 跳 count 一致；
变异验证：site 改回空串则 Q1 用例必失败）；`linkrs-query` lib 全绿。
遗留：Q1 606ms vs 上轮 78ms——修复本身对 typed/untyped 一视同仁
（同一取回路径，parity by construction），差值来自 planner 的新计划形状。
EXPLAIN 实测：`partition_mode=count_frontier` 但
`count_fallback=[count frontier: storage schema proof failed]`——untyped 下快速路径
举证失败，回退逐行 walk + 按 chunk 取回，主开销在 `partition_advance`。
不能用 plan 标签强行启用快速路径：闭环在 untyped 数据上不可证，启用会错数。
回归门（完成性）已恢复；identity/count-frontier 在全图 count 查询上的盈利性
列为 planner 后续专项。

### 事务层（2 套件，全绿）

transaction_bench：认证快路径 read_only 7.19µs、single_writer 7.52µs、
empty_write_set 7.48µs（上轮三档 7.1~7.4µs，持平）；写集构建 10/100/1000 条
925ns/8.85µs/109.8µs（上轮 1.14µs/10.9µs/136µs，三档均快约 19%，近线性不变）；
冲突检查 10/100/1000 条约 183ns/1.92µs/19.6µs；MVCC acquire_read_ts 304ns
（上轮 297ns）、acquire_write_ts 509ns（511ns）；snapshot_tracker min_active 1.7ns、
contains_fast_negative 27.3ns。无回归信号。

txn_conflict_bench（round 中位数；括号内为上轮）：ov0 下 c1 214µs（205µs）、
c4 501µs（489µs）、c8 879µs（859µs）；ov50 c8 666µs；ov100 c8 564µs（542µs）。
随客户端数增长平滑（c1→c8 约 4x），有重叠反而更快（早冲突早返回），形状与上轮一致
（+2~4%，噪声范围内）。无 cliff。

### 全文与序列化（2 套件，全绿）

fulltext_bench（Bm25）：index_build/100 中位数 1.36s/iter（含 drop+create+100 篇+commit），
/500 为 1.38s/iter（固定开销主导；上轮 1.31s/1.34s，持平）；
search_rust 1.75µs（上轮 1.72µs）、search_database_performance 5.28µs（5.05µs）、
search_search_query 4.71µs（4.49µs）。三档搜索与上轮一致（±5% 内）。

serde_bench：serialize_vertex 421ns（上轮 503ns）、serialize_100_vertices 33.2µs（45µs）、
deserialize_vertex 1.12µs（1.5µs），三档快约 16~26%（工具链改善量级）。记为改进。

### 本轮头条与遗留

1. rollback B4 全量验证通过（5000 边 362.8s→4.22s；25000 边行首次完成）。
2. 分片提交门扩展性反转（4 线程门等待 50%→3.85%）；单线程绝对值下降待安静窗口确认。
3. 同期查询引擎 perf 提交带来 traversal/columnar/parallel 多处加速（非分区锁重构引入）。
4. olap 回归已修复并验证（上文）；Q1 606ms 的 planner 盈利性问题列为后续专项。
5. 存疑项复核结论（安静窗口 load≈1.2~1.6 重跑，见下；density/crash 重跑进行中）：
   (a) 窄表 1 万行投影反转——已证伪：复测 1.69x，与上轮完全一致，轮次数字为噪声；
   但随机点查投影/全量 0.89~0.91x（投影慢约 10%）两轮一致，为真实但可忽略的微观特征
   （亚微秒级；上轮无此口径基线）。
   (b) ingest——轮次的 4.7x WAL 增长为干扰污染：复测 50k 批 CPU/WAL 为
   顶点 234/334ms、边 149/260ms（单边 single/wal 40.5µs，与上轮约 40µs 一致；
   batch/wal 4.97µs vs 轮次 13.4µs）。真实 delta 约为 batch WAL +20%（单边成本不变），
   与重构收紧 WAL 同步的取舍一致；点写延迟（敏感路径）零变化，不作回归处理。
   (c) 锚定 1 跳 3ms→7ms——复测稳定复现（7/7/7ms，含修复后二进制），为真变化但非 bug：
   新计划把 tiny 查询也分区（2 分区 + Exchange 开销主导，门限 100ms 下 14x 余量），
   而非锚定（重要形状）快 4~7x；属 planner 取舍，不修（调分区门限是无界 cost-model 手术）。
   (d) edge_insert_density：复测 sparse 75.44ms/39.77Kelem/s（与上轮 40.1 持平，
   轮次 -5% 为噪声，结案）；dense 三轮一致 25.48/25.70/25.45Kelem/s，
   相对上轮 28.7 为 -11%，已定位并修复（见下）。环境解释当时已排除：上轮
   storage_bench 同样跑在 load 8 争用下仍得 28.7，而本轮三次（负载各异）
   数字不动——争用只影响 sparse（随安静恢复），dense 不动。

   dense 根因（perf profile 实锤，`perf record -g` + 调用图）：单边提交
   `commit_staging_batch_with_sync` 下，轮间新增的 `prevalidate_sorted_out_leg`
   对每批按 (src, ts) 分组做全量邻居扫描 + HashSet 建集再探查——单成员组
   （即逐条插入）同样付出全扫描 + 哈希/rehash 代价（profile 占 ~5.5%），宽行随度数
   增长呈 O(n²) 放大（dense 100 边/行 vs sparse 3 边/行，解释了为何只有 dense 中招）。
   旧版单边走 `has_edge` 点查。
   修复：在 `prevalidate_sorted_out_leg` / `prevalidate_sorted_in_leg` 中为单成员组
   恢复点查（`edge_id_of`）+ 早退占用扫描，多成员组保留批量扫描（摊薄意图不变）；
   语义与旧逐条路径完全一致（Single 占用优先、后存在性；同错同文）。
   验证：dense 3.89s→3.52s/28.42Kelem/s（恢复至上轮 28.7 的 1% 内），sparse 持平；
   276 个 edge_table 单测 + 新增 2 个单成员去重/占用单测全过。
   附带观察（profile）：`used_memory_size` 全量 walk（backpressure + maintenance 检查
   合计 ~6%）、timestamp 分配+提交 ~1.8%、admission 检查 ~1.5%——均为逐语句成本，
   属重构引入的固定开销量级，未达修的阈值，记录备查。
   crash：复测 clean 190.74ms→安静起点 128.37ms（轮次 261ms，上轮安静窗口 109.6ms）、
   tail 1522→1317→1220ms（上轮 1143ms），随安静单调趋近上轮——环境梯度确凿，
   定为 HDD 争用，不作回归处理；最终数字待完全安静窗口一次确认即可。
6. 轮后验证中发现 `linkrs-query` 集成测试 `copy_e2e::test_copy_no_header` 确定性失败，
   已定位并修复（见下）。

### COPY NO HEADER 双宽度修复（轮后提交，与 olap 修复同批验证）

现象：`COPY VERTEX person FROM ... WITH NO HEADER BATCH_SIZE 1`（4 列 `10,10,Frank,40`）
成功但 0 行；HEADER 变体通过。根因：NO HEADER 分支把 `id` 属性与 vid 合并（不占列，
期望宽度 3），4 列记录被当作 malformed 静默跳过；而 HEADER 分支 `id` 占独立列——
两分支对同一逻辑数据产生不同形状的顶点（且 `id` 缺失时读取不回退 vid，返回 NULL）。
初版修复（删 alias、强制 full）破坏了 3 个依赖 compact 形式的 bulk_memory 测试，
证明 compact 形式是既定语义（单元测试亦有 pin），遂改为双宽度兼容：
NO HEADER 下 schema 含 `id` 时同时接受 full 形（`id` 占列）与 compact 形（省 `id` 列）；
compact 记录在读取时规整为 full 形（key 值复制进 `id` 位），下游只见一种形状
（`ColumnMapping::normalize_record`，HEADER/edge 路径不受影响）。
验证：copy_e2e 8/8、bulk_memory 3/3（含 1M 行用例）、lib copy 单测 19/19 全过；
HEADER/compact 任一形状的 `WHERE n.id` 行为与修复前一致（compact 行此前无存储 id
亦通过点查，规整后 id 值与 vid 相同，无行为变化）。
