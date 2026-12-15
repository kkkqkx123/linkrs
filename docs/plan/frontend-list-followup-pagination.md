# 列表后续改造：服务端分页、公共分页状态与大数据量约束

## 一、背景

前三轮（列表统一 → UI 一致性整改 → 窄屏适配）已经把列表的**标记层**收敛到
`app.css` 的 `ui-*` 组件类与 `DataTable` / `ListState` / `ListToolbar` /
`Pagination` 四个共享组件，剩下的问题分两类：

1. **行为层还没收敛**：分页/过滤/页码重置在 6 个页面各写一遍，三态里只有
   `loading` 有时接线、`error` 从未接线；页码越界靠每个页面自觉夹紧。
2. **真实数据下的分页缺口**：`/v1/users`、`/v1/sessions` 返回全量数组，没有
   `limit` / `offset` / `total`，用户与会话列表只能全量拉取后客户端切片；过滤
   也只能作用于已加载的全量数据。

本文给出这两类问题的设计，并回答"静态表是否需要虚拟化"。

## 二、现状盘点

| 列表 | 数据来源 | 分页轨道 | 真实数据下的风险 |
|---|---|---|---|
| 数据浏览（tag/edge） | `/v1/graph/{space}/vertices` 等，已带 `limit`/`offset`/`total` | 服务端 | 无（每页 50） |
| 账号管理 | `/v1/users` 全量 | 客户端 20/页 | 全量拉取 + 全量过滤；条数增长后首屏变慢 |
| 会话管理 | `/v1/sessions` 全量 | 客户端 20/页 | 同上；且 `total` 无法表达"共 N 条" |
| Schema 五个 tab | schema store 全量 | 客户端 20/页 | schema 规模天然有界，无风险 |
| 活动事务 | `/v1/transactions` 全量 | 客户端 20/页 | 活动事务数天然有界 |
| 监控审计 | 本地维护日志 + 前 20 条慢查询，硬截断 50 | 客户端 20/页 | 有界 |
| 同步 DLQ / degraded | `/v1/sync/**`，已带 `limit`/`offset` | 服务端（`hasMore`） | 无 |
| 导入导出记录 | localStorage | 客户端 20/页 | 有界 |
| 全文检索 / 向量检索结果 | `SEARCH ... LIMIT n`，`n` 由用户输入且**无上限** | 不分页 | 用户填 100000 时静态表一次性渲染全部命中 |
| 查询结果 / 慢查询 | 流式或全量 | `VirtualTable` 虚拟滚动 | 已有虚拟化 |

## 三、静态表是否需要虚拟化（结论先行）

**不需要给 `DataTable` 增加虚拟化，但必须补两条硬约束。**

理由：

- `DataTable` 的职责是"页内列表"。本方案的服务端分页与服务层改造完成后，所有
  静态列表渲染的行数都等于 `pageSize`（20/50/100），DOM 规模是几十行 × 十列
  以内，虚拟化没有收益，反而要引入行高测量、滚动容器内 sticky、追加行等逻辑，
  与 `VirtualTable` 的职责重叠。
- 真正的无界路径只有两条，都可以用约束消除，而不是靠窗口化：
  1. 检索面板的 `LIMIT` 没有上限（`FulltextSearchPanel.svelte:107-110`、
     `VectorSearchPanel.svelte:132-137`），用户可以请求任意多行；
  2. 账号/会话列表"全量拉取 + 客户端切片"，数据量增长后内存与过滤成本线性上涨
     （由第四节的 B-1/B-2 消除）。
- 一旦有超过千行的结果需要展示，正确做法是走已有的 `VirtualTable`
  （固定列宽、窗口化、追加行），而不是把 `DataTable` 改成半虚拟化实现。

由此确定三条契约，写入组件注释与校验：

| 契约 | 内容 | 落地 |
|---|---|---|
| 行数上限 | `DataTable` 单次渲染不超过 200 行；超过说明调用方漏了分页 | 组件内 `import.meta.env.DEV` 时 `console.warn`，注释声明契约 |
| 检索上限（L-10） | 检索面板 `LIMIT` 输入 `min=1 max=200`，提交前 clamp | `FulltextSearchPanel` / `VectorSearchPanel` |
| 大结果集 | 超过 200 行的结果集使用 `VirtualTable` | 文档约定，不新增组件 |

## 四、后端分页契约

### 4.1 契约形状

两个端点都改为"可选分页 + 返回总数"：

```
GET /v1/users?limit=&offset=&q=&role=&status=
GET /v1/sessions?limit=&offset=&q=
```

- `limit` 缺省表示**不分页，返回全部**（CLI `\users` 与 GPUI 客户端不传参数，
  保持现有行为）；`limit` 取值范围 `1..=200`，超出返回 400。
- `offset` 缺省 0；`limit` 缺省时 `offset` 仍然生效（等价于"跳过前 N 条"）。
- `q` 为大小写不敏感子串匹配：用户匹配 `username`，会话匹配 `username` 或
  `space_name`。
- `role` / `status` 精确匹配用户字段（`enabled` / `disabled`）。
- 过滤先于分页；`total` 是**过滤后的总行数**，与 `limit`/`offset` 无关。

响应体增加 `total`：

```rust
pub struct UserListResponse {
    #[serde(default)]
    pub users: Vec<UserListItem>,
    /// Rows matching the filters, independent of `limit` / `offset`.
    #[serde(default)]
    pub total: u64,
}

pub struct SessionListResponse {
    #[serde(default)]
    pub sessions: Vec<SessionListItem>,
    #[serde(default)]
    pub total: u64,
}
```

`#[serde(default)]` 让 GPUI 客户端与旧快照仍能反序列化，不会因为新字段编译失败。

### 4.2 实现位置

- 新增 `crates/linkrs-server/src/http/pagination.rs`（在 `http.rs` 里
  `pub mod pagination;` 注册），承载两个端点共用的窗口解析与切片，避免把参数
  校验复制到各 handler。错误类型用 `super::error::HttpError`：

```rust
pub const MAX_PAGE_SIZE: usize = 200;

pub struct PageWindow {
    offset: usize,
    limit: Option<usize>,
}

impl PageWindow {
    pub fn new(limit: Option<usize>, offset: Option<usize>) -> Result<Self, HttpError> {
        if let Some(limit) = limit {
            if limit == 0 || limit > MAX_PAGE_SIZE {
                return Err(HttpError::bad_request(format!(
                    "limit must be between 1 and {MAX_PAGE_SIZE}"
                )));
            }
        }
        Ok(Self { offset: offset.unwrap_or(0), limit })
    }

    /// Truncate to the requested window and report the pre-slice total.
    pub fn slice<T>(&self, rows: Vec<T>) -> (Vec<T>, u64) {
        let total = rows.len() as u64;
        let page = rows.into_iter().skip(self.offset).take(self.limit.unwrap_or(usize::MAX));
        (page.collect(), total)
    }
}
```

- `crates/linkrs-server/src/http/handlers/users.rs`：在 `list` 中按 `q` / `role`
  / `status` 过滤 `list_users_detailed()` 的结果（该函数已按 `username` 排序，
  分页稳定），再 `slice`，最后返回 `{ users, total }`。
- `crates/linkrs-server/src/http/handlers/session.rs`：`list_sessions()` 来自
  `DashMap` 迭代，顺序不稳定，必须**先按 `session_id` 排序**再过滤/切片，与
  `serve_show_sessions`（`graph_service/session.rs:573`）保持同一顺序约定。
- 两处查询参数用独立的 `Query` 结构体（与 `handlers/sync.rs` 的
  `DeadLetterQuery` 同风格），并在 `#[utoipa::path]` 的 `params` 中逐项声明，
  保证 `openapi.json` 与前端类型同步：

```rust
#[derive(Debug, Deserialize)]
pub struct UserListQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub q: Option<String>,
    pub role: Option<String>,
    pub status: Option<String>,
}
```

### 4.3 测试

- `tests/integration_web_management.rs` 已有 `create_test_web_state()` 登录与
  会话辅助，在其中新增：
  1. 创建 3 个用户后 `limit=2&offset=0` 返回 2 条、`total=3`；
  2. `offset=2` 返回第 3 条；
  3. `role` 过滤后 `total` 等于过滤结果数；
  4. `limit=0` 与 `limit=201` 返回 400。
- 会话侧新增：造 3 个会话，`limit=2` 分两页取回且并集等于全量、顺序单调递增。

## 五、前端数据层

### 5.1 分页状态公共化（L-1）

新增 `frontend/src/lib/utils/pagination.ts`，只做纯函数，可用现有 `node:test`
直接覆盖：

```ts
export interface PageSlice<T> {
	rows: T[];
	page: number;
	pageCount: number;
	total: number;
}

/** Clamp the requested page into range and slice the page window. */
export function pageSlice<T>(rows: T[], page: number, pageSize: number): PageSlice<T>;

/** Number of pages, never below 1 so an empty list still renders "1 / 1". */
export function pageCountOf(total: number, pageSize: number): number;
```

迁移清单（删除各页面的 `Math.max(1, Math.ceil(...))`、`Math.min(page, ...)`、
`slice(...)`、`PAGE_SIZE` 重复定义）：

| 文件 | 现值位置 |
|---|---|
| `routes/(app)/users/+page.svelte` | 32、70-76 |
| `routes/(app)/sessions/+page.svelte` | 21、32-38 |
| `routes/(app)/transactions/+page.svelte` | 32、47-56 |
| `routes/(app)/transfer/+page.svelte` | 37、48 |
| `routes/(app)/monitoring/+page.svelte` | 118、131-139 |
| `routes/(app)/schema/[tab=schemaTab]/+page.svelte` | 231-246 |

统一到一个 `PAGE_SIZE` 常量（`frontend/src/lib/config/pagination.ts`，通过
`$config/pagination` 引入；默认 20，数据浏览沿用 50）避免 6 处魔法数字各自漂移。

新增 `frontend/src/lib/utils/pagination.test.ts`：空数组、整除边界、页码越界
夹紧、`pageSize` 变化后重新切片。

### 5.2 三态接线（L-2）

`ListState` 现在的行为是"只要 `rows` 为空就渲染空态"，导致请求过程中先闪一次
"暂无数据"。改为：

| 状态 | 渲染 |
|---|---|
| `error !== null` | `ui-alert ui-alert-error`，保留已有行 |
| `loading && 无行` | `LoadingState` |
| `!loading && 无行` | `EmptyState` |
| 其余 | 表格（`loading` 时加 `aria-busy` 与降低透明度） |

同时把 `loading` / `error` 接到所有列表：`users`、`sessions`、`transfer`、
`transactions`、`monitoring`、`SyncPanel` 目前只传了 `emptyMessage`，
`error` 从未被任何调用方传入（等价死代码）。页面已有 `try/catch`，把捕获到的
消息落到新的 `listError` 状态并传给 `DataTable` 即可。

### 5.3 服务层与 mock（B-1/B-2 的前端侧）

```ts
// $services/users.ts
list(params: { page: number; pageSize: number; q?: string; role?: string; status?: string })
  : Promise<{ users: ManagedUser[]; total: number; serverPaged: boolean }>;
```

- HTTP 路径带 `limit/offset/q/role/status`；`offset = (page - 1) * pageSize`。
- `SHOW USERS` 回退路径无法分页，返回 `serverPaged: false` 与
  `total = users.length`，页面据此切回客户端分页（`pageSlice`），两种轨道共用
  同一份 UI。
- 会话服务同理（无回退路径，`serverPaged` 恒为 `true`）。

mock 同步：

- `src/lib/mock/handlers/users.ts` 的 `GET /v1/users` 解析 `ctx.query`
  的 `limit/offset/q/role/status`，返回 `{ users, total }`。
- `src/lib/mock/handlers/connection.ts` 的 `GET /v1/sessions` 同样处理
  `limit/offset/q`，并按 `session_id` 排序后切片。
- `scripts/check-mock-semantics.mjs` 的"paging, sorting and filtering"段追加
  两条断言：`/v1/users` 分页并集等于全量、`total` 不随分页变化。

### 5.4 页面接服务端分页（users / sessions）

- 状态从"全量数组 + 客户端过滤"改为"当前页数组 + `total` + 服务端过滤条件"。
- 过滤条件变化：`page = 1` 后重新请求（沿用现有 `onSearchChange` 入口）。
- `roleOptions` / `statusOptions` 原来自 `users` 派生，改为页面固定的档位常量
  （`enabled` / `disabled` 与角色阶梯），否则分页后下拉选项会随当前页变化。
- `Pagination` 使用 `total` 模式，`onPageSizeChange` 也接上（当前 users /
  sessions 未提供该回调）。

### 5.5 schema 页面拆分（可选，最后做）

`routes/(app)/schema/[tab=schemaTab]/+page.svelte` 已经 1330 行，7 个 tab 共用
一份脚本，分页/过滤/URL 状态三项改造都会落到同一文件里，冲突成本高。建议在
5.4 完成后，按 tab 拆到 `components/business/schema/tabs/`（`TagsTab`、
`EdgesTab`、`IndexesTab`、`FunctionsTab` 四个带列表的 tab 优先，其余三个纯表单
tab 保持原样），页面只保留 tab 路由与共享 store 订阅。此项不影响功能正确性，
可作为独立提交，不进本轮主线。

## 六、窄屏与视觉缺陷

### 6.1 冻结首列底色（L-3）

`app.css:627-637` 的 `td:first-child { background: inherit }` 继承的是 `tr` 的
`transparent`，横滚时下方的单元格会从冻结列透出来。改为行级变量：

```css
.ui-table tbody tr {
	--row-bg: var(--color-bg-white);
}
.ui-table tbody tr:hover {
	--row-bg: var(--color-bg-hover);
	background: var(--row-bg);
}
@media (max-width: 1279px) {
	.ui-table-frame .ui-table th:first-child,
	.ui-table-frame .ui-table td:first-child {
		position: sticky;
		left: 0;
		z-index: 1;
	}
	.ui-table-frame .ui-table td:first-child {
		background: var(--row-bg);
	}
}
```

`rowClass` 需要高亮的行（如 `schema` 当前 space）改用
`[--row-bg:var(--color-info-light)]`，不再直接写 `bg-info-light`，否则冻结列
会与新底色脱节。

### 6.2 侧栏首屏宽度（L-4）

`Sidebar.svelte:37-43` 用 `Number(storage.get(...))`，无存档时 `Number(null) === 0`
是有限数，直接夹到 `SIDEBAR_MIN = 76`，于是首帧是 76px，等
`document.fonts.ready` 量完再跳到贴合宽度，而且测量结果不落盘，每次刷新都重现。

- 存档改为 `{ width: number; locale: string }`（读取时兼容旧的裸数字）；
- 初始宽度 = 存档宽度 ?? `SIDEBAR_DEFAULT`，不再是 76；
- 字体就绪后测量一次；**语言未变则跳过测量，语言变了才重测并回写**，配合
  "拖动即持久化"消除每次加载的跳动。

### 6.3 空态 i18n 拼接（L-5）

`routes/(app)/data-browser/+page.svelte:833-841` 的 `{:else}` 把
`common.select` + `sidebar.spaces` + `common.loading` 拼成
"Select Spaces Loading"。新增 `dataBrowser.selectSpace`（`en`/`zh` 同步），
替换为单条消息；同时把"是否已选 space"与"是否加载中"拆成两个分支。

### 6.4 工具栏宽度（L-6）

`.ui-toolbar > .ui-input { width: auto }` 在 `@layer components`，任何 `w-*`
工具类都会覆盖它：`ListToolbar.svelte:28` 写死 `w-64`，
`SyncPanel.svelte:433/438/444` 写死 `w-36`。

- 删除这些 `w-*`，宽度由 `.ui-toolbar` 作用域（`auto` + `min-width: 8rem` +
  `max-width: 20rem`）统一决定；
- `check-ui-conventions.mjs` 增加规则：同一个 `class` 属性里同时出现 `ui-input`
  与 `w-<数字>` / `w-[...]` 时直接报错。

## 七、校验与可访问性补强

### 7.1 校验脚本盲区（L-7）

| 盲区 | 规则 |
|---|---|
| 只解析 `class="..."`，`class:` 指令绕过 | 解析 `class:xxx`，要求 `xxx` 是已声明的 `ui-*` 或已知工具类 |
| 只拦 `w-[Nrem]` | 增加 `ui-input` + `w-*` 规则（见 6.4） |
| 相邻 `t()` 拼接 | 匹配 `{t('a')}` 后紧跟 `{t('b')}`，报"合并为整句 key" |
| 代码内中文 | 扫描 `src/**/*.{svelte,ts,mjs,css}` 的 CJK，命中即失败 |

中文扫描落地前，先把 `LanguageSwitcher.svelte:11` 的 `'中文'` 移入消息目录
（`locale.name.en` / `locale.name.zh`），避免规则一开始就需要白名单。

### 7.2 浮层可访问性（L-8）

当前 `Modal` / `Drawer` 只做了 `aria-modal`、Escape、焦点移入与 body 滚动锁，
缺焦点陷阱与关闭后的焦点归还。新增
`frontend/src/lib/actions/overlay.ts`（Svelte action）：

- `lockScroll()`：引用计数，嵌套浮层按 LIFO 释放；
- `trapFocus(panel)`：`Tab` / `Shift+Tab` 在面板内循环，面板内无可聚焦元素时
  焦点停在面板本身；
- `restoreFocus()`：关闭时把焦点还给触发元素。

`Modal` / `Drawer` / `CommandPalette` 三处复用；不引入 portal，也不给背景加
`inert`（会把同页渲染的浮层一起禁用），背景隔离由焦点陷阱覆盖主要路径。

## 八、URL 查询状态（L-9，可选阶段）

`users`、`sessions` 与数据浏览的 `page` / `pageSize` / 过滤条件目前只在内存，
刷新或分享链接会丢失。设计一个薄封装
`frontend/src/lib/utils/queryState.ts`：

```ts
export function readInt(url: URL, key: string, fallback: number): number;
export function writeQuery(url: URL, patch: Record<string, string | null>): URL;
```

页面用 `$page.url` 初始化，变更时 `goto(..., { replaceState: true, keepFocus: true, noScroll: true })`。
服务端分页接通后再做这一层，避免两轮改动互相覆盖。

## 九、任务拆解与顺序

| 阶段 | 内容 | 验收 |
|---|---|---|
| A 后端契约 | B-1/B-2：wire `total`、`PageWindow`、两个 handler、排序与过滤 | `cargo test -p linkrs-wire`、`cargo test --test integration_web_management`、新增分页断言 |
| B 契约同步 | 刷新 `frontend/openapi.json`、`npm run gen:api`、mock 与 mock 语义断言 | `LINKRS_REFRESH_OPENAPI=1 cargo test -p linkrs-server --features vector,fulltext openapi_snapshot_matches`；`npm run check:mock` |
| C 前端数据层 | 5.3 服务层 + 5.4 页面接服务端分页 + L-1 公共分页 + L-2 三态 | `npm run check`、`npm run test`；手工验分页边界 |
| D 视觉缺陷 | L-3 冻结列底色、L-4 侧栏宽度、L-5 空态文案、L-6 工具栏宽度 | 1280 / 1024 / 768 三档目视 |
| E 护栏与清理 | L-7 规则、L-8 浮层 action、L-10 检索上限、L-9 URL 状态、D-1 文档归档 | `npm run check && npm run lint && npm run test` |

配套的文档清理（D-1）：把 `docs/plan/frontend-list-unification.md`、
`frontend-ui-consistency-remediation.md`、`frontend-narrow-screen-support.md`
移入 `docs/archive/frontend/`，并修正四处与代码不符的描述：`DataTable.dense`
仍在使用、`ui-table-dense` 已删除、侧栏初始宽度并非 176、`w-64` 这类档位宽度
未纳入"固定宽度"规则。

## 十、风险与不做的事

- **不为 `DataTable` 增加虚拟化**：见第三节；大结果集继续走 `VirtualTable`。
- **不把过滤下沉到通用组件**：`ListToolbar` 只负责摆放，条件语义留在页面或
  服务层。
- **不改 GPUI / CLI 的调用方式**：`limit` 缺省返回全部，两个客户端无需改动；
  需要分页时再加参数。
- **分页排序**：账号按 `username`、会话按 `session_id`，避免
  `DashMap`/`HashSet` 迭代顺序导致翻页重复或漏行。
- **`total` 语义**：始终是过滤后的总数，不是"当前页条数"，客户端不得用
  `rows.length` 代替。

## 十一、已知限制

- 客户端分页轨道（schema / transfer / 事务 / 审计）仍是全量加载后切片，数据量
  上限由各自数据源保证；若其中某一类开始无界增长，应改为服务端分页而不是加
  虚拟化。
- `ListState` 的 `error` 只覆盖"列表加载失败"，行内操作失败仍走 toast，两套
  反馈并存是有意为之。
- URL 状态只覆盖分页与过滤，不覆盖列宽、排序等展示态。
