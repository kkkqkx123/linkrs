# Linkrs 多语言绑定

嵌入式直调绑定：每个语言都是 C API 上的薄封装，复用统一约定（状态码、借用入参、库分配出参、JSON 穿越复杂值、环境变量优先的库定位、纯代码包）。

## 目录

| 语言 | 目录 | 形态 |
|---|---|---|
| Python | `bindings/python` | 标准库 `ctypes` 直调，无需编译器 |
| JavaScript | `bindings/js` | `node:ffi`（Node 22+），零依赖 |
| Go | `bindings/go` | cgo，需 C 工具链 |
| Java | `bindings/java` | JNI 薄桥接，需 C 工具链与 JDK |
| R | `bindings/r` | C 桥接返回码三元组，需 C 工具链 |

WASM 不在范围内：存储引擎无法装入浏览器，见设计文档。

## 能力矩阵口径

以 `include/linkrs.h` 与 `crates/linkrs-api/src/embedded/c_api` 对照为准，两侧一致由 `tests/c_api_header_consistency.rs` 保证。头文件共声明 172 个导出函数；五端各自覆盖 158–160 个能力符号（差异仅为 `linkrs_free`、`linkrs_errstr` 等通用辅助函数由各语言等价机制承担），剩余 12 个回调类符号（函数/聚合/执行上下文 8 个、钩子与跟踪 4 个）暂不支持，见下节。符号说明：有表示该层已封装可用，缺表示未封装。

### 生命周期与配置

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 打开文件库/内存库 | `linkrs_open/open_memory` | 有 | 有 | 有 | 有 | 有 |
| 配置打开/关闭 | `linkrs_open_with_config/close` | 有 | 有 | 有 | 有 | 有 |
| 配置构造与释放 | `linkrs_config_new/file/memory/free` | 有 | 有 | 有 | 有 | 有 |
| 配置项设置 | `linkrs_config_set_*` | 有 | 有 | 有 | 有 | 有 |
| 配置查询 | `linkrs_config_get_path/is_memory` | 有 | 有 | 有 | 有 | 有 |
| 错误码/文本 | `linkrs_errcode/errmsg` | 有 | 有 | 有 | 有 | 有 |
| 版本 | `linkrs_libversion` | 有 | 有 | 有 | 有 | 有 |
| 运行时配置 | `linkrs_config_get/update/reset/bulk_update` | 有 | 有 | 有 | 有 | 有 |
| 数据库概览/导出 | `linkrs_database_overview/export_to_file` | 有 | 有 | 有 | 有 | 有 |
| 事务监控 | `transaction_count/list/metrics` | 有 | 有 | 有 | 有 | 有 |
| 中断事务 | `linkrs_kill_transaction` | 有 | 有 | 有 | 有 | 有 |
| 版本与迁移历史 | `applied_versions/label_version_history` | 有 | 有 | 有 | 有 | 有 |
| 迁移 | `migration_plan/execute/rollback` | 有 | 有 | 有 | 有 | 有 |

### 会话与查询

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 会话创建关闭 | `linkrs_session_create/close` | 有 | 有 | 有 | 有 | 有 |
| 空间切换与查询 | `session_use_space/current_space` | 有 | 有 | 有 | 有 | 有 |
| 直接执行 | `linkrs_execute` | 有 | 有 | 有 | 有 | 有 |
| 参数化执行 | `linkrs_execute_params` | 有 | 有 | 有 | 有 | 有 |
| 命名参数/会话变量执行 | `execute_named_params/execute_with_variables` | 有 | 有 | 有 | 有 | 有 |
| 查询校验/解释 | `validate_query/explain_query` | 有 | 有 | 有 | 有 | 有 |
| 会话统计 | `session_get_statistics` | 有 | 有 | 有 | 有 | 有 |
| 自动提交 | `session_set/get_autocommit` | 有 | 有 | 有 | 有 | 有 |
| 繁忙超时 | `session_busy_timeout/get` | 有 | 有 | 有 | 有 | 有 |
| 中断控制 | `connection_interrupt/clear_interrupt/is_interrupted` | 有 | 有 | 有 | 有 | 有 |
| 变更计数 | `session_changes/total_changes` | 有 | 有 | 有 | 有 | 有 |
| 最近插入 ID | `session_last_insert_vertex/edge_id` | 有 | 有 | 有 | 有 | 有 |
| 会话变量 | `session_set/get/remove_variable/variables_snapshot` | 有 | 有 | 有 | 有 | 有 |
| 结果导出 | `linkrs_export_result_to_file` | 有 | 有 | 有 | 有 | 有 |

### 结果集

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 释放 | `linkrs_result_free` | 有 | 有 | 有 | 有 | 有 |
| 行列计数/列名 | `column/row_count/column_name` | 有 | 有 | 有 | 有 | 有 |
| 列类型 | `linkrs_column_type/types` | 有 | 有 | 有 | 有 | 有 |
| 执行统计 | `result_execution_time_ms/rows_scanned` | 有 | 有 | 有 | 有 | 有 |
| 整集/单行导出 | `result_to_json/row_to_json` | 有 | 有 | 有 | 有 | 有 |
| 空值判断 | `linkrs_cell_is_null` | 有 | 有 | 有 | 有 | 有 |
| 逐格标量访问器 | `linkrs_get_int/float/bool/string/blob`（按名/按下标） | 有 | 有 | 有 | 有 | 有 |
| BLOB 参数 | `LINKRS_BLOB`（`bytes`/`Buffer`/`[]byte`/`byte[]`/`raw`） | 有 | 有 | 有 | 有 | 有 |

### 事务

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 开始/只读/带配置开始 | `txn_begin/begin_readonly/begin_with_config` | 有 | 有 | 有 | 有 | 有 |
| 事务内执行（含参数变体） | `txn_execute/execute_params/...` | 有 | 有 | 有 | 有 | 有 |
| 提交/回滚/释放 | `commit/rollback/free` | 有 | 有 | 有 | 有 | 有 |
| 保存点 | `savepoint/release/rollback_to` | 有 | 有 | 有 | 有 | 有 |
| 事务信息与保存点查询 | `txn_info/list/find_savepoint` | 有 | 有 | 有 | 有 | 有 |

### 模式

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 空间增删查 | `create/drop/list/get_space` | 有 | 有 | 有 | 有 | 有 |
| 标签增删查 | `create/drop/list/get_tag` | 有 | 有 | 有 | 有 | 有 |
| 边类型增删查 | `create/drop/list/get_edge_type` | 有 | 有 | 有 | 有 | 有 |

### 批处理与预处理

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 批量写入器 | `linkrs_batch_*` | 有 | 有 | 有 | 有 | 有 |
| 预处理语句 | `linkrs_prepare/stmt_*` | 有 | 有 | 有 | 有 | 有 |

### 检索、扩展与繁忙处理器

| 能力 | C API | Python | JS | Go | Java | R |
|---|---|---|---|---|---|---|
| 全文/混合/向量检索 | `fulltext/hybrid/vector_*` | 有 | 有 | 有 | 有 | 有 |
| 扩展装载卸载/重载 | `load/unload/reload_extension` | 有 | 有 | 有 | 有 | 有 |
| 扩展列举/安装 | `list/install_extension` | 有 | 有 | 有 | 有 | 有 |
| 繁忙处理器 | `linkrs_busy_handler_*`（7 个） | 有 | 有 | 有 | 有 | 有 |

### 暂不支持（回调类，12 个符号）

`linkrs_create_function`、`linkrs_create_aggregate`、`linkrs_delete_function`、`linkrs_context_arg_count`、`linkrs_context_get_arg`、`linkrs_context_result_type`、`linkrs_context_set_result`、`linkrs_context_set_error`（UDF/聚合/执行上下文 8 个），以及 `linkrs_trace`、`linkrs_commit_hook`、`linkrs_rollback_hook`、`linkrs_update_hook`（钩子与跟踪 4 个）。原因、线程与生命周期约束见 `docs/plan/linkrs-bindings-design.md` 第四节。

## 行数据形态

结果集整集导出是 `{columns, rows, metadata}` 信封，各绑定的取行接口直接返回其中的行列表；单行导出即单行对象。单元格值保持引擎的标签序列化形态（如 `{"String": ...}`、`{"BigInt": ...}`），绑定层不做静默类型擦除。需要类型化取值时使用逐格访问器；BLOB 以宿主字节类型（`bytes`/`Buffer`/`[]byte`/`byte[]`/`raw`）传入与取出。

## 错误映射

主码决定异常大类（忙、只读、未找到、模式、约束、类型失配、误用七组具名，其余归入基类并保留数字码），扩展码与错误位置作为属性保留。五端划分一致。

## 构建与测试

```shell
# 基础能力（核心 C ABI）
cargo build --features c_api
# 完整能力（全文、迁移、Qdrant 向量后端；需要 protoc）
cargo build --features c_api,fulltext,migration,vector-qdrant
cargo test --test c_api_header_consistency
cd bindings/python && python -m unittest discover -s tests
cd bindings/js && npm test
cd bindings/go && go test ./...
cd bindings/java && sh scripts/build-native.sh && mvn -o test
R CMD INSTALL bindings/r              # 需先设 LINKRS_LIB
```

未启用 `fulltext` / `migration` / `vector-qdrant` 时，对应符号仍可加载调用，但返回 `LINKRS_NOT_IMPLEMENTED`，各绑定按普通库错误抛出。基础能力使用 `cargo build --features c_api` 即可运行全部绑定冒烟测试。所有绑定与动态库保持同一检出，跨版本混用不受支持。
