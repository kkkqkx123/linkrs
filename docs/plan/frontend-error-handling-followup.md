# 前端错误处理后续改造：任务清单与修改方案

## 一、背景与依据

基于提交 `2a44e826 update frontend error handling` 之后的现状审计。该提交已经建立了单一 `ApiError`、纯 TS 核心 `api/errorCore.ts`、框架适配 `api/errors.ts`、`utils/errorReport.ts` 与全局兜底，真实/预览模式共享错误与鉴权逻辑，方向合理。

审计发现的核心缺口集中在四类断点：

1. `handleUnauthorized()` 只清除 localStorage 中的 session id，未同步 `connectionStore` 登录态，401 跳登录后仍会短暂放行受保护路由。
2. `client.real.ts` 的 `bigintFetch` 未包装 `fetch` 网络异常，typed client 路径与 `rawFetch` 路径对同一断网给出不同错误码。
3. `query.ts`、`migrationStream.ts`、`monitoringStream.ts` 在服务层把 `ApiError` 压成 `QueryError` 或纯字符串，`status` 与 `code` 在跨层时丢失。
4. `reportError` 仅做长度截断，仍把后端原始英文详情直出 Toast 与内联错误区，去重键粒度过粗；页面层仍有大量 `catch` 未收敛。

约束遵循 `AGENTS.md`：代码、注释、日志与错误信息使用英文；代码中不引用外部计划标识；前端纯函数测试使用 `node:test` 且核心错误模块仅使用相对路径导入；不引入向后兼容包袱，保持合理架构。

## 二、架构决策说明

- **不引入自动重试**：普通请求、查询流与迁移流均为非幂等或长连接语义，自动重试可能造成重复提交或重复消费；超时继续由调用方 `AbortSignal` 控制。仅监控统计 SSE 保留已有的 2s→30s 指数退避重连与轮询降级。此决策替代原方案中"缺少统一包装、容错与重试"里关于重试的模糊表述，避免为非幂等写操作引入风险。
- **流错误统一承载 `ApiError`**：所有流 outcome 的 `streamError` 使用 `ApiError | null`，而不是自定义 `{code, message}` 或 `string`。这既保留 `status`/`code`/`cause`，也让 `reportError` 能直接识别死会话并抑制 Toast。
- **单一错误类型贯穿到展示入口**：`reportError` 以 `ApiError` 为主输入，按 `code` 选择本地化文案，后端原始 `message` 只在确需展示细节时作为有界补充，且不再绕过 i18n。

## 三、完整任务清单与修改方案

### 任务一：会话失效与 `connectionStore` 状态联动

- 目标文件：`frontend/src/lib/api/errors.ts`、`frontend/src/lib/stores/connection.ts`
- 修改方案：
  - 在 `errors.ts` 暴露 `onSessionInvalidated(listener)` 注册接口，由 `handleUnauthorized()` 在 `clearSessionId()` 之后、`goto('/login')` 之前通知监听者。采用回调注册而非静态导入 store，避免 `errors.ts → stores/connection.ts → services/connection.ts → client.ts → errors.ts` 的循环依赖。
  - 在 `stores/connection.ts` 抽出 `clearLocalSession()`，统一重置 `isConnected/isVerified/sessionId/role/mustChangePassword/expiresAt`、取消过期定时器、持久化空状态并清除 session id；`doLogout` 的 `finally` 与 `onSessionInvalidated` 回调复用它。
- 验收：401 或 403+死会话码发生时，localStorage 与 `connectionStore` 同时清空；再次进入受保护路由不会因 `isAuthenticated` 残留而闪现页面。

### 任务二：typed client 网络异常归一为 `NETWORK_ERROR`

- 目标文件：`frontend/src/lib/api/client.real.ts`、`frontend/src/lib/api/errors.ts`、`frontend/src/lib/api/errorCore.ts`、`frontend/src/lib/api/errorCore.test.ts`
- 修改方案：
  - 在 `errorCore.ts` 新增 `wrapTransportError(error)`：`AbortError` 原样透传；已是 `ApiError` 原样返回；`TypeError` 或缺少 `status` 的网络异常归一为 `ApiError(message, 0, 'NETWORK_ERROR', { cause })`。
  - `client.real.ts` 的 `bigintFetch` 用其包装 `fetch` 异常，保留现有 `INVALID_JSON` 逻辑；`errors.ts` 的 `call()` 在 `catch` 中复用同一归一函数，保证所有 typed client 路径一致。
  - 补充 `node:test` 用例覆盖 `wrapTransportError` 的取消透传、网络异常与既有 `ApiError` 保真。
- 验收：`/v1/query` 与 `/v1/query/stream` 在断网时均产生 `code === 'NETWORK_ERROR'`、`status === 0`；非法 JSON 仍为 `INVALID_JSON`。

### 任务三：流层与服务层错误契约保真

- 目标文件：`types/query.ts`、`services/query.ts`、`services/streamQuery.ts`、`services/migrationStream.ts`、`services/monitoringStream.ts`、`stores/stream.ts`、`stores/console.ts`、`routes/(app)/migration/+page.svelte`
- 修改方案：
  - `QueryError` 增加可选 `status?: number`；`services/query.ts` 的 `catch` 把 `ApiError.status` 一并写入 `QueryError`；`toStatementResult` 中 HTTP envelope 失败时保持无 status。
  - `streamQuery`、`migrationStream`、`monitoringStream` 的 `StreamQueryOutcome.streamError`、`MigrationStreamOutcome.streamError`、`MonitoringStreamOutcome.streamError` 全部改为 `ApiError | null`；流中断、无 body、SSE `error` 事件均构造 `ApiError` 并保留后端 `code`，其中流中断码为 `STREAM_INTERRUPTED`、不可用码为 `STREAM_UNAVAILABLE`。
  - `stores/stream.ts` 读取 `outcome.streamError.code/.message` 填充卡片与整体错误；`stores/console.ts` 与 `stores/monitoring.ts` 的 truthy 判断保持兼容，`routes/(app)/migration/+page.svelte` 直接把 `ApiError` 传给 `reportError`。
  - 所有错误文案使用英文或 i18n 键，避免英文硬编码与中文混用。
- 验收：错误从后端经传输层、服务层到展示层保留 `status`/`code`；死会话触发的流错误不再弹出多余 Toast。

### 任务四：展示层收敛、i18n 映射与去重改进

- 目标文件：`utils/errorReport.ts`、`messages/en.json`、`messages/zh.json`、`routes/(app)/transactions/+page.svelte`、`routes/(app)/schema/[tab=schemaTab]/+page.svelte`、`components/business/monitoring/SyncPanel.svelte`、`components/business/monitoring/OpsPanel.svelte`、`components/business/monitoring/TransactionPanel.svelte`、`components/layout/ForcePasswordChange.svelte`、`stores/schema.ts` 等仍各自消费 `err.message` 的位置
- 修改方案：
  - 在 `errorReport.ts` 建立 `ApiError.code → MessageKey` 映射，覆盖常见后端与传输码（`NETWORK_ERROR`、`INVALID_JSON`、`NOT_FOUND`、`BAD_REQUEST`、`INTERNAL_ERROR`、`QUERY_ERROR`、`unauthenticated`、`account_locked`、`password_change_required`、`STORAGE_ERROR` 及流错误码），同步补充 `en.json`/`zh.json` 的 `errors.code.*` 键；未命中映射时回退到截断后的原始详情（保证未知错误仍可诊断）。
  - 提供 `describeError` 供内联错误区复用（默认截断 300 字符），统一 Toast 与内联展示的安全边界；`reportError` 抑制 `password_change_required` 的 Toast（改密页已呈现该状态）。
  - 去重键加入描述文本（`key:code:description`），避免同码不同细节被误合并；保留 1 秒窗口与容量清理。
  - 将仍以 `err instanceof Error ? err.message : t('notification.requestFailed')` 写内联错误的页面补上 `reportError(err)`，内联字段统一使用 `describeError(err)`；`stores/schema.ts` 的 `console.error` 保留诊断日志并补 `reportError(err)`；`routes/+error.svelte` 与仅内联展示的组件（`ServerExportButtons`、`HealthMonitor`）统一使用 `describeError` 截断。
- 验收：中文界面不再出现后端原始英文错误详情；同一秒内不同错误不会被去重吞掉；页面内联错误与 Toast 口径一致。

### 任务五：后端契约文档同步

- 目标文件：`docs/api/web/error_handling.md`
- 修改方案：将码表与实际后端 `crates/linkrs-server/src/http/middleware/auth.rs`、`crates/linkrs-server/src/http/error.rs` 对齐，补充 `unauthenticated`/`account_locked`/`password_change_required` 与鉴权中间件响应形态，说明前端 `SESSION_DEAD_CODES` 依赖该契约。
- 验收：文档码表与后端常量一致，无过时的大写 `UNAUTHORIZED` 误述。

### 任务六：测试补充与全量验证

- 目标文件：`frontend/src/lib/api/errorCore.test.ts`、`frontend/src/lib/utils/sseParser.test.ts`（已有坏帧用例，按需补充）
- 执行顺序：`npm run test` → `npm run check` → `npm run lint` → `npm run check:preview` → `npm run build`（若构建因沙箱缺少 tree-sitter CLI 失败，单独记录并说明与本次改动无关）。
- 规范核对：代码中无中文、无计划标识；无 `git status` 之外的意外改动。

### 任务七：生成可应用的 patch

- 使用 `git add -N` 纳入新增文件（计划文档、测试文件），执行 `git diff HEAD > /workspace/linkrs-error-handling.patch`，校验补丁包含所有新增与修改文件且无 `node_modules`、构建产物或依赖锁文件变更；随后 `git reset` 恢复索引状态。
- 验收：patch 文件可在本地仓库通过 `git apply --check` 校验通过。

## 四、明确不做的变更

- 不改动 Rust 后端与 wire 契约，不修改 `openapi.json` 与 `schema.d.ts`。
- 不为非幂等请求增加自动重试；不引入全局请求超时默认值（由调用方通过 `AbortSignal` 控制）。
- 不移除业务内联 `error` 状态（持久展示必需），只统一其文案提取与去重口径。
