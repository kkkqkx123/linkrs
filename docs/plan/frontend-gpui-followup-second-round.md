# 桌面端 GPUI 后续增强第二轮

## 背景

前两轮已完成 Web 端与 GPUI 端的 UI/UX 对齐及后续收敛，并在
`frontend-gpui-uiux-followup-design.md` 中保留了四项尚未落地的后续增强：

1. 概览自动轮询与骨架屏；
2. 顶栏健康详情弹出层；
3. 图面板 PNG 导出、批量任务错误明细表格化、Schema ER 详情编辑跳转；
4. 快捷帮助浮层的完整焦点陷阱。

本轮针对上述剩余项给出细化方案并完成实现。

## 修改方案

### 1. 概览自动轮询与骨架屏

当前状态：概览只能手动刷新，首次进入时直接显示空占位值；统计流未接入概览。

方案：

- 在 `OverviewPanel` 增加 `loaded`、`stream_live`、`generation` 状态与 5 秒
  轮询循环；首次请求返回前以 `skeleton_rows` 渲染骨架屏，避免空状态闪烁。
- 接入 `monitoring_service::stream`：流在线时直接反序列化 `database`、
  `system` 快照更新 KPI，轮询只兜底刷新查询计数；流断开后自动恢复完整
  四项刷新。
- 所有异步写回通过 `generation` 校验，视图释放后定时循环与流任务自动退出。

涉及文件：`crates/linkrs-gpui/src/views/overview.rs`。

### 2. 顶栏健康详情弹出层

当前状态：点击顶栏健康胶囊只会重新探测延迟，没有详情浮层。

方案：

- 在 `connection_service` 增加 `health_detail`，读取完整 `/v1/health` 负载
  （服务名、版本、健康状态、检查项）。
- `MainWindow` 增加浮层状态（开关、加载中、健康详情、系统快照、错误、
  上次检查时间）；点击健康胶囊切换浮层并懒加载健康详情与系统资源快照。
- 浮层以遮罩 + 右上角卡片实现：点击遮罩、关闭按钮或 `Esc` 均可关闭；
  卡片展示连接状态、端点、服务、版本、健康状态、延迟、进程内存、磁盘用量、
  活跃连接与上次检查时间，并支持手动刷新与错误提示。
- 浮层内容沿用 `kv_list` 与现有主题语义色，新增文案写入中英文目录。

涉及文件：`crates/linkrs-gpui/src/services/connection_service.rs`、
`crates/linkrs-gpui/src/views/main_window.rs`、
`crates/linkrs-gpui/messages/en.json`、`crates/linkrs-gpui/messages/zh.json`、
`crates/linkrs-gpui/src/i18n.rs`。

### 3. 图面板 PNG 导出

当前状态：图面板只支持场景 JSON 导出与加载。

方案：

- 在 `GraphModel` 增加 `export_png_bytes`，复用画布同一套节点配色、选中
  高亮、边颜色/虚线、标签文本与图片缓存，通过 compograph 的
  `ExportSnapshot` + `ExportScope::FullGraph` 以 2 倍分辨率软件光栅化并编码
  PNG。
- 工具栏增加 PNG 导出按钮，空图禁用；输出路径由场景路径推导（`.json` 替换
  为 `.png`，否则补 `.png`），写入成功后走统一通知与错误上报流程。

涉及文件：`crates/linkrs-gpui/src/components/graph_host.rs`、
`crates/linkrs-gpui/src/views/graph.rs`。

### 4. 批量任务错误明细表格化

当前状态：执行批量任务后仅展示状态 JSON，执行结果与错误明细未单独呈现。

方案：

- `BatchPanel` 保存最近一次 `execute` 返回的 `BatchResultData`，新建/删除任务
  时清空。
- 渲染执行结果卡片：以 `kv_list` 展示顶点/边插入、更新、删除计数；错误明细
  使用 `SimpleTable` 展示序号、类型、错误信息三列，超过 50 条时仅展示前
  50 条并提示总条数；无错误时显示无错误文案。
- 新增中英文文案覆盖结果计数、错误列头与截断提示。

涉及文件：`crates/linkrs-gpui/src/views/batch.rs`、
`crates/linkrs-gpui/messages/en.json`、`crates/linkrs-gpui/messages/zh.json`。

### 5. Schema ER 详情编辑跳转

当前状态：ER 详情卡片只读展示字段，无法直接跳回树视图编辑。

方案：

- 在 ER 详情卡片头部增加“在树中编辑”按钮，点击后退出 ER 视图并保留当前
  选中目标，树视图与侧边栏修改区域立即可用。

涉及文件：`crates/linkrs-gpui/src/views/schema.rs`、
`crates/linkrs-gpui/messages/en.json`、`crates/linkrs-gpui/messages/zh.json`。

### 6. 快捷帮助浮层完整焦点陷阱

当前状态：快捷帮助浮层仅处理 Esc 关闭，Tab 焦点仍可逃逸到背后界面。

方案：

- 为帮助浮层增加独立 `FocusHandle`：打开时记录原焦点并将焦点移入浮层；
  关闭时归还焦点。
- 浮层容器接入 gpui-kit 的 `focus_trap`（同时自动 `track_focus`），Tab /
  Shift-Tab 在浮层内循环，不再逃逸。
- 浮层遮罩与关闭按钮均走带 `Window` 的关闭方法，保证焦点恢复一致。

涉及文件：`crates/linkrs-gpui/src/views/main_window.rs`。

### 7. 附带修正

- `monitoring.rs` 的冻结审计调用先取本地文案再可变借用 `cx`，消除借用冲突，
  保证当前工具链下可编译。

## 验证

```sh
# 已安装 Rust 1.97.0 与 libdbus-1-dev、libxkbcommon-dev、libxkbcommon-x11-dev
RUSTC_BOOTSTRAP=1 \
RUSTFLAGS="-Zcrate-attr=feature(trim_prefix_suffix,cfg_select,cold_path,drop_guard,if_let_guard,atomic_try_update)" \
cargo check --manifest-path crates/linkrs-gpui/Cargo.toml

RUSTC_BOOTSTRAP=1 \
RUSTFLAGS="-Zcrate-attr=feature(trim_prefix_suffix,cfg_select,cold_path,drop_guard,if_let_guard,atomic_try_update)" \
cargo test --manifest-path crates/linkrs-gpui/Cargo.toml

rustfmt --edition 2021 --check <修改的 Rust 文件>
```

结果：`cargo check` 0 错误；`cargo test` 107 项全部通过（含 i18n 目录一致性、
键引用与占位符检查）；修改文件 `rustfmt --check` 通过。
