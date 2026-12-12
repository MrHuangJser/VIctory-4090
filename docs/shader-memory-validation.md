# 着色器正确性与压力回收验证

[English](en/shader-memory-validation.md) · [文档目录](README.md)

这组回归测试使用合成夹具，不需要游戏。它和超分验证的判据不同：这里比较通道、掩码、写入结果和资源释放时机。

## 正确性边界

分别覆盖首活动通道、Wave64 掩码的两个半部、比较结果、标量条件与分歧后的标量值。小工作组和描述符选择不能因为其他情况需要跨半波交换，就被强制指定不合适的波宽。

## 压力下回收

区分空闲命令列表、过大的取回缓冲和仍在飞行中的分配。提交尚未完成时不得复用。分别量化压力前、回收后和再次分配时的内存及延迟。

```text
cargo test --locked -p victory-shader --lib
cargo test --locked -p victory-gpu --lib -- --test-threads=1
```

## 历史结果的范围

[上游 PR 479](https://github.com/trustno1-coder/VIctory-NVIDIA/pull/479) 的对照基线是 `64d4931b`，当时验证的来源是 `b2a3daba`。它不代表当前代码已重跑，也不支持游戏帧率结论。记录跳过的验证器、设备或编译器依赖。

[核对原始实验资料](en/shader-memory-validation.md#evidence)（仅作历史依据，旧指令与预估不代表当前行为）。
