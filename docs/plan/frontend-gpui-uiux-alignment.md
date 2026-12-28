# 前端与 GPUI 桌面端 UI/UX 一致性补齐方案

## 背景

Web 前端（`frontend/`）与 GPUI 桌面端（`crates/linkrs-gpui/`）已经通过
`design/tokens.json` 共享颜色、字号、圆角、阴影、控件高度与版心宽度，功能面板
也基本一一对应。但两端在交互系统的可发现性、外壳层信息组织、控制台结果形态、
密度策略、规范约束强度上仍存在差异。

本方案以 Web 端为交互参考，只对桌面端做对齐；Web 端仅扩展设计 token 同步校验。
桌面端独有能力（停靠多面板、系统托盘、compograph 图布局等）明确保留，不
强行与 Web 保持一致。

## 差异与处理结论

| 维度 | 现状差异 | 处理 |
| --- | --- | --- |
| 快捷键 | GPUI 使用 `ctrl-k` / `ctrl-enter` / `ctrl-space`，缺少快捷键帮助浮层、聚焦编辑器、历史、结果视图切换；Header 无命令面板入口 | 统一改用 `secondary-*`；补快捷键帮助浮层、Header 入口、控制台动作与结果视图快捷键 |
| 外壳 | StatusBar 与 Header 重复展示 Space，侧栏 footer 与 StatusBar 重复展示版本号；侧栏默认宽 176 小于拖拽下限 180 | StatusBar 左侧改为当前面板名，右侧保留版本号；移除侧栏版本号；修正侧栏宽度常量为 176 / 160 / 300 |
| 设计 token | 等宽字号 13px、通知宽度 384px 硬编码在主题覆盖代码中 | 收编进 `design/tokens.json` 的 `desktop` 块并由前端同步校验脚本检查 |
| 控制台结果 | GPUI 结果区只有表格；EXPLAIN 直接进入表格 Tab | 增加 表格 / JSON / 图 三视图切换及快捷键；JSON 视图由结果快照生成；图视图提供发送到图面板的入口 |
| UI 规范约束 | Web 有 `check:ui` 扫描圆角/字号/颜色/浮层约定；GPUI 仅校验颜色 token，共享组件模块还带全局 `allow(dead_code)` | 移除全局 allow 并清理未使用方法；新增 Rust 单元测试扫描视图层禁止硬编码十六进制色、原始 rgba/hsla 与越界字号 |
| 密度 | Web 按路由默认 dense（监控、会话），用户手动切换后覆盖；GPUI 只有全局开关 | 增加 `density_user_set` 持久化标记，未手动设置时按面板默认密度，手动切换后保持用户选择 |
| 导航信息架构 | Web 3 组（查询与探索 / 数据管理 / 运维与治理）；GPUI 4 组且 management 过重 | 收敛为与 Web 同名的 3 组，保留桌面端独有的向量、全文、函数、配置面板并归入合适分组 |
| i18n | 两套独立消息目录，导航与快捷键文案可能漂移 | 新增跨端目录一致性单测，校验导航与快捷键同名键的中英文与 Web 一致 |
| 工具提示 | GPUI 图标按钮只有无障碍标签，缺少悬停提示 | 为 Header、侧栏切换、控制台结果视图等仅图标按钮补充 tooltip |

## 任务清单

### 桌面端 GPUI

- [x] **D1 共享设计 token 收编**
  - 范围：`design/tokens.json`、`frontend/scripts/check-design-tokens.mjs`、
    `crates/linkrs-gpui/src/design_tokens.rs`、`crates/linkrs-gpui/src/theme.rs`
  - 方案：`desktop` 块新增 `monoFontSize`（13px）与 `notificationWidth`（384px）；
    token 结构体新增字段与解析函数；主题覆盖改读 token；前端同步脚本校验这两个
    字段存在且为像素值；Rust 单测断言数值。
  - 验收：`theme.rs` 不再出现硬编码 13 / 384；token 校验脚本与 Rust 单测通过。

- [x] **D2 快捷键体系与可发现性**
  - 范围：`crates/linkrs-gpui/src/app.rs`、`views/main_window.rs`、
    `views/console.rs`、`messages/*.json`
  - 方案：
    1. 全局键位改用 `secondary-k`（命令面板）、`secondary-enter`（执行）、
       `secondary-space`（补全）、`secondary-l`（聚焦编辑器）、`secondary-h`
       （查询历史）、`secondary-1/2/3`（结果视图：表格 / JSON / 图）、`f1`
       （快捷键帮助）；保留既有主题与退出键位。
    2. Header 增加命令面板按钮并显示快捷键提示，命令面板增加“快捷键”命令项。
    3. 新增快捷键帮助浮层，列出全局与控制台快捷键，支持关闭按钮、遮罩点击与
       再次触发 F1 关闭。
    4. 控制台新增 `FocusEditor`、`OpenHistory` 与结果视图动作及对应处理函数。
  - 验收：快捷键与命令面板动作可用；帮助浮层中英文齐全；控制台按键仅在
    `Console` 键位上下文生效。

- [x] **D3 外壳信息去重与侧栏宽度修正**
  - 范围：`crates/linkrs-gpui/src/views/main_window.rs`、
    `crates/linkrs-gpui/src/metrics.rs`
  - 方案：StatusBar 左侧显示当前激活面板的本地化名称，移除与 Header 重复的
    Space 文本；侧栏 footer 只保留折叠按钮，移除版本号；侧栏默认宽 176、拖拽
    下限 160、上限 300。
  - 验收：Space 只在 Header 出现，版本号只在 StatusBar 出现；侧栏宽度常数
    自洽并带单测。

- [x] **D4 控制台结果视图补齐**
  - 范围：`crates/linkrs-gpui/src/views/console.rs`、
    `crates/linkrs-gpui/src/components/result_table.rs`、`messages/*.json`
  - 方案：控制台保存当前结果视图状态（Table / Json / Graph），结果栏提供分段
    切换按钮与快捷键提示；`QueryTableData::to_json` 将列/行快照转为对象数组并
    附单测；表格沿用现有 `DataTable`；JSON 视图使用共享 `render_json_block`；
    图视图展示说明与“发送到图”按钮（发送后由外壳自动切换到图面板）。
  - 验收：三种视图可切换；空结果、失败状态与图数据缺失均有明确空态；JSON
    视图能正确还原数值、字符串与 NULL。

- [x] **D5 UI 规范约束与死代码清理**
  - 范围：`crates/linkrs-gpui/src/components/ui.rs` 及其子模块、新增
    `crates/linkrs-gpui/src/ui_conventions.rs`、`crates/linkrs-gpui/src/main.rs`
  - 方案：移除 `components/ui.rs` 顶部全局 `allow(unused_imports)` 与
    `allow(dead_code)`，删除确认未使用的便捷函数；新增仅测试模块扫描
    `src/views` 与 `src/components`，禁止十六进制颜色字面量、原始
    `rgba(`/`hsla(` 调用与类型阶梯之外的字号（允许集合与现有视觉一致并在注释中
    记录）。
  - 验收：Rust 单测通过；视图层不再出现绕过 token 的颜色写法。

- [x] **D6 按面板默认密度**
  - 范围：`crates/linkrs-gpui/src/settings.rs`、`views/main_window.rs`
  - 方案：`Settings` 新增 `density_user_set`（serde 默认 false）。未手动设置时，
    激活监控 / 会话面板默认 dense，其余面板 comfortable；Header 与命令面板的
    密度切换写入 `density_user_set = true`，此后保持用户选择。首次加载未手动
    设置时按默认面板密度初始化。
  - 验收：纯函数单测覆盖面板默认值与覆盖逻辑；持久化字段向后兼容。

- [x] **D7 导航分组对齐与跨端 i18n 校验**
  - 范围：`crates/linkrs-gpui/src/views/main_window.rs`、`messages/*.json`、
    `src/i18n.rs`
  - 方案：侧栏收敛为三组，复用 Web 端组名翻译（查询与探索 / 数据管理 /
    运维与治理）；分组为：查询与探索（概览、控制台、数据浏览、图）、数据管理
    （Schema、批量、导入导出、迁移、向量、全文、函数）、运维与治理（监控、
    会话、事务、同步、用户、配置），保留角色能力过滤。新增单测读取
    `frontend/messages/*.json`，断言共享 `nav.*` 与 `shortcuts.*` 键的中英文与
    Web 完全一致（桌面特有键白名单：概览、配置、侧栏切换等）。
  - 验收：`cargo test --manifest-path crates/linkrs-gpui/Cargo.toml` 通过。

- [x] **D8 工具提示与交互反馈**
  - 范围：`crates/linkrs-gpui/src/views/main_window.rs`、
    `views/console.rs`
  - 方案：为 Header 全部按钮、侧栏折叠按钮、帮助浮层关闭按钮、控制台结果视图
    切换按钮补充 tooltip（带快捷键提示）；浮层、下拉菜单、通知沿用 gpui-kit
    内建动效，不额外引入自定义动画。
  - 验收：仅图标按钮均有可见悬停提示与无障碍标签。

### Web 前端

- [x] **W1 设计 token 同步校验扩展**
  - 范围：`frontend/scripts/check-design-tokens.mjs`
  - 方案：在 `design/tokens.json` 的 `desktop` 块新增字段校验，要求
    `monoFontSize`、`notificationWidth` 为像素值；不新增 CSS 变量，保持
    `app.css` 四个同步块不变。
  - 验收：`cd frontend && npm run check:tokens` 通过。

## 明确保留的差异

- 桌面端使用 Dock 停靠区支持多面板并行，Web 保持单路由单页。
- 桌面端保留系统托盘与关闭驻留偏好，Web 无对应能力。
- 桌面端图使用 compograph（6 种布局、缩略图），Web 使用 cytoscape
  （4 种布局、数值参数滑块）；图预览嵌入方式不同（Web 内嵌，桌面端发送到图面板）。
- 桌面端数据浏览详情使用右侧表单面板，Web 使用模态框；两端均保留。
- 桌面端快捷键使用 `secondary-*`（含结果视图 `Ctrl/⌘ 1/2/3`），避免与编辑器
  纯数字输入冲突；Web 在编辑器失焦时响应 `1/2/3`。
- EXPLAIN 计划树可视化（Web 的 `PlanPanel`）暂未在桌面端实现，桌面端当前以
  结果表格 + JSON 视图呈现。

## 验证命令

```sh
cd frontend && node scripts/check-i18n.mjs
cd frontend && node scripts/check-design-tokens.mjs
cd frontend && node scripts/check-ui-conventions.mjs
npm run check && npm run test && npm run lint && npm run build   # 安装前端依赖后执行

# 当前环境缺少 Cargo.toml 声明的 Rust 1.97，使用 stable（1.96）并显式注入
# 上游 gpui 依赖尚未稳定的标准库特性；工具链对齐后可直接去掉这一段前缀。
RUSTUP_TOOLCHAIN=stable RUSTC_BOOTSTRAP=1 \
  RUSTFLAGS="-Zcrate-attr=feature(trim_prefix_suffix,cfg_select,cold_path,drop_guard,if_let_guard,atomic_try_update)" \
  cargo check --ignore-rust-version --manifest-path crates/linkrs-gpui/Cargo.toml
RUSTUP_TOOLCHAIN=stable RUSTC_BOOTSTRAP=1 \
  RUSTFLAGS="-Zcrate-attr=feature(trim_prefix_suffix,cfg_select,cold_path,drop_guard,if_let_guard,atomic_try_update)" \
  cargo test --ignore-rust-version --manifest-path crates/linkrs-gpui/Cargo.toml
```

> 说明：上游 `gpui-kit` 子模块需完整初始化；Linux 构建还需安装
> `libdbus-1-dev`、`libxkbcommon-dev` 等系统依赖。
