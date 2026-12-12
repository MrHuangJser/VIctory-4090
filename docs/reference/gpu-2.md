# GPU 提交、同步与内存 · 2

[English](../en/reference/gpu-2.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_EXACT_SLAB` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow/exact.rs`](../../crates/victory-gpu/src/shadow/exact.rs) |
| `VICTORY_FACE_HEADROOM_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_FAST_CORES` | 数值 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_FAST_LIST_RESET` | 默认开，0 关闭 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_FENCE_WAIT_MS` | 时长或间隔 | [`crates/victory-gpu/src/fence.rs`](../../crates/victory-gpu/src/fence.rs) |
| `VICTORY_FIRST_WAVE_LISTS` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FIRST_WAVE_PARTS` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FOLD_FORCE_MS` | 时长或间隔 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FRAMEGEN_ROOM_RESERVE` | 布尔 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_FRAME_CSV` | 见实现 | [`crates/victory-gpu/src/host/frame_log.rs`](../../crates/victory-gpu/src/host/frame_log.rs) |
| `VICTORY_FRAME_INTERVAL_MS` | 时长或间隔 | [`crates/victory-gpu/src/frame.rs`](../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_FRAME_INTERVAL_US` | 时长或间隔 | [`crates/victory-gpu/src/frame.rs`](../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_FRAME_SAMPLES` | 模式或字符串 | [`crates/victory-gpu/src/host/present.rs`](../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_GIANT_STRIPE_KB` | 容量或预算 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GPU_LOAD_MS` | 时长或间隔 | [`crates/victory-gpu/src/queue.rs`](../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_GPU_MARKERS` | 见实现 | [`crates/victory-gpu/src/host/markers.rs`](../../crates/victory-gpu/src/host/markers.rs) |
| `VICTORY_GPU_RO_SKIP` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_GPU_TIMES` | 布尔 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_GPU_TIMING` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_GROUP_WAITS` | 模式或字符串 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_GUARDED_DIRTY_STRIPE_KB` | 见实现 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GUARD_AHEAD` | 默认关，1 开启 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GUARD_DIFF_COPY` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_GUARD_HOT` | 数值 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_HOT_ALIAS` | 见实现 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_HOT_DIFF_MS` | 见实现 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_REST` | 默认开，0 关闭 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_UNLOCKED_VP` | 默认开，0 关闭 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_HEAP_HOOKS` | 布尔 | [`crates/victory-gpu/src/heap_hooks.rs`](../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_HEAP_HOOKS_STRICT` | 布尔 | [`crates/victory-gpu/src/heap_hooks.rs`](../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_HEAP_ROUND` | 见实现 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_HEAP_SYNC_AT_SUBMIT` | 布尔 | [`crates/victory-gpu/src/heap_marks.rs`](../../crates/victory-gpu/src/heap_marks.rs) |
| `VICTORY_HEAP_SYNC_EARLY` | 数值 | [`crates/victory-gpu/src/descriptor.rs`](../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_HEAP_SYNC_FIRST` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_HELPER_PRIORITY` | 数值 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_HOST_RDNA` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_HOST_TEXTURE_SWEEP` | 布尔 | [`crates/victory-gpu/src/residency.rs`](../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_IDLE_RECLAIM` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_IDLE_RT_EVICT` | 默认关，1 开启 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_INDIRECT_BATCH` | 模式或字符串 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_INDIRECT_REST` | 模式或字符串 | [`crates/victory-gpu/src/indirect.rs`](../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_INDIRECT_STATS` | 模式或字符串 | [`crates/victory-gpu/src/host/list_ops.rs`](../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_INDIRECT_WIDE` | 模式或字符串 | [`crates/victory-gpu/src/indirect.rs`](../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_INDIRECT_WINDOW` | 布尔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_INPLACE` | 数值 | [`crates/victory-gpu/src/inplace.rs`](../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_MB` | 容量或预算 | [`crates/victory-gpu/src/inplace.rs`](../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_PROBE` | 数值 | [`crates/victory-gpu/src/inplace.rs`](../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_PROBE_MB` | 容量或预算 | [`crates/victory-gpu/src/inplace.rs`](../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_JOIN_COPIES` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_JOIN_COPY_SAFE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_JOIN_LISTS` | 数值 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_JOIN_PARTS` | 数值 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_KEEP_SHOWN` | 数值 | [`crates/victory-gpu/src/descriptor/host/translate.rs`](../../crates/victory-gpu/src/descriptor/host/translate.rs) |
| `VICTORY_LANDED_LAG` | 时长或间隔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LAND_ECHO` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LAND_SKIP` | 布尔 | [`crates/victory-gpu/src/land.rs`](../../crates/victory-gpu/src/land.rs) |
| `VICTORY_LAND_THREADS` | 数值 | [`crates/victory-gpu/src/land.rs`](../../crates/victory-gpu/src/land.rs) |
| `VICTORY_LATE_WAIT` | 模式或字符串 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LATE_WAITS` | 布尔 | [`crates/victory-gpu/src/frame.rs`](../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_LATE_WAIT_LISTS` | 数值 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_LAZY_BACK` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LAZY_BACK_BESIDE` | 默认关，1 开启 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LEARNED_PIECES` | 默认关，1 开启 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LEVELS_MIN_KB` | 容量或预算 | [`crates/victory-gpu/src/tiles.rs`](../../crates/victory-gpu/src/tiles.rs) |
| `VICTORY_LEVELS_ON_DEMAND` | 模式或字符串 | [`crates/victory-gpu/src/tiles.rs`](../../crates/victory-gpu/src/tiles.rs) |
| `VICTORY_LIST_CCD` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIST_COALESCE_BARRIERS` | 默认开，0 关闭 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_POOL_IDLE_S` | 时长或间隔 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_PRIORITY` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIST_PUT_CHECK` | 模式或字符串 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_SLOTS` | 数值 | [`crates/victory-gpu/src/draw/table_cache.rs`](../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_LIST_SOFT_CCD` | 默认关，1 开启 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIVE_CONFIG` | 见实现 | [`crates/victory-gpu/src/host/live_config.rs`](../../crates/victory-gpu/src/host/live_config.rs) |
| `VICTORY_LOWSPEC_ADAPTIVE` | 布尔 | [`crates/victory-gpu/src/ahead.rs`](../../crates/victory-gpu/src/ahead.rs) |
| `VICTORY_LOWSPEC_SNAPSHOT_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/card_io.rs`](../../crates/victory-gpu/src/shadow/card_io.rs) |
| `VICTORY_LOW_EARLY_MB` | 容量或预算 | [`crates/victory-gpu/src/upload.rs`](../../crates/victory-gpu/src/upload.rs) |
| `VICTORY_MEMORY_CARD_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_MEMORY_DUMP` | 模式或字符串 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_MEMORY_FLOOR_MB` | 容量或预算 | [`crates/victory-gpu/src/memguard.rs`](../../crates/victory-gpu/src/memguard.rs) |
| `VICTORY_MEMORY_NO_WAIT` | 布尔 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_MEMORY_OWNER_STATS` | 默认关，1 开启 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_MEMORY_TRACE` | 布尔 | [`crates/victory-gpu/src/host/present.rs`](../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_MESH_REST` | 模式或字符串 | [`crates/victory-gpu/src/mesh_rest.rs`](../../crates/victory-gpu/src/mesh_rest.rs) |
| `VICTORY_NARROW_ACCESS` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/place.rs`](../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NARROW_BARRIERS` | 模式或字符串 | [`crates/victory-gpu/src/host/place.rs`](../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NARROW_SYNC_ENHANCED` | 默认开，0 关闭 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
| `VICTORY_NARROW_TEX` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/place.rs`](../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NATIVE_1440P` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_NOT_ZEROED` | 数值 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_NO_EMPTY_GLOBAL_UAV` | 默认开，0 关闭 | [`crates/victory-gpu/src/list.rs`](../../crates/victory-gpu/src/list.rs) |
