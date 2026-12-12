# GPU submission, synchronisation and memory · 3

[简体中文](../../reference/gpu-3.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_OFF_LINE` | bool | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_OFF_TITLE_CCD` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_OWNERLESS_VIEWS` | mode / string | [`crates/victory-gpu/src/descriptor.rs`](../../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_PACER_FLOOR_US` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PAGE_WRITES` | mode / string | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_PAINTED_EVERY` | duration / interval | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_PARALLEL_TEX_CATCHUP` | On; 0 disables | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_PASSES_HOT` | numeric / tuning | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_PENDING_SPANS_FAST` | On; 0 disables | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_PICKED_MB` | size / budget | [`crates/victory-gpu/src/picked.rs`](../../../crates/victory-gpu/src/picked.rs) |
| `VICTORY_PICKED_WRITES` | mode / string | [`crates/victory-gpu/src/picked.rs`](../../../crates/victory-gpu/src/picked.rs) |
| `VICTORY_PIPELINE_FAST_CORES` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_PLACED_FILLS` | bool | [`crates/victory-gpu/src/host/card_steps.rs`](../../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_PLACED_ORDER` | bool | [`crates/victory-gpu/src/host/card_steps.rs`](../../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_POOL_RECYCLE` | On; 0 disables | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_POOL_SMALL` | bool | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_POOL_STATS` | bool | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_PORT_CBV_PLACE` | On; 0 disables | [`crates/victory-gpu/src/port_cbv.rs`](../../../crates/victory-gpu/src/port_cbv.rs) |
| `VICTORY_PORT_CONSTANTS` | mode / string | [`crates/victory-gpu/src/port.rs`](../../../crates/victory-gpu/src/port.rs) |
| `VICTORY_PRELUDE_UPLOADS` | bool | [`crates/victory-gpu/src/texture.rs`](../../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_PROF_REFRESH` | Off; 1 enables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_PROF_TABLES` | Off; 1 enables | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_PSO_EVICT` | On; 0 disables | [`crates/victory-gpu/src/pipeline/host.rs`](../../../crates/victory-gpu/src/pipeline/host.rs) |
| `VICTORY_PSO_IDLE_S` | See source | [`crates/victory-gpu/src/pipeline/make.rs`](../../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PURE_ENHANCED` | On; 0 disables | [`crates/victory-gpu/src/host/place.rs`](../../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_QUEUE_CENSUS` | bool | [`crates/victory-gpu/src/queue.rs`](../../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_QUEUE_HOST_TEXTURES` | bool | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_QUIET_WAITS` | bool | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_RANGE_LOCK` | bool | [`crates/victory-gpu/src/watch.rs`](../../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_RAW_VIEWS` | bool | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_RAYMISS_KEEP` | bool | [`crates/victory-gpu/src/draw/bind.rs`](../../../crates/victory-gpu/src/draw/bind.rs) |
| `VICTORY_READBACK_POOL` | bool | [`crates/victory-gpu/src/texback.rs`](../../../crates/victory-gpu/src/texback.rs) |
| `VICTORY_REFRESH_FRONT` | bool | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_REFRESH_STEAL` | Off; 1 enables | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_RELAY` | mode / string | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_RELAY_COPY` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_RELAY_TIMING` | bool | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_RELEASE_DXIL` | On; 0 disables | [`crates/victory-gpu/src/pipeline.rs`](../../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_REMAP_TIMING` | bool | [`crates/victory-gpu/src/queue.rs`](../../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_RESIDENCY_PRIORITY` | bool | [`crates/victory-gpu/src/residency.rs`](../../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_RIPE_BLOCKS` | numeric / tuning | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_ROOM_REAL` | On; 0 disables | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_ROOT_UAV_MB` | size / budget | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ROOT_VIEW_MB` | size / budget | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_RT_FAULT_KEEP` | mode / string | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_RT_FAULT_MB` | size / budget | [`crates/victory-gpu/src/memory.rs`](../../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_RYZEN_PREP` | bool | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SAME_LIST_SYNC` | On; 0 disables | [`crates/victory-gpu/src/host/cross.rs`](../../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_SAME_RECORDS` | On; 0 disables | [`crates/victory-gpu/src/heap_hooks.rs`](../../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_SAMPLED_EVICT` | bool | [`crates/victory-gpu/src/sampled.rs`](../../../crates/victory-gpu/src/sampled.rs) |
| `VICTORY_SAVE_DATA` | mode / string | [`crates/victory-gpu/src/save_share.rs`](../../../crates/victory-gpu/src/save_share.rs) |
| `VICTORY_SAVE_SHARE` | mode / string | [`crates/victory-gpu/src/save_share.rs`](../../../crates/victory-gpu/src/save_share.rs) |
| `VICTORY_SCATTER_MULTI` | On; 0 disables | [`crates/victory-gpu/src/host/send.rs`](../../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SCRATCH_SHARED` | On; 0 disables | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_SCRATCH_WB` | mode / string | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_SEND_BAR` | mode / string | [`crates/victory-gpu/src/host/send.rs`](../../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SEND_SHORT` | See source | [`crates/victory-gpu/src/host/send.rs`](../../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SEND_WB` | On; 0 disables | [`crates/victory-gpu/src/host/send.rs`](../../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SHADOW_FILE` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_SHADOW_VIEW_CACHE_MB` | size / budget | [`crates/victory-gpu/src/shadow/file_cpu.rs`](../../../crates/victory-gpu/src/shadow/file_cpu.rs) |
| `VICTORY_SHARED_ROOT_SRV` | On; 0 disables | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SHOW_AFTER` | bool | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SHOW_NEW_LATER` | bool | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SLOT_EVICT` | mode / string | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_LOW_PERCENT` | numeric / tuning | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_PERCENT` | numeric / tuning | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SMALL_COPY` | numeric / tuning | [`crates/victory-gpu/src/safecopy.rs`](../../../crates/victory-gpu/src/safecopy.rs) |
| `VICTORY_SNAP_BESIDE` | bool | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SPANS_QUICK` | bool | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SPARE_BLOCKS` | numeric / tuning | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_SPLIT_GIANT_SPANS` | On; 0 disables | [`crates/victory-gpu/src/host/refresh.rs`](../../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_STALE_TEXTURES` | mode / string | [`crates/victory-gpu/src/descriptor/host/spans.rs`](../../../crates/victory-gpu/src/descriptor/host/spans.rs) |
| `VICTORY_STORE_BESIDE` | Off; 1 enables | [`crates/victory-gpu/src/titlewrite.rs`](../../../crates/victory-gpu/src/titlewrite.rs) |
| `VICTORY_STREAMING_SPILL` | See source | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMISSION_TIMING` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SUBMIT_CORE` | mode / string | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_CORE_ALONE` | mode / string | [`crates/victory-hle/src/modules/kernel.rs`](../../../crates/victory-hle/src/modules/kernel.rs) |
| `VICTORY_SUBMIT_DEPTH` | numeric / tuning | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SUBMIT_FRAMES` | numeric / tuning | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SUBMIT_HELP` | See source | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_SUBMIT_LAND_ASYNC` | On; 0 disables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SUBMIT_PRIORITY` | numeric / tuning | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_SIBLING` | See source | [`crates/victory-gpu/src/cores.rs`](../../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_SPLIT` | bool | [`crates/victory-core/src/launcher_config.rs`](../../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_SWEEP_AHEAD` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SWEEP_EVERY_MS` | duration / interval | [`crates/victory-gpu/src/host/buffers.rs`](../../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_SYNC_FINE` | bool | [`crates/victory-gpu/src/descriptor.rs`](../../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_SYNC_IN_PLACE` | bool | [`crates/victory-gpu/src/descriptor.rs`](../../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_TABLED_REREAD` | bool | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
