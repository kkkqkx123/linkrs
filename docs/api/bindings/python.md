# Python 绑定

目录 `bindings/python`，包名 `linkrs`，基于标准库 `ctypes`，
无需编译器，只发布纯 Python 代码；附带 `py.typed` 与 `.pyi` 类型存根。

## 前置要求

```shell
cargo build --features c_api
export LINKRS_LIB=/path/to/liblinkrs.so   # 可选，默认搜 target/debug|release
```

完整能力（全文、迁移、Qdrant 向量后端）使用
`cargo build --features c_api,fulltext,migration,vector-qdrant`，需要 `protoc`。
`linkrs/_native.py` 按 `LINKRS_LIB`、工作区 `target/debug|release` 下的
`liblinkrs.so/.dylib/.dll` 顺序定位；找不到抛 `LinkrsError` 并列出尝试过的路径。

## 用法

```python
from linkrs import Database

with Database.open_memory() as db:
    db.create_space("g")
    with db.session() as session:
        session.use_space("g")
        with session.execute("SHOW SPACES") as result:
            print(result.rows())
        with session.begin() as txn:
            txn.execute("SHOW SPACES")
```

## API 一览（`linkrs/database.py`）

- `Config`：`new/for_file/memory`，`set_cache_size/set_timeout/set_read_only/
  set_create_if_missing/set_enable_wal/set_checkpoint_on_close/set_sync_mode/
  set_vector_enabled/set_vector_local_dir/set_vector_qdrant`，
  `is_memory/get_path/close`。
- `Database`：`open/open_memory/open_with_config/close`、`errcode/last_message/libversion`、
  `session`、空间/标签/边类型增删查、`get_config_value/update_config_value/
  reset_config_value/bulk_update_config`、`overview/export_to_file`、
  `kill_transaction/transaction_count/transaction_list/transaction_metrics`、
  `label_version_history/applied_versions`、`migration_plan/migration_execute/migration_rollback`。
- `Session`：`use_space/current_space`、`execute/execute_params/execute_named_params/
  execute_with_variables`、`validate_query/explain_query`、`statistics`、
  `begin/begin_readonly/begin_with_config`、`set_autocommit/get_autocommit`、
  `busy_timeout/busy_timeout_get`、`interrupt/clear_interrupt/is_interrupted`、
  `changes/total_changes/last_insert_vertex_id/last_insert_edge_id`、`batch/prepare`、
  `set_variable/get_variable/remove_variable/variables`、
  `fulltext_search/hybrid_search/vector_create_index/vector_drop_index/vector_search`、
  `export_result_to_file`、`load_extension/unload_extension/reload_extension/
  list_extensions/install_extension`。
- `Transaction`：`execute/execute_params/execute_named_params/execute_with_variables`、
  `commit/rollback`、`savepoint/release_savepoint/rollback_to_savepoint`、
  `info/list_savepoints/find_savepoint`（异常退出 `with` 自动回滚）。
- `Result`：`column_count/row_count/column_names/column_type/column_types`、
  `execution_time_ms/rows_scanned`、`rows/row(index)`、
  `cell_is_null`、`get_int/get_float/get_bool/get_string/get_blob` 及
  `*_by_index` 变体。
- `Batch`：`add_vertex/add_vertices/add_edge/add_edges/execute`、
  `vertices_inserted/edges_inserted/buffered_vertices/buffered_edges/result`。
- `Statement`：`bind/bind_many/clear_bindings/reset/execute/execute_update/
  param_count/param_name/param_names/execute_repeated/query`。
- `BusyHandler`：`handle/is_timeout/retry_count/elapsed_ms/reset/close`，
  支持上下文管理。

## 查询参数

`_pack_values` 支持空、布尔、整数、浮点、字符串，以及
`bytes`/`bytearray`/`memoryview`（BLOB）。复杂值走 JSON 文本。
逐格访问器在类型失配时抛 `TypeMismatchError`，越界抛 `MisuseError`。

## 错误（`linkrs/errors.py`）

`LinkrsError` 基类（保留数字码）与
`BusyError/ReadonlyError/NotFoundError/SchemaError/ConstraintError/TypeMismatchError/MisuseError`
七组具名，扩展码与错误位置为异常属性。
支持标量 UDF、聚合注册、执行上下文 `FunctionContext` 与 `set_trace/set_commit_hook/set_rollback_hook/set_update_hook`；会话关闭或显式删除时清理回调并触发 `destroy`。回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 BLOB，复杂值会抛出 `MisuseError`。聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。`Database.errcode` 与 `Database.last_message` 在运行时与 `.pyi` 中均为只读属性。

## 测试

```shell
cd bindings/python && python -m unittest discover -s tests
```
