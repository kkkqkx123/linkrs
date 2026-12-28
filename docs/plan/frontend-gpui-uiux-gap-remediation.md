# 前端与 GPUI 桌面端 UI/UX 差异收敛方案

## 1. 背景

Web 端与 GPUI 桌面端共享 `design/tokens.json` 的颜色、圆角、阴影、字体与控件高度，但交互层仍存在一轮可落地的差异：

- GPUI 控制台结果摘要硬编码英文 `pending` / `running…` / `{} rows · {} ms` / `failed`，中文界面会出现英文碎片。
- GPUI 登录页没有主题切换入口，也未处理全局主题快捷键；语言按钮缺少 tooltip 与可访问性标签。
- GPUI 登录卡片、命令面板、快捷键帮助使用固定像素宽度，没有按窗口视口夹取，窄窗口或缩放异常时可能溢出。
- GPUI 控制台与图面板工具栏是不换行的横向 `h_flex`，Dock 面板被拖窄后会挤压或截断按钮。
- GPUI Schema 侧栏固定 320px 且把创建空间、标签/边类型、修改、索引、版本五组表单纵向堆叠，信息密度过高。
- GPUI 侧栏分组中 Migration 位于 data 组，而 Web 端位于 ops 组；Console 导航项通过消息文本二次反查 key，写法不一致。
- Web 端快捷键帮助只支持 `?`，桌面端只支持 `F1`，跨端切换时肌肉记忆不一致。
- `components/ui/page.rs` 文档注释写 16px 标题，实现为 24px。

## 2. 目标与范围

本轮聚焦低风险、可验证的体验收敛，覆盖 Web 1 项、GPUI 7 项：

1. Web 快捷键帮助兼容 `F1`，并在帮助浮层同时展示 `?` 与 `F1`。
2. GPUI 控制台结果摘要接入消息目录，补中英文消息键与纯函数单测。
3. GPUI 登录页支持主题切换快捷键与主题菜单，补齐语言按钮的可访问性标签与 tooltip。
4. GPUI 登录卡片、命令面板、快捷键帮助宽度按窗口视口夹取。
5. GPUI Schema 侧栏按“空间 / 标签与边 / 修改 / 索引 / 版本”分区切换，并按窗口宽度自适应侧栏宽度；选中树节点自动定位到修改分区。
6. GPUI 控制台、图面板、监控面板工具栏/操作行支持换行，避免窄 Dock 面板溢出。
7. GPUI 导航分组顺序对齐 Web（Migration 归入 management 组），Console 导航项使用稳定 literal label。
8. 修正 `panel_header` 文档注释。

不纳入本轮、保留为后续跟踪的事项：

- Dock 内直接点击 tab 切换时同步侧栏高亮与状态栏面包屑：当前仓库未初始化 `crates/gpui-kit` 子模块，无法确认 `DockEvent` 是否存在激活面板变更事件，需先在完整依赖环境中核对事件契约。
- 共享组件升级：`SimpleTable` 排序、每页条数选择、按页面形态区分的骨架屏、统一列表三态封装。
- 控制台自动校验、错误位置跳转、结果截断提示、trace/stage 展示与 Explain 计划面板。
- 图面板边类型过滤、样式面板、fit/reset、图例、截断与性能信息。
- Schema 完全按 Web 七 tab + Modal/Drawer 重构。
- 跨端共享导航注册表与基础文案目录、全局动效与可访问性专项、桌面端 `ui_conventions` 间距/宽度约束扩展。

## 3. 任务清单与修改方案

| 状态 | 编号 | 任务 | 主要文件 | 验收 |
| --- | --- | --- | --- | --- |
| [x] | W1 | Web 快捷键帮助兼容 F1 | `frontend/src/routes/(app)/+layout.svelte`、`frontend/src/lib/components/common/ShortcutHelpDialog.svelte` | 全局按 `F1` 打开/关闭快捷键帮助；帮助行同时显示 `?` 与 `F1`；`npm run check`、`npm run test`、`npm run lint` 通过 |
| [x] | D1 | GPUI 控制台结果摘要本地化 | `crates/linkrs-gpui/src/views/console.rs`、`crates/linkrs-gpui/messages/en.json`、`zh.json` | 结果摘要通过 `console.pending` / `console.runningEllipsis` / `console.rowsMs` / `console.failed` 渲染；新增纯函数单测覆盖中英文 |
| [x] | D2 | GPUI 登录页主题切换与无障碍 | `crates/linkrs-gpui/src/connection/login_view.rs` | 登录页可点击主题菜单并响应 `ThemeLight/ThemeDark/ThemeSystem` 快捷键，选择结果持久化；语言与主题按钮具备 tooltip/accessibility_label |
| [x] | D3 | GPUI 浮层宽度视口夹取 | `crates/linkrs-gpui/src/views/main_window.rs`、`crates/linkrs-gpui/src/connection/login_view.rs` | 登录卡片最大 380px、命令面板最大 560px、快捷键帮助最大 540px，且不超过视口宽度减 32px，最小宽度有下限 |
| [x] | D4 | GPUI Schema 侧栏分区与自适应宽度 | `crates/linkrs-gpui/src/views/schema.rs` | 侧栏顶部出现五分区切换按钮，仅渲染当前分区；窗口较窄时侧栏宽度从 320 收窄到 264；选中树节点切换到 Alter 分区 |
| [x] | D5 | GPUI 工具栏/操作行换行 | `crates/linkrs-gpui/src/views/console.rs`、`graph.rs`、`monitoring.rs` | 控制台工具栏、图面板工具栏、监控操作行使用 `flex_wrap`，窄宽度下按钮换行而非溢出 |
| [x] | D6 | GPUI 导航分组与 label 收敛 | `crates/linkrs-gpui/src/views/main_window.rs` | Migration 移入 management 分组且位于 Sync 之后；Console 侧栏项使用稳定 `"Console"` label 并通过 `nav_key` 解析 |
| [x] | D7 | GPUI 文档注释修正 | `crates/linkrs-gpui/src/components/ui/page.rs` | 注释与 24px 标题实现一致 |

### 3.1 W1 Web 快捷键帮助兼容 F1

- 在 `handleGlobalKeydown` 中增加 `e.key === 'F1'` 分支，阻止浏览器默认行为后调用 `toggleShortcutHelp()`。
- `ShortcutHelpDialog` 全局帮助行的按键展示改为 `['?', 'F1']`，本地化文案沿用 `shortcuts.help`。

### 3.2 D1 GPUI 控制台结果摘要本地化

- 提取 `result_summary(status, rows, elapsed_ms, locale)` 纯函数，供 `render_results` 调用。
- 新增消息键：
  - `console.pending`: `Pending` / `等待执行`
  - `console.runningEllipsis`: `Running…` / `运行中…`
- 已完成状态使用现有 `console.rowsMs` 与 `tf_args`，失败状态复用 `console.failed`。
- 在 `console.rs` 的 `tests` 模块中新增英文、中文摘要断言。

### 3.3 D2 GPUI 登录页主题切换与无障碍

- 在 `LoginView` 根节点注册 `ThemeLight`、`ThemeDark`、`ThemeSystem` action 监听，更新设置并调用 `crate::theme::set_mode`。
- 在卡片底部版本/语言行增加主题按钮，图标按当前 `ThemeModeSetting` 显示 Monitor/Sun/Moon，`dropdown_menu` 提供浅色、深色、跟随系统三项，文案复用 `status.themeLight`、`status.themeDark`、`status.themeSystem`。
- 为语言切换按钮补充 `tooltip` 与 `accessibility_label`。

### 3.4 D3 GPUI 浮层宽度视口夹取

- `LoginView::render` 根据 `window.viewport_size().width` 计算卡片宽度：`(viewport - 32).clamp(300, 380)`。
- `MainWindow::render` 计算弹层可用宽度 `(viewport - 32).clamp(300, 560)`，分别传入 `render_palette` 与 `render_shortcut_help`；快捷键帮助再与 540 取最小值。

### 3.5 D4 GPUI Schema 侧栏分区与自适应宽度

- 新增 `SchemaSideTab` 枚举（`Spaces`、`Entry`、`Alter`、`Indexes`、`Versions`），默认 `Spaces`，标签复用 `schema.sectionSpaces`、`schema.sectionTags`、`schema.sectionAlter`、`schema.sectionIndexes`、`schema.sectionVersions`。
- `render_side` 顶部渲染五分区按钮条，下方只渲染当前选中的 section。
- `render` 按窗口宽度选择侧栏宽度：宽度小于 1180 时使用 264px，否则 320px。
- 树节点激活 tag/edge 时把 `side_tab` 定位到 `Alter`，与“选中后修改”的操作路径一致。

### 3.6 D5 GPUI 工具栏换行

- 控制台执行工具栏、结果操作行增加 `flex_wrap`。
- 图面板顶部工具栏增加 `flex_wrap`，seed 输入仍保持可伸缩。
- 监控页顶部操作按钮行增加 `flex_wrap` 与 `justify_end`。

### 3.7 D6 GPUI 导航与 label

- 将 Migration 的导航项从 `nav.data` 分组移入 `nav.management` 分组，放在 Sync 之后，与 Web 端 `ops` 分组顺序一致。
- Console 侧栏项使用 `label: "Console"`，与其他静态 label 一样经 `nav_key` 映射为 `nav.console`。

### 3.8 D7 文档注释

- `panel_header` 文档注释由“16px title”改为“24px title”。

## 4. 验证命令

- 前端：`cd frontend && npm run check && npm run test && npm run lint`
- GPUI：当前仓库 `crates/gpui-kit` 子模块为空且本机 `rustc` 为 1.92（依赖要求更高版本），无法执行 `cargo check`；完成后对修改的 Rust 文件执行 `rustfmt --edition 2021 --check` 校验格式与语法解析。
- 交付：基于 `git diff` 生成 patch 文件，包含本方案文档与全部代码修改。

### 验证结果

- `npm run check`：通过（i18n 807 条、设计 token 107 项、UI 规范 76 个组件类 / 90 个组件 0 问题、svelte-check 0 error / 0 warning、mock 125/125、语义 79 项）。
- `npm run test`：通过（130 项测试）。
- `npm run lint`：通过。
- `crates/linkrs-gpui/messages/en.json` / `zh.json`：JSON 解析通过，键集合一致，占位符数量一致（931 条）。
- GPUI Rust 修改文件：`rustfmt --edition 2021 --check` 通过；因 `crates/gpui-kit` 子模块未初始化且本机工具链版本低于依赖要求，未执行 `cargo check` / `cargo test`，需在完整构建环境复验。
- `node_modules` 由 `npm ci` 安装，已被 git 忽略，不进入 patch。
