# 启动、路径与界面

[English](../en/reference/launcher.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_ALLOW_MODDED` | 模式或字符串 | [`apps/victory/src/native_1440p.rs`](../../apps/victory/src/native_1440p.rs) |
| `VICTORY_ARCHIVE_CHECK` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_CACHE_DIR` | 路径 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_CONFIG` | 路径 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_CONSOLE` | 见实现 | [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_CRASH_SAVE` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_DATA_DIR` | 路径 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_DUMP_MATCH` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_EMIT_OUT` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_FAIL_DUMP` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_FSR_PATH` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_GAME_DIR` | 路径 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_GFX_AUTO_BUDGET` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_GFX_DUMP_STOCK` | 布尔 | [`crates/victory-game/src/settings/runtime.rs`](../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_LIVE_RESET` | 布尔 | [`crates/victory-game/src/settings/runtime.rs`](../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_PRESET` | 模式或字符串 | [`crates/victory-game/src/settings/runtime.rs`](../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_GFX_SETTINGS` | 路径 | [`crates/victory-game/src/settings/runtime.rs`](../../crates/victory-game/src/settings/runtime.rs) |
| `VICTORY_HOME` | 路径 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_HOST_MAX_WAVE` | 数值 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_HOST_WAVE` | 数值 | [`apps/victory/src/main.rs`](../../apps/victory/src/main.rs) |
| `VICTORY_HUD` | 布尔 | [`crates/victory-gpu/src/host/hud.rs`](../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_CPU_MODE` | 模式或字符串 | [`crates/victory-gpu/src/host/hud.rs`](../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_ITEMS` | 逗号分隔 | [`crates/victory-gpu/src/host/hud.rs`](../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_POS` | 模式或字符串 | [`crates/victory-gpu/src/host/hud.rs`](../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_HUD_SCALE` | 整数缩放 | [`crates/victory-gpu/src/host/hud.rs`](../../crates/victory-gpu/src/host/hud.rs) |
| `VICTORY_IME_ENGLISH` | 模式或字符串 | [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_KEEP_RAM_GB` | 容量或预算 | [`apps/victory/src/play.rs`](../../apps/victory/src/play.rs) |
| `VICTORY_LOG` | 路径 | [`crates/victory-core/src/logging.rs`](../../crates/victory-core/src/logging.rs) |
| `VICTORY_LOG_FILE` | 路径 | [`crates/victory-core/src/logging.rs`](../../crates/victory-core/src/logging.rs) |
| `VICTORY_LOG_SYNC` | 布尔 | [`crates/victory-core/src/logging.rs`](../../crates/victory-core/src/logging.rs) |
| `VICTORY_MFG_UNLOCKER` | 模式或字符串 | [`apps/victory/src/play.rs`](../../apps/victory/src/play.rs) |
| `VICTORY_MNK_BINDINGS` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_MOUSE_CAPTURE` | 模式或字符串 | [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_NATIVE_4K` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_NATIVE_SIZE` | 模式或字符串 | [`apps/victory/src/native_1440p.rs`](../../apps/victory/src/native_1440p.rs) |
| `VICTORY_PAIRS` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_PC_FSR` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_POKE` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_PRELOAD_JOBS` | 数值 | [`apps/victory/src/main.rs`](../../apps/victory/src/main.rs) |
| `VICTORY_PRELOAD_USED_MIN` | 数值 | [`apps/victory/src/warm.rs`](../../apps/victory/src/warm.rs) |
| `VICTORY_RENDERER_TEMPORAL` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_RENDER_1080P` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_RT_HEAP_MB` | 容量或预算 | [`apps/victory/src/heap_budget.rs`](../../apps/victory/src/heap_budget.rs) |
| `VICTORY_SCENE_POOL_MB` | 容量或预算 | [`apps/victory/src/heap_budget.rs`](../../apps/victory/src/heap_budget.rs) |
| `VICTORY_SHADER_ONLY` | 模式或字符串 | [`apps/victory/src/shader.rs`](../../apps/victory/src/shader.rs) |
| `VICTORY_SKIP_CPU_CHECK` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_SKIP_FILE_CHECK` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_SKIP_TO_IIS` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_TEST_TITLES` | 模式或字符串 | [`crates/victory-core/src/config.rs`](../../crates/victory-core/src/config.rs) |
| `VICTORY_TITLE_FPS` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_PATCH` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_PATCHES` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_TITLE_WATCHDOG` | 布尔 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
| `VICTORY_TRANSLATE_ONLY` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_VEHICLE_AUTO_CENTER` | 模式或字符串 | [`crates/victory-hle/src/mousehook.rs`](../../crates/victory-hle/src/mousehook.rs) |
| `VICTORY_VIEW_LIMIT` | 数值 | [`apps/victory/src/main.rs`](../../apps/victory/src/main.rs) |
| `VICTORY_WARM_BAD` | 布尔 | [`apps/victory/src/warm.rs`](../../apps/victory/src/warm.rs) |
| `VICTORY_WARM_LIBRARY_THREADS` | 数值 | [`apps/victory/src/warm.rs`](../../apps/victory/src/warm.rs) |
| `VICTORY_WARM_SECONDS` | 时长或间隔 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_WARM_SHARED` | 布尔 | [`apps/victory/src/warm.rs`](../../apps/victory/src/warm.rs) |
| `VICTORY_WATCH` | 模式或字符串 | [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) |
