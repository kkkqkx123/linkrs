# Linkrs JavaScript 绑定

基于 `node:ffi`（实验特性）的嵌入式直调绑定，零依赖。调用者先构建动态库并指定路径，本包只发布纯 JavaScript 代码。

> 运行时要求：必须使用提供实验性 `node:ffi` 模块（含 `dlopen` 及回调函数指针支持）的 Node.js 构建，并以 `--experimental-ffi` 启动。标准 Node.js 发行版（如 v22.24.0）不包含 `node:ffi`，此时导入会抛出明确的 `LinkrsError`。

## 前置要求

```shell
cargo build --features c_api
```

完整能力（全文、迁移、Qdrant 向量后端）使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`，需要 `protoc`；未启用对应特性时符号仍可调用但返回 `LINKRS_NOT_IMPLEMENTED`。


默认在仓库 `target/debug` 或 `target/release` 下查找 `liblinkrs`；也可用环境变量显式指定：

```shell
export LINKRS_LIB=/path/to/liblinkrs.so
```

找不到动态库时抛出 `LinkrsError` 并列出尝试过的路径。

## 用法

```js
import { Database } from "linkrs";

using db = Database.openMemory();
db.createSpace("g");
using session = db.session();
session.useSpace("g");
using result = session.execute("SHOW SPACES");
console.log(result.rows());
using txn = session.begin();
txn.execute("SHOW SPACES");
txn.commit();
```

所有句柄类支持显式资源管理（`using` 声明）与可重复调用的 `close()`，并暴露 `closed` 属性。

## 范围

覆盖 C API 全部业务能力（含回调类）：数据库/配置/运行时配置、会话与查询（含命名参数、会话变量、自动提交、繁忙超时、中断与统计）、事务与保存点、结果集 JSON 与逐格访问器、模式、批量写入器、预处理语句、全文/混合/向量检索、迁移与版本历史、扩展管理以及繁忙处理器（`BusyHandler`）。查询参数支持空、布尔、整数、浮点、字符串、BigInt 以及 `Buffer`/`Uint8Array`（BLOB）；复杂值走 JSON。包内附 `src/index.d.ts` 类型声明。

支持标量 UDF、聚合注册、执行上下文与 trace/commit/rollback/update 钩子；`FunctionContext` 同时从包入口与 `src/database.js` 导出。聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 BLOB，复杂值会抛出 `MisuseError`。

错误为两级：主码决定异常大类（`BusyError`、`ReadonlyError`、`NotFoundError`、`SchemaError`、`ConstraintError`、`TypeMismatchError`、`MisuseError`，其余归入 `LinkrsError`），扩展码与错误位置作为异常属性保留。

## 资源与线程

子对象持有父引用，父先关闭则子调用报误用异常。会话不得跨线程（Worker）并发共享，每个线程使用独立会话。

## 测试

```shell
cd bindings/js && npm test
```

冒烟测试覆盖建模、写入、查询、事务、保存点、错误映射全链路。
