# 存储占用实测归档：example 用法与分阶段文件大小

归档一次确定性实测的用法与数字，供后续改动对照。分析结论见 `docs/plan/storage-footprint-design.md`，任务清单见 `docs/plan/storage-footprint-tasks.md`。只记录条件与数字，不记录演进过程。

## 用法

example 位置：`crates/linkrs-storage/examples/storage_footprint.rs`。

```bash
cargo build --example storage_footprint -p linkrs-storage
rm -rf /tmp/linkrs-footprint
LINKRS_FP_DIR=/tmp/linkrs-footprint ./target/debug/examples/storage_footprint
```

环境变量：`LINKRS_FP_DIR`（输出目录，不存在则新建，存在则先清空）、`LINKRS_V`（顶点数，默认 1000）、`LINKRS_EPV`（每顶点边数，默认 20）。

example 固定为确定性配置：关闭异步检查点、插入段使用批量会话（只抑制阈值与时间触发，显式落盘与检查点不受影响）。跑五个阶段并逐阶段打印文件数、逻辑总字节、分目录统计、前十五大文件：空库打开未落盘、建表落盘、无变化重复落盘（比对元数据 mtime 是否被重写）、写入后落盘、显式检查点后。

## 实测环境

- 机器：devs，32 核，`/tmp` 所在卷约 1.8T（实测时已用约一半）
- 工具链：rustc 1.100.1，debug profile
- 口径：`V=1000`、`EPV=20`（两万边，边无属性），同步落盘（每次写入附带文件同步），压缩为默认 zstd
- 远端日志：`/data/kkkqkx/linkrs/probe-footprint-v2.log`

## 分阶段总量

| 阶段 | 文件数 | 逻辑字节 | 说明 |
|---|---|---|---|
| 空库打开未落盘 | 2 | 4,194,344 | 日志段稀疏预分配 4MiB + 快照元信息 40B |
| 建表落盘后 | 19 | 4,197,615 | 数据区 14 文件仅 1,766B |
| 写入后落盘 | 21 | 4,384,550 | 数据区 16 文件 188,701B，折约每边 9B |
| 一次检查点后 | 62 | 4,768,647 | 新增检查点与快照各一份完整拷贝，各约 192KB |

磁盘实际占用（`du`，含稀疏文件空洞扣除）：约 3.2MB；逻辑累计（`du -sb`）：约 4.9MB。差额主要来自稀疏预分配的日志段。

## 建表落盘后的文件明细（数据区，逻辑字节）

| 文件 | 字节 | 说明 |
|---|---|---|
| `schema/schema.json` | 1442 | 全库最大单文件，空表阶段 |
| `data/vertices/label_1/commit_manifest.json` | 266 | 分片提交清单 |
| `data/vertices/label_1/shard_0/meta.bin` | 230 | 顶点表元数据容器 |
| `data/edges/1_1_1/meta.bin` | 229 | 边表元数据容器 |
| `data/vertices/label_1/table_manifest.json` | 204 | 表清单 |
| `data/edges/1_1_1/in_g0.bin` | 122 | 入向空分组 |
| `data/edges/1_1_1/out_g0.bin` | 122 | 出向空分组 |
| `data/edges/1_1_1/segment_stats.bin` | 121 | 空段统计快照 |
| `data/vertices/label_1/shard_0/columns.bin` | 120 | 空列存 |
| `data/edges/1_1_1/form_profile.bin` | 115 | 形态画像快照 |
| `data/vertices/label_1/shard_0/id_indexer.bin` | 79 | 空主键索引 |
| `data/vertices/label_1/shard_0/timestamps.bin` | 79 | 空时间戳 |
| `index_meta/index_meta.json` | 61 | 空索引元数据 |
| `data/users.json` | 48 | 用户区占位 |

结论：空表阶段单个表约四到五个小文件，每个逻辑数十到数百字节；块取整后磁盘占用为逻辑数倍。

## 写入两万边后的文件明细（前十五，逻辑字节）

| 文件 | 字节 | 说明 |
|---|---|---|
| `data/edges/1_1_1/props_g0.bin` | 65978 | 空属性分片（以偏移为主，压缩后） |
| `data/edges/1_1_1/ts_g0.bin` | 46479 | 边时间戳分片（压缩后，约每边 2.3B） |
| `data/edges/1_1_1/in_g0.bin` | 36719 | 入向拓扑（约每边 1.8B） |
| `data/edges/1_1_1/out_g0.bin` | 33530 | 出向拓扑（约每边 1.7B） |
| `data/vertices/label_1/shard_0/id_indexer.bin` | 2150 | 千顶点主键索引 |
| `data/vertices/label_1/shard_0/columns.bin` | 1505 | 单整数列 |
| `data/vertices/label_1/shard_0/timestamps.bin` | 1086 | 顶点时间戳 |

检查点后上述边表四个大文件在 `data/`、`checkpoint/checkpoint_1/data/`、`snapshots/snapshot_0000000001/data/` 各出现一次（未修改表走硬链接复用，本轮首个检查点为全量拷贝）。

## 无变化重复落盘

连续两次落盘之间无写入时，第二次不重写元数据文件（以 mtime 不变确认）。增量页目录在建表、写入、检查点三阶段均零出现。

## 复用建议

- 换规模只改 `LINKRS_V` 与 `LINKRS_EPV`；换目录改 `LINKRS_FP_DIR`（注意每次运行清空该目录）。
- 对比慢盘或不同文件系统时，同时记录 `du -sb`（逻辑）与 `du -sh`（磁盘），稀疏日志段会让两者差一个数量级内的固定差。
- debug 下逐条写入受每次同步限速（本轮两万边约十余分钟）；只要总数级结论，不要 wall time 对比。如需计时，改 release 再跑。
- 不要在默认异步检查点配置下跑导入量级写入：实测中后台检查点曾连续触发上百次并产生同等数量的临时目录，另有表级日志目录竞态待另案处理；测占用一律用 example 内置的确定性配置。
