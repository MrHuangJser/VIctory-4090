# GPU submission, synchronisation and memory · 1

[简体中文](../../reference/gpu-1.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_AHEAD_GAP_KB` | See source | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_AHEAD_GAP_MB` | See source | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_AHEAD_MB` | See source | [`crates/victory-gpu/src/texture/ahead.rs`](../../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_AHEAD_WORKERS` | See source | [`crates/victory-gpu/src/texture/ahead.rs`](../../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_ALLOCATOR_TRIM` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_ALLOCATOR_TRIM_S` | duration / interval | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_AMBIENT_SPECULAR_ALPHA` | bool | [`crates/victory-gpu/src/draw/bind.rs`](../../../crates/victory-gpu/src/draw/bind.rs) |
| `VICTORY_ASK_EARLY` | mode / string | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASK_FIRST` | bool | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASK_HOLD_ALL` | mode / string | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASYNC_COMPUTE` | Off; 1 enables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_ASYNC_CROSS_COPY` | Off; 1 enables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_ASYNC_HEAP_TEXTURES` | On; 0 disables | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ASYNC_SEND_TAKE` | On; 0 disables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_ASYNC_SUBMIT` | bool | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_BAKE_SCOPED_FLUSH` | On; 0 disables | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BAKE_TEXTURES_MS` | duration / interval | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BARRIER_TEST_SECS` | numeric / tuning | [`crates/victory-gpu/src/copystat.rs`](../../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_BAR_WINDOW_HEAP` | On; 0 disables | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_BATCH_STATE_BARRIERS` | On; 0 disables | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_BENCH_CSV` | mode / string | [`crates/victory-gpu/src/host/frame_log.rs`](../../../crates/victory-gpu/src/host/frame_log.rs) |
| `VICTORY_BIND_CACHE` | bool | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BUDGET_PACK` | bool | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_BUFFERS_AHEAD` | numeric / tuning | [`crates/victory-gpu/src/ahead.rs`](../../../crates/victory-gpu/src/ahead.rs) |
| `VICTORY_BUFFER_POOL` | mode / string | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_BUILD_NAME` | mode / string | [`crates/victory-gpu/build.rs`](../../../crates/victory-gpu/build.rs) |
| `VICTORY_BURY_LAG` | duration / interval | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_BVH_SIZES_WAIT` | bool | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_BVH_SIZE_COPY` | bool | [`crates/victory-gpu/src/host/place.rs`](../../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_BVH_TRACE` | bool | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_CACHE_CORES` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CARD_ACCOUNTING` | bool | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_CARD_BUFFERS` | bool | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MIN_KB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MIN_MB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_COMPARE_MULTI` | On; 0 disables | [`crates/victory-gpu/src/host/check.rs`](../../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_CARD_CPU_HEAP` | bool | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_CARD_REHASH_RUNS` | bool | [`crates/victory-gpu/src/host/check.rs`](../../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_CARD_ROOM_FOR_TARGETS_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS` | duration / interval | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_CARD_STEPS` | mode / string | [`crates/victory-gpu/src/host/card_steps.rs`](../../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_CARD_STEPS_BEFORE_ASK` | On; 0 disables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_CARD_STEPS_JOIN` | numeric / tuning | [`crates/victory-gpu/src/host/card_steps.rs`](../../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_CARD_WINDOWS_IDLE_MS` | duration / interval | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_LATE` | numeric / tuning | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_MB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_PERCENT` | numeric / tuning | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CCD1_CORE_PIN` | On; 0 disables | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CHECK_DEGRADE` | bool | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CHECK_FG_CAP_2` | bool | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CHECK_MOTION` | bool | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SKIP_EVALUATE` | mode / string | [`crates/victory-gpu/src/streamline/probe.rs`](../../../crates/victory-gpu/src/streamline/probe.rs) |
| `VICTORY_CHECK_SPLIT_TOKEN` | mode / string | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SR_ASYNC` | mode / string | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SR_INIT_FAIL` | bool | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CLAMP_EARLY` | bool | [`crates/victory-gpu/src/indirect.rs`](../../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_CLOSE_LEAN` | mode / string | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_COALESCE_BARRIERS` | On; 0 disables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_COALESCE_CARD_EXEC` | On; 0 disables | [`crates/victory-gpu/src/host/check.rs`](../../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_COALESCE_FOLDED_US` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_COALESCE_SHADOW_REFRESH` | On; 0 disables | [`crates/victory-gpu/src/host/list_ops.rs`](../../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_COLD_WW_GUARD` | On; 0 disables | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_COMING_AT_SUBMIT` | On; 0 disables | [`crates/victory-gpu/src/host/list_ops.rs`](../../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_COMMIT_FLOOR_MB` | size / budget | [`crates/victory-gpu/src/memguard.rs`](../../../crates/victory-gpu/src/memguard.rs) |
| `VICTORY_COMMIT_GROWTH` | bool | [`crates/victory-gpu/src/residency.rs`](../../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_COPY_BESIDE` | Off; 1 enables | [`crates/victory-gpu/src/titlewrite.rs`](../../../crates/victory-gpu/src/titlewrite.rs) |
| `VICTORY_COPY_OVER_TITLE` | mode / string | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_CPU_LOG` | bool | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CROSS_BAR` | See source | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SHADOW_SYNC` | On; 0 disables | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SMALL_INLINE` | On; 0 disables | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SPLICE` | On; 0 disables | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_UPLOAD_MAX_MB` | See source | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_D3D12_BACKGROUND` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_DRED` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_GBV` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_WARP` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DECLARE_ONCE` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DEFER_TABLE_BATCH` | On; 0 disables | [`crates/victory-gpu/src/descriptor/host/list_views.rs`](../../../crates/victory-gpu/src/descriptor/host/list_views.rs) |
| `VICTORY_DIRECT_L1` | On; 0 disables | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_DRIVER_CACHE` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DUE_INDEX` | bool | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_DUMP_READS` | bool | [`crates/victory-gpu/src/draw/table_cache.rs`](../../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_DUP_CENSUS` | numeric / tuning | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_DYNAMIC_SLOTS` | numeric / tuning | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_EAGER_COMPUTE` | See source | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_EARLY_TEXTURES_MS` | duration / interval | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ENHANCED_BARRIERS` | bool | [`crates/victory-gpu/src/host/buffers.rs`](../../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_EXACT_POOL_MB` | size / budget | [`crates/victory-gpu/src/shadow/exact.rs`](../../../crates/victory-gpu/src/shadow/exact.rs) |
