# 管线与缓存

[English](../en/reference/cache.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_ACTIVATE_RAYS` | 布尔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_BVH_BUILDER` | 布尔 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_BVH_MISS` | 布尔 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_BVH_QUARANTINE` | 布尔 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_COMPUTE_KEEP` | 数值 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_DESERIALIZE_COMPUTE` | 默认关，1 开启 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_DESERIALIZE_DUMP` | 模式或字符串 | [`crates/victory-gpu/src/device.rs`](../../crates/victory-gpu/src/device.rs) |
| `VICTORY_DUMP_PSO` | 模式或字符串 | [`crates/victory-gpu/src/device.rs`](../../crates/victory-gpu/src/device.rs) |
| `VICTORY_DXC` | 路径 | [`crates/victory-gpu/src/hlsl.rs`](../../crates/victory-gpu/src/hlsl.rs) |
| `VICTORY_HELD_FRAME_MS` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LEAVE_OUT` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LIBRARY_DIR` | 路径 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_KEEP_MB` | 容量或预算 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_LOADS` | 数值 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_BUSY_S` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_MADE` | 数值 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_QUIET` | 数值 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_S` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_TIMER_S` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LIBRARY_SHARDS` | 数值 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_STATIC_SAMPLERS` | 布尔 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_TRIM` | 默认开，0 关闭 | [`crates/victory-gpu/src/pipeline/library.rs`](../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LOOSE_COMPUTE` | 布尔 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_LOOSE_PIPELINES` | 布尔 | [`crates/victory-gpu/src/device.rs`](../../crates/victory-gpu/src/device.rs) |
| `VICTORY_LOOSE_PSO_TRACE` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/loose_trace.rs`](../../crates/victory-gpu/src/pipeline/loose_trace.rs) |
| `VICTORY_LOOSE_PSO_TRACE_LIMIT` | 数值 | [`crates/victory-gpu/src/pipeline/loose_trace.rs`](../../crates/victory-gpu/src/pipeline/loose_trace.rs) |
| `VICTORY_MED3_CLAMP` | 模式或字符串 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_MINMAX_NONZERO` | 模式或字符串 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_NAN_SCRUB` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_PIPELINE_ASKED_WORKERS` | 数值 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_BOOK` | 布尔 | [`crates/victory-gpu/src/pipeline/known.rs`](../../crates/victory-gpu/src/pipeline/known.rs) |
| `VICTORY_PIPELINE_COMPUTE_WAIT_MS` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_KEEP_FREE` | 数值 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_LOWEST` | 布尔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_SLOW` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_SLOW_QUIET` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_WAIT_MS` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_WORKERS` | 数值 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_ROOT_SRV_DIRECT` | 布尔 | [`crates/victory-gpu/src/pipeline/host.rs`](../../crates/victory-gpu/src/pipeline/host.rs) |
| `VICTORY_RT_RESOLVE` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_RT_SKIP_DEAD` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_RT_SKIP_GATHER_COPY` | 模式或字符串 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_SCREEN_WAIT_MS` | 时长或间隔 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_SHADER_CAPS` | 布尔 | [`crates/victory-gpu/src/pipeline/refused.rs`](../../crates/victory-gpu/src/pipeline/refused.rs) |
| `VICTORY_SHADER_SAVE` | 模式或字符串 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_SHADER_SOURCE_HASH` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SHADER_SWITCHES` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SKIP_PIPELINES` | 模式或字符串 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_TRANSLATE_JOBS` | 数值 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_WAVE_FOLDED_ONLY` | 模式或字符串 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_WAVE_FOLDED_SKIP` | 模式或字符串 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
