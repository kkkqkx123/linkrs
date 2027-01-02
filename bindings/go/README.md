# Linkrs Go 绑定

基于 cgo 的嵌入式直调薄封装。调用者先构建动态库并指定路径，本包只发布纯 Go 代码；启用 cgo 与 C 工具链为前置要求。

## 前置要求

```shell
cargo build --features c_api
```

完整能力（全文、迁移、Qdrant 向量后端）使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`，需要 `protoc`；未启用对应特性时符号仍可调用但返回 `LINKRS_NOT_IMPLEMENTED`。


编译期与运行期搜索路径默认指向仓库 `target/debug` 与 `target/release` 下的 `liblinkrs`，调用者保持绑定与动态库来自同一检出。

## 用法

```go
package main

import (
    "fmt"

    linkrs "github.com/kkkqkx123/linkrs/bindings/go"
)

func main() {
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
    rows, err := result.Rows()
    if err != nil {
        panic(err)
    }
    fmt.Println(rows)
}
```

文件数据库用 `Open(path)`，配置文件打开用 `NewConfig`、`ConfigForFile`、`MemoryConfig` 配合 `OpenWithConfig`。

## 范围

覆盖 C API 全部业务能力（含回调类）：数据库/配置/运行时配置、会话与查询（含命名参数、会话变量、自动提交、繁忙超时、中断与统计）、事务与保存点、结果集 JSON 与逐格访问器、模式、批量写入器、预处理语句、全文/混合/向量检索、迁移与版本历史、扩展管理以及繁忙处理器（`BusyHandler`）。查询参数支持空、布尔、整数、浮点、字符串以及 `[]byte`（BLOB）；复杂值走 JSON。

支持标量 UDF、聚合注册、执行上下文（含 `UserData()`）与 trace/commit/rollback/update 钩子；聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 BLOB，复杂值会返回错误。

错误映射与 Python、JavaScript 绑定一致：高频主码返回具名包装错误，其余降级为 `LinkrsError` 基类并保留数字码，另提供 `IsNotFound` 系列与 `CodeOf`、`ExtendedOf` 辅助判断。

## 资源与线程

子对象持有父引用，父先关闭则子调用报误用错误。`Close` 可重复调用并有终结器兜底。会话内部以读写锁串行化，不同 goroutine 应优先使用独立会话。

## 测试

```shell
cd bindings/go && go test ./...
```

冒烟测试覆盖建模、写入、查询、事务、保存点、错误映射全链路，另加重复关闭用例。
