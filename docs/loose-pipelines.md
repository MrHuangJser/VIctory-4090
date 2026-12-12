# 分散管线：识别和回退

[English](en/loose-pipelines.md) · [文档目录](README.md)

当日志说管线来自分散部件时，要先分辨图形和计算两条路径。一次拒绝不意味着最终没有可用管线。

## 计算路径

`device.rs` 将 `0x218` 交给 `pipeline::deserialize_compute`。实际开关是 `VICTORY_DESERIALIZE_COMPUTE=1`，不是旧笔记中的 `VICTORY_LOOSE_COMPUTE`。默认拒绝这条尝试，让调用方走普通容器路径。

启用时检查包、元数据和计算程序部件，再重组为可翻译的容器。部件缺失时输出指针保持空并返回参数错误。历史实验曾出现只剩界面的灰屏，不能把接受更多管线当成正确性证据。

## 图形路径

`0x1c8` 仍经 `unknown_pipeline`。图形管线还涉及插值、输入布局和阶段签名。缺失的元数据不能从计算路径简单套用。记录后续是否有成功的替代创建、实际丢绘和画面变化。

实现位置：[`crates/victory-gpu/src/device.rs`](../crates/victory-gpu/src/device.rs) · [`crates/victory-gpu/src/pipeline.rs`](../crates/victory-gpu/src/pipeline.rs)
