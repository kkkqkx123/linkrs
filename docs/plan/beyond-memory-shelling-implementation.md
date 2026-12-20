# 剩余内存壳化任务：设计决策与细化实施方案

基线：`main` 提交 `a756194`（已落地 T1、T4 与 T7 可独立部分）。
剩余任务：T5 边时间戳壳化、T6 列 mmap 打开（顶点列 / 边属性）、T8 验证与回归。

## 1. 现状要点

- 边时间戳分片是按页压缩文件，不能直接按 `mmap` 切片做二分；当前加载把全表
  `EdgeTimestamps` 放入 `AuthorityMap` 堆映射。
- `edge_timestamps.get` 返回借用引用，`iter/keys/values` 暴露全表迭代，写路径直接
  修改权威状态；`edge_owner` 是稠密边 id 路由表。
- 顶点列已有目录扫描、`PageWindowCursor`、`ChunkResidency::Evicted` 与
  `.snapshot` mmap sidecar，但预算打开时仍在打开阶段逐 chunk 解码再淘汰。
- 边属性把每个 owner 组 shard 导入全局堆 `CsrWithProperties`，其
  `visibility/edge_map/row_to_edge/columns` 随边数线性常驻。
- Pure/Bundled 记录内联值已由 CSR 组壳承载，不在本次重复改造范围。

## 2. 设计决策

### D1 T5 不改时间戳 shard 格式

打开时流式消费现有分片，生成稀疏定长 dense sidecar（16 字节/边，按 edge_id
直接寻址，头部记录 count/tombstones/max_create/max_edge_id），`mmap` 后注册
page-frame。缺失/损坏 dense 时回退流式重建，不改变主分片格式。

- `AuthorityMap` 变为“覆盖层 + dense 基线”：
  - 覆盖层只存打开后的新增/修改/复活/墓碑条目；
  - `removed` 位图屏蔽已移除的基线条目，防止复活；
  - `get` 返回 `Option<EdgeTimestamps>` 值语义（16 字节 Copy）；
  - 计数与 `max_create_ts` 从 dense 头初始化，增量维护。
- checkpoint 对 clean owner 组复制/保留原 shard；对 dirty 组沿用现有重写，
  同时把覆盖层变更 patch 进 dense sidecar 并更新头部。
- 全表遍历改流式回调，避免 `keys/iter` 物化全表。

### D2 T5 点读不依赖 owner 路由

dense sidecar 以 `edge_id * 16` 直接寻址，可见性查询无需 `edge_owner`；
`edge_owner` 只服务写路径、属性路由和 checkpoint 分组。

### D3 T6 顶点列延迟 chunk

- 打开只扫描目录并建立 chunk 元数据，不再逐 chunk 解码/编码。
- 已有 `.snapshot` sidecar 直接 `mmap` 安装；缺失时按需从 columns 流式解码，
  首次读写触发的 chunk 提升为 Resident。
- flush 仅对脏 chunk 重生成 sidecar。

### D4 T6 边属性按 owner 组壳化

- 新增 `ShardedPropertyStore`：每个 owner 组登记 shell 元数据，首次访问才
  物化该组 `CsrWithProperties`；复用有界组缓存（组数 + 字节双上限）。
- 点读按 `edge_owner` 定位组；扫描/审计/索引按组流式遍历；写入物化目标组
  并记脏组/脏列。
- checkpoint clean 组复制原分片，脏组物化后按现有格式写出。

### D5 T7 遗留项不纳入本轮

流式解析直接生成有序 disk tier 需要外部排序，保留当前“文件头快开 + 流式回退
+ free list 延迟重建”，仅在 M 验收不达标时单独立项。

### D6 T8 验收

- 回归：`cargo test -p linkrs-storage --lib` 全绿，新增 T5/T6 路径测试。
- 内存：G/M 夹具 + `/proc/self/status` 采样，验证打开常驻与边数解耦、
  维护瞬时增量有界、查询循环无单调增长。

## 3. 修改步骤

### 步骤 1：T5 边时间戳壳化

- `edge/edge_table/timestamp_dense.rs`：dense sidecar 打开、构建、patch。
- `edge/edge_table/mvcc.rs`：`AuthorityMap` 基线/覆盖层、removed 位图、
   owned get、流式遍历、计数维护、reclaim。
- `edge/edge_table/checkpoint/timestamps.rs`：dense 优先加载与流式重建、
  checkpoint 复制 clean 分片与 dense patch。
- `edge/edge_table/core/owner.rs` 等调用点适配值语义与流式遍历。
- 测试：跨组可见性/墓碑、reclaim 不复活、dense 缺失回退、checkpoint/reload 一致。

### 步骤 2：T6a 顶点列延迟 chunk

- `vertex/column/chunk_residency.rs`、`column.rs`：延迟/按需提升。
- `vertex/vertex_table/persistence/load.rs`：打开不逐 chunk 解码。
- 测试：sidecar 命中/缺失/损坏、写入提升、checkpoint 往返。

### 步骤 3：T6b 边属性壳化

- 新增组壳集合与共享有界缓存，`properties` 字段切换。
- `edge/edge_table/checkpoint/properties.rs`：只建 shell，clean 组复制、
  脏组合并写出。
- 适配读/写/压缩/remap/schema 演化路径为按组或流式全组遍历。
- 测试：单组物化、跨组扫描与一致性、崩溃矩阵。

### 步骤 4：T8 验证

- 补 M 夹具与采样断言，跑全量 storage 测试与崩溃矩阵。

## 4. 实施进度

- [x] 步骤 1 T5：边时间戳壳化
  - 新增 `edge/edge_table/timestamp_dense.rs`（dense 侧车打开/构建/增量 patch）。
  - `AuthorityMap` 支持覆盖层 + dense 基线 + removed 位图，`get` 改值语义。
  - 加载优先 dense，缺失/损坏回退分片流式重建；checkpoint patch dense。
  - 通过 `edge::edge_table::{persistence,checkpoint,core}::tests` 及新增 dense 往返/
    回退测试。
- [ ] 步骤 2 T6a：顶点列延迟 chunk
- [ ] 步骤 3 T6b：边属性按组壳化
- [ ] 步骤 4 T8：M 夹具与完整回归门禁
