# 资源释放与 Linux 内存回收

[English](../en/research/resource-retention.md) · [文档目录](../README.md)

合成程序不启动游戏，也不创建渲染窗口。每个进程提交四波 32 MiB 拷贝，经过八次栅栏核对 128 MiB 数据；每次等待上限为三秒。

## 先建立生命周期对照

```sh
cargo build --locked --release -p victory-gpu --example resource_retention
```

每种模式用新进程。`release` 每轮释放，`reuse` 等栅栏后复用，`hold` 留到最后；三者请求的默认缓冲峰值分别为 32、32、128 MiB，另有各 32 MiB 上传与读回缓冲。`--small` 用 64 KiB 替代 4 MiB 分块。

## 对齐进程与主机采样

独立前缀和 cgroup v2 服务能减少无关进程干扰。用适配器 UUID 核对设备。每次输出到仓库外的新文件，`--sync` 握手使观察者和程序对齐。DXGI 查询失败的 `NA` 不是零。

```sh
python3 scripts/sample_resource_retention.py <wine> <resource_retention.exe> release <GPU-UUID> <output.jsonl>
```

固定 `memory.max`、交换策略和文件读取计划，只改变 `memory.high`；重复时反转顺序。用 PSI 总时长量化停顿、用 `memory.events` 计数。若未产生回收或没有重叠读取，不计为有效对照。参阅 [cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory-interface-files) 与 [DXGI](https://learn.microsoft.com/windows/win32/api/dxgi1_4/nf-dxgi1_4-idxgiadapter3-queryvideomemoryinfo)。

实现位置：[`scripts/sample_resource_retention.py`](../../scripts/sample_resource_retention.py) · [`crates/victory-gpu/examples/resource_retention.rs`](../../crates/victory-gpu/examples/resource_retention.rs)
