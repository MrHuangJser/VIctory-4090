# 着色器翻译

[English](../en/reference/shader.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_ADAPTER` | 模式或字符串 | [`crates/victory-shader/src/emit/host.rs`](../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_ALL_RESOURCES_BOUND` | 见实现 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_BVH_BOUNDS` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_BVH_FENCES` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_BVH_NO_HIT` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_CODE_TABLE_AFTER` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_DEFRAG` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_DEFRAG_TALLY` | 见实现 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_DESC_WHY` | 布尔 | [`crates/victory-shader/src/emit/descriptor_data.rs`](../../crates/victory-shader/src/emit/descriptor_data.rs) |
| `VICTORY_DXIL` | 路径 | [`crates/victory-shader/src/emit/validator.rs`](../../crates/victory-shader/src/emit/validator.rs) |
| `VICTORY_EARLY_DEPTH` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_F16_NEAREST` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FAST_FLOAT` | 见实现 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_FILTER_3D` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FIRSTLANE_OWN` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FIRST_HALF` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_FOLD_DUMP` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_FOLD_HEAVY_BARRIERS` | 见实现 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_GROUP_SYNC` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_HDR_CLAMP` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_HEAP_CBV_RAW` | 见实现 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_HELPER_OWN` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_HW_RT_WHY` | 布尔 | [`crates/victory-shader/src/emit/rayquery.rs`](../../crates/victory-shader/src/emit/rayquery.rs) |
| `VICTORY_LDS_BOUNDS` | 布尔 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_BOUNDS_EXEMPT` | 模式或字符串 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_FIRST_INIT` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_LDS_INIT_HOIST` | 布尔 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_LAST_RESORT` | 模式或字符串 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_LOOP_ATOMICS` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_LDS_MESH_FREE` | 布尔 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_LDS_WRITE_ONLY_OK` | 布尔 | [`crates/victory-shader/src/emit/lds.rs`](../../crates/victory-shader/src/emit/lds.rs) |
| `VICTORY_LOOPS_WAVE` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_MEMORY_NEAR` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_MESH_EARLY_STORES` | 布尔 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_MESH_LINK` | 布尔 | [`crates/victory-shader/src/emit/mesh_link.rs`](../../crates/victory-shader/src/emit/mesh_link.rs) |
| `VICTORY_MESH_OUTPUT_STRICT` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_MESH_SINGLE_EMIT` | 见实现 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_PORT_CBV` | 布尔 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_QUAD_DIVERGENT` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_QUAD_HELPER` | 默认开，0 关闭 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_RAW_HIGH` | 布尔 | [`crates/victory-shader/src/resource.rs`](../../crates/victory-shader/src/resource.rs) |
| `VICTORY_RDNA_FLOAT` | 模式或字符串 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SAFE_SINGLE_WAVE` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SAMPLED_MARKS` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_SHADER_CENSUS` | 布尔 | [`crates/victory-shader/src/emit/bitcode/census.rs`](../../crates/victory-shader/src/emit/bitcode/census.rs) |
| `VICTORY_SHADER_LOOP_LIMIT` | 数值 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SHADER_OPT` | 数值 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_SPINE_HANDLE_CACHE` | 见实现 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_STRICT_JOINS` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_TBUF_BRANCHLESS` | 见实现 | [`crates/victory-shader/src/emit/shader.rs`](../../crates/victory-shader/src/emit/shader.rs) |
| `VICTORY_THREAD_TICKET` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_UNIFORM_LOADS` | 布尔 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_WARP` | 模式或字符串 | [`crates/victory-shader/src/emit/host.rs`](../../crates/victory-shader/src/emit/host.rs) |
| `VICTORY_WATER_VOLUME_PORTALS` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_DEEP_SKIPS` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_FOLDED` | 布尔 | [`crates/victory-shader/src/fold.rs`](../../crates/victory-shader/src/fold.rs) |
| `VICTORY_WAVE_LOCAL` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_OWN_BITS` | 布尔 | [`crates/victory-shader/src/emit/lower.rs`](../../crates/victory-shader/src/emit/lower.rs) |
| `VICTORY_WAVE_PAIR` | 布尔 | [`crates/victory-shader/src/emit/lower/pair.rs`](../../crates/victory-shader/src/emit/lower/pair.rs) |
| `VICTORY_WAVE_PAIR_NOT` | 模式或字符串 | [`crates/victory-shader/src/emit/lower/pair.rs`](../../crates/victory-shader/src/emit/lower/pair.rs) |
| `VICTORY_WAVE_WHY` | 布尔 | [`crates/victory-shader/src/ir.rs`](../../crates/victory-shader/src/ir.rs) |
| `VICTORY_WAVE_WIDE` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_WIDE_FALLBACK` | 布尔 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
| `VICTORY_WAVE_WIDE_FALLBACK_SKIP` | 模式或字符串 | [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs) |
| `VICTORY_ZERO_LDS_HALF_MEETS` | 见实现 | [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs) |
