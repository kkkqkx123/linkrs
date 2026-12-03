# 三引擎数据集可用性修复方案

日期：2026-12-01
背景：上一轮分析确认只有 LSQB-sf0.1 q1-q9 可三方直接对比，其余数据集均存在数据缺失、格式错配或工具链缺口。本文给出修复内容、下载安排与编译服务器同步方式，修完后各数据集达到可对比或明确不可比（进 skip）。

## 现状结论

LSQB q1-q9 已验证三方 COUNT 全等。operators 组 13 条中 11 条可比，2 条为 Linkrs 单机方言。LDBC 在本仓库仅有 schema 与 3 条代表查询，数据需用已有的 Neug SF1（标准 SNB 目录）提供 sf1 规模来源，sf10/sf100 无法公开获取。Click 缺 hits 数据，schema 为热路径子集，INT128 映射为文本后数值聚合不可比。算法图 soc-livejournal 数据齐全但 Linkrs 导入语句与无表头逗号格式错配，会错导首行。graph500-27 无数据，datagen-sf10k 依赖内网，均不可比。

## 修改内容

导入路径：linkrs-bench 的 COPY 预处理此前无条件把首行当表头改写。改为显式声明无表头时直接透传原路径，不再生成 sidecar。算法图 schema 同步改为无表头逗号声明，与 Snap 转换产物的实际格式一致。

位置映射：无表头位置导入此前要求属性列数加 key 列数等于记录宽度，导致仅 key 列的顶点文件整表被跳过。现与表头分支对齐，key 属性不再占用额外列宽。

检查点竞态：连续 COPY 的最终检查点可能与后台检查点互斥失败，改为等待收敛后复核，仍需锚定时才执行自己的检查点，超时则 loudly 报错。

内存预算：嵌入式默认预算装不下大图导入，新增透传开关，用方按需放大，默认行为不变。

大表分片：单 COPY 超过事务暂存上限或内存预算时按行数拆分为多 COPY（顶点 700K、边 200K 为已验证尺寸），顶点分片在前、边分片在后。

外部 runner：neug_runner 的查询发现改为递归扫描，使 operators 子目录与新增数据集目录无需逐个点名。结果键保留相对路径，跨数据集重名查询不再互相覆盖。Linkrs 侧已递归，保持一致。

对比工具：compare.py 按逻辑名精确匹配，匹配失败时退化为末段同名唯一匹配。重名歧义不猜测，保持未匹配，由报告阅读者处理。skip 语义不变。

方言层：dialect.py 维持机械替换定位，不扩展。LDBC 行内属性谓词、多键排序、时间字面量等语义差异逐条走 skip 或个案验证，不做近似翻译。

## 数据下载安排（本地经 7890 代理）

Click hits 压缩包约 16GB，本地下载后保持压缩形态，随包传往编译服务器，不在本地解压。LSQB 已有 sf0.1/sf1，不再下载。LDBC 直接复用本地已有的 Neug SF1 标准 SNB 目录作为 sf1 数据源，使用前把 dynamic 与 static 合并为单目录 staging。graph500-27 不在本地生成，由编译服务器现场用 kron 脚本生成。datagen-sf10k 依赖内网，不下载，维持 skip。

## 同步到编译服务器

代码包走常规源代码同步通道，排除数据目录与构建产物，随附版本记录。数据包单独传输压缩归档，解压后按行数抽查。kron 生成与全量对比在独占机器上执行，结果回传后归档。传输细节与目录约定以 devs 同步说明与基准同步方案为准。

## 内存分析（devs 31GB 实测结论）

- 常驻结构：14M 行库 open 后约 10GB（id 索引、CSR、缓存），与 8GB 预算无关地增长；13.3GB anon-RSS 触发过 OOM（预算外约 5GB）。
- 预算只覆盖分批 staging、缓冲池等；检查点全量刷盘缓冲、快照复制、open 时结构重建不受其约束。
- 单 COPY 提交 flush 为 O(db) 时间与内存（分片耗时 4s→21s→260s，随库增长），因此分片策略是：语句数尽量少、单语句行数顶着行上限（边 400K）。
- 脏页风暴是另一凶手：21GB page cache + 回写延迟（w_await 60ms+）导致回收停滞，诱发 OOM 与假死。导入必须独占机器串行跑。
- 已做修复：copy 默认批量模式（阈值最大、间隔 24h、WAL 硬上限提到 100GB、快照关），WAL 保耐久，close 时一次终态检查点；脚本每约 2M 行插一条显式 CHECKPOINT，截断 WAL、约束重放与 open 成本。
- 关键定位：WAL 100MB 硬阀值会在批量会话中途强制检查点，与会话挂起互斥导致零 IO 假死（两次复现）。批量导入必须显式管理检查点节拍，硬阀值只作兜底。
- 待引擎侧改进（本次不做）：增量 flush、open 重读循环剖析、copy 进度行刷（块缓冲导致日志滞后，曾两次误判假死）。

## 字符串损坏根因（引擎 bug，已修）

- 现象：locationIP/email 等列读出前缀正确 + 后缀堆垃圾，源文件无此串，等值过滤 0 命中。干净小库（9892 行单 COPY）稳定复现，与规模/kill/断点无关。
- 根因：FSST 编解码缺转义。字面字节与已分配符号码相同时无法区分，解码必错；表越大（locationIP/email 高基数，码表打满）坏得越多，低基数列（browserUsed/language）恰好不碰冲突值所以一直正常，LSQB q1-q9 也因此恰好全对。
- 复现：`encoding::fsst::tests::test_fsst_roundtrip_high_cardinality_ip`（0.09 秒失败，"10.0.0.0" 解出 "10.0.0.0.1"）。
- 修复：码 0 作转义（`insert` 本就不分配 0），字面冲突字节编为 `0,byte`，解码遇 0 取下一字节为字面。storage 全套件 1424 通过；端到端点查精确；LSQB 重跑 q1-q9 数值零回归，三引擎对比仍全 True。
- 回归用例：单测 `test_fsst_roundtrip_high_cardinality_ip`（0.09 秒复现）+ 集成 `tests/e2e/social_network.rs::test_high_cardinality_string_roundtrip`（600 行 INSERT→MATCH 逐值比对，5 秒通过）。
- 数据文件归位：原始 JSON 移入 `perf-data/parity/2026-12-02/`（已忽略），`docs/archive/perf/parity/2026-12-02/` 只留 `cmp-*.md` 报告；`.gitignore` 加 guard（`parity/**/*.json` + `*-linkrs*/`），已验证 probe 被忽略；`cmp-lbug.md` 更新为 fix 后跑数（q1-q9 仍全 True）。
- 代价：旧 FSST 数据无法解码（本就没有转义标记），所有 parity 库必须 wipe 重导（LSQB 已做且数值零回归；LDBC 全量重导在第 51/115 COPY 被 OOM killer 收割，改走小库+C SV 地面真值认证；algo 用新二进制重导中）。
- LDBC 最终认证（无需全量重导）：q14=254=CSV grep；q15=2009736=CSV 逻辑记录逐行计数（comment content 含换行，用 `\|(\d+)\n$` 行尾判定，2052169 记录零残留）；q33 七个返回列全部在新二进制小库逐值验证精确（DATE/TIMESTAMP 列从未走 FSST）。
- algo-slj：`full_fresh_algo.cypher`（7 person + 128 knows_big，每 4 边 CHECKPOINT，共 173 行，已持久化到 devs `soc-livejournal/`）+ `--max-memory-mb 4096` 串行重导中，`pr/wcc` 跑完后同步。

## LDBC-sf1 全量结论（devs 实测定论）

- 顶点 100% 入库（person 9892、forum 90492、post 约 1M、comment 约 2.4M、tag 16080、tagclass 71、place 1460、organisation 7955）；边约 60%（约 14M/23M 行，卡在 comment_hastag 区域）。
- 全量查询对比阻塞：14M 行库 open 需 20 分钟以上并伴随启动检查点不收敛（60 分钟零写出、40GB 重读），三次尝试均未进入 COPY 阶段。11M 行时 open 曾只需约 3 分钟，属状态相关悬崖，非线性退化。
- 小规模同款流程冒烟全过（9 表 + 3 查询，行数精确），程序正确；放量后是引擎 O(db) 提交 flush + open 重读 + 脏页风暴三重叠加。
- 过程资产全部保留：staging、big 分片、resume 脚本、行数守恒校验，换引擎版本或更大内存后可直接续跑。

## 追加发现（devs 实测）

- 无表头单列顶点文件：位置映射此前要求属性数加 key 列数等于记录宽度，整表被跳过。现与表头分支对齐，key 属性不再占额外列。
- 连续 COPY 的最终检查点可能与后台检查点互斥失败，finish 改为等待收敛后复核，仍需锚定时才执行，超时 loudly 报错。
- 嵌入式默认内存预算装不下大图导入，linkrs-bench 新增开关按需放大，默认不变。
- 大表按行数拆分为多 COPY（顶点 700K、边 200K 为已验证尺寸），顶点在前、边在后；Click 先由脚本按逻辑行切分并预置行号。
- SNB 日期是 `T` 分隔带零时区的 ISO 格式，引擎只接受空格分隔，staging 用脚本规范化（UTC 无损），自由文本列不动。
- Click 105 列无 ID 列，SERIAL 为生成行号，staging 预置行号后与 Ladybug ID 顺序一致。

## 验收

Linkrs 对 soc-livejournal 做小规模导入抽查，行数与源 CSV 一致。neug_runner 对 operators 目录一次跑通，文件键含子目录。compare.py 对短名与全名混合输入产出正确关联行。Click 压缩包在两侧落盘且体积一致。LDBC staging 目录文件名与 schema 引用一一对应。

## 非目标

不实现 k-core、SCC、Louvain 与投影图。不新增整数类型。不把 Click 全量 105 列与 LDBC 54 条一次性补齐，先保证已落地子集可比。不同步 target 与构建产物，不使用校验和。
