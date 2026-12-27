# 前端与桌面应用错误处理统一化任务清单与修改方案

## 一、背景与现状

提交 `2a44e82` 与 `688b832` 已完成前端错误处理统一化的主体改造：建立了框架无关的 `api/errorCore.ts`、共享的 `api/errors.ts`、单一 `ApiError`、`utils/errorReport.ts` 与全局兜底，真实模式与预览模式共用同一套错误和鉴权逻辑。对照后端契约（`docs/api/web/error_handling.md`、`crates/linkrs-server/src/http/middleware/auth.rs`、`crates/linkrs-server/src/http/error.rs`）与桌面应用 `crates/linkrs-gpui` 的实现，仍存在以下缺口：

1. **前端流状态层覆盖错误码**：`stores/stream.ts` 在 `!outcome.doneReceived` 时忽略 `streamQuery` 已构造的 `outcome.streamError`，统一改写成 `STREAM_INTERRUPTED`；`catch` 分支也未复用 `toCodedApiError`。
2. **前端登录链路与内联展示未收敛**：`stores/connection.ts`、`routes/login/+page.svelte` 以及若干页面/组件仍直接读取 `err.message`，绕过 i18n 码映射与长度上限。
3. **前端错误码映射覆盖不足**：`utils/errorReport.ts` 的 `CODE_MESSAGE_KEYS` 未覆盖 `EXECUTION_ERROR`、`NO_SESSION`、`QUERY_CANCELLED`、`NOT_ELIGIBLE`、`STREAM_CANCELLED`、`STREAM_INTERRUPTED` 等常见码。
4. **共享客户端 `linkrs-client` 丢失结构化错误码**：`HttpClient::check_response` 把状态码、上下文与响应体拼接成单个字符串塞入 `ClientError::Http { status, message }`，后端 `{ error: { code, message } }` 的 `code` 无法被桌面端消费。
5. **桌面 SSE 完整性不足**：`crates/linkrs-client/src/sse.rs` 将 `error` 事件的 `code` 拼入字符串，并且不检查 `done` 标记，流被截断时会把部分行当作成功结果。
6. **桌面取消语义与错误类型不匹配**：`runtime::spawn_cancellable` 返回 `ClientError::Other("request cancelled")`，而 `ClientError::QueryCancelled` 在 GUI 中从未被匹配。
7. **桌面会话失效判定与前端不一致**：`connection_service::is_session_expired` 只认 `AuthError` 与 HTTP 401，漏掉 `403 + account_locked`，也未处理 `403 + password_change_required`；61 处视图重复「判失效 → 触发重连 → 直出错误文本」三段式。
8. **桌面展示口径碎片化**：14 个视图共 80 处 `error.to_string()` 直出英文原始后端消息，`Alert::error` 与 `Notification::error` 均无长度上限与去重（`gpui_kit::Notification` 支持 `id` 去重但未被使用）。

## 二、设计原则与明确不做的变更

- **契约来源唯一**：后端三种失败形态与 `unauthenticated` / `account_locked` / `password_change_required` 码表为唯一基准；401 一律视为会话不可复用，403 仅凭 `account_locked` 判定死会话，`password_change_required` 保留会话并路由到改密界面。
- **错误码端到端保真**：传输层、服务层、状态层、展示层之间不丢失 `status` 与 `code`，仅在确实缺失时补充兜底码。
- **受控取消不算故障**：前端 `AbortError` 透传、桌面 `ClientError::QueryCancelled` 单列，均不弹错误提示、不写失败错误卡片。
- **展示安全边界**：中文界面优先使用本地化文案，原始后端详情作为有界补充（默认截断 300 字符），同类错误按 code 去重，抑制死会话与改密场景的重复 Toast。
- **不为非幂等请求增加自动重试**：普通查询、迁移、文件传输保持由调用方 `AbortSignal` / `CancellationToken` 控制；仅保留监控统计与会话重连已有的退避机制。
- **遵循 `AGENTS.md`**：代码、注释、日志与错误信息使用英文；代码中不引用计划标识；文档使用中文；禁用 `unwrap`；不改动后端与 wire 契约、不修改 `openapi.json` 与 `schema.d.ts`、不引入向后兼容包袱。

## 三、完整任务清单与修改方案

### 任务一：前端流状态层错误码保真

- 目标文件：`frontend/src/lib/stores/stream.ts`
- 修改方案：
  - `!outcome.doneReceived` 分支优先使用 `outcome.streamError`，仅在其为空时构造 `STREAM_INTERRUPTED`；用 `toCodedApiError` 保证码存在。
  - `catch` 分支改用 `toCodedApiError(error, ..., 'STREAM_CONNECTION_ERROR')`，保留上层 `ApiError` 的 `status`/`code`/`cause`。
  - `onStreamError` 与 `onStatementEnd` 继续保留卡片首次错误优先语义，单语句 `outcome.streamError` 同步写入整体错误字段，避免双通道重复提示。
- 验收：流连接失败、读取中断、SSE 错误事件三类路径均保留原始 `code` 与 `status`。

### 任务二：前端登录链路与内联展示收敛

- 目标文件：`frontend/src/lib/stores/connection.ts`、`frontend/src/routes/login/+page.svelte`、`frontend/src/routes/(app)/data-browser/+page.svelte`、`frontend/src/routes/(app)/users/+page.svelte`、`frontend/src/routes/(app)/sessions/+page.svelte`、`frontend/src/lib/components/business/monitoring/FreezePanel.svelte`、`frontend/src/lib/components/business/monitoring/RunningQueriesPanel.svelte`、`frontend/src/lib/stores/cursor.ts`、`frontend/src/lib/stores/console.ts`、`frontend/src/lib/stores/monitoring.ts`
- 修改方案：
  - 登录失败的内联文案改用 `describeError`（必要时配合 `describeErrorCode`），不再直接取 `err.message`。
  - 其余仍以 `err instanceof Error ? err.message : t(...)` 写内联错误的页面统一改用 `describeError(err) ?? t(...)`。
  - 保留各页面持久展示所需的内联 `error` 状态，仅统一文案提取与安全边界。
- 验收：中文界面不再出现未截断的后端原始英文详情；登录失败文案受控。

### 任务三：前端错误码映射与文案补齐

- 目标文件：`frontend/src/lib/utils/errorReport.ts`、`frontend/messages/en.json`、`frontend/messages/zh.json`、`frontend/src/lib/api/errorCore.test.ts`
- 修改方案：
  - 在 `CODE_MESSAGE_KEYS` 补齐 `EXECUTION_ERROR`、`NO_SESSION`、`EMPTY_QUERY`、`QUERY_CANCELLED`、`STREAM_INTERRUPTED`、`STREAM_CANCELLED`、`NOT_ELIGIBLE`、`MISSING_RESULT`、`INVALID_VALUE` 等码，统一使用 `errors.code.*` 键；`describeErrorCode` 在未知码但存在 `status` 时回退到 `HTTP_<status>` 的本地化描述。
  - 同步补充 `messages/en.json` 与 `messages/zh.json` 的对应键。
  - 扩展 `errorCore.test.ts` 覆盖新增归一化路径与流式错误码保真。
- 验收：常见传输、业务与流错误码均有中英文案；核心单测通过。

### 任务四：共享客户端结构化错误契约

- 目标文件：`crates/linkrs-client/src/utils/error.rs`、`crates/linkrs-client/src/http_client.rs`、`crates/linkrs-client/src/sse.rs`
- 修改方案：
  - `ClientError::Http` 增加 `code: Option<String>` 字段，保留 `status` 与 `message`；`ClientError::http(status, message)` 维持兼容并置 `code: None`，新增 `ClientError::http_coded(status, code, message)`、`ClientError::code()` 与 `ClientError::status()` 访问器。
  - `HttpClient::check_response` 读取响应体并解析 `{ error: { code, message } }`、`{ error: "..." }`、`{ message }` 与纯文本；结构化 `code` 写入 `ClientError::Http`，仅把操作上下文作为前缀，纯文本详情截断至 300 字符，不把整段原始响应体无界塞进 UI 文案。
  - `sse.rs` 的 `SseParser` 增加 `done_seen: bool` 与结构化的 `stream_error: Option<(String, String)>`：`error` 事件解析 `code` 与 `message`；`finish()` 在存在错误事件时返回 `ClientError::StreamError { code, message }`，在未收到 `done` 时返回 `ClientError::StreamError { code: "STREAM_INTERRUPTED", ... }`，正常完成才返回 `QueryResult`。
  - 新增 `ClientError::StreamError { code, message }` 并更新 `code()` 映射；同步更新 `sse.rs` 与 `http_client.rs` 的单元测试。
- 验收：后端鉴权码、通用 HTTP 错误与 SSE 错误码在共享客户端层不再丢失；断流不再被误判为成功。

### 任务五：桌面取消语义与会话失效判定对齐

- 目标文件：`crates/linkrs-gpui/src/runtime.rs`、`crates/linkrs-gpui/src/services/connection_service.rs`、`crates/linkrs-gpui/src/connection/session_store.rs`
- 修改方案：
  - `runtime::spawn_cancellable` 的取消分支返回 `ClientError::QueryCancelled`，消除 `ClientError::Other("request cancelled")` 与未使用的 `QueryCancelled` 之间的分裂。
  - `connection_service::is_session_expired` 对齐后端契约：HTTP 401、鉴权 `AuthError`、HTTP 403 且 `code == "account_locked"`、或 `ClientError::AccountLocked` 视为会话失效；`password_change_required` 不失效会话，由 `AppState` 切换到改密视图。
  - 在 `connection_service` 增加供视图调用的 `is_password_change_required(&ClientError)`，并在 403 该码时设置 `AppState::must_change_password`，使会话中途被要求改密也能进入 `ChangePasswordView`。
  - 为上述判定补齐单元测试。
- 验收：401 与 403+`account_locked` 均触发会话恢复；`password_change_required` 进入改密流程且不触发重登风暴。

### 任务六：桌面统一错误展示入口与视图收敛

- 目标文件：新增 `crates/linkrs-gpui/src/error_report.rs`（并在 `main.rs`/`lib.rs` 注册模块）、`crates/linkrs-gpui/src/i18n.rs`、`crates/linkrs-gpui/messages/en.json`、`crates/linkrs-gpui/messages/zh.json`、`crates/linkrs-gpui/src/views/*.rs`、`crates/linkrs-gpui/src/connection/login_view.rs`
- 修改方案：
  - 新增 `describe_error(&ClientError, Locale) -> SharedString`：按 `ClientError` 与结构化 `code` 映射到本地化文案，未命中时回退到截断至 300 字符的错误详情，杜绝无界英文原文直出；`bounded_detail` 提供统一的字符数截断（不切分多字节字符）。
  - 新增 `report_error(&ClientError, title, window, cx)` 与 `error_notification(...)`：`Notification::error` 使用稳定 `id1` 键做同类替换去重，抑制 `QueryCancelled`、会话失效与改密场景的重复提示；`set_inline_error(&mut Option<SharedString>, error, cx)` 统一写入视图内联错误槽并跳过受控取消。
  - 新增 `handle_session_error(error, cx)` 集中处理会话失效（调用 `invalidate_session`）与 `password_change_required`（置位 `AppState::must_change_password` 切入改密视图），各视图不再重复判定。
  - 在 `views/*.rs` 中把 `error.to_string()` 统一替换为 `describe_error`/`set_inline_error`，错误 Toast 统一走 `report_error`；本地文件与 JSON 解析错误走 `report_plain_error`；登录视图保留凭据错误专属映射并通过 `error_notification` 去重。
  - 补充 `error_report.rs`、`connection_service.rs` 单元测试覆盖码映射、截断、通知键与三种会话失效/改密判定。
- 验收：桌面内联错误与 Toast 口径与前端一致；同类错误不再刷屏；所有新增代码符合 `AGENTS.md`。

## 四、验收命令

```shell
cd frontend && npm run test
cd frontend && npm run check
cd frontend && npm run lint
cd frontend && npm run build
cargo test -p linkrs-client
cargo build --manifest-path crates/linkrs-gpui/Cargo.toml
cargo test --manifest-path crates/linkrs-gpui/Cargo.toml
```

若沙箱缺少前端依赖或桌面系统库导致部分命令无法执行，需如实记录失败阶段，并以静态核对与可运行的单测结果为准；最终基于 `git diff HEAD` 生成可在本地仓库直接 `git apply` 的补丁文件。
