# JavaScript 绑定

目录 `bindings/js`，包名 `linkrs`，基于实验性 `node:ffi`（需使用提供该模块的
Node.js 构建并以 `--experimental-ffi` 启动；标准 Node.js 发行版不包含此模块），
零依赖，只发布纯 JavaScript 代码，并提供 `src/index.d.ts` 类型声明。

## 前置要求

```shell
cargo build --features c_api
export LINKRS_LIB=/path/to/liblinkrs.so   # 可选，默认搜 target/debug|release
node --experimental-ffi ...
```

完整能力使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`（需 `protoc`）。
`src/native.js` 定位规则与 Python 一致；找不到抛 `LinkrsError` 并列出尝试过的路径。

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

所有句柄类支持显式资源管理（`using` 声明）与可重复调用的 `close()`，
并暴露 `closed` 属性。

## API 一览（`src/database.js`）

- `Config`：`create/forFile/memory`、`setCacheSize/setTimeout/setReadOnly/
  setCreateIfMissing/setEnableWal/setCheckpointOnClose/setSyncMode/
  setVectorEnabled/setVectorLocalDir/setVectorQdrant`、`isMemory/getPath/close`。
- `Database`：`open/openMemory/openWithConfig/libversion/close`、错误码/文本、
  `session`、空间/标签/边类型增删查、`getConfigValue/updateConfigValue/
  resetConfigValue/bulkUpdateConfig`、`overview/exportToFile`、`killTransaction`、
  `transactionCount/transactionList/transactionMetrics`、
  `labelVersionHistory/appliedVersions`、`migrationPlan/migrationExecute/migrationRollback`。
- `Session`：`useSpace/currentSpace`、`execute/executeParams/executeNamedParams/
  executeWithVariables`、`validateQuery/explainQuery`、`statistics`、
  `begin/beginReadonly/beginWithConfig`、`setAutocommit/getAutocommit`、
  `busyTimeout/busyTimeoutGet`、`interrupt/clearInterrupt/isInterrupted`、
  `changes/totalChanges/lastInsertVertexId/lastInsertEdgeId`、`batch/prepare`、
  `setVariable/getVariable/removeVariable/variables`、
  `fulltextSearch/hybridSearch/vectorCreateIndex/vectorDropIndex/vectorSearch`、
  `exportResultToFile`、`loadExtension/unloadExtension/reloadExtension/
  listExtensions/installExtension`。
- `Transaction`：`execute/executeParams/executeNamedParams/executeWithVariables`、
  `commit/rollback`、`savepoint/releaseSavepoint/rollbackToSavepoint`、
  `info/listSavepoints/findSavepoint`。
- `Result`：`columnCount/rowCount/columnNames/columnType/columnTypes`、
  `executionTimeMs/rowsScanned`、`rows/row(index)`、`cellIsNull`、
  `getInt/getFloat/getBool/getString/getBlob` 及 `*ByIndex` 变体。
- `Batch`：`addVertex/addVertices/addEdge/addEdges/execute`、
  `verticesInserted/edgesInserted/bufferedVertices/bufferedEdges/result`。
- `Statement`：`bind/bindMany/clearBindings/reset/execute/executeUpdate/
  paramCount/paramName/paramNames/executeRepeated/query`。
- `BusyHandler`：`handle/isTimeout/retryCount/elapsedMs/reset/close`，
  支持 `using`。

## 查询参数与错误

参数支持空、布尔、整数、浮点、字符串、BigInt，以及 `Buffer`/`Uint8Array`（BLOB）；
复杂值走 JSON 文本。错误类位于 `src/errors.js`，与 Python 同样的七组具名加基类划分。
支持 `createFunction`、`createAggregate`、`deleteFunction`、`setTrace/setCommitHook/setRollbackHook/setUpdateHook` 与 `FunctionContext`（`FunctionContext` 同时从包入口与 `src/database.js` 导出）；回调依赖 `node:ffi` 运行时函数指针能力，缺失时抛出明确的 `LinkrsError`。回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 BLOB，复杂值会抛出 `MisuseError`。聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。

## 测试

```shell
cd bindings/js && npm test
```
