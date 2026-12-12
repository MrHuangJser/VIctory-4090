# 单帧录制与离线回放

[English](en/replay.md) · [文档目录](README.md)

回放记录的是宿主 D3D12 工作和输入，不是可播放的视频。做画面瞬态排查请看[视频验收](ai-research-guide.md)。录制目录和所有回放产物必须放在仓库外。

## 录制边界

```text
cargo build --locked --profile diag -p victory --features diagnostics
victory.exe replay --help
```

设置 `VICTORY_RECORD=<folder>`。`VICTORY_RECORD_AT` 接受设备创建后的相对秒数或 `f<frame>`；也可以在目标目录创建 `go` 文件触发。`VICTORY_RECORD_FRAMES` 默认 1。只有旧列表没有被记录时才考虑 `VICTORY_RECORD_ALWAYS=1`。

触发后可能要等列表完全覆盖。核对成功标记、`frame.bin` 和 `notes.txt`；若有 `failed.txt` 先查失败原因。录制会排空队列，不能用这段停顿推算正常帧时间。

## 回放与比较

```text
victory.exe replay <capture> --timing lists --loops 10
victory.exe replay <capture> --listing 3..7
```

先在同一设备、驱动、构建上重复基线，再改变一个条件。`--compare` 用于结果检查；`--retranslate` 用当前翻译器重建程序。区分屏障合并、缓冲操作和辅助哈希的成本。跳过步骤只用于估计上限，不能作为正确性证明。

| 问题 | 对照选项 | 如何解释 |
|---|---|---|
| 哪个列表最慢 | `--timing lists` 与 `--timing detailed` | 详细时间戳本身有成本，重叠指令不能按独立耗时相加 |
| 参数限幅开销 | `--batch-clamps`、`--skip-clamps` | 比较批处理和理论上限 |
| 屏障开销 | `--merge-barriers`、`--no-barriers` | 后者会改变同步语义，不能用于生产 |
| 显存位置 | `--buffers vram`、`--buffers sysmem` | 用 `--only-buffers` 限定一类资源 |
| 重放依赖 | `--no-restore`、`--only 3..7` | 用于发现输入依赖，不能混入常规基准 |

## 定位像素和差异

先查列表和目标，再查改变目标像素的操作与输入。区分原始场景、叠加 UI 和最终呈现。发现差异先找首次不一致的写入，而不是最后一次读取。命令组合以该构建的 `--help` 为准。

未捕获的队列工作、跨帧依赖和外部 SDK 状态都会限制回放。旧捕获若曾导致设备挂起，不要反复运行。更多实验设计见[低帧回放计划](gpu-low-frame-replay-plan.md)。

实现位置：[`apps/victory/src/replay.rs`](../apps/victory/src/replay.rs) · [`crates/victory-gpu/src/replay/record.rs`](../crates/victory-gpu/src/replay/record.rs)
