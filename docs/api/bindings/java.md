# Java 绑定

目录 `bindings/java`（Maven，`io.linkrs`），JNI 薄桥接，
只发布纯 Java 代码，需 C 工具链与 JDK。

## 前置要求

```shell
cargo build --features c_api
sh bindings/java/scripts/build-native.sh
```

完整能力使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`（需 `protoc`）。
桥接加载器（`NativeLib`）按系统属性（`-Dlinkrs.jni.lib=<path>`）、
环境变量（`LINKRS_JNI_LIB`）、工作区构建产物、系统库路径的顺序定位桥接库，
并预加载 `LINKRS_LIB` 指定的 Rust 动态库；
绑定、桥接库、动态库三者保持同一检出。

## 用法

```java
import io.linkrs.Database;
import io.linkrs.Result;
import io.linkrs.Session;
import io.linkrs.Transaction;

try (Database db = Database.openMemory()) {
    db.createSpace("g");
    try (Session session = db.session()) {
        session.useSpace("g");
        try (Result result = session.execute("SHOW SPACES")) {
            System.out.println(result.rows());
        }
        try (Transaction txn = session.begin()) {
            txn.execute("SHOW SPACES");
            txn.commit();
        }
    }
}
```

所有句柄类实现 `AutoCloseable`，支持 try-with-resources 与可重复关闭。

## API 一览

- `Config`：`create/forFile/memory/close`，`setCacheSize/setTimeout/setReadOnly/
  setCreateIfMissing/setEnableWal/setCheckpointOnClose/setSyncMode/
  setVectorEnabled/setVectorLocalDir/setVectorQdrant/isMemory/getPath`。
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
  `executionTimeMs/rowsScanned`、`rows/row`、`cellIsNull`、
  `getInt/getFloat/getBool/getString/getBlob` 及 `*ByIndex` 变体。
- `Batch`、`Statement`：批量写入与预处理语句全套方法。
- `BusyHandler`（`BusyHandler.java`）：实现 `AutoCloseable`，提供
  `handle/isTimeout/retryCount/elapsedMs/reset/close/isClosed`，由 `Cleaner` 兜底。
- 错误：`LinkrsError` 基类与
  `BusyError/ReadonlyError/NotFoundError/SchemaError/ConstraintError/TypeMismatchError/MisuseError`
  （`Json` 工具类负责信封解析）。
- JNI 桥接（`src/main/c/linkrs_jni.c`）：覆盖上述全部能力，
  含参数打包（`byte[]` 作为 BLOB）、逐格访问器、扩展管理与繁忙处理器入口。

## 查询参数

参数支持空、布尔、整数、浮点、字符串与 `byte[]`（BLOB，`types=10`）；
文本统一以 UTF-8 `byte[]` 穿越 JNI。支持 `createFunction`、`createAggregate`（均提供带 `Runnable destroy` 的重载，删除/覆盖/会话关闭时触发）、`deleteFunction` 与 `setTrace/setCommitHook/setRollbackHook/setUpdateHook`，通过 `FunctionContext` 访问参数与结果；回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 `byte[]`，复杂值会在 `FunctionContext.arg/args` 抛出 `MisuseError`。聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），
见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。

## 测试

```shell
cd bindings/java && mvn -o test       # 需先 sh scripts/build-native.sh
```
