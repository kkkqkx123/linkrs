# Linkrs Java 绑定

基于 JNI 薄桥接层的嵌入式直调绑定。调用者先构建动态库与桥接库并指定路径，本包只发布纯 Java 代码；启用 C 工具链与 JDK 头文件为前置要求。

## 前置要求

```shell
cargo build --features c_api

完整能力（全文、迁移、Qdrant 向量后端）使用 `cargo build --features c_api,fulltext,migration,vector-qdrant`，需要 `protoc`；未启用对应特性时符号仍可调用但返回 `LINKRS_NOT_IMPLEMENTED`。
sh bindings/java/scripts/build-native.sh
```

桥接加载器按系统属性（`-Dlinkrs.jni.lib=<path>`）、环境变量（`LINKRS_JNI_LIB`）、工作区构建产物、系统库路径的顺序定位桥接库，并预加载 `LINKRS_LIB` 指定的 Rust 动态库。调用者保持绑定、桥接库、动态库三者来自同一检出。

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

文件数据库用 `Database.open(path)`，配置文件打开用 `Config.create()`、`Config.forFile(path)`、`Config.memory()` 配合 `Database.openWithConfig(config)`。所有句柄类实现 `AutoCloseable`，支持 try-with-resources 写法与可重复关闭。

## 范围

覆盖 C API 全部业务能力（含回调类）：数据库/配置/运行时配置、会话与查询（含命名参数、会话变量、自动提交、繁忙超时、中断与统计）、事务与保存点、结果集 JSON 与逐格访问器、模式、批量写入器、预处理语句、全文/混合/向量检索、迁移与版本历史、扩展管理以及繁忙处理器（`BusyHandler`）。查询参数支持空、布尔、整数、浮点、字符串与 `byte[]`（BLOB）；文本统一以 UTF-8 字节穿越 JNI，复杂值走 JSON。

支持标量 UDF、聚合注册（均提供带 `Runnable destroy` 的重载，删除/覆盖/会话关闭时触发）、执行上下文与 trace/commit/rollback/update 钩子；聚合 UDF 可在 SQL 聚合查询中执行（由流式聚合节点按名分发 step/final，不参与部分聚合拆分与溢写），详见 `docs/plan/linkrs-bindings-callbacks-and-parity.md`。回调参数仅支持标量（空/布尔/整数/浮点/字符串）与 `byte[]`，复杂值会在 `FunctionContext.arg/args` 抛出 `MisuseError`。

错误映射与其它绑定一致：高频主码抛出具名异常（`BusyError`、`ReadonlyError`、`NotFoundError`、`SchemaError`、`ConstraintError`、`TypeMismatchError`、`MisuseError`），其余降级为 `LinkrsError` 基类并保留数字码与 `getCode()` 访问，另提供 `isNotFound` 系列与 `codeOf` 辅助判断。

## 资源与线程

子对象持有父引用，父先关闭则子调用报误用异常，回收器提供兜底。会话方法互斥串行化，会话不得跨线程并发共享。

## 测试

```shell
cd bindings/java && mvn -o test
```

冒烟测试覆盖建模、写入、查询、事务、保存点、错误映射全链路，另加重复关闭用例。
