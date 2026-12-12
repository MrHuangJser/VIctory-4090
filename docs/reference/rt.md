# 光追与环境光

[English](../en/reference/rt.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_AMBIENT` | 数值 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_AIR` | 模式或字符串 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_ASIDE` | 布尔 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_CHROMA_SCRUB` | 模式或字符串 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_ONCE` | 布尔 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_RT` | 模式或字符串 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SHADE` | 模式或字符串 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SPECULAR` | 数值 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SPECULAR_BOUND` | 布尔 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_BVH_SIZE_ANSWER` | 数值 | [`crates/victory-gpu/src/dxr.rs`](../../crates/victory-gpu/src/dxr.rs) |
| `VICTORY_D3D12_DEBUG` | 布尔 | [`crates/victory-shader/src/emit/host.rs`](../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_HW_RT` | 默认关，1 开启 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_ARENA` | 默认开，0 关闭 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_AUTO_COMPACT` | 默认开，0 关闭 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_CHECK` | 默认关，1 开启 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_COMPACT` | 见实现 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_ENHANCED_BARRIERS` | 布尔 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_EVICT` | 默认开，0 关闭 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_IDLE_S` | 时长或间隔 | [`crates/victory-gpu/src/hwrt/arena.rs`](../../crates/victory-gpu/src/hwrt/arena.rs) |
| `VICTORY_HW_RT_REFIT` | 布尔 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_SCOPED_BLAS_BARRIER` | 默认开，0 关闭 | [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_TUNE_FLAGS` | 布尔 | [`crates/victory-gpu/src/hwrt/abi.rs`](../../crates/victory-gpu/src/hwrt/abi.rs) |
| `VICTORY_MIRROR_AMBIENT` | 数值 | [`crates/victory-gpu/src/mirror.rs`](../../crates/victory-gpu/src/mirror.rs) |
| `VICTORY_PROBE_NEUTRAL` | 数值 | [`crates/victory-gpu/src/ambient.rs`](../../crates/victory-gpu/src/ambient.rs) |
