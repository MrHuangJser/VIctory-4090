# GPU 提交、同步与内存 · 1

[English](../en/reference/gpu-1.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_AHEAD_GAP_KB` | 见实现 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_AHEAD_GAP_MB` | 见实现 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_AHEAD_MB` | 见实现 | [`crates/victory-gpu/src/texture/ahead.rs`](../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_AHEAD_WORKERS` | 见实现 | [`crates/victory-gpu/src/texture/ahead.rs`](../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_ALLOCATOR_TRIM` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_ALLOCATOR_TRIM_S` | 时长或间隔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_AMBIENT_SPECULAR_ALPHA` | 布尔 | [`crates/victory-gpu/src/draw/bind.rs`](../../crates/victory-gpu/src/draw/bind.rs) |
| `VICTORY_ASK_EARLY` | 模式或字符串 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASK_FIRST` | 布尔 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASK_HOLD_ALL` | 模式或字符串 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_ASYNC_COMPUTE` | 默认关，1 开启 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_ASYNC_CROSS_COPY` | 默认关，1 开启 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_ASYNC_HEAP_TEXTURES` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ASYNC_SEND_TAKE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_ASYNC_SUBMIT` | 布尔 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_BAKE_SCOPED_FLUSH` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BAKE_TEXTURES_MS` | 时长或间隔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BARRIER_TEST_SECS` | 数值 | [`crates/victory-gpu/src/copystat.rs`](../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_BAR_WINDOW_HEAP` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_BATCH_STATE_BARRIERS` | 默认开，0 关闭 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_BENCH_CSV` | 模式或字符串 | [`crates/victory-gpu/src/host/frame_log.rs`](../../crates/victory-gpu/src/host/frame_log.rs) |
| `VICTORY_BIND_CACHE` | 布尔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_BUDGET_PACK` | 布尔 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_BUFFERS_AHEAD` | 数值 | [`crates/victory-gpu/src/ahead.rs`](../../crates/victory-gpu/src/ahead.rs) |
| `VICTORY_BUFFER_POOL` | 模式或字符串 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_BUILD_NAME` | 模式或字符串 | [`crates/victory-gpu/build.rs`](../../crates/victory-gpu/build.rs) |
| `VICTORY_BURY_LAG` | 时长或间隔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_BVH_SIZES_WAIT` | 布尔 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_BVH_SIZE_COPY` | 布尔 | [`crates/victory-gpu/src/host/place.rs`](../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_BVH_TRACE` | 布尔 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_CACHE_CORES` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CARD_ACCOUNTING` | 布尔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_CARD_BUFFERS` | 布尔 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MIN_KB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_BUFFERS_MIN_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_COMPARE_MULTI` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/check.rs`](../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_CARD_CPU_HEAP` | 布尔 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_CARD_REHASH_RUNS` | 布尔 | [`crates/victory-gpu/src/host/check.rs`](../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_CARD_ROOM_FOR_TARGETS_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS` | 时长或间隔 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_CARD_STEPS` | 模式或字符串 | [`crates/victory-gpu/src/host/card_steps.rs`](../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_CARD_STEPS_BEFORE_ASK` | 默认开，0 关闭 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_CARD_STEPS_JOIN` | 数值 | [`crates/victory-gpu/src/host/card_steps.rs`](../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_CARD_WINDOWS_IDLE_MS` | 时长或间隔 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_LATE` | 数值 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CARD_WINDOWS_PERCENT` | 数值 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_CCD1_CORE_PIN` | 默认开，0 关闭 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CHECK_DEGRADE` | 布尔 | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CHECK_FG_CAP_2` | 布尔 | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CHECK_MOTION` | 布尔 | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SKIP_EVALUATE` | 模式或字符串 | [`crates/victory-gpu/src/streamline/probe.rs`](../../crates/victory-gpu/src/streamline/probe.rs) |
| `VICTORY_CHECK_SPLIT_TOKEN` | 模式或字符串 | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SR_ASYNC` | 模式或字符串 | [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../crates/victory-gpu/src/streamline/probe/combined.rs) |
| `VICTORY_CHECK_SR_INIT_FAIL` | 布尔 | [`crates/victory-gpu/src/streamline/probe/fg.rs`](../../crates/victory-gpu/src/streamline/probe/fg.rs) |
| `VICTORY_CLAMP_EARLY` | 布尔 | [`crates/victory-gpu/src/indirect.rs`](../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_CLOSE_LEAN` | 模式或字符串 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_COALESCE_BARRIERS` | 默认开，0 关闭 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_COALESCE_CARD_EXEC` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/check.rs`](../../crates/victory-gpu/src/host/check.rs) |
| `VICTORY_COALESCE_FOLDED_US` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_COALESCE_SHADOW_REFRESH` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/list_ops.rs`](../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_COLD_WW_GUARD` | 默认开，0 关闭 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_COMING_AT_SUBMIT` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/list_ops.rs`](../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_COMMIT_FLOOR_MB` | 容量或预算 | [`crates/victory-gpu/src/memguard.rs`](../../crates/victory-gpu/src/memguard.rs) |
| `VICTORY_COMMIT_GROWTH` | 布尔 | [`crates/victory-gpu/src/residency.rs`](../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_COPY_BESIDE` | 默认关，1 开启 | [`crates/victory-gpu/src/titlewrite.rs`](../../crates/victory-gpu/src/titlewrite.rs) |
| `VICTORY_COPY_OVER_TITLE` | 模式或字符串 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_CPU_LOG` | 布尔 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_CROSS_BAR` | 见实现 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SHADOW_SYNC` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SMALL_INLINE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_SPLICE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_CROSS_UPLOAD_MAX_MB` | 见实现 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_D3D12_BACKGROUND` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_DRED` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_GBV` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_D3D12_WARP` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DECLARE_ONCE` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DEFER_TABLE_BATCH` | 默认开，0 关闭 | [`crates/victory-gpu/src/descriptor/host/list_views.rs`](../../crates/victory-gpu/src/descriptor/host/list_views.rs) |
| `VICTORY_DIRECT_L1` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_DRIVER_CACHE` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_DUE_INDEX` | 布尔 | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_DUMP_READS` | 布尔 | [`crates/victory-gpu/src/draw/table_cache.rs`](../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_DUP_CENSUS` | 数值 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_DYNAMIC_SLOTS` | 数值 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_EAGER_COMPUTE` | 见实现 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_EARLY_TEXTURES_MS` | 时长或间隔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ENHANCED_BARRIERS` | 布尔 | [`crates/victory-gpu/src/host/buffers.rs`](../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_EXACT_POOL_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/exact.rs`](../../crates/victory-gpu/src/shadow/exact.rs) |
