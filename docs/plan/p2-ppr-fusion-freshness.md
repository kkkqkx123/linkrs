# P2 实现方案：PPR 内核、三路融合与读取时 freshness

依据：`docs/analysis/linkrs-能力分析与调参设计方案.md` 第 6 节（P2 复审结论与修正设计）。
本文把该节落成可执行的阶段划分、接口契约、校验规则与验收门。代码侧注释与本方案分离：
代码注释只描述行为，不引用本文编号。

## 1. 范围与现状核对

P0/P1 已具备：PageRank 参数化与边属性权重、字段级 BoostQuery、`fuse_multi`、原因链
`SearchHit::reasons`、HTTP/gRPC/`CALL hybrid.search` 混合入口。P2 只处理三件事：

1. PPR 内核及标量图函数 `ppr(options)`；
2. 图分支作为第三路进入 `HybridFusionRequest` 的融合管线；
3. 读取时 freshness 衰减（含 JIT stale 提示）。

现状核对结果：三块核心实现已存在于代码树（`crates/linkrs-query/src/ppr.rs`、
`crates/linkrs-query/src/fusion.rs`、`crates/linkrs-config/src/recall.rs` 及
HTTP / `CALL hybrid.search` / 嵌入式 `Session` 接线）。本轮按阶段逐项核对契约与边界，
补齐以下缺口后交付：

- `fuse_hybrid_branches` 在图分支种子推导前未按 `per_branch_limit` 截断召回列表，
  直接传入超深列表会让超出契约深度的命中参与种子权重；
- `current_days` 与 `value_to_days` 的纪元不一致（Unix 纪元对文明历纪元），
  导致所有日期年龄被钳制为 0、衰减与 stale 提示实际失效；
- `[recall.freshness].classification` 的键只校验非空，未约束 `tag.field` 形态；
- 缺少三路 `Weighted` 权重顺序、freshness 过量取数、分页预算、确定性的专项单测；
- 缺少 P2 性能基准用例与说明文档；
- `config.toml` 未给出 `[recall.freshness]` 默认样例。

## 2. 阶段一：PPR 内核与 `ppr(options)`

### 2.1 参数结构 `PprParams`

字段与默认值：

| 字段 | 默认 | 约束 / 语义 |
| :--- | :--- | :--- |
| `restart` | `0.15` | `(0, 1)`，重启概率；迭代中质量回到种子分布 |
| `max_iterations` | `50` | `1..=10000`，功率迭代上限 |
| `tolerance` | `1e-6` | 正有限数，L1 变化小于该值提前收敛 |
| `max_hops` | `3` | `1..=32`，BFS 物化子图的最大跳数 |
| `reverse_factor` | `1.0` | `[0, 1]`，逆边权重系数；`0` 禁止反向游走 |
| `edge_types` | `None` | 非空字符串集合；限定时只扩散指定边类型 |
| `edge_type_weights` | 空 | 键非空、值正有限；未列出类型权重 `1.0` |
| `weight_attribute` | `None` | 非空属性名；读取边属性作为基础权重，缺省 `1.0`，非正/非有限移除该边 |
| `min_score` | `0.0` | 非负有限数，过滤低分输出 |
| `limit` | `100` | `> 0`，输出条数上限 |
| `seed_limit` | `20` | `> 0`，融合推导种子的数量上限 |
| `max_vertices` | `100000` | `> 0`，物化子图顶点预算 |
| `include_seeds` | `true` | 融合分支设为 `false`，避免种子证据重复计数 |

单一语义：`restart`（接受 `alpha` 作为别名）是重启概率。迭代公式
`r = restart * v + (1 - restart) * P^T r`，其中 `v` 是归一化种子分布；悬挂点质量经 `v`
回收，总质量守恒为 1。未设置 `hop_decay`：路径长度的几何衰减由重启概率天然给出，hop 仅作
BFS 报告字段。

### 2.2 执行模型 `run_ppr`

- 输入：`seeds: &[(VertexId, f64)]`、`params: &PprParams`、`incident_edges` 闭包
  （返回任意方向与给定顶点相接的边，方向由内核按 `edge.src/dst` 判定）；
- 重复种子按顶点合并权重，种子分布归一化；种子个数超过 `max_vertices` 直接报错；
- BFS 物化有界子图：从种子按顶点显示形式排序出队，`hop_of` / `parent_of` 记录首次发现
  距离与前驱边类型；邻居与边类型排序保证确定性；
- 每条有向转移权重 = `edge_type_weight * attribute_weight * direction_factor`，其中正向
  `1.0`、逆向 `reverse_factor`；权重在每点出边权重和内归一，不单独缩放分数；
- 功率迭代内存执行，物化后不再读存储；输出按 `score` 降序、顶点 id 升序打破平局，
  截断 `limit`；
- 输出行 `PprHit { vertex, score, hop, path, via }`：`path.len() == hop + 1`，
  `via.len() == hop`，`path` 为首次发现前驱链（最短 BFS 距离链）。

### 2.3 标量函数 `ppr(options)`

- 与 `pagerank()` 同族注册为标量函数，参数为一个 Map，返回 `List<Map>`，每项含
  `vertex`（字符串显示形式）、`score`（Double）、`hop`（BigInt）、`path`（List<String>）、
  `via`（List<String>）；
- `seeds` 必填，元素支持四种形态：顶点对象、vertex id（整数/字符串）、
  `[id, weight]` 列表、`{id, weight}` 映射；缺省权重 `1.0`；
- 选项别名：`restart|alpha|restart_probability`、`maxIter|max_iter|iters`、
  `tolerance|tol`、`max_hops|hops`、`reverse_factor`、`edge_types`、`edge_type_weights`、
  `weight|weight_attribute`、`min_score`、`limit`、`max_vertices`；未知键报错；
- 执行走 `GraphStorageRef`，`get_node_edges(..., Both, &[])` 提供原始边；无存储上下文时
  报“requires graph storage access”；
- 注册返回类型为 `List<Map<Empty>>`，与运行时返回结构一致。

## 3. 阶段二：三路融合接线

### 3.1 种子推导 `derive_graph_seeds`

- 输入为全文与归一化后的向量命中列表，以及空间 `vid_type`；
- 命中 id 先按空间 vid 类型解析成 `VertexId`：整数空间按 `i64` 解析，文本空间去掉显示
  引号后构造文本 vid；解析失败（如边文档 `src->dst#type#rank`）跳过；
- 权重取排名权重 `1 / (60 + rank)`（rank 从 1 开始），同一顶点在双路出现时求和；
- 按权重降序、顶点 id 升序稳定排序，截断 `seed_limit`；
- 只使用 `per_branch_limit` 范围内的命中推导种子（与融合截断契约一致）。

### 3.2 三路融合 `HybridFusionRequest`

- 契约增加可选字段 `graph: Option<PprParams>` 与 `freshness: Option<FreshnessParams>`，
  校验时递归校验参数；
- `execute` / `execute_multi` 拒绝携带 graph/freshness 的请求，必须走存储支持的
  `fuse_hybrid_branches` / `search_hybrid_with_graph` 或 `execute_with_graph`；
- 图分支命中必须排除种子（`include_seeds = false`）：种子证据已在全文/向量两路计过，
  再次进入第三路会重复奖励“成为种子”；图分支为空时退化为两路融合，不报错；
- `Rrf{k}`：三路列表 `[fulltext, vector, graph]` 直接交由 `rrf_fuse`；
- `Weighted{alpha, normalize}`：保持 `alpha` 的两路语义（向量权重），列表顺序
  `[vector, fulltext, graph]`，权重 `[alpha, (1-alpha)/2, (1-alpha)/2]`；不得直接套用
  通用多路权重（会把 alpha 改写成第一路全文权重）；
- 原因链：全文/向量命中追加 `keyword(score)` / `vector(score)`，图命中在转换时携带
  `graph(score) hop=N via=a->b`，融合时去重合并；
- 图分支输出经 `ppr_hits_to_search_hits` 转换，id 使用顶点显示形式。

### 3.3 统一后处理入口 `fuse_hybrid_branches`

顺序固定：`validate` → 按需过量取数（freshness 开启时 `fused_limit` 临时提升到
`per_branch_limit`）→ 按需种子推导与 PPR → 两路/三路融合 → 按需 freshness 衰减重排 →
截断到请求的 `fused_limit`。嵌入式 Session、HTTP、`CALL hybrid.search` 共用该入口；
`search_hybrid` 拒绝携带 graph/freshness 的请求，`search_hybrid_with_graph` 透传存储源。

## 4. 阶段三：读取时 freshness 与 JIT 提示

### 4.1 分层

- 机制放查询层：`FreshnessParams { half_life_days, floor, stale_days, date_property }`，
  默认 `90 / 0.75 / 60 / "verified_at"`；校验正半衰期、`floor ∈ [0,1]`、属性名非空；
- 策略放配置层：`[recall.freshness]`（`enabled`、`half_life_days`、`decay_floor`、
  `stale_days`、`date_property`、`classification`）。分类键为 `"tag.field"`，
  值 `volatile | timeless`，未列出默认 timeless；仅 `enabled = true` 且分类为
  `volatile` 的 `(tag, field)` 生效；
- HTTP 按服务端策略自动生成请求参数；`CALL hybrid.search` 通过 options 的
  `freshness: true` 显式开启（执行运行时无配置通道，不为 CALL 新增配置字段）；
  gRPC 不扩 proto 字段，沿用 HTTP handler 的服务端策略；C API 签名不变；嵌入式
  `Session::hybrid_search` 由调用方在请求中携带 `freshness`。

### 4.2 衰减与提示

- 公式：`factor(age) = floor + (1 - floor) * 0.5^(age / half_life_days)`，`age` 以天计，
  负值钳制为 0；命中分数乘以 `factor` 后原地按分数稳定重排；
- 日期属性缺失或不可解析（非 Date/DateTime/`YYYY-MM-DD` 前缀字符串）时不衰减、不追加
  提示，不惩罚存量数据；
- 查询时点与属性日期必须使用同一日历纪元：属性侧换算为 `DateValue::to_days` 的文明历
  天数，`current_days` 以 Unix 纪元天数加 1970-01-01 的文明历序数对齐，否则年龄钳制为 0
  会使衰减整体失效；
- `age > stale_days` 时向 `reasons` 追加 `stale: <date_property> is <age> days old`，
  沿既有 reasons 通道输出 JIT 提示；
- 衰减在读取时计算，不写回存储，保持 MVCC 快照语义；
- 过量取数：融合阶段临时把 `fused_limit` 提到 `per_branch_limit`，衰减重排后再截断到
  原始 `fused_limit`，避免先截断后衰减漏掉应被顶上的候选；
- id → 顶点解析同样按空间 `vid_type` 执行，解析失败的边文档或非法 id 跳过。

### 4.3 配置校验

- `[recall.freshness].classification` 的键必须为 `tag.field` 形态（非空、唯一分隔点、
  两侧均非空且无首尾空白），防止拼错键静默失效；
- `Config::load` 的顶层未知 section 检查依赖默认配置序列化结果，新增 `recall` 后保持
  默认合并与 `deny_unknown_fields` 行为不变。

## 5. 阶段四：服务面与配置

- 嵌入式 `Session::hybrid_search`：可选 graph/freshness 需要已选空间，取空间 `vid_type`
  并提供 `get_node_edges` / `get_vertex` 闭包；
- HTTP `POST /v1/search/hybrid`：请求体增加可选 `graph` 对象（restart/alpha、max_hops、
  max_iter、tolerance、reverse_factor、edge_types、edge_type_weights、weight_attribute、
  min_score、limit、seed_limit、max_vertices）；freshness 由 `[recall.freshness]` 策略
  自动装配；
- gRPC `SearchHybrid`：proto 不新增字段，转调 HTTP handler 保证服务端 freshness 仍生效；
- `CALL hybrid.search`：options 支持 `graph` 对象与 `freshness` 布尔及曲线覆盖；YIELD
  列 `id / score / highlights / reasons`；
- 根配置样例 `config.toml` 补充 `[recall.freshness]` 默认值与分类示例（注释形态）。

## 6. 阶段五：测试与性能基准

### 6.1 单元测试

- `linkrs-query`：PPR 排序/路径/质量守恒/反向系数/边类型过滤与权重/属性权重/
  hop 预算/顶点预算与确定性/种子合并与参数拒绝；三路融合空图退化、种子排除、
  `Weighted` 权重顺序、freshness 过量取数与 stale 提示、日期解析、id 形态解析；
- `linkrs-config`：`[recall.freshness]` TOML 解析、分类查询、参数校验、
  `tag.field` 键校验与 `Config::load` 合并；
- 既有 P0/P1 测试保持全绿。

### 6.2 性能基准

新增 `crates/linkrs-query/benches/ppr_fusion_bench.rs`（plain-main，支持 `QUICK=1`）：

- PPR：1/2/3 跳物化加迭代（含确定性邻接），报告命中数与中位耗时；
- 种子推导：20/50 条双路命中；
- 三路融合：RRF 与 Weighted（MinMax），各 50 条；
- freshness：1000 条命中（混合新旧日期）衰减与重排；
- 端到端：种子推导 + PPR + 三路融合 + freshness 过量取数。

说明文档放 `docs/tests/ppr_fusion_bench.md`，给出数据形状、指标口径、运行命令与解读方式。
本轮只交付用例与文档，基准数字由使用方在目标机器复测。

## 7. 文件清单

- `crates/linkrs-query/src/ppr.rs`：PPR 内核与单测；
- `crates/linkrs-query/src/fusion.rs`：融合契约、种子推导、freshness、后处理与单测；
- `crates/linkrs-query/src/executor/expression/functions/builtin/graph{.rs,/storage.rs,/pure.rs}`：
  标量函数注册与实现；
- `crates/linkrs-query/src/executor/streaming/operators/ddl_operator/maintenance_executor/call_hybrid.rs`：
  `CALL hybrid.search` options；
- `crates/linkrs-config/src/recall.rs`、`crates/linkrs-config/src/lib.rs`：服务端策略配置；
- `crates/linkrs-server/src/http/handlers/hybrid.rs`、`crates/linkrs-server/src/grpc/hybrid.rs`：
  HTTP/gRPC 接入；
- `crates/linkrs-api/src/embedded/session/hybrid.rs`：嵌入式 Session；
- `crates/linkrs-query/benches/ppr_fusion_bench.rs` 与 `crates/linkrs-query/Cargo.toml`；
- `config.toml`：`[recall.freshness]` 样例；
- `docs/tests/ppr_fusion_bench.md`。

## 8. 验收门

```bash
cargo test -p linkrs-config --lib recall
cargo test -p linkrs-query --lib 'ppr::'
cargo test -p linkrs-query --lib 'fusion::'
cargo bench -p linkrs-query --bench ppr_fusion_bench QUICK=1
```

- 单测全绿；
- 基准冒烟可运行并输出各分组中位数，不改变默认回归门；
- 相对 `main` 生成的 patch 仅包含上述文件改动。
