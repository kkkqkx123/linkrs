# 数据集基准套件

公开数据集基准（查询文件与外部 runner 日志可比）。方法论、口径与实施顺序见
`docs/release/benchmark/dataset-benchmark.md`（权威文档）；边类型端点约束等
持久化要求见其 §4.4。

## 目录

- `lsqb/` — LSQB projected-fk：`schema/lsqb.cypher` + `queries/q1..q9 + operators/` + `skip.txt`
- `ldbc-sf100/` — LDBC SNB：`schema/ldbc.cypher` + `queries/filter + ldbc_snb_is/` + `skip.txt`（zonemap/加权拼写 skip）
- `click/` — ClickBench：`schema/click.cypher`（INT128 映为 STRING，热路径子集）+ `queries/` + `skip.txt`
- `algo-graph/` — 算法图：`schema/algo.cypher` + `queries/pr,wcc,weighted` + `skip.txt`（k-core/SCC/Louvain skip）
- `adapters/dialect.py` — Ladybug → Linkrs 机械翻译（保留字、加权最短路、函数名）
- `compare.py` — 双边 JSON → markdown 对比表（离线，不上报）
- `runner.py` — 单数据集编排：copy → run → compare

## 用法

```shell
# 1. 导入（表头自动改写到 sidecar，原始 CSV 不动；version.txt 相同则跳过）
cargo run --release --features embedded --bin linkrs-bench -- copy \
  --dataset lsqb-sf0.1 \
  --csv-dir graphdb-ben/data/social-network-sf0.1-projected-fk \
  --script benches/datasets/lsqb/schema/lsqb.cypher \
  --db /tmp/linkrs-bench/lsqb-sf0.1/db

# 2. 跑查询（warmup 1 + run 3，LSQB 口径；run 模式会先 USE <space>；
#    dangling-free 证明默认对 --space 生效，脏库直接失败）
cargo run --release --features embedded --bin linkrs-bench -- run \
  --db /tmp/linkrs-bench/lsqb-sf0.1/db \
  --space lsqb \
  --benchmark-dir benches/datasets/lsqb/queries \
  --warmup 1 --run 3 \
  --out /tmp/linkrs-bench/results/lsqb-sf0.1
```

`--no-snapshots` 关闭当次运行的快照创建（复测口径保持库体积稳定）；
`--no-dangling-proof` 跳过证明，用于显式度量回退路径。

```shell
# 一键编排（仍调 linkrs-bench 二进制）+ 离线对比
python benches/datasets/runner.py --dataset lsqb-sf0.1 \
  --csv-dir graphdb-ben/data/social-network-sf0.1-projected-fk \
  --script benches/datasets/lsqb/schema/lsqb.cypher \
  --db /tmp/linkrs-bench/lsqb-sf0.1/db --space lsqb \
  --benchmark-dir benches/datasets/lsqb/queries --out /tmp/linkrs-bench/results/lsqb-sf0.1
python benches/datasets/compare.py --linkrs-dir /tmp/linkrs-bench/results/lsqb-sf0.1 \
  --other /tmp/lbug.json --skip-file benches/datasets/lsqb/skip.txt \
  --dataset lsqb-sf0.1 --out docs/archive/perf/parity/lsqb-sf0.1.md
```

快速门：`scripts/ci/parity-quick.sh` 只跑 LSQB-sf0.1 全量 + LDBC filter 冒烟；
全量 sf100/Click/算法图保持手动独占机器运行。

## 查询文件格式

```
----name
lsqb/q1
----query
MATCH (n:Person) RETURN count(n)
----expected
1700
```

`----expected` 缺省时只记录可执行与行数；存在时逐行比对，不一致记 `mismatch`。

runner 递归扫描 `--benchmark-dir` 下的子目录，因此查询可按数据集与算子组归档。
查询文件还支持 `----prerun`（分号分隔的会话语句）和 `----compare`，后者取
`exact`、`float`（浮点相对误差 1e-3）或 `unordered`（先排序再逐行比对）。
上游的 `-NAME` / `-QUERY` / `-PRERUN` 标记与 `---- <行数>` 期望块
也可直接解析。`--skip-file` 每行只取第一个 token 作为名称，后续内容可写原因与
解禁条件。
