## 错误处理

后端 Web API 通过 HTTP 状态码表达失败类别，响应体存在三种形态，前端统一归一到 `ApiError(message, status, code, cause)`。

### 鉴权中间件错误码

`crates/linkrs-server/src/http/middleware/auth.rs` 定义了结构化错误码：

| 错误码 | HTTP 状态码 | 描述 | 前端会话处理 |
|--------|------------|------|-------------|
| `unauthenticated` | 401 | 缺少、无效或过期的会话 id | 清除本地会话并跳转登录 |
| `account_locked` | 403 | 账号被锁定 | 清除本地会话并跳转登录 |
| `password_change_required` | 403 | 需要先修改密码 | 保留会话，展示改密界面 |

响应格式：

```json
{
  "error": { "code": "unauthenticated", "message": "session not found or expired" },
  "status": 401
}
```

### 通用 HTTP 错误

`crates/linkrs-server/src/http/error.rs` 的 `HttpError` 按状态码返回纯文本错误说明，不包含 `code`：

| HTTP 状态码 | 场景 |
|------------|------|
| 400 | 请求参数错误 |
| 401 | 未授权 |
| 403 | 权限不足 |
| 404 | 资源不存在 |
| 409 | 事务或资源冲突 |
| 500 | 内部服务器错误 |

响应格式：

```json
{
  "error": "Space 'my_space' not found",
  "status": 404
}
```

### 业务信封错误

部分 Web 管理端点使用统一信封表达业务失败：

```json
{
  "success": false,
  "error": {
    "code": "QUERY_ERROR",
    "message": "syntax error near 'MATCH'"
  }
}
```

### 前端契约依赖

- `frontend/src/lib/api/errorCore.ts` 的 `failureMessage` 同时兼容 `{ error: { code, message } }`、`{ error: "..." }`、`{ message }` 与纯文本。
- `SESSION_DEAD_CODES` 与 `isSessionDead` 依赖上述鉴权码与状态码；修改后端码表时必须同步更新前端常量与 `frontend/src/lib/utils/errorReport.ts` 的本地化映射。
- 传输层网络故障归一为 `NETWORK_ERROR`（status 0），非法 JSON 响应归一为 `INVALID_JSON`。
