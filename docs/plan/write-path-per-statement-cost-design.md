# 写路径逐语句固定开销设计

## 背景与证据

e2eef988 轮 dense（100 边/行、单条插入 10 万边）25.5Kelem/s，上轮 28.7（-11%），
三轮复测一致，排除环境。perf profile 定位：单成员预检组的全量邻居扫描 +
HashSet 建集占约 5.5%（已修：单成员组恢复点查，dense 回到 28.42K，上轮 1% 内）。
剩余逐语句成本：`used_memory_size` 全量 walk（backpressure 检查 + maintenance
检查合计约 6%）、timestamp 分配 + 提交约 1.8%、admission 检查约 1.5%。
单条 fsync 主导的写入下这些全部不可见（single 写 1.96ms 持平），只在批量单条流
（dense bench、逐行 COPY 类路径）中显现。

## 现状分析

每一项单独看都小，加总约 9%。共同特点是“按语句重复计算本可按批复用的量”：
内存用量在一次提交窗口内本可算一次；admission 是速率型判断，不需要逐语句精度；
timestamp 已有组提交共享首时间戳的纪律，单条自动提交是否可搭同类便车尚未论证。
三者都贴着正确性红线：WAL 同步不可削弱，快照隔离要求全局有序时间戳，
maintenance 检查不可漏（否则堆积无界）。任何改动先证不碰红线，再谈开销。

## 设计方向（相互独立，逐项用 dense 子集做 criterion A/B 验证）

* 内存用量按窗口缓存：backpressure 与 maintenance 共用一次读数，
  只在结构性变化（分配/释放超过阈值）时重算，不再逐语句全量 walk。
* admission 检查降频：按语句数或字节阈值触发，而非逐条。阈值走配置，
  默认先保守（降频倍数小），凭实测放大。
* timestamp 共享论证：先只做论证，不动手。把单条自动提交的时间戳获取/
  提交路径与组提交的共享纪律对照，写出“何种共享不破坏全局序与可见性”的
  结论；只有结论成立才进入实现。结论不成立则此项关闭。
* 度量先行：每项落地前先在 dense 子集上 A/B，动不到 2% 的项不上（避免为小钱
  动红线旁的代码）。

## 改动边界

只动“算几次、多久算一次”，不动“算什么”。WAL 同步点、时间戳定序、
maintenance 触发条件、组提交原子性一字不改。dense 子集（`edge_insert_density`）
与 checkpoint/crash 相关套件是回归哨兵。

## 验证与验收

* dense 子集回到 28.7K 基线 3% 内（含已落地的预检修复），sparse 不变。
* single 持久单边写维持 1.9~2.0ms（fsync 主导口径不变）。
* linkrs-storage 全量 lib 测试绿；profile 复查逐语句热点无新增大项。

## 写路径结论（已翻转：默认 `interval 8` + 巨型必查 + 安全套件全绿）

详见 `docs/archive/perf/gate-calibration-bench.md` §3（A/B）与 §5（翻转验证）。
10 万单边语句 `(8,0) +92%`、`(16,0) +106%`，窗口 `+1~5%` 不可靠不叠加。
翻转：默认 `write_admission_check_interval 1→8`，巨型语句阈值
`write_admission_large_statement_entities = 10_000` 必查
（`(8-1)×10000` 实体上限远小于默认预算）；`memory_window` 保持 `0`。
翻转验证：标准 bench `dense +75%`、`sparse +127%`、`single` 顶点提升边持平；
`e2e bulk_memory 3/3`（含紧预算）、`social_network 27/27`、
`storage lib 1446` 全绿。`timestamp` 共享仍只论证不实现。

## 风险

timestamp 共享一旦论证有误即破坏快照隔离，且故障是偶发可见性错误，
极难复现。所以该项只允许“论证→评审→实现”的顺序，不允许先实现后补论证。
admission 降频的上限由 OOM 实测定，不拍脑袋。
