# Shader translation

[简体中文](../../reference/shader.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_ADAPTER` | mode / string | [`crates/victory-shader/src/emit/host.rs`](../../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_ALL_RESOURCES_BOUND` | See source | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_BVH_BOUNDS` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_BVH_FENCES` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_BVH_NO_HIT` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_CODE_TABLE_AFTER` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_DEFRAG` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_DEFRAG_TALLY` | See source | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_DESC_WHY` | bool | [`crates/victory-shader/src/emit/descriptor_data.rs`](../../../crates/victory-shader/src/emit/descriptor_data.rs) |
| `VICTORY_DXIL` | path | [`crates/victory-shader/src/emit/validator.rs`](../../../crates/victory-shader/src/emit/validator.rs) |
| `VICTORY_EARLY_DEPTH` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_F16_NEAREST` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FAST_FLOAT` | See source | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_FILTER_3D` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FIRSTLANE_OWN` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FIRST_HALF` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FOLD_DUMP` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_FOLD_HEAVY_BARRIERS` | See source | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_GROUP_SYNC` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_HDR_CLAMP` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_HEAP_CBV_RAW` | See source | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_HELPER_OWN` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_HW_RT_WHY` | bool | [`crates/victory-shader/src/emit/rayquery.rs`](../../../crates/victory-shader/src/emit/rayquery.rs) |
| `VICTORY_LDS_BOUNDS` | bool | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_BOUNDS_EXEMPT` | mode / string | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_FIRST_INIT` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_LDS_INIT_HOIST` | bool | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_LAST_RESORT` | mode / string | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_LOOP_ATOMICS` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_LDS_MESH_FREE` | bool | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_WRITE_ONLY_OK` | bool | [`crates/victory-shader/src/emit/lds.rs`](../../../crates/victory-shader/src/emit/lds.rs) |
| `VICTORY_LOOPS_WAVE` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_MEMORY_NEAR` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_MESH_EARLY_STORES` | bool | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_MESH_LINK` | bool | [`crates/victory-shader/src/emit/mesh_link.rs`](../../../crates/victory-shader/src/emit/mesh_link.rs) |
| `VICTORY_MESH_OUTPUT_STRICT` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_MESH_SINGLE_EMIT` | See source | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_PORT_CBV` | bool | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_QUAD_DIVERGENT` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_QUAD_HELPER` | On; 0 disables | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_RAW_HIGH` | bool | [`crates/victory-shader/src/resource.rs`](../../../crates/victory-shader/src/resource.rs) |
| `VICTORY_RDNA_FLOAT` | mode / string | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SAFE_SINGLE_WAVE` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SAMPLED_MARKS` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_SHADER_CENSUS` | bool | [`crates/victory-shader/src/emit/bitcode/census.rs`](../../../crates/victory-shader/src/emit/bitcode/census.rs) |
| `VICTORY_SHADER_LOOP_LIMIT` | numeric / tuning | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SHADER_OPT` | numeric / tuning | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SPINE_HANDLE_CACHE` | See source | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_STRICT_JOINS` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_TBUF_BRANCHLESS` | See source | [`crates/victory-shader/src/emit/shader.rs`](../../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_THREAD_TICKET` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_UNIFORM_LOADS` | bool | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_WARP` | mode / string | [`crates/victory-shader/src/emit/host.rs`](../../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_WATER_VOLUME_PORTALS` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_DEEP_SKIPS` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_FOLDED` | bool | [`crates/victory-shader/src/fold.rs`](../../../crates/victory-shader/src/fold.rs) |
| `VICTORY_WAVE_LOCAL` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_OWN_BITS` | bool | [`crates/victory-shader/src/emit/lower.rs`](../../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_WAVE_PAIR` | bool | [`crates/victory-shader/src/emit/lower/pair.rs`](../../../crates/victory-shader/src/emit/lower/pair.rs) |
| `VICTORY_WAVE_PAIR_NOT` | mode / string | [`crates/victory-shader/src/emit/lower/pair.rs`](../../../crates/victory-shader/src/emit/lower/pair.rs) |
| `VICTORY_WAVE_WHY` | bool | [`crates/victory-shader/src/ir.rs`](../../../crates/victory-shader/src/ir.rs) |
| `VICTORY_WAVE_WIDE` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_WIDE_FALLBACK` | bool | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_WIDE_FALLBACK_SKIP` | mode / string | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_ZERO_LDS_HALF_MEETS` | See source | [`crates/victory-shader/src/emit/mod.rs`](../../../crates/victory-shader/src/emit/mod.rs) |
