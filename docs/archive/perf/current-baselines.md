# 当前实际性能基线（59af4be0 + 盈利账本/证书/写路径开关）

本文给出改动落地后、服务器轻负载窗口复测确认的实际数字，供后续
A/B 与回归对照。旧轮次数据不动（见同目录 2c9b92f8 系列与
`../benchmark.md` e2eef988 轮）；本文件的数字全部来自 devs 实测，
原始日志在 `/data/kkkqkx/linkrs/verify-*.log`，本地无数字。

## 版本与环境

- 代码：59af4be0 + 盈利账本/闭环证书展示/写路径默认关闭开关
  （行为零变化：原因串只追加、证书只展示、开关默认等于改前）。
- 工具链：devs rustc 1.100.1，release；`RUST_TEST_THREADS=1`，
  `TMPDIR=/data/kkkqkx/linkrs/tmp`，`ulimit -n 65536`，
  `numactl --cpunodebind=1 --membind=1`。
- 负载要求：结论数字取自 load 2~5 窗口；load 16~20 时 Q3/Q4 可漂移
  +20%/+45%（已复现并 wash out，见第 5 节），读数前必须先看 `uptime`。
- criterion 基线曾被高负载轮次污染，后续对照前建议重置基线再跑。

## 正确性门（全绿，默认开关等价性即这些套件）

- storage lib：cadence 3、边写 10、config 13，全过。
- query 分区单测 49（含账本断言）、`count_partition_boundary` 3、
  `untyped_seed_domain` 2（含账本/证书断言），全过。

## 查询基线

traversal（20k 顶点×3 边，criterion/手工中位数，门限 100/2000ms）：

| 查询 | 串行 | 2 worker | 4 worker |
|---|---|---|---|
| 锚定 1 跳 | 7ms | 7ms | 7ms |
| 非锚定 2 跳 | 14~19ms | 12~15ms | 9~10ms |

QUICK（10k 顶点，便宜重试口径）：锚定 4/3/4ms，非锚定 8/6/5ms。

`parallel_scale`（20k 顶点/60k 边，release，单位 µs）：

| 查询 | 串行 | 2w | 4w | 8w | 备注 |
|---|---|---|---|---|---|
| Q1 scan+filter+agg | 10746 | 11044（回退） | 14779 | 16859 | 分区不赚 |
| Q2 scan+groupby | 10370 | 11840 | 13925 | 8647（实际 4 分区，1.20x） | 加速比门 |
| Q3 2-hop | 7011 | 7209 | 7321 | 7693 | 全串行 |
| E1 union | 31687 | 32080（回退） | 25478（1.24x） | 27517 | 加速比门 |
| E2 edge scan | 60759 | 59041 | 36671（1.66x） | 32260（实际 8 分区，1.88x） | 加速比门 |

olap（5k 顶点，安静窗口，criterion 中位数）：

| 查询 | 基线 | 说明 |
|---|---|---|
| Q1 无锚定 2 跳计数 | ~28ms（证书接门后；口径见下注） | 分区并行展开，NUMA 敏感 |
| Q2 锚定 2 跳 | ~9.4~10.0ms | 持平 |
| Q3 group aggregate TopN | ~114~117ms | 持平（高负载曾到 140~176ms，已 wash out） |
| Q4 过滤边扫描 | ~44ms | 持平（高负载曾到 50~65ms，已 wash out） |
| Q5 过滤顶点扫描 | ~3.4~3.6ms | 持平 |

注：Q1 基线只认 `numactl --cpunodebind=1 --membind=1` 绑定口径（28.1ms，2026-12-09 复核）。
同机非绑定跑三次均为 ~39.6~40.0ms，是 NUMA/负载口径差而非回归；无绑定数字不得直接判偏离。

### Q1 非绑定口径记录（2026-12-09，单独条目）

三次非绑定的 `olap_e2e_bench` 全量（devs，负载 0.7~4.4）Q1 均为 ~40ms：

| 轮次 | Q1 | Q2 | Q3 | Q4 | Q5 | 说明 |
|---|---|---|---|---|---|---|
| P2 复测 | 40.19ms | 8.40ms | 19.33ms | 43.35ms | 3.43ms | 代码含 P1+P2 |
| 基线对照（P2 回退） | 39.63ms | — | — | — | — | 只跑 Q1，证伪 P2 回归 |
| P3 复测 | 39.6ms | 8.46ms | 19.45ms | 43.9ms | 3.49ms | 代码含 P1+P2+P3 |
| 低负载复测 | 40.0ms | 8.50ms | 19.58ms | 44.19ms | 3.43ms | 负载 0.8 起跑 |
| 绑定口径复核 | 28.13ms | — | — | — | — | `numactl` 绑定，与 28.84ms 锚点贴合 |

结论：非绑定 ~40ms 与绑定 ~28ms 都是稳定可复现的，差值来自 NUMA 绑定与并行展开的亲和性，
不是代码回归。以后 Q1 只认绑定口径；非绑定跑只看与 40ms 档的偏离。

## 存储基线

QUICK（便宜重试口径；全量 dense 见下）：

| 项 | 基线 | 说明 |
|---|---|---|
| sparse（1k×3） | ~38~42Kelem/s | criterion 判无变化 |
| dense（1k×100） | **28.70Kelem/s**（重试确认值；单次 10 采样曾出 24.59 坏窗口，按协议重跑即回） | 回到 28.7K 基线 |
| single 边写 | ~1.6~2.0ms | `No change`（fsync 主导） |
| single 顶点写 | QUICK ~0.19ms（采样口径产物，只作参考，不进验收门） | `No change` |

## 已验证的机制点（对照用，不再复述推理）

- 锚定 1 跳三档全部回退（串行档“partitioning is disabled”，4 worker 档
  “expanded rows (300) below threshold”）：7ms 是串行计划成本，
  盈利门救不了它。
- 非锚定 2 跳“串行”档实际已是 2 分区（默认配置灰度放行，
  种子门 20000≥256）；4 worker 档 4 分区，advance 占主导
  （work 143ms/wall 39ms）。盈利门必须按形状区分单行成本。
- `closure-cert=[Knows: src={Person} dst={Person} via=survey]` 与原文
  回退串在同一 EXPLAIN 共存；混合标签数据集串行=分区=蛮力值。
- 写路径两开关默认值（1, 0）等于改前行为；翻转只允许服务器 A/B。

## 复跑方法（小数据集优先）

```bash
# 先看负载；高于 ~8 推迟重跑，数字不采信
uptime
# 正确性门（秒级）
cargo test -p linkrs-storage --lib resource_admission
cargo test -p linkrs-query --lib optimizer::partitioning
cargo test -p linkrs-query --test count_partition_boundary --test untyped_seed_domain
# QUICK bench（分钟级）
QUICK=1 numactl --cpunodebind=1 --membind=1 cargo bench -p linkrs-query --bench traversal_perf_bench
QUICK=1 numactl --cpunodebind=1 --membind=1 cargo bench -p linkrs-storage --bench storage_bench -- edge_insert_density
QUICK=1 numactl --cpunodebind=1 --membind=1 cargo bench -p linkrs-storage --bench storage_bench -- single
# olap 全量（Q3/Q4 只认安静窗口）
numactl --cpunodebind=1 --membind=1 cargo bench -p linkrs-query --bench olap_e2e_bench
```

单次 QUICK dense 偏离超 5% 时必须立即原地重跑一次再下结论
（本轮 24.59→28.70 即按此协议洗清）。

## 1f45e656 验证状态（实现输入已齐）

本轮（账本/证书/写开关）验证全绿，决策数据见
`docs/archive/perf/1f45e656-decision-data.md`：
`traversal QUICK 4ms/10-6-4ms`、`dense 28.89K`、`olap Q1 608ms/Q2 9.45ms/Q3 114.84ms` 守住（接门前）；
`Q4/Q5` 与 `parallel_scale 8w` 偏软判为负载污染，需安静窗口重测。
盈利门校准（`C1` 在 `Q1 4w` 证伪）、证书三串与失效成本（写入后重收 `136ms`）、
写路径 `A/B`（准入 `+42%`、`debug` 口径）均已落盘，下一轮可直接进入代码实现。

## 证书接门后基线（执行侧单标签证明已落地，`certgate-*.log`）

* `olap`：`Q1 28.06ms`（接门前 `608.24ms`，`21.7x`）、`Q2 8.51ms`、
  `Q3 19.42ms`（单步列式同步接通）、`Q4 44.80ms`、`Q5 3.45ms`。
* `traversal QUICK`：锚定 `4/3/3ms`，非锚定 `12/6/5ms`，全 `PASS`。
* 正确性门：`query --lib 2371`、`untyped 4`、`count_boundary 3` 全绿；
  存储侧未动，沿用本轮绿色结论。

## 门控校准 bench 基线（`gate-calibration-bench.md`，三套新 bench）

* 盈利校准（20k 图，48 格 + `C3` 16 格 + 安静复测 64 格）：`Q1/Q2` 在
  `C0/C1/C2` 下误放行；`C3 = base C1 + scan 16k` 使 `Q1/Q2` 三轮零误放行，
  `E1` 放行 `1.04~1.08x` 正确。`E2` 安静复测 11 格误放行遍及全配置
  （含 `C0`），同运行内同计划分歧（`C1-8w 1.10x` vs `C3-8w 0.77x`）判环境方差；
  Edge 形保持 base 放行，`parallel_scale E2 8w ≥1.5x` 验收挂起待 `load<1` 窗口。
* 小图（1k 图）：`C0` 放行 `0.12~0.85x` 全亏，`C1` 全拒正确；
  默认阈值下小图走行数门，不建独立旁路模块。
* 写路径 A/B（release，10 万语句）：`(8,0) +92%`、`(16,0) +106%`、
  窗口 `+1~5%` 不稳不叠加；已翻转（默认 `8` + 巨型必查），
  `bulk_memory 3/3`、`social 27/27` 全绿。
