# design/

本目录存放跨客户端共享的设计 token 数据文件。

## `tokens.json`

`tokens.json` 是 Web 端（`frontend/src/app.css`）与桌面端（`crates/linkrs-gpui`）之间共享的设计 token 单一数据源，**不是设计稿或原型残留，不能删除**。

实际使用位置：

- 桌面客户端编译期嵌入：`crates/linkrs-gpui/src/design_tokens.rs`
  ```rust
  const TOKEN_JSON: &str = include_str!("../../../design/tokens.json");
  ```
  桌面端的主题、颜色、字号、阴影、布局等都从该文件读取。
- 前端同步检查：`frontend/scripts/check-design-tokens.mjs`
  作为 `npm run check:tokens` / `npm run check` 的一部分，校验 `tokens.json` 与 `frontend/src/app.css` 中的 CSS 变量保持一致。

其中 `theme`、`root`、`dense`、`dark` 四块与 `frontend/src/app.css` 同步；`desktop` 块存放桌面端专属的字体栈、按下态颜色、等宽字号（`monoFontSize`）与通知宽度（`notificationWidth`），后两者也会被 `check-design-tokens.mjs` 校验。

四个块的划分不是按“客户端”而是按 **CSS 变量的声明位置**：

- `theme`：声明在 `@theme` 里，既生成 Tailwind 工具类（`rounded-md`、`text-sm`、`shadow-lg`、`bg-primary`）又被组件类引用。颜色、字号阶梯、圆角、阴影都在这里，改动它等于同时改工具类和组件样式。
- `root`：声明在 `:root` 里，只被手写 CSS 与桌面端 `metric()` 读取。间距阶梯（`--size-*`）、控件高度、焦点环、表格单元格内边距在这里。
- `dense`：`[data-density='dense']` 的紧凑模式覆盖值（可声明在根元素上整站生效，
  也可声明在单个表格容器上做局部紧凑）。
- `dark`：`.dark` 的暗色覆盖值。

因此新增或迁移 token 时，先确定它“是否需要生成工具类”：需要就放 `@theme`（`theme` 块），不需要才放 `:root`（`root` 块）。把需要生成工具类的 token 放进 `:root` 会导致工具类走 Tailwind 默认值，两边静默不一致。

如需修改设计 token，请同时更新 `frontend/src/app.css` 与本文件，并运行：

```sh
cd frontend && npm run check:tokens
cd frontend && npm run check:ui   # 组件类、圆角/字号档位、手写浮层
```

以及桌面端构建检查：

```sh
cargo check --manifest-path crates/linkrs-gpui/Cargo.toml
```