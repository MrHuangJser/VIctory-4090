# 测试、基准与示例

[English](../en/reference/testing.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_A` | 见实现 | [`crates/victory-gpu/tests/unit/ab.rs`](../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_ACCEPTANCE` | 布尔 | [`crates/victory-gpu/tests/unit/pool.rs`](../../crates/victory-gpu/tests/unit/pool.rs) |
| `VICTORY_B` | 见实现 | [`crates/victory-gpu/tests/unit/ab.rs`](../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_BCPACK_CASES` | 模式或字符串 | [`crates/victory-formats/tests/unit/bcpack.rs`](../../crates/victory-formats/tests/unit/bcpack.rs) |
| `VICTORY_BCPACK_TABLES` | 模式或字符串 | [`crates/victory-formats/tests/unit/bcpack.rs`](../../crates/victory-formats/tests/unit/bcpack.rs) |
| `VICTORY_BENCH_CHUNKS` | 模式或字符串 | [`crates/victory-hle/tests/unit/modules/dstorage.rs`](../../crates/victory-hle/tests/unit/modules/dstorage.rs) |
| `VICTORY_BENCH_CS` | 模式或字符串 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_FILE` | 路径 | [`crates/victory-gpu/tests/unit/texture/allocation_costs.rs`](../../crates/victory-gpu/tests/unit/texture/allocation_costs.rs) |
| `VICTORY_BENCH_HOLES` | 布尔 | [`crates/victory-gpu/tests/unit/host/refresh_tests.rs`](../../crates/victory-gpu/tests/unit/host/refresh_tests.rs) |
| `VICTORY_BENCH_LOAD` | 数值 | [`crates/victory-gpu/tests/unit/shadow/wide_tests.rs`](../../crates/victory-gpu/tests/unit/shadow/wide_tests.rs) |
| `VICTORY_BENCH_N` | 数值 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_S` | 时长或间隔 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_THREADS` | 数值 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_WARP` | 布尔 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BLOCK_WAY` | 模式或字符串 | [`crates/victory-gpu/tests/unit/indirect.rs`](../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_CACHE_BVH_NO_HIT_KEY_CHILD` | 模式或字符串 | [`crates/victory-gpu/tests/unit/shader_cache.rs`](../../crates/victory-gpu/tests/unit/shader_cache.rs) |
| `VICTORY_CACHE_KEY_CHILD` | 模式或字符串 | [`crates/victory-gpu/tests/unit/shader_cache.rs`](../../crates/victory-gpu/tests/unit/shader_cache.rs) |
| `VICTORY_CONSOLE_DXC` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/diff_tests.rs`](../../crates/victory-shader/tests/unit/emit/diff_tests.rs) |
| `VICTORY_DIFF_ONLY` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/diff_tests.rs`](../../crates/victory-shader/tests/unit/emit/diff_tests.rs) |
| `VICTORY_DISPLAY_PROFILE_TEST_IMAGE` | 模式或字符串 | [`apps/victory/tests/unit/heap_budget.rs`](../../apps/victory/tests/unit/heap_budget.rs) |
| `VICTORY_EXIT_CHILD` | 布尔 | [`crates/victory-loader/tests/unit/threads.rs`](../../crates/victory-loader/tests/unit/threads.rs) |
| `VICTORY_FFX_DLL` | 路径 | [`crates/victory-gpu/tests/unit/pipeline.rs`](../../crates/victory-gpu/tests/unit/pipeline.rs) |
| `VICTORY_HEAP_WINDOWS` | 模式或字符串 | [`crates/victory-loader/tests/unit/heap_sites.rs`](../../crates/victory-loader/tests/unit/heap_sites.rs) |
| `VICTORY_HOST_LOCK_CHILD` | 模式或字符串 | [`crates/victory-hle/tests/unit/host/imp.rs`](../../crates/victory-hle/tests/unit/host/imp.rs) |
| `VICTORY_KNOWN_SHADERS` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/rayquery.rs`](../../crates/victory-shader/tests/unit/emit/rayquery.rs) |
| `VICTORY_MEMBENCH_STRICT` | 布尔 | [`crates/victory-gpu/tests/unit/host/membench.rs`](../../crates/victory-gpu/tests/unit/host/membench.rs) |
| `VICTORY_NONE_SUCH` | 见实现 | [`crates/victory-gpu/tests/unit/ab.rs`](../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_PAD_SECONDS` | 时长或间隔 | [`crates/victory-hle/tests/unit/modules/gameinput/playstation.rs`](../../crates/victory-hle/tests/unit/modules/gameinput/playstation.rs) |
| `VICTORY_PC_DXC` | 模式或字符串 | [`crates/victory-gpu/tests/unit/pipeline/host.rs`](../../crates/victory-gpu/tests/unit/pipeline/host.rs) |
| `VICTORY_PERF_SUMMARY` | 见实现 | [`crates/victory-core/tests/unit/launcher_config.rs`](../../crates/victory-core/tests/unit/launcher_config.rs) |
| `VICTORY_PROBE` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/probe_tests.rs`](../../crates/victory-shader/tests/unit/emit/probe_tests.rs) |
| `VICTORY_REF_PS` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/mod.rs`](../../crates/victory-shader/tests/unit/emit/mod.rs) |
| `VICTORY_REF_VS` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/mod.rs`](../../crates/victory-shader/tests/unit/emit/mod.rs) |
| `VICTORY_REQUIRE_HW_GPU` | 布尔 | [`crates/victory-shader/tests/unit/emit/wave64_tests.rs`](../../crates/victory-shader/tests/unit/emit/wave64_tests.rs) |
| `VICTORY_SAVE_CHILD` | 模式或字符串 | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SAVE_OP` | 模式或字符串 | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SAVE_STOP` | 模式或字符串 | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SCRATCH_E2E_CHILD` | 模式或字符串 | [`crates/victory-gpu/tests/unit/host/card_steps.rs`](../../crates/victory-gpu/tests/unit/host/card_steps.rs) |
| `VICTORY_SHADER_FILTER` | 模式或字符串 | [`crates/victory-shader/tests/unit/emit/rayquery.rs`](../../crates/victory-shader/tests/unit/emit/rayquery.rs) |
| `VICTORY_TEST_D3D_DEBUG` | 布尔 | [`crates/victory-gpu/tests/replay.rs`](../../crates/victory-gpu/tests/replay.rs) |
| `VICTORY_TEST_DEBUG_LAYER` | 布尔 | [`crates/victory-gpu/tests/unit/descriptor/host/view_limit_tests.rs`](../../crates/victory-gpu/tests/unit/descriptor/host/view_limit_tests.rs) |
| `VICTORY_TEST_DYNAMIC_SLOTS_CHILD` | 模式或字符串 | [`crates/victory-gpu/tests/unit/descriptor/host.rs`](../../crates/victory-gpu/tests/unit/descriptor/host.rs) |
| `VICTORY_TEST_LOAD` | 数值 | [`crates/victory-gpu/tests/unit/cores.rs`](../../crates/victory-gpu/tests/unit/cores.rs) |
| `VICTORY_TEST_PAGE_DIR` | 路径 | [`crates/victory-gpu/tests/unit/shadow/file_backing_tests.rs`](../../crates/victory-gpu/tests/unit/shadow/file_backing_tests.rs) |
| `VICTORY_TEST_PLACE` | 模式或字符串 | [`crates/victory-gpu/tests/unit/cores.rs`](../../crates/victory-gpu/tests/unit/cores.rs) |
| `VICTORY_TEST_PSO_DIR` | 路径 | [`crates/victory-gpu/tests/unit/pipeline.rs`](../../crates/victory-gpu/tests/unit/pipeline.rs) |
| `VICTORY_TEST_ROUNDS` | 数值 | [`crates/victory-gpu/tests/unit/host/refresh_tests.rs`](../../crates/victory-gpu/tests/unit/host/refresh_tests.rs) |
| `VICTORY_TILES_TEST_CARD` | 布尔 | [`crates/victory-gpu/tests/unit/tiles.rs`](../../crates/victory-gpu/tests/unit/tiles.rs) |
| `VICTORY_TRAP_LOG` | 路径 | [`crates/victory-loader/tests/unit/thunks.rs`](../../crates/victory-loader/tests/unit/thunks.rs) |
| `VICTORY_WATER_LIGHT` | 见实现 | [`crates/victory-core/tests/unit/launcher_config.rs`](../../crates/victory-core/tests/unit/launcher_config.rs) |
| `VICTORY_XMA_REFERENCE` | 模式或字符串 | [`crates/victory-formats/tests/unit/xma.rs`](../../crates/victory-formats/tests/unit/xma.rs) |
| `VICTORY_XMA_STREAMS` | 模式或字符串 | [`crates/victory-formats/tests/unit/xma.rs`](../../crates/victory-formats/tests/unit/xma.rs) |
| `VICTORY_XMEM_RANGE_LOCK_CHILD` | 模式或字符串 | [`crates/victory-hle/tests/unit/modules/xmem.rs`](../../crates/victory-hle/tests/unit/modules/xmem.rs) |
