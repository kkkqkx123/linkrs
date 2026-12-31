# devs 数据集与数据库副本位置

盘点日期：2026-12-31（devs 机器，路径均为绝对路径）。

## 存放规则：只放 `/data/kkkqkx`，禁用共享 tmpfs

数据集、数据库副本、基准查询目录一律放在 `/data/kkkqkx` 下：
源数据在 `/data/kkkqkx/graphdb-ben/data/`，库副本与基准工作目录在
`/data/kkkqkx/linkrs/work/`。**禁止**把库或数据副本放到 `/dev/shm`
等共享 tmpfs：它是 16G 多租户 tmpfs，2026-12-31 曾被写满（100%），
导致拷贝中断、开库收尾失败与结果不可信。tmpfs 仅可放编译期临时小
文件（`TempDir` 默认的短命夹具），且不得跨轮次依赖。

## 警告：开库会改变原库

`linkrs-bench run` 打开数据库时若有尾巴或需要收尾，会写入收尾检查点，
原库的检查点序列与体积随之改变。任何量测都应先把库复制到新鲜路径再
跑，逐轮副本建在 `/data/kkkqkx/linkrs/work/` 下，跑完删除（历史在
tmpfs 上逐轮复制的做法已废止，见上方存放规则）。

## 仓库内数据集（本地，`benches/datasets/`）

| 路径 | 内容 |
|---|---|
| `lsqb/schema/lsqb.cypher` | LSQB projected-fk 投影脚本（标签仅 `id`、Comment_ 更名、边类型必须声明 FROM/TO） |
| `lsqb/queries/q1.benchmark` … `q9` | LSQB 九问 |
| `lsqb/queries/operators/*.benchmark` | 算子 13 问（含 `group_by_count`） |
| `lsqb/skip.txt` | 方言互斥跳过清单（Linkrs-only 语法条目） |
| `ldbc-sf100/` | LDBC sf100 的 schema/queries/skip（无数据，数据在 devs） |

仓库内没有 LSQB 的 CSV 源数据；建库走 `linkrs-bench copy`，CSV 目录见
下表 social-network-sf0.1-projected-fk，脚本即上面的 `lsqb.cypher`。
方法学见 `docs/release/benchmark/dataset-benchmark.md`。

## devs 上的源数据（`/data/kkkqkx/graphdb-ben/data/`）

| 路径 | 体积 | 说明 |
|---|---|---|
| `social-network-sf0.1-projected-fk` | 52M | LDBC SNB sf0.1 投影后 CSV（Person/Comment/Post 等），LSQB 建库的 CSV 源 |
| `social_network-sf1-CsvComposite-StringDateFormatter` | 1.1G | sf1 CSV 变体（复合键/字符串日期格式化器） |
| `ldbc-sf1-fixed` | 23M | LDBC sf1 修正版数据 |
| `ldbc-sf1-staging` | 1.1G | LDBC sf1 暂存数据 |
| `ldbc-sf1-merged` | 128K | LDBC sf1 合并残片 |
| `soc-livejournal` | 3.9G | LiveJournal 数据集 |
| `click-chunks` | 21G | 点击流分块数据 |
| `hits.csv` | 76G | hits 原始大文件（勿整读） |

## LSQB sf0.1 数据库副本

| 路径 | 体积 | 世代与状态 |
|---|---|---|
| `/data/kkkqkx/linkrs/work/lsqb-retest3-db/db` | 约 1.1G | 2026-12-31 从 gb2 完整复制到 /data 的副本（gb2 清理 tmpfs 前抢救），已被现行 binary 开库收尾，含其写入的检查点；复测专用，结论引用前先确认其世代 |
| `/data/kkkqkx/linkrs/work/r1-lsqb-db/db` | 277M | 2026-12-17 较早世代副本（同级 `r1-lsqb-db_vector`、`copy_log_r1lsqb.json`） |

原 `/dev/shm/lsqb-gb2/db`（756M）与 `/dev/shm/lsqb-gb0/db`（304M）是
2026-12-30 的 tmpfs 工作副本，2026-12-31 按存放规则清理（tmpfs 已
写满）；清理前 gb2 已完整复制到上方 `/data` 路径，gb0 未抢救（世代
较旧、与 gb2 同源）。同日清理的还有 `/dev/shm/lsqb-benchdir`（查询
目录，已在 `/data/kkkqkx/linkrs/work/lsqb-benchdir` 重建，含
q1..q9 与 `group_by_count`）。

已删除（不要再按此路径寻找）：`/dev/shm/lsqb-a/db` 与
`/data/kkkqkx/linkrs/work/attribution-db-data/db` 是 12-30 归因轮次的
逐轮副本（tmpfs 与 /data 各一份），轮次结束已清理；12-30 存档日志
（`/data/kkkqkx/linkrs/attribution-out/`）中 `db_size_bytes=476703392`
即该轮副本的量测口径。

`/data/kkkqkx/linkrs/work/` 下其余 `lsqb-*`、`t1234-lsqb-*` 条目是历次
运行的输出目录与日志（`.benchmark` 结果、explain 输出等），不是数据库；
该目录下的库副本是 `r1-lsqb-db` 与 `lsqb-retest3-db`。

长任务（构建、拷贝、基准运行）在 devs 上一律用 `setsid` 脱离 ssh
会话启动并把输出重定向到日志文件，禁止直接在 ssh 命令里前台长跑：
ssh 中断会杀死前台任务。启动后轮询日志文件确认进度与结束。

`/dev/shm` 根下还有大量 `fixture-*` 目录，是各会话的临时测试夹具，
随时可能被清理，不可依赖。归因轮次的原始日志（可复核十二月各轮数字）
统一存放在 `/data/kkkqkx/linkrs/attribution-out/`。

## 重新生成 LSQB 库

用 devs 上已构建的 `linkrs-bench copy`（root 包 binary，需
`--features embedded`）以 `social-network-sf0.1-projected-fk` CSV 与
仓库 `lsqb.cypher` 建库到目标目录，细节（COPY 头改写、边类型 FROM/TO
要求）见脚本头注释与 `docs/release/benchmark/dataset-benchmark.md`。
建库后先做一次开库收尾检查点再复制分发，使副本处于已转码稳态。
