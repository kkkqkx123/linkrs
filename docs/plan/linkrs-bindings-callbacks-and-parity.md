# Linkrs 多语言绑定回调与能力补齐设计方案

日期：2027-01-02。基线提交：`e997391`（`update binding 2`）。
范围：`crates/linkrs-query`、`crates/linkrs-core`、`crates/linkrs-api`、`include/linkrs.h`，以及 `bindings/python`、`bindings/go`、`bindings/java`、`bindings/js`、`bindings/r` 的配套修改、测试和文档。

## 一、现状结论

五个绑定（Python、JavaScript、Go、Java、R）都是对 C API 的嵌入式薄封装。`include/linkrs.h` 当前声明 172 个导出函数，五端各自覆盖 159–160 个符号；唯一系统性缺口是 12 个回调类符号：

- UDF/聚合/上下文 8 个：`linkrs_create_function`、`linkrs_create_aggregate`、`linkrs_delete_function`、`linkrs_context_arg_count`、`linkrs_context_get_arg`、`linkrs_context_result_type`、`linkrs_context_set_result`、`linkrs_context_set_error`
- 跟踪与钩子 4 个：`linkrs_trace`、`linkrs_commit_hook`、`linkrs_rollback_hook`、`linkrs_update_hook`

分析发现，问题不只是“绑定未封装”：

1. `x_destroy` 在 C API 实现中被忽略。
2. `linkrs_delete_function` 是空实现，没有注销函数。
3. 自定义函数实际注册到全局函数注册表，会话关闭时不清理，存在跨会话残留。
4. 聚合回调只能注册，查询引擎没有自定义聚合的求值分发路径。
5. 回调值转换不完整：`core_value_to_linkrs` 未覆盖 `Value::Blob` 及复杂值；`convert_c_value_to_rust` 只支持标量 + BLOB，复杂值回落为 `NULL`。
6. 标量/聚合回调没有获取 `user_data` 的 C 入口，Go/Java/R 这类需要静态 C 入口分发的语言无法定位到具体回调。
7. 五端绑定没有统一关闭状态 API；Go 参数打包不支持常见整数/浮点宽度；五端都没有类型化的复杂参数通道。
8. 绑定测试停留在冒烟级别，且仓库没有绑定构建/测试 CI。

## 二、目标与边界

目标：

- 在 C API 层补齐 UDF 回调生命周期、注销语义、`x_destroy`、`user_data` 读取和回调值转换。
- 五端绑定补齐标量 UDF、聚合注册、执行上下文、trace 与三类会话钩子。
- 统一关闭状态查询接口，补齐可实际使用的参数类型覆盖，并在无法使用复杂参数时给出明确错误。
- 补充五端测试、类型声明、文档和本地验证脚本。

边界：

- 复杂值（`LIST/MAP/VERTEX/EDGE/PATH`）的 C ABI 仍无跨语言内存布局，本次保持“标量 + BLOB 可跨回调；复杂值走 JSON 接口”的口径，不新增 C ABI 结构。
- 自定义聚合的计算仍依赖查询引擎后续为聚合节点增加按名分发；本次完成注册、销毁、绑定 API 与错误信息，不扩展聚合执行计划。
- 跨线程回调仍受语言运行时限制，R 仅支持同线程同步回调。

## 三、阶段一：C API 回调基础设施

### 3.1 `user_data` 读取与值转换

- 在 `crates/linkrs-api/src/embedded/c_api/function.rs` 新增导出函数 `linkrs_context_user_data(context)`，返回回调注册时的 `user_data` 指针。
- 同步补充 `include/linkrs.h` 与 `docs/api/c_api/function.md`。
- `core_value_to_linkrs` 增加 `Value::Blob`，回调参数可收到二进制借用视图；`core_value_to_linkrs_type` 同步返回 `LINKRS_BLOB`。
- C 回调调用点增加 `catch_unwind` 隔离，回调 panic 转为函数执行错误。

### 3.2 注销与析构

- `CustomFunction` 持有共享析构句柄；`x_destroy` 在函数被删除、被同名覆盖或会话关闭时执行一次。
- `FunctionRegistry::unregister_custom` 返回被移除的函数，使调用方可以在释放注册表写锁后再触发析构回调，避免在锁内调用宿主代码。
- `LinkrsSessionHandle` 记录本会话注册的函数名，`linkrs_session_close` 逐个注销；`linkrs_delete_function` 真正注销并在不存在时返回 `LINKRS_NOTFOUND`。
- 修正 `argc = -1` 变参函数的元数据：`arity` 记为 0，`is_variadic` 为真，避免把 `-1 as usize` 当成最大参数个数。

### 3.3 钩子与跟踪

- `linkrs_trace`、`linkrs_commit_hook`、`linkrs_rollback_hook`、`linkrs_update_hook` 的既有 C 语义保持不变，绑定侧负责保存回调引用、分发与异常转错误文本。

## 四、阶段二：Python 绑定

- 新增 `FunctionContext`：`arg_count`、`arg(index)`、`args()`、`result_type()`、`set_result(value)`、`set_error(message)`。
- `Session` 新增 `create_function`、`create_aggregate`、`delete_function`、`set_trace`、`set_commit_hook`、`set_rollback_hook`、`set_update_hook`。
- 会话内部保存 `CFUNCTYPE` 引用和 `user_data` 令牌表，回调返回后由绑定写回结果；回调异常捕获后经 `context_set_error` 回传。
- 关闭会话或显式传入 `None` 卸载钩子时清理注册表引用。
- 补齐 `closed` 属性。

## 五、阶段三：Go 绑定

- `Session` 增加 `CreateFunction`、`CreateAggregate`、`DeleteFunction`、`SetTrace`、`SetCommitHook`、`SetRollbackHook`、`SetUpdateHook`。
- 使用 cgo `//export` C 入口 + 全局 `sync.Map` 句柄表；`user_data` 存放 C 分配的回调句柄，C 侧 `x_destroy` 回调清理句柄和映射。
- `FunctionContext` 提供 `ArgCount`、`Arg`、`Args`、`ResultType`、`SetResult`、`SetError`。
- 回调内发生 panic 时恢复并转为 `SetError`，不向 C 传播。
- 参数打包补充 `int8/int16/int32/int64/uint8/uint16/uint32/uint64/float32/float64` 等常见数值类型。

## 六、阶段四：Java 绑定

- 新增 `CallbackRegistry`（id → 回调对象）与 `FunctionContext`。
- `Session` 增加 `createFunction`、`createAggregate`、`deleteFunction`、`setTrace`、`setCommitHook`、`setRollbackHook`、`setUpdateHook`。
- JNI 桥接增加 `JNI_OnLoad` 保存 `JavaVM`、回调分发入口与上下文读写 native 方法；回调异常在 Java 侧捕获并写入 `context_set_error`。
- 保持所有句柄 `AutoCloseable` 与重复关闭语义。

## 七、阶段五：JavaScript 与 R 绑定

### 7.1 JavaScript

- 在不假设 `node:ffi` 回调 API 具体形态的前提下，提供与其余绑定同名的会话方法；通过运行时可用的回调构造器创建函数指针，回调注册表保存引用并在关闭时释放。
- 运行时缺少回调能力时抛出明确的 `LinkrsError`，不静默失败。

### 7.2 R

- 仅在 C 桥接内提供“同线程同步回调”：注册时保存 R 函数与销毁函数，回调期间用 `R_tryEval` 执行并转换错误；标量回调接收参数列表并返回值，聚合 step 接收参数列表、final 无参返回聚合值（闭包环境共享状态）。
- 提供 `linkrs_create_function`、`linkrs_create_aggregate`、`linkrs_delete_function`、`linkrs_set_trace`、`linkrs_set_commit_hook`、`linkrs_set_rollback_hook`、`linkrs_set_update_hook`；跨线程回调明确不支持。

## 八、阶段六：一致性与文档

- 五端句柄统一提供关闭状态查询：Python `closed` 属性、Go `Closed()`、Java `isClosed()`、R `linkrs_*_closed`、JS `closed` 属性。
- 统一参数校验：不支持的参数类型明确报误用错误；Go 扩展数值类型覆盖。
- 更新五端 README、`docs/api/bindings/*`、能力矩阵和 `docs/api/c_api/function.md`。
- 新增本地验证脚本 `scripts/ci/bindings-smoke.sh`，按可用工具链依次运行五端测试。

## 九、验证

- `cargo test --test c_api_header_consistency`
- `cargo test -p linkrs-api --features c_api function`（新增 UDF/删除/析构/context 测试）
- `cargo build --features c_api`
- `cd bindings/python && python -m unittest discover -s tests`
- `cd bindings/go && go test ./...`
- `cd bindings/java && sh scripts/build-native.sh && mvn -o test`
- `cd bindings/js && node --check ...`
- R 环境若不可用，静态核对 `NAMESPACE`、`init.c` 注册表与 `man/linkrs.Rd`。
