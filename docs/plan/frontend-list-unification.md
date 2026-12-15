# 前端列表统一与分页、过滤改造方案

## 一、背景与目标

前端已有 `ui-table`、`ui-table-dense`、`ui-table-frame`、`ui-kv-list`、
`ui-list-item`、`ui-empty`、`ui-toolbar` 等样式底座，但缺少组件层。各页面
自行拼装 `<table>`、滚动容器、空态、翻页和过滤，导致同一类列表在密度、
边框、空态、动作列和分页语义上互相不一致。

本方案的目标：

1. 在 `app.css` 之上补一层共享列表组件，页面只描述列、行和操作。
2. 统一分页语义，区分服务端分页、客户端分页和虚拟滚动三条轨道。
3. 补齐高价值的本地过滤，并统一过滤控件的位置与外观。
4. 不引入新的样式体系，不改变数据查询语义。

## 二、现状盘点

### 2.1 列表分布

| 场景 | 位置 | 载体 | 筛选 | 分页 |
|---|---|---|---|---|
| 数据浏览 | `routes/(app)/data-browser` | `EntityTable` | FilterPanel + 类型下拉 | 服务端 limit/offset |
| 账号管理 | `routes/(app)/users` | 内联 table | 本地姓名子串 | 无 |
| 会话管理 | `routes/(app)/sessions` | 内联 table | 无 | 无 |
| 事务 | `routes/(app)/transactions` | 内联 dense table | 无 | 无 |
| 元数据 | `routes/(app)/schema/[tab]` | 5 个内联 table | 无 | 无 |
| 监控审计 | `routes/(app)/monitoring` | 内联 table | 无 | 固定 50 条 |
| 同步 | `monitoring/SyncPanel.svelte` | 2 个 dense table | 3 个裸输入框 | offset 上/下页 |
| 查询结果 | `MaterializedResult` / `CursorResult` / `StreamingResult` | `VirtualTable` | 无 | 虚拟滚动 |
| 慢查询 | `monitoring/SlowQueryTable.svelte` | `VirtualTable` | 客户端排序 | 虚拟滚动 |
| 检索结果 | `FulltextSearchPanel` / `VectorSearchPanel` | 内联 table | 查询条件 | 无 |
| 本地记录 | transfer / history / favorites / migration / batch | table 或 `ui-list-item` | 无 | 无 |

### 2.2 已确认的偏差

1. 滚动容器：只有 `VirtualTable` 使用 `ui-table-frame`，其余表格都是
   `overflow-x-auto`，缺少统一的边框、圆角和滚动行为。
2. 空态：`EmptyState`、`<p class="text-sm text-muted">`、单个 `—` 三种写法
   并存。
3. 分页：`EntityTable` 只有上/下页；`SyncPanel` 把 `±limit` 当成 offset
   增减，且没有 total，下一页永远可点。
4. 每页条数：`dataBrowser` store 定义了 `setVertexPageSize` /
   `setEdgePageSize`，但没有任何调用点，属于死代码。
5. 过滤：`users` 有搜索、`data-browser` 有条件树、`sync` 有裸输入框，
   其余列表没有过滤；同一种“搜索框 + 下拉 + 操作”在不同页面长相不同。
6. 列表代码重复：加载态、错误提示、刷新按钮、确认对话框在每个页面重复
   拼装。

## 三、目标形态

### 3.1 组件分层

在 `components/common/` 下新增四个组件，全部只依赖现有样式底座：

| 组件 | 职责 | 关键 props |
|---|---|---|
| `ListState.svelte` | 统一 loading / error / empty 三态 | `loading`、`error`、`empty`、`emptyMessage`、`emptyHint`、`icon` |
| `ListToolbar.svelte` | 搜索框 + 过滤控件 + 操作按钮 | `search`（bindable）、`placeholder`、`children`（过滤）、`actions` |
| `Pagination.svelte` | 总数、页码、每页条数、上/下页 | `page`、`pageSize`、`total?`、`hasMore?`、`onPageChange`、`onPageSizeChange?` |
| `DataTable.svelte` | 静态表格外壳：滚动框、表头、单元格插槽、分页 | `columns`、`rows`、`rowKey`、`cell`、`header`、`rowClass`、`dense`、三态 props、分页 props |

两条轨道保持分离：

- 静态表走 `DataTable`，适合全量或服务端分页的普通列表。
- 流式/结果表继续使用 `VirtualTable`，不为统一牺牲追加行和固定列宽的性能。
  `DataTable` 不封装 `VirtualTable`，两者只共享 `ListState` / `Pagination`。

### 3.2 分页契约

统一分页模型：

```ts
interface PageQuery {
  page: number;
  pageSize: number;
}

interface PageResult<T> {
  items: T[];
  total: number;
}
```

按数据特征分轨：

| 轨道 | 适用列表 | 行为 |
|---|---|---|
| 服务端分页 | data-browser、sync DLQ | 请求带 limit/offset，组件展示 total |
| 客户端分页 | users、sessions、schema、monitoring audit、transfer | 全量加载后切片，默认每页 20 或 50 |
| 不分页 | console 结果、流式结果、慢查询 | 虚拟滚动，保持现状 |

`Pagination` 同时支持两种模式：

- 有 `total`：显示总数、页码和总页数，按 `ceil(total / pageSize)` 禁用下一页。
- 只有 `hasMore`：用于后端暂不返回 total 的接口（当前 sync DLQ），
  显示当前页，下一页由 `hasMore` 决定。

### 3.3 过滤策略

- 过滤控件统一放在 `ListToolbar`，位置固定在表格上方。
- 本地过滤只作用于已加载数据，使用 `$derived` 计算，不新增请求。
- 服务端过滤继续沿用 data-browser 的 `FilterPanel` / `filter` 表达式，
  不把条件树下沉到通用组件。
- 查询结果表（console、fulltext、vector）不增加过滤：结果集由用户语句
  决定，过滤应回到查询语句；这类表只保留必要的列排序。

优先级：

1. schema 的 tags / edges / indexes 按名称搜索。
2. sessions 按用户名、space 搜索。
3. transactions 按 state、owner、blocking 过滤。
4. monitoring 审计按类型、关键字过滤。
5. users 增加 role / status 过滤，搜索并入 `ListToolbar`。
6. transfer 记录关键字搜索；sync degraded ranges 按 target 过滤。

## 四、任务拆解

### 4.1 共享组件

1. 新增 `ListState.svelte`：`loading` 渲染 `LoadingState`，`error` 渲染
   `ui-alert ui-alert-error`，`empty` 渲染 `EmptyState`，否则渲染 children。
2. 新增 `ListToolbar.svelte`：`placeholder` 存在时才渲染搜索框；`children`
   放下拉或输入，`actions` 靠右。
3. 新增 `Pagination.svelte`：按 3.2 的两种模式渲染；每页条数下拉只在
   传入 `onPageSizeChange` 时出现。
4. 新增 `DataTable.svelte`：使用 `ui-table-frame` 包裹 `ui-table`，支持
   `dense`（追加 `ui-table-dense`）、`mono` 列、`cell` / `header` snippet、
   `rowClass`，并在表格下方渲染分页。
5. 新增词条：`common.all`、`common.pageSize`、`common.paginationTotal`、
   `monitoring.owner`、`monitoring.auditSearch`、`monitoring.degradedFilterTarget`、
   `schema.search`、`sessions.search`、`transfer.searchRecords`，
   `en.json` 与 `zh.json` 同步。

### 4.2 静态列表迁移

1. `users`：搜索并入 `ListToolbar`，增加 role / status 下拉；客户端分页
   （默认 20 条）；表格改用 `DataTable`。
2. `sessions`：增加用户名 / space 搜索；客户端分页；表格改用 `DataTable`。
3. `schema`：spaces / tags / edges / indexes / functions 五个 tab 统一改用
   `ListToolbar` + `DataTable`，标签、边、索引支持名称搜索和客户端分页；
   切换 tab 时清空搜索并回到第一页。
4. `transactions`：活动事务表改用 `DataTable`，增加 owner 搜索、
   state / blocking 过滤和客户端分页；savepoint 列表保持现有的紧凑列表。
5. `monitoring` 审计：增加类型 / 关键字过滤和客户端分页，改用 `DataTable`。
6. `transfer`：操作记录增加关键字过滤和客户端分页，改用 `DataTable`。

### 4.3 data-browser 分页补全

1. `EntityTable` 改用 `ListToolbar`（类型下拉）+ `DataTable` + `Pagination`。
2. `Pagination` 传入 `page`、`pageSize`、`total`、`onPageChange`、
   `onPageSizeChange`。
3. 页面把 `onPageSizeChange` 接到 store 的 `setVertexPageSize` /
   `setEdgePageSize`，然后重新加载当前 tab。
4. 分页组件显示总数、页码和每页条数（20 / 50 / 100），移除只在
   `EntityTable` 内部的上/下页逻辑。

### 4.4 过滤补齐

按 3.3 的顺序落地；所有本地过滤都写成 `$derived`，并在过滤条件变化时
把页码重置为 1。

### 4.5 sync DLQ 分页修正

1. 把 `pageOffset` 改为 `page`，offset 由 `(page - 1) * pageSize` 计算。
2. 下一页是否可用由 `deadRows.length === pageSize` 推导 `hasMore`，
   不假设后端返回 total。
3. 过滤条件变化时回到第一页；dead letters 和 degraded ranges 改用
   `DataTable`，空态统一为 `EmptyState`。
4. degraded ranges 增加 target 本地过滤。

### 4.6 后端分页契约（后续阶段）

`/v1/users` 与 `/v1/sessions` 当前返回全量数组，没有 limit/offset/total。
服务端分页需要同时修改：

1. `linkrs-wire` 的 `UserListResponse` / `SessionListResponse` 增加 `total`。
2. HTTP handler 接收 `limit` / `offset`（以及 `q` 等过滤参数）。
3. 用 `LINKRS_REFRESH_OPENAPI=1 cargo test -p linkrs-server --features vector,fulltext openapi_snapshot_matches`
   刷新 `frontend/openapi.json`，再执行 `npm run gen:api` 刷新
   `src/lib/api/schema.d.ts`。
4. mock handler 与 `check-mock-coverage` 同步。

该阶段依赖完整 Rust 构建与前端依赖安装，未纳入本轮；本轮前端已按
`Pagination` 的 `total` 模式预留接口，后端就绪后只需切换数据源。

## 五、验证

1. `cd frontend && npm run check`（i18n、token、UI 约定、svelte-check）。
2. `cd frontend && npm run lint`。
3. `cd frontend && npm run test`。
4. 手工检查：users / sessions / schema / transactions / monitoring /
   data-browser / sync / transfer 的空态、错误态、分页边界（第一页、最后
   一页、每页条数切换）和过滤组合。

## 六、风险与不做的事

- 不把 `VirtualTable` 并入 `DataTable`，避免流式追加和固定列宽回退。
- 不为查询结果表增加过滤或分页。
- 不在本轮修改后端 API 契约；`users` / `sessions` 先做客户端分页。
- `DataTable` 只承担展示与分页，不接管数据请求；请求、加载态和错误仍由
  页面或 service 负责。
