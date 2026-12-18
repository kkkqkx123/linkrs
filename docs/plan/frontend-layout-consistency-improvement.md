# 前端布局与 UI 一致性改进方案（第二轮）

## 一、背景

第一轮方案（`frontend-ui-consistency-remediation.md`）落地后，`app.css`
设计令牌、`ui-*` 组件类与两个校验脚本
（`check-ui-conventions.mjs` / `check-design-tokens.mjs`）均已通过，
代码扫描未再发现色值、圆角、字号层面的漂移。

本轮复查发现剩余的不一致集中在**布局结构层**——脚本覆盖不到、
但会随时间产生肉眼错位的部分，共四项。

## 二、问题与修复

### 2.1 页面模式判定分裂（WIDE_ROUTES 与页面框架两套来源）

**问题**：`routes/(app)/+layout.svelte` 用硬编码的
`WIDE_ROUTES = ['/data-browser']` 决定内容区是否限宽
（`max-w-[1500px] mx-auto` vs `w-full`）；而页面自身又各自选择
`ui-page`（画布式填满）或 `ui-page-doc`（文档式居中）。两套判定
独立维护，"画布式页面被 layout 限宽"的错位随时可能出现。

**修复**：把页面布局模式收敛为单一来源——`config/navigation.ts` 的
菜单项增加 `layout: 'canvas' | 'doc'` 字段；layout 侧从配置推导
`wide`；校验脚本新增规则：路由页面使用的框架类
（`ui-page` ↔ canvas，`ui-page-doc` ↔ doc）必须与配置一致。

### 2.2 视口高度魔法数耦合

**问题**：`SchemaErGraph.svelte` 用
`h-[calc(100vh-280px)]` 硬编码"header 高 + main 内边距 + 页头"的
合计。任何一处（`--comp-height-top`、layout 的 `py-4 md:py-8` 断点、
PageHeader）改动都会让 280px 失效，图被裁剪或留空洞。

**修复**：删除魔法数，让高度沿 flex 链路自然传递：
main → 页面 → ER 图容器逐级 `flex-1 min-h-0`，
ER 图容器改为 `flex-1 min-h-[400px]`。

### 2.3 半步间距（`N.5`）散布

**问题**：项目定义了 `--size-1..10` 间距阶梯，但存在 15 处
`gap-1.5 / mt-1.5 / py-1.5 / px-1.5 / mt-0.5` 之类的 Tailwind 半步
间距，与 `--size-3`（6px）等并存，是细节对不齐的来源。

**修复**：归并到最近的阶梯值（`N.5` 中 6px 类并入 `--size-3`
对应的 `gap-3` 系；`mt-0.5` 并入相邻档），并在
`check-ui-conventions.mjs` 新增规则禁止 `N.5` 间距 utility，
防止回潮。

### 2.4 视口单位不统一（100vh vs dvh）

**问题**：layout 已升级为 `h-dvh`，但 `LoadingScreen.svelte` 用
`h-screen`、login 页用 `min-h-screen`。移动端浏览器地址栏收展时
会出现 100vh 的经典裁剪/滚动条问题。

**修复**：统一为 `h-dvh` / `min-h-dvh`。

## 三、遗留（不在本轮）

- 断点语义化：`md:` / `lg:` / `xl:` 三档目前语义不统一
  （header 折叠在 `lg`，粘列表格在 `1279px`）。涉及交互降级策略，
  单独一轮处理。
- `max-w-[1500px]` 提升为 `--max-page-width` 令牌：随 2.1 的
  单一来源改造顺带观察，暂不动。

## 四、验证

- `node scripts/check-ui-conventions.mjs`
- `node scripts/check-design-tokens.mjs`
- `npm run check`（svelte-check + i18n 目录校验）
- `npm run test`（前端单元测试）
