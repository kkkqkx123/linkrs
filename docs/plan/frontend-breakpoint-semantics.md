# 前端断点语义化与页面限宽令牌化方案

## 一、背景

上一轮方案（`frontend-layout-consistency-improvement.md`）完成了页面模式
单一来源、ER 图高度链、半步间距与 dvh 统一。本轮处理其中遗留的两项：
响应式断点语义化与 `max-w-[1500px]` 令牌化。

## 二、断点现状与语义

扫描全部 `.svelte` 文件的断点使用（共 52 处）：

| 断点 | 处数 | 实际承担的职责 |
|---|---|---|
| `sm:` (640) | 3 | 辅助文字的隐藏（`HealthMonitor`）、`Modal` 尺寸档 |
| `md:` (768) | 30 | 页面内边距升级、表单/统计网格列数升级、Modal 密度 |
| `lg:` (1024) | 12 | Header 外观控件折叠/展开、部分统计网格升级 |
| `xl:` (1280) | 7 | 数据浏览页双栏画布（侧栏统计面板）、粘列表格 |

问题：

1. **统计网格升级点不统一**。同类的 2→4 列统计卡网格，monitoring
   三个面板用 `grid-cols-2 md:grid-cols-4`，而 transfer / batch /
   migration / VectorSearch 用 `grid-cols-2 lg:grid-cols-4`，
   schema 与 batch 的 5 列网格用 `lg:grid-cols-5`。同为"网格升级"，
   升级点相差一个断点。
2. **`xl` 的画布语义未固化**。数据浏览页的侧栏统计面板
   （`xl:w-64 xl:border-l`、`xl:flex-row`）与 `ui-table-frame` 的
   粘性首列（`max-width: 1279px`）是仅有的两处 `xl` 使用，语义上
   都是"宽桌面下的画布分栏"，但没有约定约束，其他文件随时可能
   混入别的用途。

### 语义约定（固定下来）

- **`md`（≥768px）**：密度与网格升级点。页面内边距、表单网格、
  统计卡网格的列数升级只允许发生在 `md`。
- **`lg`（≥1024px）**：Header chrome 完整点。外观控件组
  （语言/主题/密度/用户名/角色徽章）在 `lg` 及以上直接展开，
  以下收入"更多"菜单。
- **`xl`（≥1280px）**：画布分栏点。仅数据浏览页（tab + 侧栏面板
  双栏布局）与 `ui-table-frame` 粘性首列使用。
- **`sm`（≥640px）**：仅用于辅助文字的可见性；不用于网格与间距。

## 三、修复项

### 3.1 统计网格升级点统一到 `md`

将 `grid-cols-2 lg:grid-cols-4`、`lg:grid-cols-5` 类的升级断点从
`lg` 改为 `md`，与 monitoring 面板多数派一致：

- `transfer/+page.svelte`（2 处）
- `batch/+page.svelte`（2 处）
- `migration/+page.svelte`（1 处，经 `MigrationPlanForm`）
- `VectorSearchPanel.svelte`（1 处）
- `schema/+page.svelte`（1 处，`lg:grid-cols-5` → `md:grid-cols-5`）

### 3.2 页面限宽令牌化

`:root` 新增 `--page-max: 1500px`，`routes/(app)/+layout.svelte` 的
`max-w-[1500px]` 改为 `max-w-(--page-max)`（Tailwind v4 变量任意值
语法），`design/tokens.json` 的 `root` 段同步该变量
（`check-design-tokens.mjs` 为双向校验）。

### 3.3 约定脚本新增断点规则

`check-ui-conventions.mjs` 新增两条规则：

- 网格列数升级只允许 `md`：禁止 `lg:grid-cols-*`、`xl:grid-cols-*`、
  `sm:grid-cols-*`（基线 `grid-cols-2` 之类的初始列数不受限）。
- `xl:` 使用范围限定在画布分栏文件
  （`routes/(app)/data-browser/+page.svelte` 与
  `StatisticsPanel.svelte`）。

`ui-table-frame` 的粘性首列媒体查询保持 `max-width: 1279px`
（与 `xl` 断点的 1280px 精确衔接），加注释固化该对应关系。

## 四、验证

- `node scripts/check-ui-conventions.mjs`（含新规则）
- `node scripts/check-design-tokens.mjs`
- `npm run check`、`npm run test`
