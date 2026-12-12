# Environment variables by source

[简体中文](../env-switches.md) · [Docs](README.md)

Check the launcher preview and the current process log header. Most settings use `OnceLock` on first read. Restart after a change unless a documented live path applies.

## How to read the tables

- `toggled!` disables only on `0`. `asked_for!` enables only on `1`. Other types can have bounds, prerequisites or custom parsers.
- `VICTORY_QUAD_HELPER` is on by default; `0` is a control. The C1 probe was removed. `VICTORY_DESERIALIZE_COMPUTE` defaults off.
- The inventory uses Rust string literals under `apps/` and `crates/` at the `e8bd57f5` worktree. It includes test and build references, not only user settings. Dynamic names can be absent and a reference does not demonstrate execution.

## Browse by area

769 distinct names. Ranges omit the common `VICTORY_` prefix.

| Area | Name range | Count |
| --- | --- | --- |
| [Launch, paths and UI](reference/launcher.md) | ALLOW_MODDED … WATCH | 61 |
| [Display, upscaling and FG](reference/display.md) | ASYNC_PRESENT … STREAMLINE_PRESENT | 42 |
| [Ray tracing and ambient light](reference/rt.md) | AMBIENT … PROBE_NEUTRAL | 24 |
| [GPU submission, synchronisation and memory · 1](reference/gpu-1.md) | AHEAD_GAP_KB … EXACT_POOL_MB | 90 |
| [GPU submission, synchronisation and memory · 2](reference/gpu-2.md) | EXACT_SLAB … NO_EMPTY_GLOBAL_UAV | 90 |
| [GPU submission, synchronisation and memory · 3](reference/gpu-3.md) | OFF_LINE … TABLED_REREAD | 90 |
| [GPU submission, synchronisation and memory · 4](reference/gpu-4.md) | TABLED_TEXTURES … WRITE_SITES | 66 |
| [Pipelines and caches](reference/cache.md) | ACTIVATE_RAYS … WAVE_FOLDED_SKIP | 51 |
| [Shader translation](reference/shader.md) | ADAPTER … ZERO_LDS_HALF_MEETS | 65 |
| [System APIs and loading](reference/system.md) | ASYNC_LOG … XMEM_SECTIONS | 85 |
| [Diagnostics, capture and replay](reference/diagnostics.md) | AB … UPCOPY_CHECK | 52 |
| [Tests, benchmarks and examples](reference/testing.md) | A … XMEM_RANGE_LOCK_CHILD | 53 |

## Names not located from the previous table

These names had no full literal in the scanned source. This alone does not prove removal. Do not rely on former defaults or F1 availability.

`VICTORY_ADVISOR` · `VICTORY_ADVISOR_FIRST` · `VICTORY_CLEAR_SHADERS` · `VICTORY_FORCE_MFG_RTX40` · `VICTORY_FPS_LINE` · `VICTORY_MENU_ARGS` · `VICTORY_MENU_CWD` · `VICTORY_MENU_DLSS` · `VICTORY_MENU_EXE` · `VICTORY_MENU_FG_TYPE` · `VICTORY_MENU_FILE` · `VICTORY_MENU_FPS` · `VICTORY_MENU_FRAMEGEN` · `VICTORY_MENU_KEY_BINDINGS` · `VICTORY_MENU_NO_DLSS_NOTE` · `VICTORY_MENU_OPEN` · `VICTORY_MENU_PAD` · `VICTORY_MENU_PLAY` · `VICTORY_MENU_RES` · `VICTORY_MENU_S_RES` · `VICTORY_PANEL` · `VICTORY_POOL_HOOKS` · `VICTORY_PRELOAD` · `VICTORY_PROMPTS` · `VICTORY_SNAPSHOT_POOL` · `VICTORY_TEST_PRELOAD_RESTART_RESULT` · `VICTORY_WARMUP_MARK` · `VICTORY_WARMUP_RESTART` · `VICTORY_WINDOWS_BUILD`

Implementation: [`crates/victory-gpu/src/switch.rs`](../../crates/victory-gpu/src/switch.rs) · [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs)
