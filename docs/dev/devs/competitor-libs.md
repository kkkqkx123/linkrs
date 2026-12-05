# devs 对手基准环境：ladybug / neug 原生库与启动方法

落成：2026-12-05（实测验证）。前置阅读：`bench-env.md`（venv 与
openssl3/brotli 的来历）、`README.md`（机器快照）、`docs/dev/build/devs-sync.md`
（同步规则）。本文只写那两份没覆盖的：原生库从哪来、怎么启动、
内存数字怎么读。

## 一句话启动

```bash
source /data/kkkqkx/graphdb-ben/bench-env.sh   # PATH + LD_LIBRARY_PATH + DRY_RUN
export LBUG_C_API_LIB_PATH=/data/kkkqkx/graphdb-ben/.venv-bench/lib/liblbug.so  # 仅 ladybug
/data/kkkqkx/graphdb-ben/.venv-bench/bin/python sf1_import.py --engine ladybug|neug ...
```

`bench-env.sh` 解决 openssl3/brotli（`LD_LIBRARY_PATH`），但**不解决
liblbug**，必须另 export（见下）。

## ladybug 原生库（wheel 里没有）

- PyPI 的 `ladybug==0.22.3` wheel 只带 `_lbug.cpython-311` 扩展，
  不带 `liblbug.so`；扩展本身也硬链 `libssl.so.3`，devs 系统库只有 1.1。
- 正确组合（2026-12-05 验证可用）：`bench-env.sh` 的
  `/data/kkkqkx/tools/openssl3/lib64`（自构建，glibc 2.14 兼容）+
  下载的预编译 `liblbug.so`。
- 获取：在**有外网的机器**上跑 `ref/ladybug/scripts/download-liblbug.sh`
 （默认 shared），把 `liblbug.so*` scp 到
  `/data/kkkqkx/graphdb-ben/.venv-bench/lib/` 并建好 `liblbug.so` 软链。
- 版本：0.23.1 的 lib 配 0.22.3 的 Python 包已验证可建库执行
  （C API 稳定）；换版先做同款冒烟（建库 + 建表 + RETURN 1）。
- 注意：不要从本地（glibc 新）拷 `libssl.so.3` 到 devs，
  会报 `GLIBC_ABI_DT_RELR`；devs 只能用 `/data/kkkqkx/tools` 下自构建的。
- 冒烟命令（Database 参数是**文件路径**，传已存在目录会报
  "Database path cannot be a directory"）。

## neug（开箱即用）

- `neug==0.3.1` 自带 `neug.libs/`，无额外原生依赖，
  只需 venv python 直接 import。
- 计时用外部 wall-clock 包裹全物化（`QueryResult` 无内计时），
  AP 查询单线程（`max_thread_num` 只约束 TP 槽位），报告如实声明。

## 路径约定

| 用途 | 路径 |
|------|------|
| staging 数据（只读，勿动） | `/data/kkkqkx/graphdb-ben/data/ldbc-sf1-staging`（149 CSV） |
| 测试库/脚本/中间 CSV | `/data/kkkqkx/linkrs/work/`（已建，不用 `/tmp`） |
| linkrs 日志 | `/data/kkkqkx/linkrs/*.log` |
| 对手导入日志与结果 | `/data/kkkqkx/linkrs/work/sf1-{lbug,neug}.log`、`.json` |
| linkrs 仓库 | `/data/kkkqkx/linkrs/repo` |

导入是重操作：ladybug 与 neug **依次执行**，禁止并发；
linkrs 的 bench 同理（有全局 copy 锁，见 spill-reform）。

## 内存数字的读法（31GB 机器）

devs 总内存 **31GB**，`README.md` 快照正确。LDBC-sf1 导入时观测到
VmHWM 峰值 31GB ≈ 整机内存却无 OOM：31GB 里 27GB 是 buff/cache
（mmap 页缓存，可回收），不是堆。结论：

- VmHWM ≈ 机器总量不代表危险，`reclaim_failures=0` + 无 OOM
  才是安全判据。
- 但这也恰好证明 B4 的现状：堆内账本（8GB 预算）与实际常驻
  （31GB 峰值）脱节，靠的是"机器内存大 + 页缓存可回收"，
  不是预算。见 `docs/issue/` 瓶颈分析 B4。
