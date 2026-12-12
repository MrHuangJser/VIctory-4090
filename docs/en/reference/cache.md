# Pipelines and caches

[简体中文](../../reference/cache.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_ACTIVATE_RAYS` | bool | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_BVH_BUILDER` | bool | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_BVH_MISS` | bool | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_BVH_QUARANTINE` | bool | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_COMPUTE_KEEP` | numeric / tuning | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_DESERIALIZE_COMPUTE` | Off; 1 enables | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_DESERIALIZE_DUMP` | mode / string | [`crates/victory-gpu/src/device.rs`](../../../crates/victory-gpu/src/device.rs) |
| `VICTORY_DUMP_PSO` | mode / string | [`crates/victory-gpu/src/device.rs`](../../../crates/victory-gpu/src/device.rs) |
| `VICTORY_DXC` | path | [`crates/victory-gpu/src/hlsl.rs`](../../../crates/victory-gpu/src/hlsl.rs) |
| `VICTORY_HELD_FRAME_MS` | duration / interval | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LEAVE_OUT` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LIBRARY_DIR` | path | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_KEEP_MB` | size / budget | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_LOADS` | numeric / tuning | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_BUSY_S` | duration / interval | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_MADE` | numeric / tuning | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_QUIET` | numeric / tuning | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_S` | duration / interval | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_SAVE_TIMER_S` | duration / interval | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_LIBRARY_SHARDS` | numeric / tuning | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_STATIC_SAMPLERS` | bool | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LIBRARY_TRIM` | On; 0 disables | [`crates/victory-gpu/src/pipeline/library.rs`](../../../crates/victory-gpu/src/pipeline/library.rs) |
| `VICTORY_LOOSE_COMPUTE` | bool | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_LOOSE_PIPELINES` | bool | [`crates/victory-gpu/src/device.rs`](../../../crates/victory-gpu/src/device.rs) |
| `VICTORY_LOOSE_PSO_TRACE` | mode / string | [`crates/victory-gpu/src/pipeline/loose_trace.rs`](../../../crates/victory-gpu/src/pipeline/loose_trace.rs) |
| `VICTORY_LOOSE_PSO_TRACE_LIMIT` | numeric / tuning | [`crates/victory-gpu/src/pipeline/loose_trace.rs`](../../../crates/victory-gpu/src/pipeline/loose_trace.rs) |
| `VICTORY_MED3_CLAMP` | mode / string | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_MINMAX_NONZERO` | mode / string | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_NAN_SCRUB` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_PIPELINE_ASKED_WORKERS` | numeric / tuning | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_BOOK` | bool | [`crates/victory-gpu/src/pipeline/known.rs`](../../../crates/victory-gpu/src/pipeline/known.rs) |
| `VICTORY_PIPELINE_COMPUTE_WAIT_MS` | duration / interval | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_KEEP_FREE` | numeric / tuning | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_LOWEST` | bool | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_SLOW` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_SLOW_QUIET` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_WAIT_MS` | duration / interval | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PIPELINE_WORKERS` | numeric / tuning | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_ROOT_SRV_DIRECT` | bool | [`crates/victory-gpu/src/pipeline/host.rs`](../../../crates/victory-gpu/src/pipeline/host.rs) |
| `VICTORY_RT_RESOLVE` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_RT_SKIP_DEAD` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_RT_SKIP_GATHER_COPY` | mode / string | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_SCREEN_WAIT_MS` | duration / interval | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_SHADER_CAPS` | bool | [`crates/victory-gpu/src/pipeline/refused.rs`](../../../crates/victory-gpu/src/pipeline/refused.rs) |
| `VICTORY_SHADER_SAVE` | mode / string | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_SHADER_SOURCE_HASH` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SHADER_SWITCHES` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SKIP_PIPELINES` | mode / string | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_TRANSLATE_JOBS` | numeric / tuning | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_WAVE_FOLDED_ONLY` | mode / string | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_WAVE_FOLDED_SKIP` | mode / string | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
