# R 绑定

目录 `bindings/r`（包 `linkrs`，`DESCRIPTION` 版本 1），
基础 R 外部指针加 C 桥接（`src/linkrsr.c`），只发布纯 R 与 C 桥接代码，
需 C 工具链；同一对象不支持并发调用。

## 前置要求

```shell
cargo build --features c_api
export LINKRS_LIB=/path/to/liblinkrs.so   # 或依赖工作区构建产物
R CMD INSTALL bindings/r
```

完整能力使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`（需 `protoc`）。
安装期 `configure` 解析 `LINKRS_LIB` 显式路径或工作区构建产物并写入构建变量；
依赖 `jsonlite` 做信封解析。仓库不再提交 `src/*.o`、`src/*.so` 与生成的
`src/Makevars`；`man/linkrs.Rd` 覆盖全部导出函数。

## 用法

```r
library(linkrs)
db <- linkrs_open_memory()
on.exit(linkrs_close(db), add = TRUE)
linkrs_create_space(db, "g")
session <- linkrs_session(db)
linkrs_use_space(session, "g")
result <- linkrs_execute(session, "SHOW SPACES")
linkrs_cell_is_null(result, 1, 1)
linkrs_get_string(result, 1, 1)
linkrs_rows(result)
linkrs_result_free(result)
txn <- linkrs_begin(session)
linkrs_txn_execute(txn, "SHOW SPACES")
linkrs_txn_commit(txn)
linkrs_txn_free(txn)
```

所有关闭函数可重复调用，终结器兜底。

## API 一览（`R/linkrs.R`）

- 库与配置：`linkrs_open/open_memory/open_with_config/close/closed`、`linkrs_config_closed`、
  `linkrs_errcode/last_message/libversion`、`linkrs_config_*` 全套构造与设置、
  运行时配置读写重置与批量更新、`linkrs_overview/export_to_file`。
- 会话：`linkrs_session/session_close/session_closed`、`linkrs_use_space/current_space`、
  `linkrs_execute/execute_params/execute_named_params/execute_with_variables`、
  `linkrs_validate_query/explain_query/statistics`、`linkrs_begin/begin_readonly/
  begin_with_config`、自动提交、繁忙超时、中断、变更计数与最近插入 ID、
  会话变量、结果导出。
- 结果：`linkrs_result_free/result_closed`、`linkrs_column_count/row_count/column_names/column_type/
  column_types`、`linkrs_execution_time_ms/rows_scanned`、`linkrs_rows/linkrs_row`、
  `linkrs_cell_is_null`、`linkrs_get_int/get_float/get_bool/get_string/get_blob`
  及 `_by_index` 变体（行与列下标均为 1-based）。
- 事务：`linkrs_begin*`、`linkrs_txn_execute*`、`linkrs_txn_commit/rollback/free/txn_closed`、
  保存点与事务信息查询。
- 模式、批量写入器、预处理语句：与 C API 一一对应的 `linkrs_*` 函数。
- 检索与扩展：全文/混合/向量检索、`linkrs_load_extension/unload_extension/
  reload_extension/list_extensions/install_extension`。
- 迁移：`linkrs_applied_versions/label_version_history/migration_plan/
  migration_execute/migration_rollback`。
- 繁忙处理器：`linkrs_busy_handler(timeout_ms)` 创建句柄（带 finalizer），
  `linkrs_busy_handler_free/closed/handle/is_timeout/retry_count/elapsed_ms/reset`。
- 错误（`R/errors.R`）：返回码三元组（码/扩展码/文本）转条件，
  七组具名与基类划分与其他四端一致。

## 查询参数

参数支持 `NULL`、逻辑、整数、双精度、字符串与 `raw`（BLOB，任意长度）；
双精度即使为整数仍按浮点传递；计数以双精度返回。支持同线程同步回调：标量/聚合注册、删除与 `linkrs_set_trace/commit_hook/rollback_hook/update_hook`；回调通过返回值与 R 条件错误交互，回调参数仅支持标量（空/逻辑/整数/双精度/字符串）与 `raw`，复杂值会转为回调错误；聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。

## 测试

```shell
Rscript bindings/r/tests/smoke.R   # 烟雾测试（需先 R CMD INSTALL）
```
