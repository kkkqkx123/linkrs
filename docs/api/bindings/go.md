# Go 绑定

目录 `bindings/go`，模块 `github.com/kkkqkx123/linkrs/bindings/go`，
cgo 薄封装，只发布纯 Go 代码，需 C 工具链。

## 前置要求

```shell
cargo build --features c_api
```

完整能力使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`（需 `protoc`）。
编译期与运行期搜索路径默认指向工作区 `target/debug` 与 `target/release` 下的
`liblinkrs`，保持绑定与动态库来自同一检出（见 `database.go` 头部 cgo 段与 `doc.go`）。

## 用法

```go
import linkrs "github.com/kkkqkx123/linkrs/bindings/go"

db, err := linkrs.OpenMemory()
if err != nil {
    panic(err)
}
defer db.Close()

if err := db.CreateSpace("g", 1, 1, nil, nil); err != nil {
    panic(err)
}
session, err := db.Session()
if err != nil {
    panic(err)
}
defer session.Close()

if err := session.UseSpace("g"); err != nil {
    panic(err)
}
result, err := session.Execute("SHOW SPACES")
if err != nil {
    panic(err)
}
defer result.Close()
```

## API 一览（`database.go`）

- `Config`：`NewConfig/ConfigForFile/MemoryConfig/Close/Closed`，`SetCacheSize/SetTimeout/
  SetReadOnly/SetCreateIfMissing/SetEnableWAL/SetCheckpointOnClose/SetSyncMode/
  SetVectorEnabled/SetVectorLocalDir/SetVectorQdrant/IsMemory/GetPath`。
- `Database`：`Open/OpenMemory/OpenWithConfig/Close/Closed`、
  `LastCode/LastMessage/LibVersion`、`Session`、空间/标签/边类型增删查、
  `GetConfigValue/UpdateConfigValue/ResetConfigValue/BulkUpdateConfig`、
  `Overview/ExportToFile`、`KillTransaction/TransactionCount/TransactionList/TransactionMetrics`、
  `LabelVersionHistory/AppliedVersions`、`MigrationPlan/MigrationExecute/MigrationRollback`。
- `Session`：`UseSpace/CurrentSpace`、`Execute/ExecuteParams/ExecuteNamedParams/
  ExecuteWithVariables`、`ValidateQuery/ExplainQuery`、`Statistics`、
  `Begin/BeginReadonly/BeginWithConfig`、`SetAutocommit/GetAutocommit`、
  `BusyTimeout/BusyTimeoutGet`、`Interrupt/ClearInterrupt/IsInterrupted`、
  `Changes/TotalChanges/LastInsertVertexID/LastInsertEdgeID`、`NewBatch/Prepare`、
  `SetVariable/GetVariable/RemoveVariable/Variables`、
  `FulltextSearch/HybridSearch/VectorCreateIndex/VectorDropIndex/VectorSearch`、
  `ExportResultToFile`、`LoadExtension/UnloadExtension/ReloadExtension/
  ListExtensions/InstallExtension`。
- `Result`：`ColumnCount/RowCount/ColumnNames/ColumnType/ColumnTypes`、
  `ExecutionTimeMs/RowsScanned`、`Rows/Row(index)`、`CellIsNull`、
  `GetInt/GetFloat/GetBool/GetString/GetBlob` 及 `*ByIndex` 变体。
- `Transaction`：`Execute/ExecuteParams/ExecuteNamedParams/ExecuteWithVariables`、
  `Commit/Rollback`、`Savepoint/ReleaseSavepoint/RollbackToSavepoint`、
  `Info/ListSavepoints/FindSavepoint`。
- `Batch` 与 `Statement`：批量写入与预处理语句全套方法。
- `BusyHandler`：`NewBusyHandler`、`Close/Closed/Handle/IsTimeout/RetryCount/
  ElapsedMs/Reset`，带终结器兜底。

参数打包 `packValues` 支持空、布尔、整数、浮点、字符串，以及 `[]byte`（BLOB）；
复杂值走 JSON。错误见 `errors.go`（七组具名 + 基类保留数字码，另有 `IsNotFound`
系列与 `CodeOf`、`ExtendedOf`）。支持 `CreateFunction`、`CreateAggregate`、`DeleteFunction` 与 `SetTrace/SetCommitHook/SetRollbackHook/SetUpdateHook`，通过 `FunctionContext` 读写上下文（含 `UserData()`）；回调 panic 会转为错误文本，复杂回调参数会返回明确错误。聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），
见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。

## 测试

```shell
cd bindings/go && go test ./...
```
