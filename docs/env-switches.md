# `VICTORY_*` Environment Switches Reference

This document catalogs every active runtime `VICTORY_*` environment variable read across `apps/` and `crates/` after the Milestone 8 environment-switch and dead-experiment cleanup (`dd6a2d38`..`24086960`).

## Conventions

- **Single-read caching**: Almost all switches are cached in a `OnceLock` / `LazyLock` on first read and do not change mid-run (exceptions: `VICTORY_AB` alternating A/B mode and the `live: true` items in `crates/victory-gpu/src/host/menu.rs`).
- **Helpers (`crates/victory-gpu/src/switch.rs`)**: `toggled!("VICTORY_X")` defaults to **on** unless set to `"0"`; `asked_for!("VICTORY_X")` defaults to **off** unless set to `"1"`.
- **F1 Menu**: Switches marked `Yes` in the **F1** column are exposed or managed by the in-game F1 menu (`crates/victory-gpu/src/host/menu.rs`) and saved across relaunches.
- **Compile-time vars (not listed in tables)**: `VICTORY_BUILD` and `VICTORY_TRANSLATOR` are emitted by `crates/victory-gpu/build.rs` via `cargo:rustc-env`.

## Cleanup Summary (`dd6a2d38`..`24086960`, `-16,704` net LOC)

| Commit | Scope | Net LOC |
|---|---|---:|
| `dd6a2d38` | Removed 14 dead experiment modules (`shadow_pool`, `shadow_copy`, `card_upload`, `card_hash`, `card_copy`, `shadow_hash`, `watch_fast`, `watch_snap`, `slot_bitmap`, etc.) | `-7,421` |
| `8799c519` | Removed falsified `VICTORY_LAZY_LAND` demand-readback experiment and hooks | `-2,708` |
| `18b70284` | Retired ~55 settled internal A/B switches in `host.rs`, `host/card_steps.rs`, `host/send.rs`, `queue/behind.rs`, `list.rs`, `fence.rs`, `safecopy.rs`, and `cores.rs` | `-2,838` |
| `1c3e75f9` | Retired settled internal A/B switches in `shadow.rs`, `watch.rs`, and `draw.rs` (`WINDOW_GROW`, `SHARED_TABLES`, `KEEP_SNAPSHOTS`, `LIGHT_REFRESH`, `FAULT_UNLOCKED`, `ASK_ONCE`, `BAKE_SOURCES`, etc.) | `-2,478` |
| `24086960` | Retired settled internal A/B switches in `descriptor.rs`, `descriptor/host.rs`, `texture.rs`, `resource.rs`, `pool.rs`, `pipeline/{make,library,host,samplers}.rs`, `compilemem.rs`, `book.rs`, and `upload.rs` | `-1,259` |

Settled default-on mechanisms are now unconditional behaviour; falsified or superseded default-off experiments were deleted along with their dead code paths. `crates/victory-shader/` was intentionally left untouched so `VICTORY_TRANSLATOR` and warm shader caches remain valid.

## Active Switches (666 total)

### 1. Launcher, Paths, Logging & F1/F3 UI (80)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ADVISOR` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/host/panel.rs` |
| `VICTORY_ADVISOR_FIRST` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host/panel.rs` |
| `VICTORY_ALLOW_MODDED` | mode / string |  | `apps/victory/src/native_1440p.rs` |
| `VICTORY_ARCHIVE_CHECK` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_CACHE_DIR` | path |  | `crates/victory-core/src/config.rs` |
| `VICTORY_CLEAR_SHADERS` | bool (default: off, `1` enables) | Yes | `apps/victory/src/main.rs` |
| `VICTORY_CONFIG` | path |  | `crates/victory-core/src/config.rs` |
| `VICTORY_CRASH_SAVE` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_DATA_DIR` | path |  | `crates/victory-core/src/config.rs` |
| `VICTORY_DUMP_MATCH` | mode / string |  | `apps/victory/src/translate.rs` |
| `VICTORY_EMIT_OUT` | mode / string |  | `apps/victory/src/translate.rs` |
| `VICTORY_FAIL_DUMP` | mode / string |  | `apps/victory/src/translate.rs` |
| `VICTORY_FORCE_MFG_RTX40` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_FPS_LINE` | bool (default: on, `0` disables) | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_FSR_PATH` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_GAME_DIR` | path |  | `crates/victory-core/src/config.rs` |
| `VICTORY_GFX_AUTO_BUDGET` | bool (default: on, `0` disables) |  | `apps/victory/src/run.rs` |
| `VICTORY_GFX_DUMP_STOCK` | bool (default: off, `1` logs stock values on first apply) |  | `crates/victory-game/src/settings/runtime.rs` |
| `VICTORY_GFX_LIVE_RESET` | bool (default: off, `1` allows `F6` hot-reload on `Reset` keys) |  | `crates/victory-game/src/settings/runtime.rs` |
| `VICTORY_GFX_PRESET` | mode / string (`default`, `performance`, `high`, `ultra`) |  | `crates/victory-game/src/settings/runtime.rs` |
| `VICTORY_GFX_SETTINGS` | path (default `<data>/<TitleId>/settings.ini`) |  | `crates/victory-game/src/settings/runtime.rs` |
| `VICTORY_HOME` | path | Yes | `crates/victory-core/src/config.rs` |
| `VICTORY_HOST_MAX_WAVE` | numeric / tuning |  | `apps/victory/src/translate.rs` |
| `VICTORY_HOST_WAVE` | numeric / tuning |  | `apps/victory/src/main.rs` |
| `VICTORY_HUD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host/hud.rs` |
| `VICTORY_HUD_CPU_MODE` | mode / string (`logical` / `physical`) |  | `crates/victory-gpu/src/host/hud.rs` |
| `VICTORY_HUD_ITEMS` | csv (`fps,features,res,gpu,mem,cpu`) |  | `crates/victory-gpu/src/host/hud.rs` |
| `VICTORY_HUD_POS` | mode / string (`top-left` / `top-right` / `bottom-left` / `bottom-right`) |  | `crates/victory-gpu/src/host/hud.rs` |
| `VICTORY_HUD_SCALE` | numeric / integer scale (`1..=4`, default `2` at `>=1350p`, `1` below) |  | `crates/victory-gpu/src/host/hud.rs` |
| `VICTORY_IME_ENGLISH` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_KEEP_RAM_GB` | size / budget |  | `apps/victory/src/play.rs` |
| `VICTORY_LOG` | path |  | `crates/victory-core/src/logging.rs` |
| `VICTORY_LOG_FILE` | path |  | `crates/victory-core/src/logging.rs` |
| `VICTORY_LOG_SYNC` | bool (default: off, `1` enables) |  | `crates/victory-core/src/logging.rs` |
| `VICTORY_MENU_ARGS` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_CWD` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_DLSS` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_EXE` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_FG_TYPE` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_FILE` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_FPS` | numeric / tuning | Yes | `crates/victory-gpu/src/host/panel.rs` |
| `VICTORY_MENU_FRAMEGEN` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_KEY_BINDINGS` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_NO_DLSS_NOTE` | mode / string |  | `apps/victory/src/play.rs` |
| `VICTORY_MENU_OPEN` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_PAD` | mode / string | Yes | `crates/victory-gpu/src/lib.rs` |
| `VICTORY_MENU_PLAY` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_RES` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MENU_S_RES` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MFG_UNLOCKER` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MNK_BINDINGS` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_MOUSE_CAPTURE` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_NATIVE_4K` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_NATIVE_SIZE` | mode / string |  | `apps/victory/src/native_1440p.rs` |
| `VICTORY_PAIRS` | mode / string |  | `apps/victory/src/translate.rs` |
| `VICTORY_PANEL` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/host/panel.rs` |
| `VICTORY_PC_FSR` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_POKE` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_PRELOAD` | bool (default: off, `1` enables) | Yes | `apps/victory/src/main.rs` |
| `VICTORY_PRELOAD_JOBS` | numeric / tuning |  | `apps/victory/src/main.rs` |
| `VICTORY_PRELOAD_USED_MIN` | numeric / tuning |  | `apps/victory/src/warm.rs` |
| `VICTORY_PROMPTS` | mode / string |  | `apps/victory/src/play.rs` |
| `VICTORY_RENDERER_TEMPORAL` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_RENDER_1080P` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_RT_HEAP_MB` | size / budget |  | `apps/victory/src/heap_budget.rs` |
| `VICTORY_SCENE_POOL_MB` | size / budget |  | `apps/victory/src/heap_budget.rs` |
| `VICTORY_SHADER_ONLY` | mode / string |  | `apps/victory/src/shader.rs` |
| `VICTORY_SKIP_CPU_CHECK` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_SKIP_FILE_CHECK` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_SKIP_TO_IIS` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_TITLE_FPS` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_TITLE_PATCH` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_TITLE_PATCHES` | bool (default: on, `0` disables) |  | `apps/victory/src/run.rs` |
| `VICTORY_TITLE_WATCHDOG` | bool (default: off, `1` enables) |  | `apps/victory/src/run.rs` |
| `VICTORY_TRANSLATE_ONLY` | mode / string |  | `apps/victory/src/translate.rs` |
| `VICTORY_VEHICLE_AUTO_CENTER` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_VIEW_LIMIT` | numeric / tuning |  | `apps/victory/src/main.rs` |
| `VICTORY_WARMUP_MARK` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_WARMUP_RESTART` | numeric / tuning | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_WARM_BAD` | bool (default: on, `0` disables) |  | `apps/victory/src/warm.rs` |
| `VICTORY_WARM_LIBRARY_THREADS` | numeric / tuning |  | `apps/victory/src/warm.rs` |
| `VICTORY_WARM_SECONDS` | duration / interval |  | `apps/victory/src/translate.rs` |
| `VICTORY_WARM_SHARED` | bool (default: off, `1` enables) |  | `apps/victory/src/warm.rs` |
| `VICTORY_WATCH` | mode / string |  | `apps/victory/src/run.rs` |
| `VICTORY_WINDOWS_BUILD` | numeric / tuning |  | `apps/victory/src/main.rs` |

### 2. Display, Upscaling (DLSS / FSR) & Frame Generation (29)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_CHECK_TEARDOWN` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DISPLAY_MODE` | mode / string |  | `crates/victory-gpu/src/dxgi.rs` |
| `VICTORY_DISPLAY_REFRESH` | numeric / tuning |  | `crates/victory-gpu/src/dxgi.rs` |
| `VICTORY_DLSS` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_JITTER` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_MODE` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_MV` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_PRESET` | mode / string | Yes | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_RANGE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_DLSS_REACTIVE` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FG_BARS_CLEAR` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/fg_rect.rs` |
| `VICTORY_FG_RECT` | mode / string |  | `crates/victory-gpu/src/streamline/fg_rect.rs` |
| `VICTORY_FIDELITYFX_DIR` | path |  | `crates/victory-gpu/src/streamline/fsr.rs` |
| `VICTORY_FRAMEGEN` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FRAMEGEN_CYCLE` | numeric / tuning |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FRAMEGEN_HUDLESS` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FRAMEGEN_REARM` | numeric / tuning |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FRAMEGEN_X` | numeric / tuning |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_FSR_FRAMEGEN` | mode / string |  | `crates/victory-gpu/src/streamline/fsr.rs` |
| `VICTORY_FSR_FRAMEGEN_DEBUG` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/fsr.rs` |
| `VICTORY_FSR_STREAMLINE_PRESENT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_MENU_CONSOLE` | mode / string | Yes | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_MFG_UNLOCKER_DLL` | path |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_MOVIE_GATE` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_MOVIE_GATE_SCENE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_SHADOW_LIFT` | mode / string | Yes | `crates/victory-gpu/src/compose.rs` |
| `VICTORY_STREAMLINE_DIR` | path | Yes | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_STREAMLINE_LOG` | path |  | `crates/victory-gpu/src/streamline.rs` |
| `VICTORY_STREAMLINE_PRESENT` | mode / string |  | `crates/victory-gpu/src/streamline.rs` |

### 3. Hardware Ray Tracing (DXR 1.1) & Ambient Lighting (20)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_AMBIENT` | numeric / tuning | Yes | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_AIR` | mode / string | Yes | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_ASIDE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_CHROMA_SCRUB` | mode / string |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_ONCE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_RT` | mode / string |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_SHADE` | mode / string |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_SPECULAR` | numeric / tuning | Yes | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_AMBIENT_SPECULAR_BOUND` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_BVH_SIZE_ANSWER` | numeric / tuning |  | `crates/victory-gpu/src/dxr.rs` |
| `VICTORY_D3D12_DEBUG` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/ambient.rs` |
| `VICTORY_HW_RT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_CHECK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_ENHANCED_BARRIERS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_EVICT` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_IDLE_S` | duration / interval |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_REFIT` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_HW_RT_TUNE_FLAGS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/hwrt.rs` |
| `VICTORY_MIRROR_AMBIENT` | numeric / tuning |  | `crates/victory-gpu/src/mirror.rs` |
| `VICTORY_PROBE_NEUTRAL` | numeric / tuning | Yes | `crates/victory-gpu/src/ambient.rs` |

### 4. GPU Runtime: Submission, Shadows, Descriptors, Textures & Memory (242)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ALLOCATOR_TRIM` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_ALLOCATOR_TRIM_S` | duration / interval |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_AMBIENT_SPECULAR_ALPHA` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_ASK_EARLY` | mode / string |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_ASK_FIRST` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_ASK_HOLD_ALL` | mode / string |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_ASYNC_SUBMIT` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/queue/behind.rs` |
| `VICTORY_BAKE_TEXTURES_MS` | duration / interval |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_BIND_CACHE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_BLOCK_WAY` | mode / string |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_BUDGET_PACK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_BUFFERS_AHEAD` | numeric / tuning |  | `crates/victory-gpu/src/ahead.rs` |
| `VICTORY_BUFFER_POOL` | mode / string |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_BUILD_NAME` | mode / string |  | `crates/victory-gpu/build.rs` |
| `VICTORY_BURY_LAG` | duration / interval |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_BVH_SIZES_WAIT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_BVH_SIZE_COPY` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host/place.rs` |
| `VICTORY_BVH_TRACE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_CACHE_CORES` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_CARD_ACCOUNTING` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_CARD_BUFFERS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_BUFFERS_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_BUFFERS_MIN_KB` | size / budget | Yes | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_BUFFERS_MIN_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_COMPARE_MULTI` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_CARD_CPU_HEAP` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_REHASH_RUNS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_CARD_ROOM_FOR_TARGETS_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS` | duration / interval |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_CARD_STEPS` | mode / string | Yes | `crates/victory-gpu/src/host/card_steps.rs` |
| `VICTORY_CARD_STEPS_JOIN` | numeric / tuning |  | `crates/victory-gpu/src/host/card_steps.rs` |
| `VICTORY_CARD_WINDOWS_IDLE_MS` | duration / interval |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_WINDOWS_LATE` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_WINDOWS_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CARD_WINDOWS_PERCENT` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_CLAMP_EARLY` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_CLOSE_LEAN` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_COMMIT_FLOOR_MB` | size / budget |  | `crates/victory-gpu/src/memguard.rs` |
| `VICTORY_COMMIT_GROWTH` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/residency.rs` |
| `VICTORY_COPY_BESIDE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/titlewrite.rs` |
| `VICTORY_COPY_OVER_TITLE` | mode / string |  | `crates/victory-gpu/src/list.rs` |
| `VICTORY_CPU_LOG` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_CROSS_SHADOW_SYNC` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host/cross.rs` |
| `VICTORY_D3D12_BACKGROUND` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_D3D12_DRED` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_D3D12_GBV` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_D3D12_WARP` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_DECLARE_ONCE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_DRIVER_CACHE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_DUE_INDEX` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_DUMP_READS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_DUP_CENSUS` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_DYNAMIC_SLOTS` | numeric / tuning |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_EARLY_TEXTURES_MS` | duration / interval |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_ENHANCED_BARRIERS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_EXACT_POOL_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_FACE_HEADROOM_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_FAST_CORES` | numeric / tuning |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_FENCE_WAIT_MS` | duration / interval |  | `crates/victory-gpu/src/fence.rs` |
| `VICTORY_FOLD_FORCE_MS` | duration / interval |  | `crates/victory-gpu/src/queue/behind.rs` |
| `VICTORY_FRAMEGEN_ROOM_RESERVE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_FRAME_INTERVAL_MS` | duration / interval |  | `crates/victory-gpu/src/frame.rs` |
| `VICTORY_FRAME_INTERVAL_US` | duration / interval |  | `crates/victory-gpu/src/frame.rs` |
| `VICTORY_FRAME_SAMPLES` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_GIANT_STRIPE_KB` | size / budget |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_GPU_LOAD_MS` | duration / interval |  | `crates/victory-gpu/src/queue.rs` |
| `VICTORY_GPU_TIMES` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_GPU_TIMING` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_GROUP_WAITS` | mode / string |  | `crates/victory-gpu/src/list.rs` |
| `VICTORY_GUARD_HOT` | numeric / tuning |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_GUARD_REST` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_HEAP_HOOKS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/heap_hooks.rs` |
| `VICTORY_HEAP_HOOKS_STRICT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/heap_hooks.rs` |
| `VICTORY_HEAP_SYNC_AT_SUBMIT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/heap_marks.rs` |
| `VICTORY_HEAP_SYNC_EARLY` | numeric / tuning |  | `crates/victory-gpu/src/descriptor.rs` |
| `VICTORY_HEAP_SYNC_FIRST` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_HELPER_PRIORITY` | numeric / tuning |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_HOST_RDNA` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_HOST_TEXTURE_SWEEP` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/residency.rs` |
| `VICTORY_IDLE_RECLAIM` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_INDIRECT_BATCH` | mode / string | Yes | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_INDIRECT_REST` | mode / string |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_INDIRECT_STATS` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_INDIRECT_WIDE` | mode / string |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_INDIRECT_WINDOW` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_INPLACE` | numeric / tuning |  | `crates/victory-gpu/src/inplace.rs` |
| `VICTORY_INPLACE_MB` | size / budget |  | `crates/victory-gpu/src/inplace.rs` |
| `VICTORY_INPLACE_PROBE` | numeric / tuning |  | `crates/victory-gpu/src/inplace.rs` |
| `VICTORY_INPLACE_PROBE_MB` | size / budget |  | `crates/victory-gpu/src/inplace.rs` |
| `VICTORY_JOIN_COPIES` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_JOIN_LISTS` | numeric / tuning |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_JOIN_PARTS` | numeric / tuning | Yes | `crates/victory-gpu/src/host.rs` |
| `VICTORY_KEEP_SHOWN` | numeric / tuning |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_LANDED_LAG` | duration / interval |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_LAND_ECHO` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_LAND_SKIP` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/land.rs` |
| `VICTORY_LAND_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/land.rs` |
| `VICTORY_LATE_WAIT` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_LATE_WAITS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/frame.rs` |
| `VICTORY_LATE_WAIT_LISTS` | numeric / tuning |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_LEVELS_MIN_KB` | size / budget |  | `crates/victory-gpu/src/tiles.rs` |
| `VICTORY_LEVELS_ON_DEMAND` | mode / string |  | `crates/victory-gpu/src/tiles.rs` |
| `VICTORY_LIST_CCD` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_LIST_POOL_IDLE_S` | duration / interval |  | `crates/victory-gpu/src/list.rs` |
| `VICTORY_LIST_PRIORITY` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_LIST_PUT_CHECK` | mode / string |  | `crates/victory-gpu/src/list.rs` |
| `VICTORY_LIST_SLOTS` | numeric / tuning |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_LOWSPEC_ADAPTIVE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/ahead.rs` |
| `VICTORY_LOWSPEC_SNAPSHOT_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_LOW_EARLY_MB` | size / budget |  | `crates/victory-gpu/src/upload.rs` |
| `VICTORY_MEMORY_CARD_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_MEMORY_DUMP` | mode / string |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_MEMORY_FLOOR_MB` | size / budget |  | `crates/victory-gpu/src/memguard.rs` |
| `VICTORY_MEMORY_NO_WAIT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_MEMORY_OWNER_STATS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_MEMORY_TRACE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_MESH_REST` | mode / string |  | `crates/victory-gpu/src/mesh_rest.rs` |
| `VICTORY_NARROW_BARRIERS` | mode / string | Yes | `crates/victory-gpu/src/host/place.rs` |
| `VICTORY_NATIVE_1440P` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_NOT_ZEROED` | numeric / tuning |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_OFF_LINE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_OFF_TITLE_CCD` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_OWNERLESS_VIEWS` | mode / string |  | `crates/victory-gpu/src/descriptor.rs` |
| `VICTORY_PAGE_WRITES` | mode / string |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_PAINTED_EVERY` | duration / interval | Yes | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_PASSES_HOT` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_PICKED_MB` | size / budget |  | `crates/victory-gpu/src/picked.rs` |
| `VICTORY_PICKED_WRITES` | mode / string |  | `crates/victory-gpu/src/picked.rs` |
| `VICTORY_PIPELINE_FAST_CORES` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_PLACED_FILLS` | bool (default: on in prod, `0` disables) | Yes | `crates/victory-gpu/src/host/card_steps.rs` |
| `VICTORY_PLACED_ORDER` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host/card_steps.rs` |
| `VICTORY_POOL_SMALL` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_POOL_STATS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_PORT_CBV_PLACE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/port_cbv.rs` |
| `VICTORY_PORT_CONSTANTS` | mode / string | Yes | `crates/victory-gpu/src/port.rs` |
| `VICTORY_PRELUDE_UPLOADS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/texture.rs` |
| `VICTORY_PROF_REFRESH` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_QUEUE_CENSUS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/queue.rs` |
| `VICTORY_QUEUE_HOST_TEXTURES` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_QUIET_WAITS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_RANGE_LOCK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/watch.rs` |
| `VICTORY_RAW_VIEWS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_RAYMISS_KEEP` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_READBACK_POOL` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/texback.rs` |
| `VICTORY_REFRESH_FRONT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_RELAY` | mode / string | Yes | `crates/victory-gpu/src/host.rs` |
| `VICTORY_RELAY_COPY` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_RELAY_TIMING` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_REMAP_TIMING` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/queue.rs` |
| `VICTORY_RESIDENCY_PRIORITY` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/residency.rs` |
| `VICTORY_RIPE_BLOCKS` | numeric / tuning |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_ROOM_REAL` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_ROOT_UAV_MB` | size / budget |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_ROOT_VIEW_MB` | size / budget |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_RT_FAULT_KEEP` | mode / string |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_RT_FAULT_MB` | size / budget |  | `crates/victory-gpu/src/memory.rs` |
| `VICTORY_RYZEN_PREP` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_SAME_RECORDS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/heap_hooks.rs` |
| `VICTORY_SAMPLED_EVICT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/sampled.rs` |
| `VICTORY_SCRATCH_SHARED` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SCRATCH_WB` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SEND_BAR` | mode / string |  | `crates/victory-gpu/src/host/send.rs` |
| `VICTORY_SHADOW_FILE` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_SHADOW_VIEW_CACHE_MB` | size / budget (default: `auto`, `0` pins whole views) |  | `crates/victory-gpu/src/shadow/file_cpu.rs` |
| `VICTORY_SHOW_AFTER` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_SHOW_NEW_LATER` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_SLOT_EVICT` | mode / string |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_SLOT_EVICT_LOW_PERCENT` | numeric / tuning |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_SLOT_EVICT_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_SLOT_EVICT_PERCENT` | numeric / tuning |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_SMALL_COPY` | numeric / tuning |  | `crates/victory-gpu/src/safecopy.rs` |
| `VICTORY_SNAPSHOT_POOL` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_SNAP_BESIDE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SPANS_QUICK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_SPARE_BLOCKS` | numeric / tuning |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_STALE_TEXTURES` | mode / string |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_STORE_BESIDE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/titlewrite.rs` |
| `VICTORY_SUBMISSION_TIMING` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SUBMIT_CORE` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_SUBMIT_CORE_ALONE` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_SUBMIT_DEPTH` | numeric / tuning |  | `crates/victory-gpu/src/queue/behind.rs` |
| `VICTORY_SUBMIT_FRAMES` | numeric / tuning |  | `crates/victory-gpu/src/queue/behind.rs` |
| `VICTORY_SUBMIT_PRIORITY` | numeric / tuning |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_SUBMIT_SPLIT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SWEEP_AHEAD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SWEEP_EVERY_MS` | duration / interval |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_SYNC_FINE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/descriptor.rs` |
| `VICTORY_SYNC_IN_PLACE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/descriptor.rs` |
| `VICTORY_TABLED_REREAD` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_TABLED_TEXTURES` | mode / string |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_TABLE_SAME` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEARING` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_TEXSPK_PASS_MS` | duration / interval |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEXTURE_AWAY_MS` | duration / interval |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_TEXTURE_BACK` | mode / string |  | `crates/victory-gpu/src/texback.rs` |
| `VICTORY_TEXTURE_BUDGET_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_TEXTURE_CATCHUP` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEXTURE_FIRST_UPLOAD_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` | size / budget |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MS` | duration / interval |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEXTURE_HASH_EVERY` | duration / interval |  | `crates/victory-gpu/src/texture.rs` |
| `VICTORY_TEXTURE_KEEP` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_TEXTURE_NO_WAIT` | bool (default: on in prod, `0` disables) | Yes | `crates/victory-gpu/src/texture.rs` |
| `VICTORY_TEXTURE_POOL` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_TEXTURE_ROOM_PERCENT` | numeric / tuning |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_TEXTURE_SOFT_MB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_TEXTURE_STAGE_MB` | size / budget |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEXTURE_STAGE_MS` | duration / interval |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_THIN` | bool (default: on in prod, `0` disables) | Yes | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_THIN_AFFINITY` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_THIN_BAKE` | mode / string |  | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_THIN_COALESCE` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_THIN_REPEAT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_THIN_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/list/thin.rs` |
| `VICTORY_TIMER_LOG` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/frame.rs` |
| `VICTORY_UNDER_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/land.rs` |
| `VICTORY_UNDER_WIDE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_UNORDERED_NOW_KB` | size / budget |  | `crates/victory-gpu/src/resource.rs` |
| `VICTORY_UNWATCHED_FRAMES` | numeric / tuning |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_UPLOAD_AHEAD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/texture/ahead.rs` |
| `VICTORY_UPLOAD_POOL_MB` | size / budget |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_UPLOAD_SPACE` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/upload.rs` |
| `VICTORY_VIEW_COPY` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_VIEW_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/land.rs` |
| `VICTORY_VRAM_BUDGET_MB` | size / budget |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WAIT_RESIDENT` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WAIT_SPIN` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WALLS_TRACE` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WBI_SYNC` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WBI_TRACE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WC_BAR` | mode / string |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WC_DEMAND` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/wcdemand.rs` |
| `VICTORY_WC_NO_BACK` | bool (default: on in prod, `0` disables) | Yes | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WC_NO_BACK_MIN_KB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WIDE_BACK` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WIDE_CHUNK` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WIDE_REFRESH` | mode / string |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WIDE_SPIN` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WIDE_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WINDOWS_BAR_MB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WINDOW_KB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WINDOW_OFFSCREEN` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_WINDOW_REACH_KB` | size / budget |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WINDOW_SWEEP_STATS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WINDOW_TAILS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_WRITE_SITES` | mode / string |  | `crates/victory-gpu/src/titlewrite.rs` |

### 5. Pipelines, PSO Library & Shader Cache (54)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ACTIVATE_RAYS` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_BVH_BUILDER` | bool (default: off, `1` enables) | Yes | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_BVH_MISS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_BVH_QUARANTINE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_COMPUTE_KEEP` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_DESERIALIZE_COMPUTE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_DESERIALIZE_DUMP` | mode / string |  | `crates/victory-gpu/src/device.rs` |
| `VICTORY_DUMP_PSO` | mode / string |  | `crates/victory-gpu/src/device.rs` |
| `VICTORY_DXC` | path |  | `crates/victory-gpu/src/hlsl.rs` |
| `VICTORY_HELD_FRAME_MS` | duration / interval |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_LEAVE_OUT` | mode / string | Yes | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_LIBRARY_DIR` | path |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_KEEP_MB` | size / budget |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_LOADS` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_SAVE_BUSY_S` | duration / interval |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_SAVE_MADE` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_SAVE_QUIET` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_SAVE_S` | duration / interval |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_SAVE_TIMER_S` | duration / interval |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_LIBRARY_SHARDS` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_STATIC_SAMPLERS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LIBRARY_TRIM` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pipeline/library.rs` |
| `VICTORY_LOOSE_COMPUTE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_LOOSE_PIPELINES` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/device.rs` |
| `VICTORY_LOOSE_PSO_TRACE` | mode / string |  | `crates/victory-gpu/src/pipeline/loose_trace.rs` |
| `VICTORY_LOOSE_PSO_TRACE_LIMIT` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/loose_trace.rs` |
| `VICTORY_MED3_CLAMP` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_MINMAX_NONZERO` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_NAN_SCRUB` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_PC_DXC` | mode / string |  | `crates/victory-gpu/src/pipeline/host.rs` |
| `VICTORY_PIPELINE_ASKED_WORKERS` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_BOOK` | bool (default: on in prod, `0` disables) |  | `crates/victory-gpu/src/pipeline/known.rs` |
| `VICTORY_PIPELINE_COMPUTE_WAIT_MS` | duration / interval |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_KEEP_FREE` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_LOWEST` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_SLOW` | mode / string |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_SLOW_QUIET` | mode / string |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_WAIT_MS` | duration / interval |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_PIPELINE_WORKERS` | numeric / tuning |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_REF_PS` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_REF_VS` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_ROOT_SRV_DIRECT` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/pipeline/host.rs` |
| `VICTORY_RT_RESOLVE` | mode / string |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_RT_SKIP_DEAD` | mode / string |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_RT_SKIP_GATHER_COPY` | mode / string |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_SCREEN_WAIT_MS` | duration / interval |  | `crates/victory-gpu/src/pipeline/make.rs` |
| `VICTORY_SHADER_CAPS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pipeline/refused.rs` |
| `VICTORY_SHADER_SAVE` | mode / string |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_SHADER_SOURCE_HASH` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_SHADER_SWITCHES` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_SKIP_PIPELINES` | mode / string |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_TRANSLATE_JOBS` | numeric / tuning |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_WAVE_FOLDED_ONLY` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_WAVE_FOLDED_SKIP` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |

### 6. Shader Translator (`victory-shader`) (54)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ADAPTER` | mode / string | Yes | `crates/victory-shader/src/emit/host.rs` |
| `VICTORY_BVH_BOUNDS` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_BVH_FENCES` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_BVH_NO_HIT` | mode / string |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_CODE_TABLE_AFTER` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_DEFRAG` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_DESC_WHY` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/descriptor_data.rs` |
| `VICTORY_DXIL` | path |  | `crates/victory-shader/src/emit/validator.rs` |
| `VICTORY_EARLY_DEPTH` | bool (default: off, `1` enables) | Yes | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_F16_NEAREST` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_FILTER_3D` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_FIRSTLANE_OWN` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_FIRST_HALF` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_FOLD_DUMP` | mode / string |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_GROUP_SYNC` | mode / string |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_HDR_CLAMP` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_HELPER_OWN` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_HW_RT_WHY` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/rayquery.rs` |
| `VICTORY_LDS_BOUNDS` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_LDS_BOUNDS_EXEMPT` | mode / string |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_LDS_FIRST_INIT` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_LDS_INIT_HOIST` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_LDS_LAST_RESORT` | mode / string |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_LDS_LOOP_ATOMICS` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_LDS_MESH_FREE` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_LDS_WRITE_ONLY_OK` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lds.rs` |
| `VICTORY_LOOPS_WAVE` | mode / string |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_MEMORY_NEAR` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_MESH_EARLY_STORES` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/shader.rs` |
| `VICTORY_MESH_LINK` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/mesh_link.rs` |
| `VICTORY_MESH_OUTPUT_STRICT` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_PORT_CBV` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/shader.rs` |
| `VICTORY_QUAD_DIVERGENT` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_RAW_HIGH` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/resource.rs` |
| `VICTORY_RDNA_FLOAT` | mode / string |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_SAFE_SINGLE_WAVE` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_SAMPLED_MARKS` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_SHADER_CENSUS` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/bitcode/census.rs` |
| `VICTORY_SHADER_LOOP_LIMIT` | numeric / tuning |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_SHADER_OPT` | numeric / tuning |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_STRICT_JOINS` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_THREAD_TICKET` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_UNIFORM_LOADS` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/lower/analysis.rs` |
| `VICTORY_WATER_VOLUME_PORTALS` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_WAVE_DEEP_SKIPS` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_WAVE_FOLDED` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/fold.rs` |
| `VICTORY_WAVE_LOCAL` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_WAVE_OWN_BITS` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower.rs` |
| `VICTORY_WAVE_PAIR` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/lower/pair.rs` |
| `VICTORY_WAVE_PAIR_NOT` | mode / string |  | `crates/victory-shader/src/emit/lower/pair.rs` |
| `VICTORY_WAVE_WHY` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/ir.rs` |
| `VICTORY_WAVE_WIDE` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_WAVE_WIDE_FALLBACK` | bool (default: on, `0` disables) |  | `crates/victory-shader/src/emit/mod.rs` |
| `VICTORY_WAVE_WIDE_FALLBACK_SKIP` | mode / string |  | `crates/victory-shader/src/emit/lower/analysis.rs` |

### 7. HLE, Loader, Input, Audio, DirectStorage & Memory Mapping (87)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ASYNC_LOG` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/xasync.rs` |
| `VICTORY_ASYNC_LOG_MS` | duration / interval |  | `crates/victory-hle/src/modules/xasync.rs` |
| `VICTORY_AUDIO_CAPTURE` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/audio/capture.rs` |
| `VICTORY_AUDIO_CAPTURE_OF` | mode / string |  | `crates/victory-hle/src/modules/audio/capture.rs` |
| `VICTORY_CLZERO_ASK` | mode / string |  | `crates/victory-loader/src/console_insn.rs` |
| `VICTORY_CONTROLS` | mode / string | Yes | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_DARK_TITLE` | mode / string |  | `crates/victory-hle/src/modules/theme.rs` |
| `VICTORY_DPI_AWARE` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_DSP_CONVOLVE` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/dsp.rs` |
| `VICTORY_DSP_GAIN` | numeric / tuning |  | `crates/victory-hle/src/modules/dsp.rs` |
| `VICTORY_DSTORAGE_BUFFERS` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_BUFFER_BUDGET` | numeric / tuning |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_HALF` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_IO` | mode / string |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_LOG` | path |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_PRIORITY` | numeric / tuning |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_RETRIES` | numeric / tuning |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_STAGING_MB` | size / budget |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_STUCK_MS` | duration / interval |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_TRACE` | numeric / tuning |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DSTORAGE_WORKERS` | numeric / tuning |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_DUALSENSE` | mode / string |  | `crates/victory-hle/src/modules/gameinput/playstation.rs` |
| `VICTORY_EFFICIENCY_MODE` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/runtime.rs` |
| `VICTORY_FILE_BACKED_PAGES` | mode / string (default: native sparse on Windows, `0`/`off` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_FILE_BUFFERED` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/files.rs` |
| `VICTORY_FULLSCREEN` | mode / string | Yes | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_FULLSCREEN_BARS` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_FULLSCREEN_RES` | mode / string |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_GAMEPAD_LOG` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_GAMEPAD_SHIM` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_GENERIC_PADS` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/gameinput/generic.rs` |
| `VICTORY_HEAP_WINDOWS` | mode / string |  | `crates/victory-loader/src/heap_sites.rs` |
| `VICTORY_HID_PADS` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/gameinput/stadia.rs` |
| `VICTORY_ICON` | mode / string |  | `crates/victory-hle/src/modules/icon.rs` |
| `VICTORY_IMAGE_HOLD` | mode / string |  | `crates/victory-hle/src/image_watch.rs` |
| `VICTORY_IMAGE_WATCH` | mode / string |  | `crates/victory-hle/src/image_watch.rs` |
| `VICTORY_IME_ALLOW` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_INPUT_RECORD` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_INPUT_REPLAY` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_KEEP_AWAKE` | mode / string |  | `crates/victory-hle/src/awake.rs` |
| `VICTORY_KEYS` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_KEYS_FILE` | path |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_KEYS_FROM` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_LAZY_VIEWS` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_MAP_LEAN` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_MAP_RUNS` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_MAP_THREADS` | numeric / tuning |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_MNK` | bool (default: off, `1` enables) | Yes | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_MOUSE_FLOOR` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_MOUSE_INVERT_Y` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_MOUSE_SENS` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_MOUSE_STICK` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_MOUSE_WARP` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_NATIVE_MOUSE` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_ONE_PAD` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_PAD_BUTTONS` | mode / string |  | `crates/victory-hle/src/modules/gameinput/generic.rs` |
| `VICTORY_PAD_LOG` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/gameinput/stadia.rs` |
| `VICTORY_PAD_SECONDS` | duration / interval |  | `crates/victory-hle/src/modules/gameinput/playstation.rs` |
| `VICTORY_PATCH_CLZERO` | bool (default: on, `0` disables) |  | `crates/victory-loader/src/console_insn.rs` |
| `VICTORY_PATCH_SSE4A` | bool (default: on, `0` disables) |  | `crates/victory-loader/src/console_insn.rs` |
| `VICTORY_PATCH_WAITS` | bool (default: on, `0` disables) |  | `crates/victory-loader/src/console_insn.rs` |
| `VICTORY_POOL_HOOKS` | mode / string |  | `crates/victory-loader/src/heap_sites.rs` |
| `VICTORY_PROCESS_PRIORITY` | mode / string |  | `crates/victory-hle/src/runtime.rs` |
| `VICTORY_PROFILE` | mode / string |  | `crates/victory-loader/src/profile.rs` |
| `VICTORY_READ_BOUNCE` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/files.rs` |
| `VICTORY_RELAUNCHED_FROM` | mode / string |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_REMAP_SAME` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_SECTION_CACHE_MB` | size / budget (default: `0` whole sparse view; `auto` or MiB caps views) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_SECTION_WINDOW` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_SKIP_BINK` | numeric / tuning |  | `crates/victory-hle/src/modules/bink.rs` |
| `VICTORY_SOFT_VIEWS` | mode / string | Yes | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_STACKS` | mode / string |  | `crates/victory-loader/src/stacks.rs` |
| `VICTORY_STACKS_AT_KILL` | bool (default: off, `1` enables) |  | `crates/victory-loader/src/crash.rs` |
| `VICTORY_STARTUP_PRIORITIES` | mode / string |  | `crates/victory-hle/src/modules/kernel.rs` |
| `VICTORY_STREAM_NOTICE` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_STREAM_PRIORITY` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_TITLE_AFFINITY` | mode / string |  | `crates/victory-hle/src/modules/kernel.rs` |
| `VICTORY_TITLE_PRIORITIES` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/kernel.rs` |
| `VICTORY_TITLE_SPARE_MB` | size / budget |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_TRAP_LOG` | path |  | `crates/victory-loader/src/thunks.rs` |
| `VICTORY_VOICE_LOG` | path |  | `crates/victory-hle/src/modules/audio.rs` |
| `VICTORY_WATCH_LARGE_XMEM` | bool (default: on, `0` disables) |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_WHEEL_SCROLL_INVERT` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_WHEEL_SENS` | mode / string |  | `crates/victory-hle/src/modules/gameinput.rs` |
| `VICTORY_WINDOW_MAX` | mode / string |  | `crates/victory-hle/src/modules/lifecycle.rs` |
| `VICTORY_XMA_DUMP` | mode / string |  | `crates/victory-hle/src/modules/audio.rs` |
| `VICTORY_XMEM_SECTIONS` | bool (default: off, `1` enables) |  | `crates/victory-hle/src/modules/xmem.rs` |

### 8. Diagnostics, Profiling, Capture & Replay (43)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_AB` | numeric / tuning |  | `crates/victory-gpu/src/ab.rs` |
| `VICTORY_BARRIER_STATS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/barstat.rs` |
| `VICTORY_BARRIER_TEST` | mode / string |  | `crates/victory-gpu/src/copystat.rs` |
| `VICTORY_CALL_STATS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/copystat.rs` |
| `VICTORY_CAPTURE` | path |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_AHEAD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_FRAMES` | numeric / tuning |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_ON_REQUEST` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_WORLD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_WORLD_ALSO` | mode / string |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CAPTURE_WORLD_SECONDS` | duration / interval |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_CARD_METER` | mode / string |  | `crates/victory-gpu/src/cardmeter.rs` |
| `VICTORY_CARD_METER_NAMES` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/cardmeter.rs` |
| `VICTORY_CARD_METER_PIPELINES` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/cardmeter.rs` |
| `VICTORY_COPY_MODE` | mode / string |  | `crates/victory-gpu/src/copystat.rs` |
| `VICTORY_DUMP_RAW` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_DUMP_TARGETS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/capture.rs` |
| `VICTORY_FAULT_BOOK` | mode / string |  | `crates/victory-gpu/src/faultbook.rs` |
| `VICTORY_FAULT_BOOK_AT` | mode / string |  | `crates/victory-gpu/src/faultbook.rs` |
| `VICTORY_FETCH_CHECK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host/torn.rs` |
| `VICTORY_MEMORY_MAP` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/copystat.rs` |
| `VICTORY_MEM_PROBE` | mode / string |  | `crates/victory-gpu/src/memprobe.rs` |
| `VICTORY_POP_ALL` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/popwatch.rs` |
| `VICTORY_POP_FOLDER` | path |  | `crates/victory-gpu/src/popwatch.rs` |
| `VICTORY_POP_WATCH` | numeric / tuning |  | `crates/victory-gpu/src/popwatch.rs` |
| `VICTORY_PRIVATE_RESIDENCY` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/procmem/resident.rs` |
| `VICTORY_PROCESS_HEAPS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/procmem.rs` |
| `VICTORY_PROCESS_MEMORY` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/procmem.rs` |
| `VICTORY_RECORD` | path |  | `crates/victory-gpu/src/replay/record.rs` |
| `VICTORY_RECORD_ALWAYS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/replay/record.rs` |
| `VICTORY_RECORD_AT` | numeric / tuning |  | `crates/victory-gpu/src/replay/record.rs` |
| `VICTORY_RECORD_FRAMES` | numeric / tuning |  | `crates/victory-gpu/src/replay/record.rs` |
| `VICTORY_REPLAY_GBV` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/replay/play.rs` |
| `VICTORY_REPLAY_KEEP` | mode / string |  | `crates/victory-gpu/src/replay/play.rs` |
| `VICTORY_REPLAY_LEAN` | mode / string |  | `crates/victory-gpu/src/replay/play.rs` |
| `VICTORY_REPLAY_PEEK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/replay/play/diverge.rs` |
| `VICTORY_REPLAY_STEPS` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/replay/play.rs` |
| `VICTORY_REPLAY_VENDOR` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/replay/play.rs` |
| `VICTORY_SLOT_CHECK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/book.rs` |
| `VICTORY_TIMELINE` | path |  | `crates/victory-gpu/src/timeline/record.rs` |
| `VICTORY_TIMELINE_AT` | numeric / tuning |  | `crates/victory-gpu/src/timeline/record.rs` |
| `VICTORY_TIMELINE_FRAMES` | numeric / tuning |  | `crates/victory-gpu/src/timeline/record.rs` |
| `VICTORY_TIMELINE_STALL` | numeric / tuning |  | `crates/victory-gpu/src/timeline/record.rs` |
| `VICTORY_UPCOPY_CHECK` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host/upcheck.rs` |

### 9. Test, Benchmark & Harness Switches (57)

| Switch | Kind / Default | F1 | Primary Source |
|---|---|:-:|---|
| `VICTORY_ACCEPTANCE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/pool.rs` |
| `VICTORY_BARRIER_TEST_SECS` | numeric / tuning |  | `crates/victory-gpu/src/copystat.rs` |
| `VICTORY_BCPACK_CASES` | mode / string |  | `crates/victory-formats/src/bcpack.rs` |
| `VICTORY_BCPACK_TABLES` | mode / string |  | `crates/victory-formats/src/bcpack.rs` |
| `VICTORY_BENCH_CHUNKS` | mode / string |  | `crates/victory-hle/src/modules/dstorage.rs` |
| `VICTORY_BENCH_CS` | mode / string |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_BENCH_CSV` | mode / string |  | `crates/victory-gpu/src/host/frame_log.rs` |
| `VICTORY_BENCH_FILE` | path |  | `crates/victory-gpu/src/texture.rs` |
| `VICTORY_BENCH_HOLES` | bool (default: on, `0` disables) |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_BENCH_LOAD` | numeric / tuning |  | `crates/victory-gpu/src/shadow.rs` |
| `VICTORY_BENCH_N` | numeric / tuning |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_BENCH_S` | duration / interval |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_BENCH_THREADS` | numeric / tuning |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_BENCH_WARP` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/indirect.rs` |
| `VICTORY_CACHE_BVH_NO_HIT_KEY_CHILD` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_CACHE_KEY_CHILD` | mode / string |  | `crates/victory-gpu/src/shader_cache.rs` |
| `VICTORY_CHECK_DEGRADE` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/probe/fg.rs` |
| `VICTORY_CHECK_FG_CAP_2` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/probe/fg.rs` |
| `VICTORY_CHECK_MOTION` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/probe/combined.rs` |
| `VICTORY_CHECK_SKIP_EVALUATE` | mode / string |  | `crates/victory-gpu/src/streamline/probe.rs` |
| `VICTORY_CHECK_SPLIT_TOKEN` | mode / string |  | `crates/victory-gpu/src/streamline/probe/combined.rs` |
| `VICTORY_CHECK_SR_ASYNC` | mode / string |  | `crates/victory-gpu/src/streamline/probe/combined.rs` |
| `VICTORY_CHECK_SR_INIT_FAIL` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/streamline/probe/fg.rs` |
| `VICTORY_CONSOLE_DXC` | mode / string |  | `crates/victory-shader/src/emit/diff_tests.rs` |
| `VICTORY_DIFF_ONLY` | mode / string |  | `crates/victory-shader/src/emit/diff_tests.rs` |
| `VICTORY_DISPLAY_PROFILE_TEST_IMAGE` | mode / string |  | `apps/victory/src/heap_budget.rs` |
| `VICTORY_EMIT_DUMP` | mode / string |  | `crates/victory-shader/src/emit/diff_tests.rs` |
| `VICTORY_EXIT_CHILD` | bool (default: on, `0` disables) |  | `crates/victory-loader/src/threads.rs` |
| `VICTORY_FFX_DLL` | path |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_HOST_LOCK_CHILD` | mode / string |  | `crates/victory-hle/src/host.rs` |
| `VICTORY_KNOWN_SHADERS` | mode / string |  | `crates/victory-shader/src/emit/rayquery.rs` |
| `VICTORY_MEMBENCH_STRICT` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/host/membench.rs` |
| `VICTORY_PROBE` | mode / string |  | `crates/victory-shader/src/emit/probe_tests.rs` |
| `VICTORY_REQUIRE_HW_GPU` | bool (default: off, `1` enables) |  | `crates/victory-shader/src/emit/wave64_tests.rs` |
| `VICTORY_SAVE_CHILD` | mode / string |  | `crates/victory-hle/src/modules/xgamesave.rs` |
| `VICTORY_SAVE_DATA` | mode / string |  | `crates/victory-gpu/src/save_share.rs` |
| `VICTORY_SAVE_OP` | mode / string |  | `crates/victory-hle/src/modules/xgamesave.rs` |
| `VICTORY_SAVE_SHARE` | mode / string |  | `crates/victory-gpu/src/save_share.rs` |
| `VICTORY_SAVE_STOP` | mode / string |  | `crates/victory-hle/src/modules/xgamesave.rs` |
| `VICTORY_SCRATCH_E2E_CHILD` | mode / string |  | `crates/victory-gpu/src/host/card_steps.rs` |
| `VICTORY_SHADER_FILTER` | mode / string |  | `crates/victory-shader/src/emit/rayquery.rs` |
| `VICTORY_TEST_D3D_DEBUG` | bool (default: off, `1` enables) |  | `crates/victory-gpu/tests/replay.rs` |
| `VICTORY_TEST_DEBUG_LAYER` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/draw.rs` |
| `VICTORY_TEST_DYNAMIC_SLOTS_CHILD` | mode / string |  | `crates/victory-gpu/src/descriptor/host.rs` |
| `VICTORY_TEST_LOAD` | numeric / tuning |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_TEST_PAGE_DIR` | path |  | `crates/victory-gpu/src/shadow/file_backing_tests.rs` |
| `VICTORY_TEST_PLACE` | mode / string |  | `crates/victory-gpu/src/cores.rs` |
| `VICTORY_TEST_PRELOAD_RESTART_RESULT` | mode / string | Yes | `crates/victory-gpu/src/host/menu.rs` |
| `VICTORY_TEST_PSO_DIR` | path |  | `crates/victory-gpu/src/pipeline.rs` |
| `VICTORY_TEST_REFUSE_MB` | size / budget |  | `crates/victory-hle/src/modules/xmem.rs` |
| `VICTORY_TEST_ROUNDS` | numeric / tuning |  | `crates/victory-gpu/src/host.rs` |
| `VICTORY_TEST_TITLES` | mode / string |  | `crates/victory-core/src/config.rs` |
| `VICTORY_TILES_TEST_CARD` | bool (default: off, `1` enables) |  | `crates/victory-gpu/src/tiles.rs` |
| `VICTORY_WARP` | mode / string |  | `crates/victory-shader/src/emit/diff_tests.rs` |
| `VICTORY_XMA_REFERENCE` | mode / string |  | `crates/victory-formats/src/xma.rs` |
| `VICTORY_XMA_STREAMS` | mode / string |  | `crates/victory-formats/src/xma.rs` |
| `VICTORY_XMEM_RANGE_LOCK_CHILD` | mode / string |  | `crates/victory-hle/src/modules/xmem.rs` |
