# GPU submission, synchronisation and memory · 2

[简体中文](../../reference/gpu-2.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_EXACT_SLAB` | On; 0 disables | [`crates/victory-gpu/src/shadow/exact.rs`](../../../crates/victory-gpu/src/shadow/exact.rs) |
| `VICTORY_FACE_HEADROOM_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_FAST_CORES` | numeric / tuning | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_FAST_LIST_RESET` | On; 0 disables | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_FENCE_WAIT_MS` | duration / interval | [`crates/victory-gpu/src/fence.rs`](../../../crates/victory-gpu/src/fence.rs) |
| `VICTORY_FIRST_WAVE_LISTS` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FIRST_WAVE_PARTS` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FOLD_FORCE_MS` | duration / interval | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_FRAMEGEN_ROOM_RESERVE` | bool | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_FRAME_CSV` | See source | [`crates/victory-gpu/src/host/frame_log.rs`](../../../crates/victory-gpu/src/host/frame_log.rs) |
| `VICTORY_FRAME_INTERVAL_MS` | duration / interval | [`crates/victory-gpu/src/frame.rs`](../../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_FRAME_INTERVAL_US` | duration / interval | [`crates/victory-gpu/src/frame.rs`](../../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_FRAME_SAMPLES` | mode / string | [`crates/victory-gpu/src/host/present.rs`](../../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_GIANT_STRIPE_KB` | size / budget | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GPU_LOAD_MS` | duration / interval | [`crates/victory-gpu/src/queue.rs`](../../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_GPU_MARKERS` | See source | [`crates/victory-gpu/src/host/markers.rs`](../../../crates/victory-gpu/src/host/markers.rs) |
| `VICTORY_GPU_RO_SKIP` | On; 0 disables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_GPU_TIMES` | bool | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_GPU_TIMING` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_GROUP_WAITS` | mode / string | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_GUARDED_DIRTY_STRIPE_KB` | See source | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GUARD_AHEAD` | Off; 1 enables | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_GUARD_DIFF_COPY` | On; 0 disables | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_GUARD_HOT` | numeric / tuning | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_HOT_ALIAS` | See source | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_HOT_DIFF_MS` | See source | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_REST` | On; 0 disables | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_GUARD_UNLOCKED_VP` | On; 0 disables | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_HEAP_HOOKS` | bool | [`crates/victory-gpu/src/heap_hooks.rs`](../../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_HEAP_HOOKS_STRICT` | bool | [`crates/victory-gpu/src/heap_hooks.rs`](../../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_HEAP_ROUND` | See source | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_HEAP_SYNC_AT_SUBMIT` | bool | [`crates/victory-gpu/src/heap_marks.rs`](../../../crates/victory-gpu/src/heap_marks.rs) |
| `VICTORY_HEAP_SYNC_EARLY` | numeric / tuning | [`crates/victory-gpu/src/descriptor.rs`](../../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_HEAP_SYNC_FIRST` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_HELPER_PRIORITY` | numeric / tuning | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_HOST_RDNA` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_HOST_TEXTURE_SWEEP` | bool | [`crates/victory-gpu/src/residency.rs`](../../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_IDLE_RECLAIM` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_IDLE_RT_EVICT` | Off; 1 enables | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_INDIRECT_BATCH` | mode / string | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_INDIRECT_REST` | mode / string | [`crates/victory-gpu/src/indirect.rs`](../../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_INDIRECT_STATS` | mode / string | [`crates/victory-gpu/src/host/list_ops.rs`](../../../crates/victory-gpu/src/host/list_ops.rs) |
| `VICTORY_INDIRECT_WIDE` | mode / string | [`crates/victory-gpu/src/indirect.rs`](../../../crates/victory-gpu/src/indirect.rs) |
| `VICTORY_INDIRECT_WINDOW` | bool | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_INPLACE` | numeric / tuning | [`crates/victory-gpu/src/inplace.rs`](../../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_MB` | size / budget | [`crates/victory-gpu/src/inplace.rs`](../../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_PROBE` | numeric / tuning | [`crates/victory-gpu/src/inplace.rs`](../../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_INPLACE_PROBE_MB` | size / budget | [`crates/victory-gpu/src/inplace.rs`](../../../crates/victory-gpu/src/inplace.rs) |
| `VICTORY_JOIN_COPIES` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_JOIN_COPY_SAFE` | On; 0 disables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_JOIN_LISTS` | numeric / tuning | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_JOIN_PARTS` | numeric / tuning | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_KEEP_SHOWN` | numeric / tuning | [`crates/victory-gpu/src/descriptor/host/translate.rs`](../../../crates/victory-gpu/src/descriptor/host/translate.rs) |
| `VICTORY_LANDED_LAG` | duration / interval | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LAND_ECHO` | On; 0 disables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LAND_SKIP` | bool | [`crates/victory-gpu/src/land.rs`](../../../crates/victory-gpu/src/land.rs) |
| `VICTORY_LAND_THREADS` | numeric / tuning | [`crates/victory-gpu/src/land.rs`](../../../crates/victory-gpu/src/land.rs) |
| `VICTORY_LATE_WAIT` | mode / string | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LATE_WAITS` | bool | [`crates/victory-gpu/src/frame.rs`](../../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_LATE_WAIT_LISTS` | numeric / tuning | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_LAZY_BACK` | On; 0 disables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LAZY_BACK_BESIDE` | Off; 1 enables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_LEARNED_PIECES` | Off; 1 enables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_LEVELS_MIN_KB` | size / budget | [`crates/victory-gpu/src/tiles.rs`](../../../crates/victory-gpu/src/tiles.rs) |
| `VICTORY_LEVELS_ON_DEMAND` | mode / string | [`crates/victory-gpu/src/tiles.rs`](../../../crates/victory-gpu/src/tiles.rs) |
| `VICTORY_LIST_CCD` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIST_COALESCE_BARRIERS` | On; 0 disables | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_POOL_IDLE_S` | duration / interval | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_PRIORITY` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIST_PUT_CHECK` | mode / string | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_LIST_SLOTS` | numeric / tuning | [`crates/victory-gpu/src/draw/table_cache.rs`](../../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_LIST_SOFT_CCD` | Off; 1 enables | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_LIVE_CONFIG` | See source | [`crates/victory-gpu/src/host/live_config.rs`](../../../crates/victory-gpu/src/host/live_config.rs) |
| `VICTORY_LOWSPEC_ADAPTIVE` | bool | [`crates/victory-gpu/src/ahead.rs`](../../../crates/victory-gpu/src/ahead.rs) |
| `VICTORY_LOWSPEC_SNAPSHOT_MB` | size / budget | [`crates/victory-gpu/src/shadow/card_io.rs`](../../../crates/victory-gpu/src/shadow/card_io.rs) |
| `VICTORY_LOW_EARLY_MB` | size / budget | [`crates/victory-gpu/src/upload.rs`](../../../crates/victory-gpu/src/upload.rs) |
| `VICTORY_MEMORY_CARD_MB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_MEMORY_DUMP` | mode / string | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_MEMORY_FLOOR_MB` | size / budget | [`crates/victory-gpu/src/memguard.rs`](../../../crates/victory-gpu/src/memguard.rs) |
| `VICTORY_MEMORY_NO_WAIT` | bool | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_MEMORY_OWNER_STATS` | Off; 1 enables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_MEMORY_TRACE` | bool | [`crates/victory-gpu/src/host/present.rs`](../../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_MESH_REST` | mode / string | [`crates/victory-gpu/src/mesh_rest.rs`](../../../crates/victory-gpu/src/mesh_rest.rs) |
| `VICTORY_NARROW_ACCESS` | On; 0 disables | [`crates/victory-gpu/src/host/place.rs`](../../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NARROW_BARRIERS` | mode / string | [`crates/victory-gpu/src/host/place.rs`](../../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NARROW_SYNC_ENHANCED` | On; 0 disables | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
| `VICTORY_NARROW_TEX` | On; 0 disables | [`crates/victory-gpu/src/host/place.rs`](../../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_NATIVE_1440P` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_NOT_ZEROED` | numeric / tuning | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_NO_EMPTY_GLOBAL_UAV` | On; 0 disables | [`crates/victory-gpu/src/list.rs`](../../../crates/victory-gpu/src/list.rs) |
