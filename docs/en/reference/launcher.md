# Launch, paths and UI

[简体中文](../../reference/launcher.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_ALLOW_MODDED` | mode / string | [`apps/victory/src/native_1440p.rs`](../../../apps/victory/src/native_1440p.rs) |
| `VICTORY_ARCHIVE_CHECK` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_CACHE_DIR` | path | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_CONFIG` | path | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_CONSOLE` | See source | [`crates/victory-core/src/launcher_config.rs`](../../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_CRASH_SAVE` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_DATA_DIR` | path | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_DUMP_MATCH` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_EMIT_OUT` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_FAIL_DUMP` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_FSR_PATH` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_GAME_DIR` | path | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_GFX_AUTO_BUDGET` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_GFX_DUMP_STOCK` | bool | [`crates/victory-game/src/settings/runtime.rs`](../../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_LIVE_RESET` | bool | [`crates/victory-game/src/settings/runtime.rs`](../../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_PRESET` | mode / string | [`crates/victory-game/src/settings/runtime.rs`](../../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_SETTINGS` | path | [`crates/victory-game/src/settings/runtime.rs`](../../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_HOME` | path | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_HOST_MAX_WAVE` | numeric / tuning | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_HOST_WAVE` | numeric / tuning | [`apps/victory/src/main.rs`](../../../apps/victory/src/main.rs) |
| `VICTORY_HUD` | bool | [`crates/victory-gpu/src/host/hud.rs`](../../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_CPU_MODE` | mode / string | [`crates/victory-gpu/src/host/hud.rs`](../../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_ITEMS` | csv | [`crates/victory-gpu/src/host/hud.rs`](../../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_POS` | mode / string | [`crates/victory-gpu/src/host/hud.rs`](../../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_SCALE` | numeric / integer scale | [`crates/victory-gpu/src/host/hud.rs`](../../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_IME_ENGLISH` | mode / string | [`crates/victory-core/src/launcher_config.rs`](../../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_KEEP_RAM_GB` | size / budget | [`apps/victory/src/play.rs`](../../../apps/victory/src/play.rs) |
| `VICTORY_LOG` | path | [`crates/victory-core/src/logging.rs`](../../../crates/victory-core/src/logging.rs) |
| `VICTORY_LOG_FILE` | path | [`crates/victory-core/src/logging.rs`](../../../crates/victory-core/src/logging.rs) |
| `VICTORY_LOG_SYNC` | bool | [`crates/victory-core/src/logging.rs`](../../../crates/victory-core/src/logging.rs) |
| `VICTORY_MFG_UNLOCKER` | mode / string | [`apps/victory/src/play.rs`](../../../apps/victory/src/play.rs) |
| `VICTORY_MNK_BINDINGS` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_MOUSE_CAPTURE` | mode / string | [`crates/victory-core/src/launcher_config.rs`](../../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_NATIVE_4K` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_NATIVE_SIZE` | mode / string | [`apps/victory/src/native_1440p.rs`](../../../apps/victory/src/native_1440p.rs) |
| `VICTORY_PAIRS` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_PC_FSR` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_POKE` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_PRELOAD_JOBS` | numeric / tuning | [`apps/victory/src/main.rs`](../../../apps/victory/src/main.rs) |
| `VICTORY_PRELOAD_USED_MIN` | numeric / tuning | [`apps/victory/src/warm.rs`](../../../apps/victory/src/warm.rs) |
| `VICTORY_RENDERER_TEMPORAL` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_RENDER_1080P` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_RT_HEAP_MB` | size / budget | [`apps/victory/src/heap_budget.rs`](../../../apps/victory/src/heap_budget.rs) |
| `VICTORY_SCENE_POOL_MB` | size / budget | [`apps/victory/src/heap_budget.rs`](../../../apps/victory/src/heap_budget.rs) |
| `VICTORY_SHADER_ONLY` | mode / string | [`apps/victory/src/shader.rs`](../../../apps/victory/src/shader.rs) |
| `VICTORY_SKIP_CPU_CHECK` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_SKIP_FILE_CHECK` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_SKIP_TO_IIS` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_TEST_TITLES` | mode / string | [`crates/victory-core/src/config.rs`](../../../crates/victory-core/src/config.rs) |
| `VICTORY_TITLE_FPS` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_PATCH` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_PATCHES` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_WATCHDOG` | bool | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
| `VICTORY_TRANSLATE_ONLY` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_VEHICLE_AUTO_CENTER` | mode / string | [`crates/victory-hle/src/mousehook.rs`](../../../crates/victory-hle/src/mousehook.rs) |
| `VICTORY_VIEW_LIMIT` | numeric / tuning | [`apps/victory/src/main.rs`](../../../apps/victory/src/main.rs) |
| `VICTORY_WARM_BAD` | bool | [`apps/victory/src/warm.rs`](../../../apps/victory/src/warm.rs) |
| `VICTORY_WARM_LIBRARY_THREADS` | numeric / tuning | [`apps/victory/src/warm.rs`](../../../apps/victory/src/warm.rs) |
| `VICTORY_WARM_SECONDS` | duration / interval | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_WARM_SHARED` | bool | [`apps/victory/src/warm.rs`](../../../apps/victory/src/warm.rs) |
| `VICTORY_WATCH` | mode / string | [`apps/victory/src/run.rs`](../../../apps/victory/src/run.rs) |
