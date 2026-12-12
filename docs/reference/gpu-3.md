# GPU 提交、同步与内存 · 3

[English](../en/reference/gpu-3.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_OFF_LINE` | 布尔 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_OFF_TITLE_CCD` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_OWNERLESS_VIEWS` | 模式或字符串 | [`crates/victory-gpu/src/descriptor.rs`](../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_PACER_FLOOR_US` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PAGE_WRITES` | 模式或字符串 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_PAINTED_EVERY` | 时长或间隔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_PARALLEL_TEX_CATCHUP` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_PASSES_HOT` | 数值 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_PENDING_SPANS_FAST` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_PICKED_MB` | 容量或预算 | [`crates/victory-gpu/src/picked.rs`](../../crates/victory-gpu/src/picked.rs) |
| `VICTORY_PICKED_WRITES` | 模式或字符串 | [`crates/victory-gpu/src/picked.rs`](../../crates/victory-gpu/src/picked.rs) |
| `VICTORY_PIPELINE_FAST_CORES` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_PLACED_FILLS` | 布尔 | [`crates/victory-gpu/src/host/card_steps.rs`](../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_PLACED_ORDER` | 布尔 | [`crates/victory-gpu/src/host/card_steps.rs`](../../crates/victory-gpu/src/host/card_steps.rs) |
| `VICTORY_POOL_RECYCLE` | 默认开，0 关闭 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_POOL_SMALL` | 布尔 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_POOL_STATS` | 布尔 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_PORT_CBV_PLACE` | 默认开，0 关闭 | [`crates/victory-gpu/src/port_cbv.rs`](../../crates/victory-gpu/src/port_cbv.rs) |
| `VICTORY_PORT_CONSTANTS` | 模式或字符串 | [`crates/victory-gpu/src/port.rs`](../../crates/victory-gpu/src/port.rs) |
| `VICTORY_PRELUDE_UPLOADS` | 布尔 | [`crates/victory-gpu/src/texture.rs`](../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_PROF_REFRESH` | 默认关，1 开启 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_PROF_TABLES` | 默认关，1 开启 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_PSO_EVICT` | 默认开，0 关闭 | [`crates/victory-gpu/src/pipeline/host.rs`](../../crates/victory-gpu/src/pipeline/host.rs) |
| `VICTORY_PSO_IDLE_S` | 见实现 | [`crates/victory-gpu/src/pipeline/make.rs`](../../crates/victory-gpu/src/pipeline/make.rs) |
| `VICTORY_PURE_ENHANCED` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/place.rs`](../../crates/victory-gpu/src/host/place.rs) |
| `VICTORY_QUEUE_CENSUS` | 布尔 | [`crates/victory-gpu/src/queue.rs`](../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_QUEUE_HOST_TEXTURES` | 布尔 | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_QUIET_WAITS` | 布尔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_RANGE_LOCK` | 布尔 | [`crates/victory-gpu/src/watch.rs`](../../crates/victory-gpu/src/watch.rs) |
| `VICTORY_RAW_VIEWS` | 布尔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_RAYMISS_KEEP` | 布尔 | [`crates/victory-gpu/src/draw/bind.rs`](../../crates/victory-gpu/src/draw/bind.rs) |
| `VICTORY_READBACK_POOL` | 布尔 | [`crates/victory-gpu/src/texback.rs`](../../crates/victory-gpu/src/texback.rs) |
| `VICTORY_REFRESH_FRONT` | 布尔 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_REFRESH_STEAL` | 默认关，1 开启 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_RELAY` | 模式或字符串 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_RELAY_COPY` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_RELAY_TIMING` | 布尔 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_RELEASE_DXIL` | 默认开，0 关闭 | [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs) |
| `VICTORY_REMAP_TIMING` | 布尔 | [`crates/victory-gpu/src/queue.rs`](../../crates/victory-gpu/src/queue.rs) |
| `VICTORY_RESIDENCY_PRIORITY` | 布尔 | [`crates/victory-gpu/src/residency.rs`](../../crates/victory-gpu/src/residency.rs) |
| `VICTORY_RIPE_BLOCKS` | 数值 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_ROOM_REAL` | 默认开，0 关闭 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_ROOT_UAV_MB` | 容量或预算 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_ROOT_VIEW_MB` | 容量或预算 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_RT_FAULT_KEEP` | 模式或字符串 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_RT_FAULT_MB` | 容量或预算 | [`crates/victory-gpu/src/memory.rs`](../../crates/victory-gpu/src/memory.rs) |
| `VICTORY_RYZEN_PREP` | 布尔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SAME_LIST_SYNC` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/cross.rs`](../../crates/victory-gpu/src/host/cross.rs) |
| `VICTORY_SAME_RECORDS` | 默认开，0 关闭 | [`crates/victory-gpu/src/heap_hooks.rs`](../../crates/victory-gpu/src/heap_hooks.rs) |
| `VICTORY_SAMPLED_EVICT` | 布尔 | [`crates/victory-gpu/src/sampled.rs`](../../crates/victory-gpu/src/sampled.rs) |
| `VICTORY_SAVE_DATA` | 模式或字符串 | [`crates/victory-gpu/src/save_share.rs`](../../crates/victory-gpu/src/save_share.rs) |
| `VICTORY_SAVE_SHARE` | 模式或字符串 | [`crates/victory-gpu/src/save_share.rs`](../../crates/victory-gpu/src/save_share.rs) |
| `VICTORY_SCATTER_MULTI` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/send.rs`](../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SCRATCH_SHARED` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_SCRATCH_WB` | 模式或字符串 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_SEND_BAR` | 模式或字符串 | [`crates/victory-gpu/src/host/send.rs`](../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SEND_SHORT` | 见实现 | [`crates/victory-gpu/src/host/send.rs`](../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SEND_WB` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/send.rs`](../../crates/victory-gpu/src/host/send.rs) |
| `VICTORY_SHADOW_FILE` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_SHADOW_VIEW_CACHE_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/file_cpu.rs`](../../crates/victory-gpu/src/shadow/file_cpu.rs) |
| `VICTORY_SHARED_ROOT_SRV` | 默认开，0 关闭 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SHOW_AFTER` | 布尔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SHOW_NEW_LATER` | 布尔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SLOT_EVICT` | 模式或字符串 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_LOW_PERCENT` | 数值 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SLOT_EVICT_PERCENT` | 数值 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_SMALL_COPY` | 数值 | [`crates/victory-gpu/src/safecopy.rs`](../../crates/victory-gpu/src/safecopy.rs) |
| `VICTORY_SNAP_BESIDE` | 布尔 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SPANS_QUICK` | 布尔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_SPARE_BLOCKS` | 数值 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_SPLIT_GIANT_SPANS` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/refresh.rs`](../../crates/victory-gpu/src/host/refresh.rs) |
| `VICTORY_STALE_TEXTURES` | 模式或字符串 | [`crates/victory-gpu/src/descriptor/host/spans.rs`](../../crates/victory-gpu/src/descriptor/host/spans.rs) |
| `VICTORY_STORE_BESIDE` | 默认关，1 开启 | [`crates/victory-gpu/src/titlewrite.rs`](../../crates/victory-gpu/src/titlewrite.rs) |
| `VICTORY_STREAMING_SPILL` | 见实现 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMISSION_TIMING` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SUBMIT_CORE` | 模式或字符串 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_CORE_ALONE` | 模式或字符串 | [`crates/victory-hle/src/modules/kernel.rs`](../../crates/victory-hle/src/modules/kernel.rs) |
| `VICTORY_SUBMIT_DEPTH` | 数值 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SUBMIT_FRAMES` | 数值 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SUBMIT_HELP` | 见实现 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_SUBMIT_LAND_ASYNC` | 默认开，0 关闭 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SUBMIT_PRIORITY` | 数值 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_SIBLING` | 见实现 | [`crates/victory-gpu/src/cores.rs`](../../crates/victory-gpu/src/cores.rs) |
| `VICTORY_SUBMIT_SPLIT` | 布尔 | [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_SWEEP_AHEAD` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_SWEEP_EVERY_MS` | 时长或间隔 | [`crates/victory-gpu/src/host/buffers.rs`](../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_SYNC_FINE` | 布尔 | [`crates/victory-gpu/src/descriptor.rs`](../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_SYNC_IN_PLACE` | 布尔 | [`crates/victory-gpu/src/descriptor.rs`](../../crates/victory-gpu/src/descriptor.rs) |
| `VICTORY_TABLED_REREAD` | 布尔 | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
