# Tests, benchmarks and examples

[简体中文](../../reference/testing.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_A` | See source | [`crates/victory-gpu/tests/unit/ab.rs`](../../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_ACCEPTANCE` | bool | [`crates/victory-gpu/tests/unit/pool.rs`](../../../crates/victory-gpu/tests/unit/pool.rs) |
| `VICTORY_B` | See source | [`crates/victory-gpu/tests/unit/ab.rs`](../../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_BCPACK_CASES` | mode / string | [`crates/victory-formats/tests/unit/bcpack.rs`](../../../crates/victory-formats/tests/unit/bcpack.rs) |
| `VICTORY_BCPACK_TABLES` | mode / string | [`crates/victory-formats/tests/unit/bcpack.rs`](../../../crates/victory-formats/tests/unit/bcpack.rs) |
| `VICTORY_BENCH_CHUNKS` | mode / string | [`crates/victory-hle/tests/unit/modules/dstorage.rs`](../../../crates/victory-hle/tests/unit/modules/dstorage.rs) |
| `VICTORY_BENCH_CS` | mode / string | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_FILE` | path | [`crates/victory-gpu/tests/unit/texture/allocation_costs.rs`](../../../crates/victory-gpu/tests/unit/texture/allocation_costs.rs) |
| `VICTORY_BENCH_HOLES` | bool | [`crates/victory-gpu/tests/unit/host/refresh_tests.rs`](../../../crates/victory-gpu/tests/unit/host/refresh_tests.rs) |
| `VICTORY_BENCH_LOAD` | numeric / tuning | [`crates/victory-gpu/tests/unit/shadow/wide_tests.rs`](../../../crates/victory-gpu/tests/unit/shadow/wide_tests.rs) |
| `VICTORY_BENCH_N` | numeric / tuning | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_S` | duration / interval | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_THREADS` | numeric / tuning | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BENCH_WARP` | bool | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_BLOCK_WAY` | mode / string | [`crates/victory-gpu/tests/unit/indirect.rs`](../../../crates/victory-gpu/tests/unit/indirect.rs) |
| `VICTORY_CACHE_BVH_NO_HIT_KEY_CHILD` | mode / string | [`crates/victory-gpu/tests/unit/shader_cache.rs`](../../../crates/victory-gpu/tests/unit/shader_cache.rs) |
| `VICTORY_CACHE_KEY_CHILD` | mode / string | [`crates/victory-gpu/tests/unit/shader_cache.rs`](../../../crates/victory-gpu/tests/unit/shader_cache.rs) |
| `VICTORY_CONSOLE_DXC` | mode / string | [`crates/victory-shader/tests/unit/emit/diff_tests.rs`](../../../crates/victory-shader/tests/unit/emit/diff_tests.rs) |
| `VICTORY_DIFF_ONLY` | mode / string | [`crates/victory-shader/tests/unit/emit/diff_tests.rs`](../../../crates/victory-shader/tests/unit/emit/diff_tests.rs) |
| `VICTORY_DISPLAY_PROFILE_TEST_IMAGE` | mode / string | [`apps/victory/tests/unit/heap_budget.rs`](../../../apps/victory/tests/unit/heap_budget.rs) |
| `VICTORY_EXIT_CHILD` | bool | [`crates/victory-loader/tests/unit/threads.rs`](../../../crates/victory-loader/tests/unit/threads.rs) |
| `VICTORY_FFX_DLL` | path | [`crates/victory-gpu/tests/unit/pipeline.rs`](../../../crates/victory-gpu/tests/unit/pipeline.rs) |
| `VICTORY_HEAP_WINDOWS` | mode / string | [`crates/victory-loader/tests/unit/heap_sites.rs`](../../../crates/victory-loader/tests/unit/heap_sites.rs) |
| `VICTORY_HOST_LOCK_CHILD` | mode / string | [`crates/victory-hle/tests/unit/host/imp.rs`](../../../crates/victory-hle/tests/unit/host/imp.rs) |
| `VICTORY_KNOWN_SHADERS` | mode / string | [`crates/victory-shader/tests/unit/emit/rayquery.rs`](../../../crates/victory-shader/tests/unit/emit/rayquery.rs) |
| `VICTORY_MEMBENCH_STRICT` | bool | [`crates/victory-gpu/tests/unit/host/membench.rs`](../../../crates/victory-gpu/tests/unit/host/membench.rs) |
| `VICTORY_NONE_SUCH` | See source | [`crates/victory-gpu/tests/unit/ab.rs`](../../../crates/victory-gpu/tests/unit/ab.rs) |
| `VICTORY_PAD_SECONDS` | duration / interval | [`crates/victory-hle/tests/unit/modules/gameinput/playstation.rs`](../../../crates/victory-hle/tests/unit/modules/gameinput/playstation.rs) |
| `VICTORY_PC_DXC` | mode / string | [`crates/victory-gpu/tests/unit/pipeline/host.rs`](../../../crates/victory-gpu/tests/unit/pipeline/host.rs) |
| `VICTORY_PERF_SUMMARY` | See source | [`crates/victory-core/tests/unit/launcher_config.rs`](../../../crates/victory-core/tests/unit/launcher_config.rs) |
| `VICTORY_PROBE` | mode / string | [`crates/victory-shader/tests/unit/emit/probe_tests.rs`](../../../crates/victory-shader/tests/unit/emit/probe_tests.rs) |
| `VICTORY_REF_PS` | mode / string | [`crates/victory-shader/tests/unit/emit/mod.rs`](../../../crates/victory-shader/tests/unit/emit/mod.rs) |
| `VICTORY_REF_VS` | mode / string | [`crates/victory-shader/tests/unit/emit/mod.rs`](../../../crates/victory-shader/tests/unit/emit/mod.rs) |
| `VICTORY_REQUIRE_HW_GPU` | bool | [`crates/victory-shader/tests/unit/emit/wave64_tests.rs`](../../../crates/victory-shader/tests/unit/emit/wave64_tests.rs) |
| `VICTORY_SAVE_CHILD` | mode / string | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SAVE_OP` | mode / string | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SAVE_STOP` | mode / string | [`crates/victory-hle/tests/unit/modules/xgamesave.rs`](../../../crates/victory-hle/tests/unit/modules/xgamesave.rs) |
| `VICTORY_SCRATCH_E2E_CHILD` | mode / string | [`crates/victory-gpu/tests/unit/host/card_steps.rs`](../../../crates/victory-gpu/tests/unit/host/card_steps.rs) |
| `VICTORY_SHADER_FILTER` | mode / string | [`crates/victory-shader/tests/unit/emit/rayquery.rs`](../../../crates/victory-shader/tests/unit/emit/rayquery.rs) |
| `VICTORY_TEST_D3D_DEBUG` | bool | [`crates/victory-gpu/tests/replay.rs`](../../../crates/victory-gpu/tests/replay.rs) |
| `VICTORY_TEST_DEBUG_LAYER` | bool | [`crates/victory-gpu/tests/unit/descriptor/host/view_limit_tests.rs`](../../../crates/victory-gpu/tests/unit/descriptor/host/view_limit_tests.rs) |
| `VICTORY_TEST_DYNAMIC_SLOTS_CHILD` | mode / string | [`crates/victory-gpu/tests/unit/descriptor/host.rs`](../../../crates/victory-gpu/tests/unit/descriptor/host.rs) |
| `VICTORY_TEST_LOAD` | numeric / tuning | [`crates/victory-gpu/tests/unit/cores.rs`](../../../crates/victory-gpu/tests/unit/cores.rs) |
| `VICTORY_TEST_PAGE_DIR` | path | [`crates/victory-gpu/tests/unit/shadow/file_backing_tests.rs`](../../../crates/victory-gpu/tests/unit/shadow/file_backing_tests.rs) |
| `VICTORY_TEST_PLACE` | mode / string | [`crates/victory-gpu/tests/unit/cores.rs`](../../../crates/victory-gpu/tests/unit/cores.rs) |
| `VICTORY_TEST_PSO_DIR` | path | [`crates/victory-gpu/tests/unit/pipeline.rs`](../../../crates/victory-gpu/tests/unit/pipeline.rs) |
| `VICTORY_TEST_ROUNDS` | numeric / tuning | [`crates/victory-gpu/tests/unit/host/refresh_tests.rs`](../../../crates/victory-gpu/tests/unit/host/refresh_tests.rs) |
| `VICTORY_TILES_TEST_CARD` | bool | [`crates/victory-gpu/tests/unit/tiles.rs`](../../../crates/victory-gpu/tests/unit/tiles.rs) |
| `VICTORY_TRAP_LOG` | path | [`crates/victory-loader/tests/unit/thunks.rs`](../../../crates/victory-loader/tests/unit/thunks.rs) |
| `VICTORY_WATER_LIGHT` | See source | [`crates/victory-core/tests/unit/launcher_config.rs`](../../../crates/victory-core/tests/unit/launcher_config.rs) |
| `VICTORY_XMA_REFERENCE` | mode / string | [`crates/victory-formats/tests/unit/xma.rs`](../../../crates/victory-formats/tests/unit/xma.rs) |
| `VICTORY_XMA_STREAMS` | mode / string | [`crates/victory-formats/tests/unit/xma.rs`](../../../crates/victory-formats/tests/unit/xma.rs) |
| `VICTORY_XMEM_RANGE_LOCK_CHILD` | mode / string | [`crates/victory-hle/tests/unit/modules/xmem.rs`](../../../crates/victory-hle/tests/unit/modules/xmem.rs) |
