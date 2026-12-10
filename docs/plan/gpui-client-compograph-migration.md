# GPUI 桌面客户端 compograph 迁移方案

## 背景

原生桌面客户端 `crates/linkrs-gpui` 通过 vendored 子模块 `crates/gpui-kit` 使用 compograph 图可视化库。2026 年 12 月 9 日，上游 compograph 完成宿主层拆分重构：框架无关的图内核保留在 `cg-*` 系列 crate，GPUI 相关的响应式驱动、主题映射与画布入口迁移到新的 `compograph-host-gpui`；gpui-kit 同步将 tray、autostart、global-hotkey 等卫星 crate 拆为 core/host 两层。桌面客户端代码停留在 2026 年 11 月，未跟进本轮重构。

当前状态：依赖解析阶段即失败，`cargo check --manifest-path crates/linkrs-gpui/Cargo.toml` 报 `found a virtual manifest at .../crates/tray/Cargo.toml`。即使依赖解析通过，源码仍存在多处 API 断裂。

本方案描述使桌面客户端恢复可编译、并对齐上游新能力的完整改动。

## 问题清单

**依赖路径失效**

- `gpui-tray` 指向 `../gpui-kit/crates/tray`，该目录已变为 workspace 虚拟清单，实际包为 `tray/crates/host-gpui`，包名 `tray-host-gpui`，需保留 `gpui-kit` feature。
- GPUI 快照版本脱节：gpui-kit 与 compograph 均已 pin `gpui-pre =0.3.15`，而 `crates/linkrs-gpui/Cargo.lock` 仍锁定 `0.3.10`，Cargo.toml 注释亦写 0.3.10。

**渲染 API 断裂**

- `graph_view` 从 `compograph_render` 移至 `compograph_host_gpui`，签名由 7 参数扩展为 11 参数，新增 `ImageCache`、`GraphTokens`、富内容回调、`MinimapView`。
- `subscribe_repaint` 从 `compograph_render` 移至 `compograph_host_gpui`，并新增 `GraphHub` 参数。

**响应式驱动 API 断裂**

- `LayoutDriver` 从 `compograph_layout` 移至 `compograph_host_gpui`，`new` 与 `set_engine` 等接口新增 `GraphHub` 参数。
- 所有图结构变更须经 `update_graph(&store, &hub, cx, ...)` 路由，由 hub 统一发出事件；直接调用 store 变更方法不再触发重绘订阅。

**新功能未接入**

- 小地图：内核 `build_minimap` / `emit_minimap` 与 host 透传均已就绪，桌面端没有任何小地图视图。
- 富内容：内核 `emit_paint_with_content` 与 host 的 `content_of` 回调已就绪，桌面端始终传空。
- 边虚线：内核 `EdgeDash` 与三端命令展开已就绪，桌面端置信度映射仍只用透明度与线宽。

## 迁移目标

1. 桌面客户端通过 `cargo check`，无需修改 gpui-base 或内核 crate。
2. 与 gpui-kit、compograph 对齐到同一 `gpui-pre` 快照，遵循上游同版本升级约束。
3. 完整接入小地图、富内容、边虚线三项新能力。
4. 保持现有交互行为（点选、拖拽、框选、滚轮缩放、布局切换）与视觉风格不变。

## 分阶段实施

### 阶段一：依赖与版本对齐

更新 `crates/linkrs-gpui/Cargo.toml`：

- 将 `gpui-tray` 路径改为 `../gpui-kit/crates/tray/crates/host-gpui`，保留 `default-features = false` 与 `gpui-kit` feature。
- 新增 `compograph-host-gpui = { path = "../gpui-kit/crates/compograph/crates/host-gpui" }`。
- 将注释中 GPUI 快照说明由 0.3.10 改为 0.3.15。
- 保留 `compograph-render` 依赖（仍提供绘制计划、相机、主题 token、小地图等类型）。
- 刷新 `crates/linkrs-gpui/Cargo.lock`，使 `gpui-pre` 系列解析到 0.3.15。

### 阶段二：宿主 API 迁移

在 `src/components/graph_host.rs` 中：

- 导入改为从 `compograph_host_gpui` 获取 `graph_view`、`LayoutDriver`、`subscribe_repaint`、`GraphHub`、`update_graph`、`theme::from_kit`；从 `compograph_layout` 仅保留 `LayoutRegistry`。
- `GraphModel` 新增 `hub: Entity<GraphHub>` 与 `images: ImageCache` 字段；`new` 接收 hub，`subscribe_repaint(cx, &hub, &store)` 替换旧订阅。
- `set_graph` 中的节点与边写入改为 `update_graph` 路由，确保布局驱动收到变更事件。
- `render_canvas_frame` 改为从 `compograph_host_gpui` 调用 `graph_view`，补齐 `ImageCache`、`GraphTokens`、富内容回调与小地图参数。

在 `src/views/graph.rs` 中：

- `LayoutDriver` 导入改为 `compograph_host_gpui::LayoutDriver`，构造时传入 hub。
- 创建 `GraphHub` 实体并传给 `GraphModel::new` 与布局驱动。
- `render_canvas` 通过 `gpui_kit::component::theme::Theme::global(cx)` 与 `from_kit` 生成 `GraphTokens`，传给画布帧。

### 阶段三：新功能接入

**小地图**：`GraphModel` 在 `plans` 时调用 `build_minimap(positions, &camera, viewport, rect, NODE_SIDE, pad)`，将视图随帧传给 `graph_view`。小地图矩形固定在画布右下角，尺寸按视口比例计算；颜色由 `GraphTokens` 统一提供，不额外定义色值。

**富内容**：`content_of` 回调按节点返回 `NodeContent`，把标签中的类型短名映射为副标题；不引入图标与徽标槽位。

**边虚线**：把置信度映射从“透明度加线宽”扩展为叠加 `EdgeDash`：实线表示确定边，虚线表示推断边，点线表示外部来源边；选中高亮逻辑保持不变。

### 阶段四：编译验证

运行 `cargo check --manifest-path crates/linkrs-gpui/Cargo.toml`，逐一修复类型与签名错误，直到无错误通过。

## 验收标准

- 依赖解析通过，`gpui-pre` 解析为 0.3.15。
- `cargo check` 无错误。
- 小地图在画布右下角显示，随相机缩放与节点位置变化。
- 富内容副标题与边虚线样式在图中可见。
- 既有交互（点选、拖拽、框选、缩放、布局切换）保持不变。

## 约束

- 代码、注释、日志与错误信息使用英文；文档使用中文；代码文件中不出现中文。
- 注释只描述代码意图，不引用任何文档结构标识符。
- 不修改 gpui-base；不改 compograph 内核 crate；不重新引入 gpui 源码或子模块挂载点。
- 遵循 GPUI builder 风格，条件表达使用 `when` / `when_some` / `map`，不拆成可变临时变量再赋值。
- 公共跨层类型保持字段私有，通过构造器与访问器暴露。

## 实施结果

本方案已全部落地，`cargo check --manifest-path crates/linkrs-gpui/Cargo.toml` 通过。实际改动如下。

**依赖层（`crates/linkrs-gpui/Cargo.toml`）**

- `gpui-tray` 改为 `package = "tray-host-gpui"` 并指向 `gpui-kit/crates/tray/crates/host-gpui`。
- 新增 `compograph-host-gpui` 路径依赖。
- 新增 `[patch.crates-io]`，把 `gpui-component` 与 `gpui-kit-assets` 指向 vendored 子模块，消除 `gpui-kit-default-icons` 的 links 冲突。
- `gpui-kit` 显式启用 `gpui-pre`、`x11`、`web-threads` feature（新版 default 不再由客户端继承）。
- 快照注释更新为 0.3.15，Cargo.lock 刷新，`gpui-pre` 解析为 0.3.15。

**根 workspace（`Cargo.toml`）与语法层**

- `tree-sitter` 由 0.26.13 升为 0.27.2，与 vendored gpui-kit 统一，消除 `links = "tree-sitter"` 冲突；生成的 parser ABI 15 落在新运行时的 13–15 接受区间。
- `crates/linkrs-grammar/src/lib.rs` 适配 0.27 API：`QueryMatch::captures` 字段改为 `captures()` 方法。

**渲染层（`components/graph_host.rs`、`views/graph.rs`、`views/schema.rs`）**

- `graph_view`、`LayoutDriver`、`subscribe_repaint`，`GraphHub`、`update_graph` 改从 `compograph_host_gpui` 获取。
- `GraphModel` 持有 hub 与 `ImageCache`，图结构变更经 `update_graph` 路由以驱动布局与重绘订阅。
- 新增 `graph_tokens` helper 把 gpui-kit 主题语义色映射为 `GraphTokens`，画布随明暗主题变化。
- 新增 `build_minimap` 生成的小地图视图，锚定画布右下角。
- 新增 `content_of` 回调，把节点标签中的类型短名作为副标题。
- 新增 `edge_dash_for`，把含 provenance 标记的边映射为虚线或点线，其余保持实线以维持原视觉。
- `render_canvas_frame` 改为接收 `&ImageCache` 与 `&GraphTokens`，并用 `use<'a>` 精确捕获生命周期，满足 Rust 2024 的 impl Trait 规则。

**工具链**

gpui-pre 0.3.15 的部分宏依赖 nightly 特性（`trim_prefix`），与 gpui-kit 官方 CI 一致，使用 `nightly-2026-10-31` 构建。稳定版工具链需在 gpui-macros 启用对应 feature 后才能编译。

**验证**

- `cargo check --manifest-path crates/linkrs-gpui/Cargo.toml`：通过。
- `cargo fmt --manifest-path crates/linkrs-gpui/Cargo.toml`：已格式化。
- 未做运行时 GUI 验证（无显示环境）；小地图落位、副标题与虚线的视觉效果需在带显示的环境人工确认。
