# Linkrs R 绑定

基于基础 R 外部指针加 C 桥接的嵌入式直调绑定。调用者先构建动态库并指定路径，本包只发布纯 R 与 C 桥接代码；启用 C 工具链为前置要求，同一对象不支持并发调用。

## 前置要求

```shell
cargo build --features c_api
```

完整能力（全文、迁移、Qdrant 向量后端）使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`，需要 `protoc`；未启用对应特性时符号仍可调用但返回 `LINKRS_NOT_IMPLEMENTED`。


安装期由 `configure` 解析 `LINKRS_LIB` 显式路径或工作区构建产物，并写入构建变量：

```shell
export LINKRS_LIB=/path/to/liblinkrs.so
R CMD INSTALL bindings/r
```

调用者保持绑定与动态库来自同一检出。

## 用法

```r
library(linkrs)
db <- linkrs_open_memory()
on.exit(linkrs_close(db), add = TRUE)
linkrs_create_space(db, "g")
session <- linkrs_session(db)
linkrs_use_space(session, "g")
result <- linkrs_execute(session, "SHOW SPACES")
linkrs_rows(result)
linkrs_result_free(result)
txn <- linkrs_begin(session)
linkrs_txn_execute(txn, "SHOW SPACES")
linkrs_txn_commit(txn)
linkrs_txn_free(txn)
```

文件数据库用 `linkrs_open(path)`，配置文件打开用 `linkrs_config_new()`、`linkrs_config_file(path)`、`linkrs_config_memory()` 配合 `linkrs_open_with_config(config)`。所有关闭函数可重复调用，终结器提供兜底。

## 范围

覆盖 C API 全部业务能力（含回调类）：数据库/配置/运行时配置、会话与查询（含命名参数、会话变量、自动提交、繁忙超时、中断与统计）、事务与保存点、结果集 JSON 与逐格访问器、模式、批量写入器、预处理语句、全文/混合/向量检索、迁移与版本历史、扩展管理以及繁忙处理器函数族。查询参数支持 `NULL`、逻辑、整数、双精度、字符串与 `raw`（BLOB）；双精度即使为整数仍按浮点传递；计数以双精度返回。逐格访问器以 1-based 行列定位，字符串为 UTF-8 字符标量，BLOB 返回 `raw` 向量。

支持同线程同步回调：标量/聚合注册、删除与 trace/commit/rollback/update 钩子，回调以 R 参数列表与返回值/条件错误交互；聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。回调参数仅支持标量（空/逻辑/整数/双精度/字符串）与 `raw`，复杂值会转为回调错误。`linkrs_config_closed`、`linkrs_result_closed`、`linkrs_txn_closed` 补齐所有句柄的关闭状态查询。

错误映射与其它绑定一致：高频主码发出具名条件（`linkrs_busy`、`linkrs_readonly`、`linkrs_not_found`、`linkrs_schema`、`linkrs_constraint`、`linkrs_mismatch`、`linkrs_misuse`），其余降级为 `linkrs_error` 基类条件并保留数字码，另提供 `linkrs_code()`、`linkrs_extended()` 与 `is_not_found()` 系列辅助判断。

## 资源与线程

子对象持有父引用（环境对象的 `parent` 槽），父先关闭则子调用报误用条件。同一句柄对象不支持并发调用，每个任务使用独立会话。

## 测试

```shell
R_LIBS=/path/to/Rlib Rscript bindings/r/tests/smoke.R
```

冒烟测试覆盖建模、写入、查询、事务、保存点、错误映射全链路。
