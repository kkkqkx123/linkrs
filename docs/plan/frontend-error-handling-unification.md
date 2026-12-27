# 前端错误处理统一化设计方案

## 一、背景

前端当前按「传输层 → 服务层 → 状态层 → 展示层」四层处理错误，整体分层清晰，对流式查询、取消语义与监控降级已有较完整设计；但实际代码在演进中形成了多套并存的错误模型，导致错误码丢失、鉴权逻辑重复、展示口径不一。

量化现状（`frontend/src`）：

| 指标 | 数量 | 说明 |
|---|---|---|
| `catch` 块 | 140 | 遍布 API、服务、store、页面与工具 |
| `instanceof ApiError` | 1 | 仅登录页按状态码分支，其余均以字符串消费异常 |
| `notificationStore.error` | 14 | Toast 展示，另有多处页面各自实现 `reportError` |
| `ui-alert-error` | 约 20 处 | 结果区/表单内联展示 |
| `console.error` | 18 | 主要位于 `utils/storage.ts` |
| `t('errors.*')` | 51 | 目录含 `errors` 32 键、`notification` 9 键 |

后端契约见 `docs/api/web/error_handling.md`：业务失败统一返回 `{ success: false, error: { code, message } }`，401 表示未授权。

## 二、现状问题

1. **错误模型三套并存、错误码在转换中丢失**
   `call()` / `unwrap()` 抛 `ApiError(status, code, message)`；`services/query.ts` 将其捕获后改写为 `code: 'EXECUTION_ERROR'` 的纯文本；SSE 服务返回 `{ cancelled, doneReceived, streamError }`。HTTP 状态码与后端错误码在跨层时丢失，页面无法按 `code` 做分支（例如区分会话过期、权限不足、查询语法错误）。

2. **真实模式与预览模式重复实现，鉴权失效处理不一致**
   `api/client.real.ts` 与 `api/client.preview.ts` 各复制一份 `ApiError`、`failureMessage`、`call`、`unwrap`、`SESSION_DEAD_CODES`、`handleUnauthorized`。`services/streamQuery.ts` 另写仅判 401 的 `handleStreamUnauthorized`；`services/migrationStream.ts` 与 `services/transfer.ts` 使用 `rawFetch` 时完全不做鉴权失效处理。

3. **传输失败缺少统一包装、容错与重试**
   `fetch` 网络异常直接以 `TypeError` 冒泡，没有 `status`/`code`；`bigintFetch` 在 JSON 解析失败时把原始文本作为 `data` 静默返回，造成类型断言与运行时值不符；除监控 SSE 的 2 s→30 s 指数退避重连（`stores/monitoring.ts`）外，普通请求、查询流与迁移流均无重试，超时完全依赖调用方传入 `AbortSignal`。

4. **展示策略碎片化，并存在原始错误细节外泄**
   同类失败有的写 store 的 `error` 字段、有的弹 Toast、有的两者都做（如 `routes/(app)/transactions/+page.svelte` 列表失败同时写 `listError` 与 `notificationStore.error`）。`notificationStore.error` Card 直接把 `err.message` 作为 `description` 显示，绕过 i18n 且可能暴露后端内部细节。缺少全局 `unhandledrejection` / `onerror` 兜底，`routes/+error.svelte` 仅覆盖 SvelteKit 路由错误。

5. **SSE 解析与错误事件细节**
   - `utils/sseParser.ts` 的 `parseJsonTolerant` 先尝试 `JSONBig.parse`，失败后直接 `JSON.parse`，未捕获第二次异常；单个坏帧可能中断整条流。
   - `services/streamQuery.ts` 把 `Stream request failed with status ...` 等英文状态直接塞进 `streamError.message`，跳过了 i18n 文案。
   - `stores/stream.ts` 同时监听 `error` 事件与 `statement_end(success=false)`，同一语句失败可能重复写卡片错误；`outcome.streamError` 只在单语句模式下提升到整体错误，批处理模式依赖卡片错误汇总。
   - `unwrap()` 将 `success: true, data: null` 判为失败，对合法空数据契约存在误报风险。

6. **错误路径缺少测试保护**
   现有单元测试集中在 `utils/*.test.ts` 与 `auth/roles.test.ts`，未覆盖 `ApiError` 归一、`call`/`unwrap`/`rawFetch` 鉴权与 SSE 坏帧容错。

## 三、设计目标与约束

- **单一错误类型**：全前端统一 `ApiError`（保留 `message`、`status`、`code`、`cause`），所有传输与服务异常归一到它；`AbortError` 作为受控取消单独透传，不视为故障。
- **无模式分裂**：真实模式与预览模式共享同一套错误与鉴权逻辑，仅底层传输实现不同。
- **错误码保真**：跨层转换时保留后端 `code` 与 `status`，仅在缺失时提供兜底码。
- **展示收敛**：统一 `reportError` 入口，承载 i18n 键、错误详情截断、去重与免打扰规则；保留各业务已有的内联 `error` 状态用于持久展示。
- **最小侵入**：不改变 `openapi-fetch` 的 `client.GET/POST/...` 接口与现有 `call<T>` / `unwrap<T>` 签名；不改动后端与 API 契约。
- **规范约束**：遵循 `AGENTS.md`——代码、注释、日志与错误信息使用英文；代码中不引用外部计划标识；前端纯函数测试使用 `node:test`（`npm run test` 直接以 Node 执行 TypeScript，不解析 `$lib` 等 Vite 别名，因此核心错误模块必须只使用相对路径导入）。

## 四、分层架构

| 模块 | 职责 | 依赖 |
|---|---|---|
| `api/errorCore.ts` | 纯 TS 核心：`ApiError`、`SESSION_DEAD_CODES`、`failureMessage`、`readFailure`、`isAbortError`、`toApiError`、`isSessionDead`、`call`、`unwrap`、`createRawFetch` | 无别名依赖，可被 `node:test` 直接导入 |
| `api/errors.ts` | 注入 SvelteKit 导航、`$app/state`、i18n 与本地会话：统一 `handleUnauthorized`、`call`、`unwrap`、`rawFetchWithAuth` | `errorCore.ts` + 框架模块 |
| `api/client.real.ts` | `bigintFetch` 解析失败抛 `ApiError`；用 `rawFetchWithAuth` 定义 `rawFetch`；从 `errors.ts` 重导出公共类型与函数 | `errors.ts` |
| `api/client.preview.ts` | 删除全部重复定义，从 `errors.ts` 重导出；`rawFetch` 复用 `rawFetchWithAuth(..., mockRawFetch)` | `errors.ts` + `mock/http.ts` |
| `utils/errorReport.ts` | 统一 `reportError(err, key?, options?)`：归一化错误、提取可展示详情、去重、抑制取消/鉴权跳转场景、发 Toast | `notification.ts` + `errorCore.ts` + `$i18n` |
| `routes/+layout.svelte` | 注册全局 `error` 与 `unhandledrejection` 监听，兜底调用 `reportError` | `errorReport.ts` |

`createRawFetch(options)` 的签名：

```ts
interface RawFetchOptions {
  baseUrl: string;
  transport: typeof fetch;
  getSessionId: () => string | null;
  onSessionDead?: (status: number, code?: string) => void;
}
```

行为约定：注入 `X-Session-ID`；`AbortError` 原样抛出；其余网络异常包装为 `ApiError(message, 0, 'NETWORK_ERROR', { cause })`；非 2xx 响应解析 `{ error: { code, message } }` / `{ message }` / 纯文本，触发 `onSessionDead`（当 `isSessionDead(status, code)` 为真），并抛带原始 `status`/`code` 的 `ApiError`；2xx 返回原 `Response` 供流或 Blob 消费。

## 五、实施任务

### 任务一：抽取核心错误模块并统一 API 客户端

- 新增 `api/errorCore.ts`、`api/errors.ts`。
- `client.real.ts` 与 `client.preview.ts` 改为薄封装，删除重复代码；`bigintFetch` 解析失败抛 `ApiError('Invalid JSON response', status, 'INVALID_JSON')`。
- `unwrap()` 仅在 `!success` 或 `data === undefined` 时抛错，`data === null` 原样返回，避免误报。
- `call()` 在 `isSessionDead` 时触发统一 `handleUnauthorized`；保留 `password_change_required` 会话（403 + 非死亡码）。

### 任务二：服务层与 SSE 容错改造

- `services/query.ts`：`runSingle` / `executeBatch` / `validate` 的 `catch` 通过 `toApiError` 保留后端 `code`（`ApiError.code` 优先，否则 `EXECUTION_ERROR`）；取消仍返回 `QUERY_CANCELLED`。
- `services/streamQuery.ts`：删除本地 `handleUnauthorized` 与英文状态拼接，统一由 `rawFetch` 抛 `ApiError`，在 `catch` 中归一化并保留 `code`；HTTP 错误体过长时截断到 300 字符。
- `services/monitoringStream.ts`、`services/migrationStream.ts`、`services/transfer.ts`：改用统一 `rawFetch` 的异常契约，返回 outcome 或向上抛 `ApiError`，保留 `code`/`status` 与取消语义。
- `utils/sseParser.ts`：`parseJsonTolerant` 捕获两次解析异常并返回 `null`，坏帧被 `frameToEvent` 跳过而不中断流。
- `stores/stream.ts`：卡片错误只在 `error` 事件或 `statement_end` 的首次失败时写入，避免双通道重复；单语句与批处理的 `error` 归一到同一路径。

### 任务三：统一展示与全局兜底

- 新增 `utils/errorReport.ts`：`reportError(error, key = 'notification.requestFailed', options?)`，默认用 `notificationStore.error(key, undefined, description)`；`description` 取 `ApiError.message` 并截断（默认 300 字符），对同一 `code + key` 在 1 秒内去重；`AbortError` 与触发了会话跳转的 401/403 默认不弹 Toast；允许调用方通过 `silent` / `description` 覆盖。
- 把 `routes/(app)/batch`、`migration`、`sessions`、`transactions`、`transfer`、`sync`、`users`、`data-browser` 及 `components/business/monitoring/FreezePanel`、`RunningQueriesPanel`、`GraphWorkbench` 中的本地 `reportError` 与零散 `notificationStore.error` 收敛到公共 `reportError`（保留各页面特有的 i18n 键）。
- `routes/+layout.svelte` 注册 `window.addEventListener('error' | 'unhandledrejection')`，记录 `console.error` 并调用 `reportError`；组件卸载时移除监听。

### 任务四：补充测试与验证

- 新增 `src/lib/api/errorCore.test.ts`（相对路径导入，无别名）：覆盖 `failureMessage` 各种负载、`isSessionDead`、`toApiError`、`call` 的成功/失败/鉴权回调、`unwrap` 的 `data: null` 语义、`createRawFetch` 的会话头注入、网络异常、非 2xx 错误解析与 401 回调、取消透传。
- 新增 `src/lib/utils/sseParser.test.ts` 的坏帧容错用例（若已有同名测试则追加用例）。
- 依次运行 `npm run check`、`npm run test`、`npm run lint`、`npm run build` 以及 `npm run check:preview`，确保真实与预览模式均通过。

## 六、验收标准

1. 任何后端错误经 `ApiError` 向上传递时，`status` 与 `code` 不丢失，页面可按 `code` 分支。
2. 真实模式与预览模式共享同一份错误与鉴权代码；401 与 `unauthenticated`/`account_locked` 在普通请求、SSE 与文件传输路径上均能清会话并跳转登录。
3. 网络断开产生 `NETWORK_ERROR`；非法 JSON 响应产生 `INVALID_JSON` 而非静默字符串。
4. 单个损坏 SSE 帧不中断流；同一语句失败不产生重复错误卡片。
5. 全局未捕获异常与 Promise 拒绝有兜底提示；Toast 不直接暴露未截断的原始后端详情。
6. AGENTS.md 约束全部满足，且所有前端校验命令通过。
