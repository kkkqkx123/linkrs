# 剩余任务代码修改方案

范围：大扇出文档十二与下一阶段文档七中未关闭条目（D1/D6 已闭环不在此列）。
只写改法与验收门，不贴代码。所有性能数字只认 release＋绑定口径。

## 共通门（每项必过）

- 正确性：`linkrs-storage --lib`、`linkrs-query --lib`、
  `linkrs-api --features embedded --lib`、`integration_stats_collector`。
- 小数据集性能门：遍历 QUICK 锚定/非锚定、olap Q1~Q5、宽表冒烟，贴锚判定。
- 导入类探针在 devs 上用小脚本（分块子集/偏斜合成），不跑全量数据集；
  全量仅在单项验收时跑一次 chunks 口径。
- 安静窗口先看 uptime，`numactl` 只绑 CPU 不绑内存，绝对中位数对照。

## M1 准入分片化（D1 残余，最高优）

现状：COPY 总耗时 65% 是写准入（1070s/1635s），随库增长（分片中位数
0.9s→1.4s）。根因已在代码核实：加权准入对 entities≥10000 的语句强制全查
（`resource_admission.rs` 的 `check_write_admission_weighted`），使每个 10k 行
分片都走全量快照，间隔抽查永不生效；bulk 窗口已跳过表字节 walk，但
`version_chain_memory_bytes` 仍对每个顶点表全量 walk；软缓解节流 2s 仍在
bulk 窗口内执行全量扫描。

改法（两步，先小后大）：

1. bulk 窗口降级强制全查：加权准入的「大语句强制全查」只在非 bulk 时生效；
   bulk 窗口内大分片改走间隔抽查（现有 decimation 计数器）。OLTP 行为不变。
2. bulk 按语句准入一次：会话层给准入结果打语句序号。会话本身在
   `persistence_coordinator.rs` 只有引用计数（`enter_bulk_load` 每条 COPY
   进入一次），在此加单调序号；`GraphStorageContext` 侧缓存（序号，判定结果）
   于现有原子字段区（与 `memory_window_*` 同居）。同语句后续分片直接复用
   判定：bulk 非表类别由分片轮转/暂存溢出限界，语句内不越限界，复用安全；
   硬限拒绝路径保留（序号变化时仍全查，超硬水位仍按容量错误拒绝）。
3. 版本链 walk 纳入窗口缓存：`version_chain_memory_bytes` 结果与表字节同法
   按结构键＋语句配额缓存（`memory_window` 机制本就为此设计，关键词触发
   时失效）。bulk 会话内不跑软缓解（只记录日志），硬限路径不变。

不动：非 bulk 准入语义、硬限拒绝、软缓解的 OLTP 路径、准入配置默认值
（第 1 步后 `large_statement_entities=10000` 对 bulk 不再强制，仅 OLTP 用）。

验收：chunks 子集导入 ADMIT 总量 ≤ 现量 1/5 且不随分片数线性增长（查
`ADMIT-DIAG` 分片计数与中位数）；超硬限时仍返回容量错误（既有准入单测加
bulk 复用判定用例）。

## M2 检查点增量化与哈希复用（F1/F2/F3）

现状：6 点斜率 47s、43s、131s、127s、2752s、4786s。代码核实三处全量：
顶点增量路径的升级门（`context/persistence.rs` 的 `flush_tables_to_checkpoint`，
dirty ratio≥0.5 或表裁定 Full 即全量重写，代码注释自记为 bulk 负载的
O(n²) 病理）；边 `Rebalance` 全量；`collect_checkpoint_files`
（`checkpoint_meta.rs`）逐文件全量重读算 CRC——46 分钟检查点读增约 6GB
与此吻合。

改法：

0. 先行归因（半天）：给显式检查点加分段计时诊断（顶点 flush／边 flush／
   文件收集算 CRC／sync_tree／manifest 写盘），env 门控，事后随修复删除
   或转正式指标。在分块子集上取 3 个递增规模点确认占比，再定第 1/2 步
   先后。此步无行为变更。
1. F2 哈希复用：flush 落盘时顺手算 CRC 并回传条目，本轮写入的文件不再
   重读；未触及文件沿用上一检查点 manifest 条目（校验条件：路径存在且
   大小与上轮一致，且本轮 flush 未标记该路径为脏）。`CheckpointFileEntry`
   格式不变，打开校验路径（`verify_checkpoint_files`）不动。
2. F1 bulk 内显式检查点去升级：bulk 会话存续期内的显式 CHECKPOINT 只走
   增量（顶点 delta＋边 AppendOnly），不因 dirty ratio 或 Full 裁定升级为
   全量；Full 基线推迟到 close 检查点。恢复语义锚点：manifest delta 重放
   到 base 的既有路径，增量前后 manifest 语义不变。非 bulk 检查点行为不变。
3. F3 脚本侧（零代码）：导入脚本去掉中途显式 CHECKPOINT（靠 WAL＋close
   检查点保 durability，与阈值开关 rationale 一致）；自动检查点本就被
   bulk 会话挂起。若第 2 步落地，脚本可保留检查点语句但成本恒定，二选一
   以第 0 步数据定。

不动：恢复路径、manifest 文件格式、close 检查点全量语义、缺清单 fail-closed。

验收：分块子集含中途检查点导入，总检查点耗时不再超线性（3 点斜率近常数
或线性于增量字节）；检查点后崩溃恢复等价（既有 checkpoint 测试加
「增量检查点后重开计数一致」用例）；第 0 步顺带验证「检查点后首块写尖峰」
（379s 现象）是否随重读消除。

## M3 度数尾中间数组去重（D4）

现状：两跳计数尾在 `reader/edge.rs` 的 `frontier_degree_batch`：order
（端点，种子序）排序后又物化一份纯端点数组 sorted，仅为去重成 unique——
sorted 是纯冗余分配（O(边）u32 一次分配加一次遍历）。阶段计时已齐
（first_hop/sort/resolve/tail 经 `record_frontier_phases` 进 columnar stats）。

改法：

1. 删除 sorted：unique 直接由已排序的 order 单遍去重生成；后续
   `unique_degrees` 下标语义（端点序游标）不变，scatter 循环不变。
2. 排序本身再定：先用既有阶段计时在两跳探针量 sort_us 占比。占比 <10%
   则到此为止；否则换基数排序（u32 键两遍 16 位）或按「distinct≪边数」
   走哈希去重，由探针的 distinct/边 比决定，不预选。

不动：portable 路径、可见性/悬挂跳过语义、动态键（EvalEnv 贯通维持不做）。

验收：结果与改前逐行一致（walk_count_hops 蛮力对照）；两跳探针总时下降
可量化，sort_us 占比入报告。

## M4 读路径统计门收敛（D2）

现状：目标化 allowlist 已就绪（`compiler.rs` 的 `stats_table_allowlist`，
无类型节点回退 None）。缺口在 MERGE：现走全量收集门，且 epoch 阈值 100
（`pipeline.rs`，约 2 epoch/单行写）使 upsert 负载约每 50 行付一次全量
收集（143~148s）。纯读与 COPY 不受影响（已收数）。

改法：

1. 先画像（已有手段）：`LINKRS_STATS_PHASES` 下跑 MERGE 探针，统计收集
   次数、每次 counts_only/allowlist 状态与耗时，确认第 2 步覆盖面。
2. MERGE 纳入 allowlist：MERGE/UPSERT 绑定形状在 `ensure_statistics_for_plan`
   决策处给出引用表集合（函数已按节点类型分发，补 MERGE 分支；含无类型
   节点仍走 `bound_has_untyped_node` 回退全量，语义不变）。
3. epoch 阈值不直接改默认值：画像若显示收集频次仍高，再单独立项调
   `DEFAULT_STATISTICS_MIN_EPOCH_DELTA`（统计陈旧只影响规划质量，ANALYZE
   强制刷新保留；正确性不受影响）。

不动：读首触收集、DDL 后重收、计数快路与固定形态跳过门。

验收：200 次单行 MERGE 探针收集次数 ≤2（首触＋allowlist 收集一次），
结果值与改前一致；`integration_stats_collector` 全绿。

## M5 暖编译绑定/上下文拆分（D3）

现状：暖编译残余约 62us parse 段，其中三个局部计时已存在于
`prepared.rs` 的 `prepare_request`（存储绑定 binding_us、上下文组装
context_us、语句绑定 bind_us），但只打 debug 日志，未进指标管线——
注意「绑定」有二：存储绑定（auto-commit/read 操作存储）与语句绑定
（`bind_parsed_statement`），拆分须分开命名。

改法：

1. 计时入管线：三个既有局部量提升为 `CompileTimes` 新字段，沿
   snapshot/assemble 的既有五段管线（metrics、profile、api 类型、embedded
   结果、bench JSON）贯通。纯计时改动，行为不变。
2. floor 库暖跑量测后决策：语句绑定占主导 → 复用 bound 结果（按
   ast＋schema_generation 键缓存，DDL 经 `clear_prebind_memos` 失效，与
   READ_AST_CACHE 同生命周期）；存储绑定占主导 → 看
   `bind_read_operation_storage` 是否可复用请求上下文已有存储；
   上下文组装占主导 → `query_context_for_request` 克隆面审计。分支由
   数据定，不预选。

不动：执行语义、缓存键空间（新缓存若做，键须含 schema 代次）、失败不入缓存。

验收：floor 暖编译三段构成入基线；选定分支落地后暖编译中位数下降 ≥30%
且结果不变；DDL 中插一跑的失效用例通过。

## M6 冷跑首触预热（D5，可选，脚本侧）

现状：ANALYZE 已有（强制全量收集，`pipeline.rs`）。读冷首触约 12s
（1.4M 顶点库）属一次性成本，验收维持引用列线性＋二次零。

改法：零代码。导入脚本收尾加 ANALYZE（或 bench 脚本前置一步），仅在
需要冷读口径的基准中使用；不进回归门。

验收：预热后首读 statistics_us≈0 的探针记录在案即可。

## 顺序

M1 → M2（第 0 步归因与 M1 可并行）→ M3 → M4 → M5 → M6（随时）。
M3/M4/M5 互不依赖。非目标不变：不重写缓冲池、不引连接并行与分区路由、
不做旧格式回退、超硬水位仍按容量错误拒绝。

## 实施记录（2026-12-16）

- M1 完成：bulk 准入按语句缓存判定，版本链字节走窗口缓存，bulk
  窗口跳软缓解。子集探针 ADMIT 中位 0us、最大约 0.2ms（此前每分片
  约 1s 级），总量不再随分片数线性增长。
- M2 完成（F1/F2，F3 脚本侧保留可选）：分段计时先行定版（flush 为
  大头、collect 与 sync 经修复后近零）。carried 边表文件凭大小与
  上轮条目复用 CRC；bulk 窗口显式检查点强制增量（首检查点无基线时
  例外写全量基线）；sync_tree 按 mtime 门控跳过已同步的 carried
  文件；retention 新增增量祖先链钉住（此前默认保留 2 会删基线致
  重开 fail-closed，单测覆盖）。子集库重开计数一致。
- M3 完成（第 1 步）：度数尾冗余端点数组删除，distinct 由已排序序
  单遍生成。第 2 步不做：两跳 MATCH 计数不走 frontier 路径，
  无 sort_us 占比数据达门槛。
- M4 完成：写形状（Insert/Update/Delete/Merge/Set/Remove）属性
  白名单就绪；属性阶段受表白名单约束；条件 MERGE 分支编译穿入外层
  白名单（此前无白名单全量采样为真缺口）。200 次单行 MERGE 探针：
  收集 5 轮、单轮约 1.1s（此前约 37s），结果不变。epoch 默认值
  100 不动（单轮成本塌陷后频次可接受；调整留独立立项）。
- M5 完成（第 1 步量测）：binding/context/bind 三段入编译分段、
  阶段度量、API 与 bench JSON。floor 暖跑三段约 1us/0us/0us、
  parse 中位约 10us，第 2 步无分支可做。
- M6 维持脚本侧可选：导入脚本收尾 ANALYZE 预热，不入回归门。

回归门全过：linkrs-storage lib 1468、linkrs-query lib 2400、
linkrs-api embedded lib 74、integration_stats_collector 3。

## 第二轮设计（2026-12-16，剩余项收尾）

剩余可执行项四件，逐项先定方向再改代码，验收只认 release 实测。

一、epoch 阈值独立立项（替代改全局默认值）：全局默认 100 是读路径
的陈旧度旋钮，改它影响所有读计划质量，不动。改为形状感知：纯写
形状（Insert/Update/Delete/Merge/Set/Remove，Pipe 子句须全为纯写，
集合运算不算纯写）的统计门使用写专用下限 10000 与配置值取大；
读形状保持配置值。理由：写执行器是固定形态、不消费新鲜统计；
写后紧跟的读仍按原阈值对同一 stamp 判新鲜，读侧陈旧度不变。
条件 MERGE 分支同理用写下限。验收：200 次单行 MERGE 收集轮数
由 5 降至 1（首触），其后点查在同一进程内越过读阈值时仍重收一次。

二、F3 脚本侧验证：同子集脚本去掉中途显式 CHECKPOINT，只留 close
检查点，比较语句总时与重开计数（WAL 加 close 的 durability 不变）。
若语句总时降幅接近中途检查点耗时之和，脚本侧删除中途检查点为
最终口径；F1 增量路径保留给必须留锚点的脚本。无代码变更。

三、M6 预热改判：核实统计不落盘，跨进程 ANALYZE 预热无效，
同进程 ANALYZE 已有，不加 bench 开关（假开关比没开关更坏）。
验收改为：新库进程首触窄读的 statistics 段实测（作用域化后应为
被引用表量级），记录后关闭；宽读首触仍付全量，维持引用列线性。

四、M3 frontier 补测：用大 FROM 种子集的 GO 两步计数触发
frontier 度数批路径，读阶段计时（sort 占比）。占比达一成才做
排序替换；仍为零或不达门槛则以数据关闭替换议题。MATCH 两跳
计数不走该路径，不作为据。

门：linkrs-query lib、linkrs-api embedded lib、
integration_stats_collector、linkrs-storage lib（涉 bench 时加
release 构建）；探针在 devs 子集与 floor 库，不跑全量。

## 第二轮实施记录（2026-12-16）

一、epoch 形状感知完成：纯写形状用写下限 10000 与配置值取大，
读形状不变；条件 MERGE 分支同用写下限；纯写判定单测覆盖
Pipe 全写、Pipe 含读子句、集合运算三态。探针（200 次单行 MERGE
加紧随点查，同进程）：收集共 2 轮（MERGE 首触 1 轮、点查越读阈值
重收 1 轮），200 次 MERGE 期间零重收，此前为 5 轮。

二、F3 验证完成：同子集同行数（3581725 行）对照，语句总时
168.1s（含中途检查点 72.0s）对 100.1s（无中途检查点），COPY 本体
两库一致（约 95s 对约 100s，机器噪声内），差额恰为两个中途检查点
耗时；无中途检查点库重开计数（Person 9892、Comment 2052169）与
含检查点库一致，close 基线完整。脚本口径定版：导入脚本默认去掉
中途显式 CHECKPOINT，靠 WAL 加 close 检查点；F1 增量路径保留给
脚本确需中途锚点时。

三、M6 改判执行：统计不落盘已核实，跨进程预热无效，不加开关。
验收数据：F3 库新进程首触窄读（Person 点查）statistics 段
约 1.09s（作用域化后量级），结果正确；宽读首触维持引用列线性。

四、M3 第 2 步执行：floor 库两跳 MATCH 计数经 EXPLAIN ANALYZE
确认走 frontier 度数批（sort 约 4.0ms，占 frontier 约 27%），
达替换门槛。`(u32, usize)` 比较排序换两遍 16 位基数排序无效
（约 3.8ms，内存序遍历主导）；载荷缩至 `(u32, u32)` 后 sort 段
约 3.1ms（降约两成），端到端中位约 17.1ms 降至约 16.4ms，
结果 8487412 不变，排序等价单测覆盖阈值两侧。保留精简载荷基数
排序；进一步算法替换（端点单数组加逐种子查找）预期收益上限为
该段差额，不做。

回归门全过：linkrs-storage lib 1469、linkrs-query lib 2401、
linkrs-api embedded lib 74、integration_stats_collector 3。
