# 前端 UI 风格一致性与缺陷修复方案

## 一、背景

前端已具备一套完整的设计底座：

- `frontend/src/app.css` 用 `@theme` / `:root` / `.dark` 三段声明颜色、字号、圆角、
  阴影、间距、控件高度与焦点环，并派生 77 个 `ui-*` 组件类。
- `frontend/scripts/check-design-tokens.mjs` 校验 `design/tokens.json` 与
  `app.css` 的 106 个变量完全一致。
- `frontend/scripts/check-ui-conventions.mjs` 校验组件类的声明/使用闭合、圆角与
  字号档位、手写浮层。

这套底座本身是合理的：85 个 `.svelte` 文件中没有任何 `<style>` 块，也没有散落
的硬编码色值，说明样式确实收敛到了单一来源。

问题不在底座，而在**落地**：同一件事（页面骨架、卡片标题、工具栏控件、表格
密度、行内操作、弹窗度量）存在多套并行实现，其中两处已经产生肉眼可见的渲染
缺陷。本方案逐项收敛，并把"靠评审发现"的部分转成校验脚本。

## 二、问题清单

### 2.1 P0：真实渲染缺陷

#### P0-1 侧栏自动贴合宽度失效，导航标签被截成单字母

现象：任意页面首次加载时，左侧导航的标签只剩首字母（`C.`、`D.`、`S.`），
"Data Browser" 显示为 `D.`。

实测数据（`/users`，视口 1280px）：

| 测量对象 | 值 |
|---|---|
| 侧栏容器 inline width | `76px`（等于下限 `SIDEBAR_MIN`） |
| `localStorage['layout.sidebar-width']` | `null`（无存档） |
| `a.offsetWidth` / `a.scrollWidth` | `76` / `73` |
| 标签 `span.scrollWidth` | `85`（"Data Browser"） |

根因：`measureFitWidth()` 遍历 `a` 元素取 `scrollWidth`。但 `a` 上带
`overflow: hidden`，其 `scrollWidth` 被自身宽度截断（实测 73 ≤ 76），永远不会
超过当前宽度，因此"贴合"逻辑恒等于当前宽度；无存档时初始宽度取
`SIDEBAR_DEFAULT = 176`，但首帧 `document.fonts.ready` 回调再次测量后得到
`MIN 76`，标签随即被 `truncate` 截断。

修复：改为测量承载文字的 `span.truncate` 的 `scrollWidth`（它是 `min-w-0
flex-1` 的 flex 子项，`scrollWidth` 反映文字真实宽度），再显式叠加图标列宽、
gap、链接左右内边距与 3px 强调边，最后夹到 `[MIN, MAX]`。

#### P0-2 `.ui-input` 写死 `width: 100%`，在 flex 工具栏里把控件拉满整行

现象：`/users` 的搜索框与两个下拉被拉成三行各占满整行；`/data-browser` 的
Tag 下拉横跨整个表格宽度；`/console` 的 "Materialized" 执行模式下拉横跨整行。

根因：`.ui-input` 默认 `width: 100%`，而列表工具栏 `.ui-toolbar` 与查询工具栏
都是 `flex + flex-wrap`。flex 子项上的 100% 会解析为容器整宽，于是每个控件独占
一行。

修复：保留 `.ui-input` 的 100% 默认（表单里仍需要撑满），在工具栏作用域内改回
内容宽度：

```css
.ui-toolbar > .ui-input,
.ui-toolbar > label > .ui-input {
	width: auto;
	min-width: 8rem;
	max-width: 20rem;
}
```

查询工具栏不属于 `.ui-toolbar`，其执行模式下拉改用显式 `w-40`。

### 2.2 P1：一致性偏差

| 编号 | 问题 | 现状 | 处置 |
|---|---|---|---|
| P1-1 | 页面骨架三套 | `ui-page-doc`（8 页）、`ui-page`（3 页）、首页手写 `max-w-5xl mx-auto space-y-6` | 首页改用 `ui-page-doc` |
| P1-2 | 卡片标题三套 | `ui-card-head`（仅弹窗/抽屉）、`ui-section-title`（22 处）、裸 `h2.text-xs.font-medium`（监控页） | 监控页裸标题改用 `ui-section-title` |
| P1-3 | 同一工具栏混用 32/24px 按钮 | `QueryToolbar` 中 Execute/Validate/Explain/Format 为默认 32px，Stream/Cursor 为 `ui-btn-sm` 24px | 统一为默认档，删除 `ui-btn-sm` |
| P1-4 | 语义色近义重复 | `ui-btn-success`（1 处）与 `ui-btn-primary` 同义；`ui-btn-muted`（3 处）与 `ui-btn-soft` 同义 | 分别替换为 primary / soft，并删除这两个 tone |
| P1-5 | 两套"紧凑表格" | 全局 `data-density=dense` 只改单元格内边距，另有一套 `ui-table-dense` 改字号；同一页出现两种紧凑；`DataTable` 的 `dense` prop 无任何调用方 | 删除 `ui-table-dense` 与 `DataTable.dense`，紧凑只由密度变量驱动 |
| P1-6 | 行内操作两种形态 | `EntityTable` 用 5 个彩色文字链并纵向堆叠（行高涨到约 110px），部分 hover 为空操作；`users` 页用并排按钮 | 改为 flex-wrap 横排 + `ui-link` / `ui-link-danger`，去掉空 hover |
| P1-7 | 弹窗度量不一致 | Modal body `p-6` + footer 带分隔线；Drawer body `p-4` + footer 无分隔线 | 统一为 `p-6` + footer `border-t` |
| P1-8 | 分段控件激活色与 Tab 不一致 | `.ui-seg-active` 用信息蓝，`.ui-tab-active` 用品牌绿，`.ui-spinner` 用信息蓝 | 统一为品牌绿（`--color-primary`） |
| P1-9 | KPI 两种形态 | 首页 `ui-kpi` 独立卡片；监控 `OverviewCards` 单卡内紧凑键值 | 保留：前者是"概览卡"，后者是"面板指标"，在本文档记录约定，不再视为偏差 |
| P1-10 | 按钮标签会折行 | `.ui-btn` 未禁用换行，窄列里的 "Reset password" 折成两行 | `.ui-btn` 加 `white-space: nowrap`，超宽时由 `.ui-table-frame` 横向滚动承接 |

### 2.3 P2：交互与可访问性

| 编号 | 问题 | 处置 |
|---|---|---|
| P2-1 | Modal / Drawer 无 Escape 关闭、无 `aria-modal`、不锁定背景滚动 | 补 `aria-modal="true"`、`<svelte:window>` Escape、打开时把焦点移入面板、锁定 body 滚动 |
| P2-2 | Toast 用 `z-[9999]`，与 Modal/Drawer 的 `z-50` 不成体系 | 浮层统一到 `z-40`，Toast 用 `z-50`（通知需盖住弹窗） |
| P2-3 | 窄视口下头部溢出、品牌名折行 | 品牌名 `whitespace-nowrap`，右簇 `flex-shrink-0`，用户名与角色徽标在 `<lg` 隐藏 |

### 2.5 已知限制（本次不修）

前端没有移动端断点体系：全项目仅 26 处 `md:`、1 处 `sm:`、1 处 `lg:`，侧栏也
没有折叠态。视口宽度低于约 1024px 时，头部 `SpaceSelector` 会与搜索按钮挤在
一起，用户表格的操作列会退化为逐行排列。本次只保证 ≥1280px 的桌面布局正确，
不引入移动端适配；若后续要支持小屏，应当单独设计折叠侧栏与图标化头部动作，
而不是继续在现结构上打补丁。

### 2.4 P3：工程侧

| 编号 | 问题 | 处置 |
|---|---|---|
| P3-1 | 统计面板空态渲染成 "Refresh Loading..."（两个 `t()` 拼接） | 只保留 `t('common.loading')` |
| P3-2 | `frontend/README.md` 描述不存在的 `npm run test:e2e`、`e2e/`、`playwright.config.ts`、`pnpm.overrides` | 删除/改正为实际脚本与 `overrides` |
| P3-3 | 校验脚本盲区：不拦 `ui-btn` 上叠加字号工具类，不拦页面骨架缺失 | `check-ui-conventions.mjs` 增加两条规则 |
| P3-4 | `Sidebar.svelte` 含中文注释，违反仓库"代码内不得出现中文"约定 | 注释改写为英文 |

## 三、修改清单

| 文件 | 改动 |
|---|---|
| `frontend/src/lib/components/layout/Sidebar.svelte` | 重写 `measureFitWidth`；中文注释转英文 |
| `frontend/src/app.css` | 新增工具栏输入宽度作用域；删除 `ui-table-dense`、`ui-btn-success`、`ui-btn-muted`；`ui-seg-active` / `ui-spinner` 改品牌绿 |
| `frontend/src/routes/(app)/+page.svelte` | 骨架改 `ui-page-doc` |
| `frontend/src/routes/(app)/monitoring/+page.svelte` | 裸 `h2` 改 `ui-section-title` |
| `frontend/src/lib/components/business/QueryToolbar.svelte` | 按钮尺寸统一；执行模式下拉 `w-40` |
| `frontend/src/lib/components/common/DataTable.svelte` | 删除 `dense` prop 与 `ui-table-dense` 绑定 |
| `frontend/src/lib/components/business/monitoring/SearchPanel.svelte` / `QueryStatsPanel.svelte` | 删除 `ui-table-dense` |
| `frontend/src/lib/components/business/dataBrowser/EntityTable.svelte` | 行内操作改横排语义链接 |
| `frontend/src/lib/components/business/monitoring/TransactionPanel.svelte` | `ui-btn` 上不再叠加 `text-xs`，改用 `ui-btn-xs` |
| `frontend/src/routes/(app)/batch/+page.svelte` | `ui-btn-success` → `ui-btn-primary` |
| `.../SyncPanel.svelte`、`VectorSearchPanel.svelte`、`FulltextSearchPanel.svelte` | `ui-btn-muted` → `ui-btn-soft` |
| `frontend/src/lib/components/common/Modal.svelte` / `Drawer.svelte` | 可访问性与度量统一 |
| `frontend/src/lib/components/common/Toast.svelte` / `CommandPalette.svelte` | z 层级收敛 |
| `frontend/src/lib/components/layout/Header.svelte` | 品牌名不折行、右簇不收缩、用户名与角色徽标 `<lg` 隐藏 |
| `frontend/src/lib/components/business/dataBrowser/StatisticsPanel.svelte` | 修正 i18n 拼接 |
| `frontend/scripts/check-ui-conventions.mjs` | 新增三条规则：`ui-btn` 禁叠字号工具类、禁任意 `z-[...]`、应用页必须有页面骨架 |
| `frontend/scripts/check-design-tokens.mjs` | 密度块选择器由 `:root[data-density]` 放宽为 `[data-density]` |
| `design/README.md` | 同步密度块选择器说明 |
| `frontend/README.md` | 修正脚本与依赖描述 |

## 四、验证

```sh
cd frontend
npm run check        # i18n + tokens + ui 约定 + svelte-check + mock 契约
npm run lint
npm run test
```

渲染复验（mock 模式 `npm run dev:mock`）：登录页、首页、监控、数据浏览、查询
控制台、用户管理、导入导出，明暗两套主题，重点确认：

1. 侧栏标签完整显示（不再出现 `C.`）。
2. 工具栏控件不再独占整行。
3. 卡片标题字号在页内一致。
4. 表格行高在同一个页面的同类表格间一致。
