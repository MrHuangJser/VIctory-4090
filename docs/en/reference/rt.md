# Ray tracing and ambient light

[简体中文](../../reference/rt.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_AMBIENT` | numeric / tuning | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_AIR` | mode / string | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_ASIDE` | bool | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_CHROMA_SCRUB` | mode / string | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_ONCE` | bool | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_RT` | mode / string | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SHADE` | mode / string | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SPECULAR` | numeric / tuning | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_AMBIENT_SPECULAR_BOUND` | bool | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
| `VICTORY_BVH_SIZE_ANSWER` | numeric / tuning | [`crates/victory-gpu/src/dxr.rs`](../../../crates/victory-gpu/src/dxr.rs) |
| `VICTORY_D3D12_DEBUG` | bool | [`crates/victory-shader/src/emit/host.rs`](../../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_HW_RT` | Off; 1 enables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_ARENA` | On; 0 disables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_AUTO_COMPACT` | On; 0 disables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_CHECK` | Off; 1 enables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_COMPACT` | See source | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_ENHANCED_BARRIERS` | bool | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_EVICT` | On; 0 disables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_IDLE_S` | duration / interval | [`crates/victory-gpu/src/hwrt/arena.rs`](../../../crates/victory-gpu/src/hwrt/arena.rs) |
| `VICTORY_HW_RT_REFIT` | bool | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_SCOPED_BLAS_BARRIER` | On; 0 disables | [`crates/victory-gpu/src/hwrt.rs`](../../../crates/victory-gpu/src/hwrt.rs) |
| `VICTORY_HW_RT_TUNE_FLAGS` | bool | [`crates/victory-gpu/src/hwrt/abi.rs`](../../../crates/victory-gpu/src/hwrt/abi.rs) |
| `VICTORY_MIRROR_AMBIENT` | numeric / tuning | [`crates/victory-gpu/src/mirror.rs`](../../../crates/victory-gpu/src/mirror.rs) |
| `VICTORY_PROBE_NEUTRAL` | numeric / tuning | [`crates/victory-gpu/src/ambient.rs`](../../../crates/victory-gpu/src/ambient.rs) |
