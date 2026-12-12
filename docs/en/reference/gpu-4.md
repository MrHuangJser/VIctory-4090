# GPU submission, synchronisation and memory · 4

[简体中文](../../reference/gpu-4.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_TABLED_TEXTURES` | mode / string | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_TABLE_SAME` | On; 0 disables | [`crates/victory-gpu/src/draw/table_cache.rs`](../../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_TEARING` | bool | [`crates/victory-gpu/src/host/present.rs`](../../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_TEXSPK_PASS_MS` | duration / interval | [`crates/victory-gpu/src/draw/table_cache.rs`](../../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_TEXTURE_AWAY_MS` | duration / interval | [`crates/victory-gpu/src/descriptor/host.rs`](../../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_TEXTURE_BACK` | mode / string | [`crates/victory-gpu/src/texback.rs`](../../../crates/victory-gpu/src/texback.rs) |
| `VICTORY_TEXTURE_BUDGET_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_CATCHUP` | bool | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` | size / budget | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS` | duration / interval | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEXTURE_HASH_EVERY` | duration / interval | [`crates/victory-gpu/src/texture.rs`](../../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_TEXTURE_KEEP` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_TEXTURE_NO_WAIT` | bool | [`crates/victory-gpu/src/texture.rs`](../../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_TEXTURE_POOL` | bool | [`crates/victory-gpu/src/pool.rs`](../../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_TEXTURE_ROOM_PERCENT` | numeric / tuning | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_SOFT_MB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_STAGE_MB` | size / budget | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEXTURE_STAGE_MS` | duration / interval | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEX_PREDRAIN` | On; 0 disables | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEX_PREP_WORKERS` | See source | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_THIN` | bool | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_AFFINITY` | On; 0 disables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_AT_SUBMIT` | On; 0 disables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_BAKE` | mode / string | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_COALESCE` | bool | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_COALESCE_LISTS` | On; 0 disables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_REPEAT` | bool | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_SPLIT` | On; 0 disables | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_THREADS` | numeric / tuning | [`crates/victory-gpu/src/list/thin.rs`](../../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_TIMER_LOG` | bool | [`crates/victory-gpu/src/frame.rs`](../../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_TRANSLATOR` | See source | [`crates/victory-gpu/src/shader_cache.rs`](../../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_UNDER_THREADS` | numeric / tuning | [`crates/victory-gpu/src/land.rs`](../../../crates/victory-gpu/src/land.rs) |
| `VICTORY_UNDER_WIDE` | On; 0 disables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_UNORDERED_NOW_KB` | size / budget | [`crates/victory-gpu/src/resource.rs`](../../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_UNWATCHED_FRAMES` | numeric / tuning | [`crates/victory-gpu/src/draw.rs`](../../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_UPLOAD_AHEAD` | bool | [`crates/victory-gpu/src/texture/ahead.rs`](../../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_UPLOAD_POOL_MB` | size / budget | [`crates/victory-gpu/src/host/pool.rs`](../../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_UPLOAD_SPACE` | bool | [`crates/victory-gpu/src/upload.rs`](../../../crates/victory-gpu/src/upload.rs) |
| `VICTORY_UPLOAD_SUBALLOC` | Off; 1 enables | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_VIEW_COPY` | bool | [`crates/victory-gpu/src/descriptor/host/translate.rs`](../../../crates/victory-gpu/src/descriptor/host/translate.rs) |
| `VICTORY_VIEW_THREADS` | numeric / tuning | [`crates/victory-gpu/src/land.rs`](../../../crates/victory-gpu/src/land.rs) |
| `VICTORY_VRAM_BUDGET_MB` | size / budget | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_VRAM_RESERVE` | On; 0 disables | [`crates/victory-gpu/src/host/buffers.rs`](../../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_WAIT_RESIDENT` | bool | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WAIT_SPIN` | numeric / tuning | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WALLS_TRACE` | mode / string | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WATCH_CLEAN_STRIPES` | On; 0 disables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WBI_SYNC` | mode / string | [`crates/victory-gpu/src/host/wbi.rs`](../../../crates/victory-gpu/src/host/wbi.rs) |
| `VICTORY_WBI_TRACE` | Off; 1 enables | [`crates/victory-gpu/src/host/wbi.rs`](../../../crates/victory-gpu/src/host/wbi.rs) |
| `VICTORY_WC_BAR` | mode / string | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WC_DEMAND` | bool | [`crates/victory-gpu/src/wcdemand.rs`](../../../crates/victory-gpu/src/wcdemand.rs) |
| `VICTORY_WC_NO_BACK` | bool | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WC_NO_BACK_MIN_KB` | size / budget | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WIDE_BACK` | bool | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_CHUNK` | numeric / tuning | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_REFRESH` | mode / string | [`crates/victory-gpu/src/host.rs`](../../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WIDE_SPIN` | numeric / tuning | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_THREADS` | numeric / tuning | [`crates/victory-gpu/src/shadow/wide.rs`](../../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WINDOWS_BAR_MB` | size / budget | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_WINDOW_KB` | size / budget | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_OFFSCREEN` | bool | [`crates/victory-gpu/src/host/buffers.rs`](../../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_WINDOW_REACH_KB` | size / budget | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_SWEEP_STATS` | Off; 1 enables | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_TAILS` | bool | [`crates/victory-gpu/src/shadow.rs`](../../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WRITE_SITES` | mode / string | [`crates/victory-gpu/src/titlewrite.rs`](../../../crates/victory-gpu/src/titlewrite.rs) |
