# GPU 提交、同步与内存 · 4

[English](../en/reference/gpu-4.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_TABLED_TEXTURES` | 模式或字符串 | [`crates/victory-gpu/src/descriptor/host/texture_queue.rs`](../../crates/victory-gpu/src/descriptor/host/texture_queue.rs) |
| `VICTORY_TABLE_SAME` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw/table_cache.rs`](../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_TEARING` | 布尔 | [`crates/victory-gpu/src/host/present.rs`](../../crates/victory-gpu/src/host/present.rs) |
| `VICTORY_TEXSPK_PASS_MS` | 时长或间隔 | [`crates/victory-gpu/src/draw/table_cache.rs`](../../crates/victory-gpu/src/draw/table_cache.rs) |
| `VICTORY_TEXTURE_AWAY_MS` | 时长或间隔 | [`crates/victory-gpu/src/descriptor/host.rs`](../../crates/victory-gpu/src/descriptor/host.rs) |
| `VICTORY_TEXTURE_BACK` | 模式或字符串 | [`crates/victory-gpu/src/texback.rs`](../../crates/victory-gpu/src/texback.rs) |
| `VICTORY_TEXTURE_BUDGET_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_CATCHUP` | 布尔 | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` | 容量或预算 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS` | 时长或间隔 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEXTURE_HASH_EVERY` | 时长或间隔 | [`crates/victory-gpu/src/texture.rs`](../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_TEXTURE_KEEP` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_TEXTURE_NO_WAIT` | 布尔 | [`crates/victory-gpu/src/texture.rs`](../../crates/victory-gpu/src/texture.rs) |
| `VICTORY_TEXTURE_POOL` | 布尔 | [`crates/victory-gpu/src/pool.rs`](../../crates/victory-gpu/src/pool.rs) |
| `VICTORY_TEXTURE_ROOM_PERCENT` | 数值 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_SOFT_MB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_TEXTURE_STAGE_MB` | 容量或预算 | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEXTURE_STAGE_MS` | 时长或间隔 | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_TEX_PREDRAIN` | 默认开，0 关闭 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_TEX_PREP_WORKERS` | 见实现 | [`crates/victory-gpu/src/draw/heap_textures.rs`](../../crates/victory-gpu/src/draw/heap_textures.rs) |
| `VICTORY_THIN` | 布尔 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_AFFINITY` | 默认开，0 关闭 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_AT_SUBMIT` | 默认开，0 关闭 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_BAKE` | 模式或字符串 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_COALESCE` | 布尔 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_COALESCE_LISTS` | 默认开，0 关闭 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_REPEAT` | 布尔 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_SPLIT` | 默认开，0 关闭 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_THIN_THREADS` | 数值 | [`crates/victory-gpu/src/list/thin.rs`](../../crates/victory-gpu/src/list/thin.rs) |
| `VICTORY_TIMER_LOG` | 布尔 | [`crates/victory-gpu/src/frame.rs`](../../crates/victory-gpu/src/frame.rs) |
| `VICTORY_TRANSLATOR` | 见实现 | [`crates/victory-gpu/src/shader_cache.rs`](../../crates/victory-gpu/src/shader_cache.rs) |
| `VICTORY_UNDER_THREADS` | 数值 | [`crates/victory-gpu/src/land.rs`](../../crates/victory-gpu/src/land.rs) |
| `VICTORY_UNDER_WIDE` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_UNORDERED_NOW_KB` | 容量或预算 | [`crates/victory-gpu/src/resource.rs`](../../crates/victory-gpu/src/resource.rs) |
| `VICTORY_UNWATCHED_FRAMES` | 数值 | [`crates/victory-gpu/src/draw.rs`](../../crates/victory-gpu/src/draw.rs) |
| `VICTORY_UPLOAD_AHEAD` | 布尔 | [`crates/victory-gpu/src/texture/ahead.rs`](../../crates/victory-gpu/src/texture/ahead.rs) |
| `VICTORY_UPLOAD_POOL_MB` | 容量或预算 | [`crates/victory-gpu/src/host/pool.rs`](../../crates/victory-gpu/src/host/pool.rs) |
| `VICTORY_UPLOAD_SPACE` | 布尔 | [`crates/victory-gpu/src/upload.rs`](../../crates/victory-gpu/src/upload.rs) |
| `VICTORY_UPLOAD_SUBALLOC` | 默认关，1 开启 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_VIEW_COPY` | 布尔 | [`crates/victory-gpu/src/descriptor/host/translate.rs`](../../crates/victory-gpu/src/descriptor/host/translate.rs) |
| `VICTORY_VIEW_THREADS` | 数值 | [`crates/victory-gpu/src/land.rs`](../../crates/victory-gpu/src/land.rs) |
| `VICTORY_VRAM_BUDGET_MB` | 容量或预算 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_VRAM_RESERVE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/buffers.rs`](../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_WAIT_RESIDENT` | 布尔 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WAIT_SPIN` | 数值 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WALLS_TRACE` | 模式或字符串 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WATCH_CLEAN_STRIPES` | 默认开，0 关闭 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WBI_SYNC` | 模式或字符串 | [`crates/victory-gpu/src/host/wbi.rs`](../../crates/victory-gpu/src/host/wbi.rs) |
| `VICTORY_WBI_TRACE` | 默认关，1 开启 | [`crates/victory-gpu/src/host/wbi.rs`](../../crates/victory-gpu/src/host/wbi.rs) |
| `VICTORY_WC_BAR` | 模式或字符串 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WC_DEMAND` | 布尔 | [`crates/victory-gpu/src/wcdemand.rs`](../../crates/victory-gpu/src/wcdemand.rs) |
| `VICTORY_WC_NO_BACK` | 布尔 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WC_NO_BACK_MIN_KB` | 容量或预算 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WIDE_BACK` | 布尔 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_CHUNK` | 数值 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_REFRESH` | 模式或字符串 | [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) |
| `VICTORY_WIDE_SPIN` | 数值 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WIDE_THREADS` | 数值 | [`crates/victory-gpu/src/shadow/wide.rs`](../../crates/victory-gpu/src/shadow/wide.rs) |
| `VICTORY_WINDOWS_BAR_MB` | 容量或预算 | [`crates/victory-gpu/src/shadow/bar_pool.rs`](../../crates/victory-gpu/src/shadow/bar_pool.rs) |
| `VICTORY_WINDOW_KB` | 容量或预算 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_OFFSCREEN` | 布尔 | [`crates/victory-gpu/src/host/buffers.rs`](../../crates/victory-gpu/src/host/buffers.rs) |
| `VICTORY_WINDOW_REACH_KB` | 容量或预算 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_SWEEP_STATS` | 默认关，1 开启 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WINDOW_TAILS` | 布尔 | [`crates/victory-gpu/src/shadow.rs`](../../crates/victory-gpu/src/shadow.rs) |
| `VICTORY_WRITE_SITES` | 模式或字符串 | [`crates/victory-gpu/src/titlewrite.rs`](../../crates/victory-gpu/src/titlewrite.rs) |
