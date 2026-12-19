# Linkrs（tantivy + 自研图引擎）能力分析与精细调参设计方案

> 仓库：https://github.com/kkkqkx123/linkrs （已克隆至 `/workspace/linkrs`，Apache-2.0）
> 分析基准：2026-12-18 浅克隆快照；所有结论均经源码逐行核实，标注了具体文件与行为。
> 参照系：DreamWiki（AI Agent 个人记忆中枢）的五阶段召回管线——本文"这些功能"指
> 混合检索、RRF/加权融合、PPR 多跳联想、谓词加权有向图、时间衰减、JIT 提示、双语分词、
> 字段级权重这套组合拳。

---

## 1. 项目概览

Linkrs 是一个 **Rust 实现的轻量级单节点图数据库**（Pre-v1.0，活跃开发），数据模型受 NebulaGraph
启发（空间/标签/边类型/属性），核心架构：

```
linkrs-metrics → core → config → fulltext → sync → transaction → storage → query → api → server
crates/tantivy（自维护 fork，发布名 kkkqkx-tantivy）   crates/simvec（SIMD 向量距离内核，独立 workspace）
crates/vector-client（本地 simvec + 远端 Qdrant 双后端） crates/llm-suite（embedding/rerank 等 LLM 周边套件）
```

- **图引擎**：自研 CSR 存储引擎（可变/不可变多种变体，MVCC，压缩），Cypher 兼容查询
  （MATCH/RETURN/CREATE，流式执行器 + 代价优化器）；
- **全文引擎**：vendored tantivy fork——fork 的唯一修改就是**暴露可配置 BM25 参数**
  （`crates/tantivy/PATCHES.md` 注释于根 Cargo.toml:34-50），加 jieba 中文分词；另支持 Elasticsearch 远端后端；
- **向量引擎**：本地 simvec（SIMD 距离内核）或远端 Qdrant，HNSW/IVF/量化参数齐全；
- **API 面**：HTTP(axum)、gRPC(tonic, 77+ RPC)、嵌入式 Rust 库、SQLite 风格 C API；
- **图→索引同步**：事务性 outbox（`linkrs-sync/src/sqlite_outbox`）+ `fulltext_sync.rs`/`fulltext_rebuild.rs`。

---

## 2. 能力矩阵：对照 DreamWiki 功能清单

| 功能 | Linkrs 现状 | 核实证据 |
| :--- | :---: | :--- |
| BM25 全文检索 | ✅ | `linkrs-fulltext/src/tantivy_index.rs`，基于 tantivy fork |
| **BM25 参数可调（k1/b）** | ✅ | fork 核心改动；`linkrs-config/src/fulltext.rs:140` `Bm25Params{k1,b}` 全局级，带校验（k1≥0、b∈[0,1]） |
| 中文分词（jieba） | ✅ | `jieba_tokenizer.rs`；`tokenizer = "jieba"` 配置项 |
| **字段级权重**（如 title 4.0 / body 1.0） | ❌ | fulltext 全 crate 无任何 boost/字段加权概念；BM25 只有无差别的全局 k1/b |
| 多字段联合查询 | ⚠️ | 融合契约要求指定 `(tag, field)` 单字段分支；无 multi-field 加权查询入口 |
| 向量检索 | ✅ | 本地 simvec SIMD 内核 + Qdrant 远端；余弦/欧氏/点积 |
| 向量索引参数调优 | ✅ 很细 | `linkrs-config/src/vector.rs`：HNSW{m, ef_construct, ef_search, on_disk...}、IVF{lists, nprobe...}、量化、本地存储 WAL/compaction |
| **混合检索融合** | ✅（仅两路） | `linkrs-core/src/fusion.rs`：`rrf_fuse`(k 参数化) + `weighted_fuse`(min-max 归一化线性加权) |
| 融合入口 API | ⚠️ 部分暴露 | 嵌入式 `Session::hybrid_search` + C API `linkrs_hybrid_search`；**未接入 Cypher 执行器、HTTP/gRPC、proto**（`vector_match.rs:14` 明示未接线） |
| 融合契约校验 | ✅ | `linkrs-query/src/fusion.rs` `HybridFusionRequest`：per_branch_limit ≥ fused_limit、strategy 合法性、yield_fields 非空 |
| C API 固定参数 | ⚠️ | `linkrs-api/src/embedded/c_api/fulltext.rs:240` RRF k **硬编码 60** |
| Cypher 多跳遍历 | ✅ | `variable_length_path`（max_depth 参数）、`shortest_path`、`bfs`、`neighbors/degree/out_edges/in_edges` |
| 图算法 | ⚠️ 仅全局 PR | `builtin/graph/storage.rs:412`：**damping=0.85、max_iter=100、tol=1e-6 全部硬编码**，无边权、无种子 |
| **PPR（个性化 PageRank）** | ❌ | 无种子集/个性化向量/边权输入——多跳联想的核心缺口 |
| 谓词/边类型加权 | ❌ | 边类型存在但遍历与算法层完全无类型权重、无正反向不对称系数 |
| **时间衰减 / freshness** | ❌ | 检索层无任何 decay；仓库中 "freshness" 均指统计/水印新鲜度，与记忆衰减无关 |
| JIT 提示（按卡片状态附加告警） | ❌ | 无对应概念 |
| 检索结果带可解释原因链 | ❌ | 融合结果只合并 payload，不产出 "keyword(0.8)/semantic/ppr-2hop(...)" 类原因 |
| 图→全文索引事务同步 | ✅ | outbox + `fulltext_sync`（读写经 `GraphStorageRef`）；`rebuild_fulltext_index` 有 tunables |
| rerank 重排 | ⚠️ 有组件未打通 | `llm-suite-rerank` + `RerankFusionStrategy::linear_weighted` 配置存在，但与 hybrid fusion 链路无集成 |
| 增量索引缓存（按内容指纹跳过重算） | ⚠️ | 有 outbox 增量同步与 rebuild tunables，但无 per-doc sha256 指纹级跳过 |
| 检索质量回归评测 | ❌ | Criterion benches 覆盖**性能**，无检索**质量**（Recall/nDCG）回归 |

**结论**：Linkrs 在「BM25 + 向量 + 两路融合」这一层已具备工业级雏形（且 BM25 参数、向量索引参数
的可调面比 DreamWiki 更细）；但在「图扩散参与召回」这一层是结构性缺失——没有 PPR、没有边权、
没有衰减，图与检索只通过"顶点属性进索引"间接关联。**多跳联想当前只能靠 Cypher 显式查询，不能隐式参与打分。**

---

## 3. 分层详细分析

### 3.1 全文层（linkrs-fulltext）

- 索引以 `(tag, field)` 为单位（融合契约强制单字段），顶点属性写入经 outbox 异步同步到 tantivy；
- `Bm25Params{k1, b}` 是**索引级全局**配置，fork 在 `IndexSettings::bm25_params` 注入；
- 分词器两种（标准/jieba），**per-field 不可选**；
- 有 `warmup.rs`（索引预热）、`metrics.rs`、`circuit_breaker.rs`（sync 层熔断）。

### 3.2 向量层（vector-client / simvec）

- 双后端工厂：本地 simvec（零外部依赖，SIMD 距离计算）与 Qdrant（grpc/http 客户端）；
- 调参面最完善的一层：HNSW 的 m/ef_construct/ef_search/full_scan_threshold、IVF 的
  lists/nprobe/drift 检查、标量量化、本地存储页参数；
- 向量命中 ID 与全文 doc ID 的空间差异由 `normalize_vector_point_id` 统一（融合前强制归一化）。

### 3.3 融合层（linkrs-core::fusion + linkrs-query::fusion）

- 两种策略：`Rrf{k}`（排名倒数融合，无需分数校准）与 `Weighted{alpha}`（min-max 归一化后线性混合）；
- 契约层（`HybridFusionRequest::validate`）保证 recall 深度 ≥ 返回深度、参数合法；
- **设计上刻意禁止旁路**：注释明确 hybrid 必须走统一入口，防止未归一化 ID 混入——这是好品味；
- 局限：仅两路；无分数校准器插拔点；无第三路图信号。

### 3.4 图层（linkrs-storage CSR + linkrs-query 执行器）

- CSR 读路径成熟（pure/mutable/hybrid 行格式、游标、MVCC）；
- 内置图函数全部走 `GraphStorageRef` 实时扫描：`execute_pagerank_with_storage` 每次调用
  全图 scan_vertices + 逐点拉边，**O(V+E) 重建邻接表后跑硬编码参数的均匀 PageRank**；
- `variable_length_path` 支持 max_depth，但存在性扫描对变长跳有限制（`ordered_existence_scan_rejects_variable_length_hop`）；
- **无任何"把图结构转化为召回分数"的机制**——这是与 DreamWiki 最本质的差距。

---

## 4. 精细调参功能设计方案

设计原则：沿用 Linkrs 现有的三个好习惯——**配置集中校验（config crate）**、
**融合必须过统一契约入口**、**图函数走 GraphStorageRef**；所有新增参数先配置化、
再函数级覆盖、最后插拔 trait 化，避免一次到位的过度设计。

### 4.1 全文层：字段级权重与分词

**目标**：支持 DreamWiki 式 `title=4.0 / tags=2.5 / body=1.0` 差异化打分。

1. **配置模型**（`linkrs-config/src/fulltext.rs`）：
   ```toml
   [fulltext.tantivy.bm25_params]        # 保留现有全局默认
   k1 = 1.2
   b = 0.75

   [fulltext.tantivy.field_weights]      # 新增：tag.field → boost
   "person.name" = 4.0
   "person.bio"  = 1.0
   ```
   `FieldWeights(HashMap<String, f32>)`，校验 boost ∈ (0, 100]。
2. **索引构建**（`tantivy_index.rs`）：为每个 `(tag, field)` 索引记录 boost；查询分支构建时
   用 tantivy 的 `BoostQuery::new(query, weight)` 包裹——**无需改 fork**，纯调用侧实现。
3. **per-field 分词器**：`TokenizerKind` 下沉到字段级（`"person.bio" = "jieba"`），建索引时按字段注册。
4. **per-tag BM25**（可选第二阶段）：`Bm25Params` 从全局提升为 per-tag 覆盖（fork 已暴露
   IndexSettings，天然支持每个 tantivy Index 独立 settings，改动只在 config 解析与工厂装配）。

### 4.2 向量层：分数校准与请求级覆盖

1. **校准带**（新增 `linkrs-config/src/vector.rs::ScoreCalibration`）：
   `floor/ceil` 线性校准（DreamWiki 的 `[0.30,0.75]→[0,1]` 做法），per-engine 或 per-collection 配置；
   实现 `linkrs-core::fusion::calibrate(v_raw, cal)`，在 `normalize_vector_hits` 后应用。
   动机：`Weighted{alpha}` 的 min-max 归一化在单次查询内自适应，但**跨请求不可比**；校准带让
   融合分数具备绝对语义，也是后续接图信号的前提。
2. **请求级覆盖**：`HybridFusionRequest` 增加可选 `vector_ef_override`、`distance_metric_override`，
   仅作用于本次查询（local 后端直接传参；Qdrant 后端映射到 search params）。

### 4.3 融合层：从两路到 N 路管线

1. **C API 参数化**：`linkrs_hybrid_search` 的 RRF k 从硬编码 60 改为可选参数（默认 60 保持 ABI 兼容，
   NULL/0 → 60）。
2. **归一化策略插拔**：
   ```rust
   pub enum NormalizeStrategy { MinMax, RankLog, ZScore, None }
   ```
   `FusionStrategy::Weighted{alpha, normalize}`；`RankLog` 实现 `log(1+1/rank)` 类 RRF 变体，
   兼顾校准与稳健。
3. **N 路融合签名**：`rrf_fuse(&[Vec<SearchHit>], k, limit)` 本就是多列表签名（已核实），
   `fuse_fulltext_and_vector` 只是两路便捷封装——新增 `fuse_multi(lists, strategy, limit)`
   并让契约层校验 `lists.len() >= 2`，**为 4.4 的图信号预留第三路**。
4. **原因链**：`SearchHit` 增加 `reasons: Vec<String>`，融合时聚合各路贡献
   （`keyword(0.82)` / `vector(0.91)` / `ppr-2hop(A→B -supersedes→)`），零存储成本、纯返回侧。
5. **打通 rerank**：融合输出后接 `llm-suite-rerank`（配置 `fusion = "linear_weighted"` 已存在），
   形成 `recall → fuse → rerank → limit` 完整管线；rerank 开关与超时进 `[vector.rerank]`。

### 4.4 图层：把多跳联想变成召回信号（核心增量）

这是从"图数据库"到"记忆引擎"的关键跃迁，分三步：

**第 1 步：PageRank 参数化（最小改动）**

`execute_pagerank_with_storage`（`builtin/graph/storage.rs:412`）签名改为接受参数结构：

```rust
pub struct PageRankParams {
    pub damping_factor: f64,   // 默认 0.85
    pub max_iterations: usize, // 默认 100
    pub tolerance: f64,        // 默认 1e-6
    pub weight_attribute: Option<String>, // 新增：按边属性加权
}
```

Cypher 调用 `pagerank({damping: 0.85, maxIter: 100, weight: 'weight'})`，
参数缺失回退默认值。邻接表构建处（`get_node_edges` 循环）读取边属性权重。

**第 2 步：新增 PPR 内置函数（核心）**

```cypher
CALL ppr({
  seeds: [(a:person {name:'Alice'})],   -- 种子顶点（可带初始权重）
  alpha: 0.45,                          -- 跳出概率
  iters: 20,
  edge_types: ['knows','likes'],        -- 可选：限定参与扩散的边类型
  reverse_factor: 0.48,                 -- 反向边权重系数
  hop_decay: [1.0, 0.86, 0.72],         -- 按跳数阻尼
  min_score: 0.01,
  limit: 20
}) YIELD vertex, score, hop, path
```

实现要点：
- 新文件 `builtin/graph/storage.rs::execute_ppr_with_storage`，种子向量归一化后迭代
  `r = (1-α)v + α(r@P)`——与 DreamWiki 相同的纯迭代法，直接复用 CSR 读游标
  拉边（比现 PageRank 的全图 scan 更省：从种子出发按需扩展）；
- **种子权重支持外部注入**：签名允许传入分数列表（这是接融合层的关键——种子 =
  FTS/向量召回的 top-k 及其分数平方），使 PPR 成为"召回扩散器"而非孤立算法；
- 返回 `(vertex, score, hop, path)`，path 为类型化边链，天然提供可解释性。

**第 3 步：三路融合——图信号进入默认召回**

在融合契约中注册第三路：

```rust
pub struct HybridFusionRequest {
    pub strategy: FusionStrategy,
    pub branches: Vec<BranchSpec>,  // fulltext / vector / graph(PPR)
    ...
}
```

`BranchSpec::Graph { seeds_from: Vec<(VertexId, f32)>, ppr_params }`。
执行顺序：FTS+向量各自召回 → top-k 命中作为 PPR 种子 → PPR 扩散 → `fuse_multi` 三路融合。
`per_branch_limit` 语义自然扩展为每路召回深度。

**第 4 步：属性级时间衰减（读取时计算，不落存储）**

- 配置（新增 `[query.recall]`）：
  ```toml
  [query.recall.freshness]
  volatile_half_life_days = 90
  volatile_decay_floor = 0.75
  stale_days = 60
  [query.recall.freshness.classification]   # tag/属性 → volatility 分类
  "note.model_limits" = "volatile"
  "person.values"     = "timeless"
  ```
- 实现：PPR 输出与融合分数在**后处理层**乘 `floor + (1-floor)·0.5^(age/half_life)`；
  `age` 从顶点属性 `verified_at`（日期类型已支持）按查询时点计算——**不写回存储**，
  保持 MVCC 快照一致性；
- 超过 `stale_days` 的 volatile 命中在 `reasons` 里追加 JIT 提示字段（`stale: true, hint: "verify against latest docs"`）。

### 4.5 服务面：接入 Cypher 与 HTTP/gRPC

当前混合检索只有嵌入式/C API 入口，补齐：

1. **Cypher 过程调用**：实现 `CALL hybrid.search(query, vector, {...}) YIELD ...` 表函数，
   内部直接走 `HybridFusionRequest`——流式执行器的算子层无需新算子
   （`vector_match.rs:14` 注释已预留此方向）；
2. **HTTP**：`POST /v1/search/hybrid`（strategy/per_branch_limit/fused_limit/weights/分支 query）；
3. **gRPC**：proto 增加 `HybridSearchRequest`（复用 77+ RPC 的认证/会话设施）；
4. C API/嵌入式/HTTP/gRPC 四个入口最终收敛到同一个契约校验 + 融合实现，保持"单一融合入口"约束。

### 4.6 调参工程化：profile、评测与可观测

参照 DreamWiki 的评测方法论补齐"调参闭环"：

1. **检索 Profile**（`[optimizer]` 旁新增 `[search_profile]`）：
   预置 `keyword_only` / `vector_only` / `hybrid_rrf` / `hybrid_weighted` / `full_ppr`，
   支持 `extends` 继承 + 单变量翻转——消融实验的载体；
2. **质量回归基准**：Criterion 只测性能；新增 `benches/search_quality/`——固定数据集 +
   标注查询集，输出 Recall@k / nDCG@k / MRR，作为调参的回归门禁（profile 变更必须跑）；
3. **延迟分解指标**：`linkrs-metrics` 已有 MetricType 注册表，新增
   `linkrs_search_fts_ms / _vector_ms / _ppr_ms / _fuse_ms` 四段直方图——没有分段延迟，
   PPR 是否值得开启就无法量化；
4. **配置热更新**：`arc-swap` 已在依赖中，检索参数（非索引结构参数）走 arc-swap 热替换，
   BM25 这类索引级参数仍走重建流程。

### 4.7 落地优先级

| 优先级 | 项 | 改动量 | 理由 |
| :---: | :--- | :--- | :--- |
| P0 | C API RRF k 参数化；SearchHit reasons | 极小 | 立即消除硬编码，可解释性零成本 |
| P0 | PageRank 参数化 + 边权 | 小 | 现有函数的参数化，无新算法 |
| P1 | 字段级权重（BoostQuery）+ per-field 分词 | 小 | tantivy 调用侧实现，检索质量收益最直接 |
| P1 | 融合层 NormalizeStrategy 插拔 + fuse_multi | 中 | 为图信号铺路 |
| P1 | HTTP/gRPC hybrid 入口 + Cypher CALL | 中 | 能力已存在，只缺服务面 |
| P2 | PPR 内置函数 + 三路融合 | 中大 | 核心增量；依赖 fuse_multi 与延迟分解指标先行 |
| P2 | freshness 衰减 + JIT 提示 | 中 | 依赖 PPR 与校准带（有绝对语义的分数才有意义地衰减） |
| P3 | 检索质量回归基准 + Profile 消融 | 中 | 调参闭环的长期基础设施 |

### 4.8 风险与边界

- **性能红线**：PPR 在查询路径执行，最坏 O(V+E) 边扫描 + 20 轮迭代。缓解：种子驱动按需扩展、
  CSR 读游标免锁快照（MVCC）、`ppr_ms` 指标熔断（超预算降级为两路融合）；量级大时考虑
  预计算全局 PageRank 缓存 + 查询期只做 personalized 修正；
- **融合语义**：PPR 分数与 BM25/余弦不同量纲，必须先过校准带或统一用 RRF（排名空间天然无量纲）；
- **中文分词覆盖**：jieba 对新词/术语的召回弱于 n-gram 混合策略，per-field 分词落地后建议
  对关键词段增加 ngram 子分词；
- **API 稳定性**：项目明示 Pre-v1.0 无兼容包袱，是引入这些改动的最佳窗口期——契约层
  （HybridFusionRequest）一旦对外固化，再改 N 路化成本会翻倍。

---

## 5. 总结

- **已支持**：BM25（k1/b 全局可调，fork 专门为此改过 tantivy）、jieba 中文分词、向量检索
  （参数调优面比 DreamWiki 还细）、RRF/加权两路融合（含契约校验与 ID 归一化）、Cypher 多跳遍历、
  事务性图→索引同步、rerank 组件；
- **核心缺口**：PPR 个性化扩散、边类型加权、时间衰减、字段级权重、图信号进融合管线、
  混合检索的服务端暴露、检索质量回归评测；
- **改进主线**：按"参数化现有能力 → 插拔化融合层 → 引入 PPR 第三路 → 读取时衰减 → 服务面收敛"
  五步走，每一步都复用 Linkrs 已有的配置校验、契约入口与 MVCC 快照机制，最终形态即
  一个带精细调参闭环的"tantivy + CSR 图扩散"混合记忆引擎。

---

## 6. P2 复审结论与修正设计（落地版）

复审基准：P0/P1 已落地（PageRank 参数化、字段权重、`fuse_multi`、原因链、HTTP/gRPC/CALL
混合入口均在代码中），故原文 4.4 第 3 步 `"为图信号预留第三路"` 与 4.7 优先级表中
"依赖 fuse_multi 先行"已成为既成事实；P2 的真实缺口只剩 PPR 内核、三路融合接线与
freshness。原文设计有六处不合理或与代码不合，修正如下：

1. **语法不成立**：原文 `CALL ppr({seeds: [(a:person {...})]}) YIELD ...` 假设模式种子与多列
   输出，但无 MATCH 绑定时模式种子没有作用域，且本仓图函数惯例是返回单个 Value 的标量
   函数（`pagerank()` 返回 Map）。修正为标量函数 `ppr(options)`，返回结果列表（每项含
   vertex、score、hop、path、via），与 `pagerank()` 同族注册；种子接受顶点、vertex id、
   `[id, weight]` 列表与 `{id, weight}` 映射四种形态。
2. **alpha 语义自相矛盾**：原文称 alpha 为"跳出概率"，公式里却作跟随概率。修正为单一语义：
   `restart`（alpha 为别名）是重启概率，迭代为种子分布与转移分布的凸组合，悬挂点质量经
   种子分布回收，总质量守恒。
3. **`hop_decay` 与重启概率重复衰减**：两者叠乘会破坏转移矩阵的归一化。删除 `hop_decay`，
   hop 仅由 BFS 定义为报告字段；行走长度的几何衰减已由重启概率天然给出。
4. **"按需扩展更省"不成立**：功率迭代第二轮起前沿即整个连通分量，逐轮读边比全图扫描更贵。
   修正为 BFS 物化有界子图一次（hop 与顶点双预算）、内存迭代，邻居排序保证结果确定性；
   hop/path/via 取首次发现前驱链，与 BFS 距离一致。
5. **种子权重"分数平方"不可比**：BM25 无界、余弦有界，平方既放大离群值又无跨路语义。
   改为排名权重（每路 `1/(60+rank)`、双路求和、种子上限截断），与 RRF 同尺度。
6. **三路融合会双重计数种子**：种子本身来自两路召回，再作第三路名单等于奖励"成为种子"。
   修正为图分支只贡献非种子扩散命中，种子证据只数一次；图分支为空时退化为两路融合。
   附带地，`Weighted` 下 alpha 的"向量权重"语义在两路时靠列表顺序维持，三路必须显式保持
   该顺序并把剩余权重均分给全文与图两路，不能无脑套用通用多路融合（会静默改变 alpha 含义）。

边权补全：原文只有边类型过滤与反向系数，恰缺其自身列为缺口的谓词加权。落地版在过滤之外
增加 per-type 权重映射，与 pagerank 同款的边属性权重相乘，反向系数在每点出边权重和内一次
归一，不单独缩放分数。

freshness 的前提修正：原文依赖 4.2 的校准带，但校准带未排期且代码中不存在。衰减是逐命中
乘法因子，只改变排序、不需要分数的绝对语义，故删除该依赖。真正的前提是另外三件原文未
言明的事：其一，分类键必须是 `tag.field`（与融合契约的单索引维度一致），未分类默认
timeless；其二，缺失或不可解析的 verified_at 不衰减、不提示，不惩罚存量数据；其三，融合后
截断到 fused_limit 再衰减会漏掉应被顶上来的候选，故实现为过量取数（fused_limit 取到
per_branch_limit）→衰减重排→截断。配置归属上，机制（请求级参数、含 date_property 与曲线）
放 query 层，config 只放服务端策略（`[recall.freshness]` 的开关、曲线与分类表）：HTTP 按
策略自动生成请求参数，CALL hybrid 用 options 显式开启（执行运行时没有 config 通道，不为
此加字段）。JIT 提示沿既有 reasons 通道输出 stale 说明。

一个原文完全遗漏的接缝：hit id 只是 vid 的显示形式，丢失了 vid 种类，直接
`try_from_string` 会把 int 空间的 `"1"` 解析成文本 vid，之后所有存储查询静默落空。故
种子推导与 freshness 查属性都必须按空间 vid 类型解析 id（int 解析失败即边文档等非顶点
命中，天然跳过）。

性能熔断修正：原文的 `ppr_ms` 指标属 4.6 的 P3 基础设施且代码中不存在，以它作 P2 前置
是循环依赖。落地版用确定性预算（max_hops、max_vertices、max_iterations）替代墙钟熔断——
可测、可复现。服务面范围：HTTP 增加 graph 对象与配置驱动 freshness；gRPC 的 proto 暂不
扩字段（仍走两路融合，但服务端 freshness 策略照常生效）；C API 签名不动（参数已达十余个，
加参属独立 ABI 变更），嵌入式 Rust Session 为完整支持面。
