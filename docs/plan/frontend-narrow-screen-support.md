# 前端窄屏适配方案

## 一、背景与目标

上一轮 UI 一致性整改把样式收敛到了 `app.css` 的 token 与 `ui-*` 组件类，但
布局仍是固定桌面宽度：侧栏宽度固定、Header 单行不收缩、弹窗写死像素宽度、
表格只有部分带滚动容器。浏览器窗口被拖窄（分屏、笔记本 1366 宽加侧边栏、
远程桌面）时会出现控件重叠与横向出血。

本方案的目标是让 **768px 及以上** 的窗口宽度可用，不引入移动端设计：

1. 窄窗下侧栏降级为图标轨道，内容区保住可用宽度。
2. Header 在窄窗收敛控件集，保持单行不重叠。
3. 弹窗/抽屉宽度一律 clamp 到视口，不再有固定像素宽度。
4. 表格统一进滚动容器，并在窄窗冻结首列。

小于 768px 不专门设计，但因为上述四项都会生效，页面不会再横向出血。

## 二、支持矩阵

| 档位 | 宽度 | 侧栏 | Header | 表格 | 浮层 |
|---|---|---|---|---|---|
| 桌面 | ≥1280 | 完整宽度，可拖拽 | 全量控件 | 常规 | 居中，固定档位宽度 |
| 窄窗/平板 | 768–1279 | **图标轨道 64px** | 品牌 + 空间选择 + 搜索 + 健康 + `更多` + 登出 | 横向滚动 + 冻结首列 | 档位宽度 clamp 到视口 |
| 极窄 | <768 | 仍为图标轨道 | 允许横向滚动 | 横向滚动 | clamp 后仍可用 |

## 三、断点约定

写死在两处，且必须与 Tailwind 默认阶梯一致（`md=768`、`lg=1024`、`xl=1280`）：

- `frontend/src/lib/stores/ui.ts` 的 `WIDE_LAYOUT = '(min-width: 1024px)'`；
- `frontend/src/app.css` 的媒体查询（`max-width: 1279px` 冻结首列、
  `max-width: 767px` 抽屉全宽）。

约定：

- **布局切换**（侧栏形态、Header 控件集）只允许 `lg`；
- **表格/浮层行为**用 `xl` 与 `md`；
- **表单栅格**从 `grid-cols-2` 起步，多列只在 `md`/`lg` 展开，不允许出现
  "窄屏直接 4–5 列"。

## 四、问题清单与处置

| 编号 | 问题 | 处置 |
|---|---|---|
| N-1 | 侧栏宽度固定，窄窗吃掉 173px 内容区 | 新增 `sidebarCollapsed` store，由 `matchMedia` 驱动；`<lg` 渲染 64px 图标轨道（隐藏分组标题与标签、隐藏拖拽手柄、品牌收敛为 `L`） |
| N-2 | Header 单行不收缩，`SpaceSelector` 与搜索按钮重叠 | 右簇改 `flex-shrink-0`；语言/主题/密度收进 `<lg` 的 `更多` 菜单；用户名与角色徽标 `<lg` 隐藏；健康状态常驻；Header 左右内边距 `px-4 md:px-7` |
| N-3 | Modal 无 `max-width`，`w-96`/`w-[26rem]`/`w-[28rem]` 在窄屏出血 | Modal 新增 `size: sm/md/lg`，宽度统一 `min(<tier>, calc(100vw - 2rem))`，容器加 `p-4`；删除调用方 8 处硬编码宽度 |
| N-4 | Drawer 在极窄屏仍留 10% 遮罩 | `<768px` 下 `width: 100%`、`max-width: 100%` |
| N-5 | 表格滚动容器两套（`ui-table-frame` 与裸 `overflow-x-auto`） | 5 处裸容器统一改为 `ui-table-frame`，并把表面色放到 frame 上 |
| N-6 | 窄屏横向滚动时丢失行标识 | `xl` 以下冻结首列（`position: sticky`），`td` 用 `background: inherit` 继承行/hover/高亮底色，避免色块断裂 |
| N-7 | 数据浏览页右侧统计面板固定 `w-64`，挤掉表格 | `<xl` 改为卡片下方整宽横条（`flex-col xl:flex-row`），指标两列排布 |
| N-8 | 数据浏览 tab 行溢出 | tab 行加 `overflow-x-auto` |
| N-9 | 表单栅格窄屏直接 5 列 | `schema`/`batch` 的 5 列改 `2 → 3 → 5`；`transfer`/`MigrationPlanForm`/`VectorSearchPanel` 的 4 列改 `2 → 4` |
| N-10 | 页面内边距不随宽度收缩 | `main` 改 `px-4 py-4 md:px-7 md:py-8`；`h-screen` 改 `h-dvh`（避免移动端地址栏高度问题） |
| N-11 | 校验脚本不拦固定宽度与裸表格 | `check-ui` 新增两条规则（见第六节） |

## 五、刻意不做

| 项 | 原因 |
|---|---|
| 行内操作的"更多"弹出菜单 | 弹出层会被 `.ui-table-frame` 的 `overflow: auto` 裁剪；按钮已 `white-space: nowrap`，横向滚动即可完整访问全部操作。做成浮层需要 portal 或 `popover` API，收益不抵复杂度 |
| 抽屉式侧栏 / 汉堡菜单 | 目标档位只到 768px，图标轨道已够用；抽屉需要遮罩、焦点陷阱与滚动锁定三套逻辑 |
| Header 紧凑高度（48px） | `<lg` 收敛控件集后 58px 单行已能容纳，无需再压高度 |
| 触控目标放大（`pointer: coarse`） | `<768px` 不在承诺范围，等真正支持移动端时随断点体系一起做 |
| 表格卡片化 | 与"横向滚动"策略二选一，已选滚动 |

## 六、修改清单

| 文件 | 改动 |
|---|---|
| `frontend/src/lib/stores/ui.ts` | 新增 `sidebarCollapsed` 与 `WIDE_LAYOUT` 媒体查询监听 |
| `frontend/src/lib/components/layout/Sidebar.svelte` | 图标轨道态：64px、隐藏分组标题/标签/拖拽手柄、图标居中、品牌收敛为 `L` |
| `frontend/src/lib/components/layout/Header.svelte` | 右簇不收缩、`更多` 菜单（语言/主题/密度）、健康状态常驻、窗口点击与 Escape 关闭、内边距响应式 |
| `frontend/src/lib/components/common/Modal.svelte` | `size` 档位 + 视口 clamp + body/footer 响应式内边距 |
| `frontend/src/app.css` | `.ui-table-frame` 承载表面色；`xl` 以下冻结首列；`<768` 抽屉全宽 |
| `frontend/src/lib/components/business/**`、`common/StructuredPayload.svelte` | 5 处表格容器改为 `ui-table-frame`；统计面板响应式；表单栅格改 `2 → N` |
| `frontend/src/routes/(app)/**` | `+layout` 用 `h-dvh` 与响应式内边距；`data-browser` 容器/ tab / Modal 档位；`schema`、`batch`、`transfer` 栅格 |
| `frontend/messages/{en,zh}.json` | 新增 `common.more` |
| `frontend/scripts/check-ui-conventions.mjs` | 新增"固定 rem 宽度"与"表格必须在滚动容器内"两条规则 |

## 七、校验

`check-ui` 新增规则：

1. `class` 中出现 `w-[<数字>rem]` 视为固定宽度，必须改用档位或视口 clamp；
2. 文件含 `<table>` 时必须同时含 `ui-table-frame`。

```sh
cd frontend
npm run check   # tokens + ui 约定 + svelte-check + mock
npm run lint
npm run test
```

渲染验收（`npm run dev:mock`，登录 demo/demo）：

| 宽度 | 期望 |
|---|---|
| 1280 | 侧栏完整宽度；Header 全量控件；弹窗居中固定档位 |
| 1024 | 侧栏 64px 图标轨道且图标完整；Header 单行无重叠；表格可横向滚动且首列固定 |
| 768 | 同上；数据浏览统计面板落在表格下方整宽；表单栅格为 2 列 |
| 375（仅回归，不承诺） | 弹窗完全可见、无横向出血 |

## 八、已知限制

- 侧栏折叠由媒体查询单向驱动：窗口从窄拖宽后侧栏自动展开，但用户拖拽的宽度
  只在 `lg+` 生效，不会在窄窗被保留为过渡态。
- 冻结首列依赖 `td { background: inherit }` 与 frame 的表面色配合；若后续给
  单元格自定义背景，需要同时确认首列可读性。
- 图标轨道使用 `title` 提供悬停提示，未引入 tooltip 组件；键盘焦点仍可用，但
  没有可视浮层。
