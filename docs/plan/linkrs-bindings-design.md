# Linkrs 多语言绑定补齐设计与实施计划

日期：2026-12-31。基线提交：`9aaf2d0`（`update binding 2`）。
范围：`bindings/python`、`bindings/js`、`bindings/go`、`bindings/java`、`bindings/r` 以及配套 C API/文档/测试。
本文取代 `bindings/README.md` 中原先指向缺失文件的绑定设计链接，并作为后续绑定改造的口径依据。

## 一、目标与原则

当前 `include/linkrs.h` 共声明 172 个导出函数，五个绑定实际覆盖 134–137 个符号，核心能力已经对齐，但仍有五类共同缺失（逐格访问器、繁忙处理器、UDF/聚合、扩展管理、钩子与跟踪）、BLOB 参数缺口，以及构建特性、类型声明、文档与测试方面的一致性问题。

本次改造遵循以下原则：

- 五端保持同一能力口径与命名语义；Python 用 snake_case，JS/Java 用 camelCase，Go 用 PascalCase，R 沿用 C API 风格的 `linkrs_*` 函数。
- 绑定层继续作为 C API 的薄封装：标量参数与逐格访问器直接走 C ABI，复杂值继续走 JSON 文本，不引入新依赖。
- 所有句柄保持可重复关闭、父子句柄保护与终结器兜底；错误继续按七组具名分类映射，扩展码与错误位置保留。
- 代码文件仅使用英文（含注释、日志、错误文本）；文档使用中文。
- 不引入向后兼容负担，接口以一致、清晰为准。

本次完成后，五端各自覆盖 158–160 个 C API 能力符号（差异仅为 `linkrs_free`、`linkrs_errstr` 等通用辅助函数由各语言等价机制承担），剩余 12 个回调类符号（UDF/聚合/上下文 8 个、钩子与跟踪 4 个）按第四节设计并明确标注为暂不支持；BLOB 参数、逐格访问器、扩展管理、繁忙处理器与构建可用性问题全部补齐。

## 二、阶段一：一致性与可用性修复

### 2.1 可选符号可用性

根 `Cargo.toml` 的默认特性为 `server + vector`，`c_api` 仅组合嵌入式接口；`fulltext`、`migration`、`vector-qdrant` 均为可选特性。

- 将 `linkrs_config_set_vector_qdrant` 改为与向量/全文/迁移一致的“符号始终存在、运行时报告可用性”：未启用 `vector-qdrant` 时导出同名桩函数，写入错误文本并返回 `LINKRS_NOT_IMPLEMENTED`。头文件与 Rust 导出保持一致，由既有头文件一致性测试兜底。
- 同步更新 `docs/api/c_api/config.md`，并在绑定文档中明确：基础能力用 `cargo build --features c_api`；完整能力建议 `cargo build --features c_api,fulltext,migration,vector-qdrant`。未启用 `fulltext` / `migration` 时，绑定方法可以加载并调用，但返回 `LINKRS_NOT_IMPLEMENTED` 或未编译错误，由各绑定按普通库错误映射抛出。

### 2.1.1 预存编译缺陷修复（完整特性组合）

仓库在此前的若干特性组合下无法编译，均属既有缺陷，本次一并修复：

- **`fulltext` + `vector` 组合（`linkrs-query`）**：`call_hybrid.rs` 的选项解析辅助函数在模块作用域引用 `PprParams`/`FreshnessParams`，而类型只在 `execute_hybrid_call_enabled` 的函数内 `use`，导致 `E0425/E0433`。修复为把全部融合类型提升为按 `#[cfg(all(feature = "fulltext", feature = "vector"))]` 门控的模块级导入。另外 `fusion.rs` 的 `search_hybrid_with_graph` / `fuse_hybrid_branches` 以裸 `&dyn Fn` 接收回调，future 不满足运行时桥接的 `Send` 约束；修复为 `&(dyn Fn(...) + Send + Sync)`（两个既有调用方传入的闭包均捕获 `Send + Sync` 的存储句柄，无需改动调用点）。
- **`vector-qdrant` 组合（`vector-client`）**：HTTP 引擎按 simvec 0.2.0 的配置面编写（`on_disk`、`payload_m`、`always_ram`、分片/副本/存储提示等），而锁定的 simvec 0.2.1 已移除这些 Qdrant 专属字段，且 gRPC 引擎已按新 API 编写，任何版本都无法整体编译。修复为把 HTTP 引擎移植到 0.2.1 配置面：创建集合请求体不再下发分片/副本/WAL/优化器提示；量化配置改用 `Memory` 三态与 `always_ram` 布尔的映射（与 gRPC 传输一致）；`PayloadSchemaType::Uuid` 映射为 `"uuid"`；范围过滤只下发数值边界（与 gRPC 一致）。simvec 版本保持锁定的 0.2.1 不变。
- **`linkrs-sync`**：默认 HNSW 配置调用已被移除的 `with_payload_m`，改为 `HnswConfig::new(16, 100)`。
- **`linkrs-api`（`vector-qdrant` 门控代码）**：`linkrs_config_set_vector_qdrant` 把 JSON 解析为 `vector_client::VectorClientConfig`，而 `with_vector_qdrant` 需要 `linkrs_config::QdrantConfig`，类型不匹配；修复为按 `[vector.qdrant]` 段的 serde 文档解析 `QdrantConfig`。

### 2.2 包与声明完整性

- JavaScript：补齐 `bindings/js/src/index.d.ts`，覆盖 `Config`、`Database`、`Session`、`Transaction`、`Result`、`Statement`、`Batch`、`BusyHandler` 与错误类及本次新增方法，使 `package.json` 的 `types`/`exports` 指向真实文件。
- Python：补齐 `bindings/python/linkrs/py.typed` 与 `linkrs/__init__.pyi`、`linkrs/database.pyi`、`linkrs/errors.pyi` 存根，声明公共类、方法签名、参数与返回类型。
- R：补充 `linkrs_libversion()`；移除仓库中提交的 `bindings/r/src/*.o`、`bindings/r/src/linkrs.so` 以及带硬编码路径的生成文件 `bindings/r/src/Makevars`（由 `configure` 从 `Makevars.in` 生成，并加入忽略规则）；补充 `man/linkrs.Rd` 文档主题覆盖所有导出函数。
- Java：保持现有 JNI 加载与 `AutoCloseable`/`Cleaner` 约定；新 JNI 入口按既有 `NativeLib` 命名与 `byte[]` 文本约定实现。

### 2.3 文档同步

- 重写 `bindings/README.md` 与 `docs/api/bindings/README.md` 的能力矩阵：删除将已实现的预编译语句、批量写入、会话变量、向量/全文/迁移列为“首版排除”的表述，改为按本计划完成后的真实覆盖状态。
- 更新 `docs/api/bindings/python.md`、`javascript.md`、`go.md`、`java.md`、`r.md` 及五端语言 README 的 API 清单与范围说明。
- `bindings/README.md` 引用的 `docs/plan/linkrs-bindings-design.md` 由本文提供。

## 三、阶段二与阶段三：核心能力补齐

### 3.1 结果集逐格访问器与空值判断

五个绑定的 `Result`（R 为函数族）补齐 11 个 C 函数：

| 语义 | C API | Python | JS / Java | Go | R |
|---|---|---|---|---|---|
| 空值判断（列下标） | `linkrs_cell_is_null` | `cell_is_null(row, col)` | `cellIsNull(row, col)` | `CellIsNull(row, col)` | `linkrs_cell_is_null(res, row, col)` |
| 按名取整/浮点/布尔/字符串/二进制 | `linkrs_get_int` 等 | `get_int(row, col)` 等 | `getInt(row, col)` 等 | `GetInt(row, col)` 等 | `linkrs_get_int(res, row, col)` 等 |
| 按下标取整/浮点/布尔/字符串/二进制 | `linkrs_get_*_by_index` | `get_int_by_index(row, index)` 等 | `getIntByIndex(row, index)` 等 | `GetIntByIndex(row, index)` 等 | `linkrs_get_int_by_index(res, row, index)` 等 |

约定：

- `cell_is_null` 以列下标定位；返回 `true/false`，越界或空句柄在 C 返回 -1，绑定映射为误用错误。
- `get_int` / `get_float` / `get_bool` 按 C 返回码校验，类型失配映射为 `TypeMismatchError`，行列不存在映射为 `NotFoundError`。
- `get_string` 复制堆字符串后立即以 `linkrs_free_string` 释放；`get_blob` 在结果集存活期内复制字节为宿主字节类型后返回。
- 绑定侧在调用前校验行/列范围与列名存在性，使 C 返回 NULL 的字符串/二进制取值能够区分“未找到”和“类型失配”。
- R 端整数/计数值沿用双精度返回，字符串为 UTF-8 字符标量，BLOB 返回 `raw` 向量。

### 3.2 BLOB 参数

C API 的 `linkrs_value_t` 已支持 `LINKRS_BLOB = 10`，`convert_c_value_to_rust` 会复制 BLOB 指向的字节。五端参数打包统一补齐：

| 语言 | 宿主类型 | 打包行为 |
|---|---|---|
| Python | `bytes`、`bytearray`、`memoryview` | 以字节视图构造 `linkrs_value_t`，保持引用存活至调用结束 |
| JavaScript | `Buffer`、`Uint8Array` | 写入 `type=10`，`data+8` 放数据指针、`data+16` 放字节长度 |
| Go | `[]byte` | `C.CBytes` 复制并在调用后释放，设置 `blob.data`/`blob.len` |
| Java | `byte[]` | `ParamArrays` 以 `types=10` 传递，JNI 桥接复制为 BLOB；原有类型 4 仅用于字符串 |
| R | `raw` 向量（`RAWSXP`） | C 桥接复制字节并设置 `LINKRS_BLOB`；任意长度 `raw` 均可作为参数 |

命名参数、事务内执行、语句绑定、会话变量与批量写入复用同一参数打包函数，因此一次改造覆盖全部入口。

查询层的参数绑定校验原先在 `type_compatible` 中未包含 `Value::Blob` 与 `DataType::Blob` 的匹配，导致 BLOB 参数被误判为类型不符；本次一并补齐并补单元测试，使 BLOB 参数可以端到端执行。

### 3.3 动态扩展管理

五端 `Session` 补齐 5 个 C 函数：

| 语义 | C API | 统一方法命名 |
|---|---|---|
| 装载扩展库 | `linkrs_load_extension` | `load_extension(path)` / `loadExtension(path)` / `LoadExtension(path)` |
| 卸载扩展 | `linkrs_unload_extension` | `unload_extension(name)` 等 |
| 重载扩展 | `linkrs_reload_extension` | `reload_extension(name)` 等，返回布尔值表示实际是否重载 |
| 列举扩展 | `linkrs_list_extensions` | `list_extensions()` 等，返回解析后的 JSON 列表 |
| 安装扩展 | `linkrs_install_extension` | `install_extension(source)` 等，返回注册名（空指针时为 `None`/`nil`） |

### 3.4 繁忙处理器

五端补齐 7 个 C 函数。Python/JS/Go/Java 提供 `BusyHandler` 句柄类（创建、`handle`、`is_timeout`、`retry_count`、`elapsed_ms`、`reset`、`close`，Python/JS/Java 支持上下文/自动释放，Go 带终结器兜底）；R 提供函数族：

- `linkrs_busy_handler(timeout_ms)` 创建并返回带 finalizer 的句柄；
- `linkrs_busy_handler_free(handler)`、`linkrs_busy_handler_closed(handler)`；
- `linkrs_busy_handler_handle(handler)`（返回逻辑值：是否继续等待）；
- `linkrs_busy_handler_is_timeout(handler)`；
- `linkrs_busy_handler_retry_count(handler)`；
- `linkrs_busy_handler_elapsed_ms(handler)`；
- `linkrs_busy_handler_reset(handler)`。

沿用 C API 语义：引擎不会自动调用繁忙处理器，调用方在自身重试循环中驱动；取消仍通过既有 `interrupt` / `kill_transaction` 完成。

## 四、阶段四：回调能力设计与边界

UDF/聚合/执行上下文（8 个符号）以及 `trace`、`commit_hook`、`rollback_hook`、`update_hook`（4 个符号）本次不提供各语言高层回调封装，原因与设计如下，能力矩阵中明确标为暂不支持。

### 4.1 回调 ABI 与共性约束

- 标量/聚合回调签名为 C 函数指针，携带 `linkrs_context_t*`、`argc`、`argv`；执行上下文只在回调期间借用有效，出参只能通过 `linkrs_context_set_result/set_error` 写回。
- 参数与返回值通过 `linkrs_value_t` 穿越；当前 C 侧对复杂值（列表/映射/点/边/路径）只传空指针占位，可安全跨语言传递的是空、布尔、整数、浮点、字符串及（按字节复制的）二进制。
- `user_data` 是裸指针，生命周期由调用方保证；`x_destroy` 在当前 C API 实现中被忽略，函数随会话销毁而释放，因此回调存活期应与会话或其显式注销操作绑定。
- 回调在查询执行线程内被同步调用，可能出现在非创建线程；回调内不得再次进入同一会话执行查询。C 侧对 panic 的隔离规则不覆盖宿主语言异常，宿主必须自行捕获并转换为 `linkrs_context_set_error`。
- 钩子/跟踪均返回/传递裸指针与字符串：提交钩子返回非零会否决提交；更新钩子传递操作类型、库、表、rowid；`linkrs_trace` 传 NULL 即卸载。

### 4.2 分语言风险与建议桥接

| 语言 | 主要风险 | 建议桥接方式 |
|---|---|---|
| Python | GIL 与回调引用生命周期；`ctypes` 回调异常不能穿越 C | 每会话维护回调注册表保存 `CFUNCTYPE` 引用与 `user_data` 句柄号；回调内捕获异常并 `set_error`；注销/关闭会话时清空 |
| JavaScript | `node:ffi` 回调能力与版本依赖；单线程事件循环但引擎可能在调用线程回调 | 先确认运行时的函数指针/回调支持；仅允许会话线程同步回调，禁用重入；回调值以数字/Buffer 拷贝 |
| Go | cgo 规则禁止传递 Go 指针；回调可能来自 C 线程，需稳定句柄表 | 使用 `//export` C 桥接函数与全局 `sync.Map` 句柄表，`user_data` 只存整数句柄；参数逐个复制，异常转为错误文本；依赖运行时对 C→Go 回调的栈切换 |
| Java | JNI 回调需全局引用、异常挂起与线程附加 | C 侧按 `user_data` 保存 `jobject` 全局引用；回调内 `GetEnv`/必要时 `AttachCurrentThread`，调用静态分发方法，检查并清理挂起异常，再写回错误文本 |
| R | R API 非线程安全且严禁从引擎线程重入；`RAWSXP`/SEXP 保护复杂 | 仅支持同线程同步回调并使用 `R_tryEval` 等保护机制；跨线程回调无法安全实现，建议长期标记不支持 |

### 4.3 后续落地顺序

若要实现，应先改造 C API 的 `x_destroy` 生命周期与 `user_data` 注销语义，再选择单语言试点（建议 Python），以端到端标量函数、聚合与四类回调测试验证线程与异常隔离后，再逐语言推进。在此之前，五端文档与能力矩阵统一标注“回调类能力暂不支持”，避免与真实能力不符。

## 五、验证与交付

- Rust 侧：`cargo build --features c_api` 与完整特性 `cargo build --features c_api,fulltext,migration,vector-qdrant`（环境安装 protoc 27.3 后）均可编译；`cargo test --test c_api_header_consistency` 校验头文件与导出符号一致；`cargo test -p linkrs-api --features c_api config`（桩函数）与 `--features c_api,vector-qdrant config`（真实现路径）均通过；`cargo test -p linkrs-query --lib fusion` 覆盖融合契约（含 BLOB 参数类型校验用例）；`cargo test -p vector-client` 88 个用例全部通过。另 `fulltext` 单独启用（无 `vector`）时的既有条件编译缺陷与 `vector-qdrant` 的 simvec API 漂移已按 2.1.1 节修复。
- Python：新增冒烟测试覆盖逐格访问器、空值判断、BLOB 参数、扩展管理错误路径、繁忙处理器生命周期与 R 版本无关的文档一致性；`python -m unittest discover -s tests` 通过。
- Go：新增相同覆盖的测试并执行 `go test ./...`。
- Java：补充 JNI 入口、Java 包装与测试，先执行 `scripts/build-native.sh`，再运行 `mvn test`。本环境仅装有 JDK 20，验证时以 `-Dmaven.compiler.release=20` 覆盖 pom 中的 release 21；代码未使用 Java 21 专有语法。
- JavaScript：`node --check` 校验语法并补 `npm test` 用例（依赖支持 `node:ffi` 的 Node 运行时）。
- R：由于本环境未安装 R，按既有代码模式补齐 C 桥接、R 包装、导出与文档主题，静态核对注册表与 NAMESPACE 一致。
- 完成后基于 `git diff` 生成统一补丁文件，包含全部源码、文档、测试与设计文档变更。
