# Hidden Graphics Settings Research & Implementation Plan (Issue #1)

> **Worktree**: `feat/hidden-gfx-settings` (branched from `main-4090` @ `5290b1d5`)
> **Tracking Issue**: `MrHuangJser/VIctory-4090#1`
> **Date**: 2026-12-08
> **Status**: Phase 1 + Phase 2 + Phase 3 implemented and unit-tested; deferred on-device live game testing per user request (main-branch perf tuning in progress).

---

## 1. Problem Statement & User Goal

Issue #1 requests exposing the console title's hidden graphics settings (comparable to Larp's `settings.ini`, ~90 engine fields not shown in the console UI) so users on high-end NVIDIA GPUs (e.g., RTX 4090 / RTX 5090) can configure higher quality presets (up to Ultra) and benchmark visual fidelity vs. frame rate in `VIctory-4090`.

---

## 2. Engine Mechanism: The `0x6F8`-Byte Settings Block & Manager Hooks

On the supported retail executable (`KnownBuild` BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`), the title manages all graphics, advanced graphics, and video configuration through a single `0x6F8`-byte settings block owned by its settings manager (`frame_settings_mgr`):

| Block Region | Offset Range | Contents |
|---|---|---|
| Profile | `+0x010 .. +0x450` | User/profile settings |
| System -> `graphics` | `+0x460 .. +0x4E0` | 16 core quality & display knobs (`gamma`, `directional_shadow_quality`, `global_illumination_quality`, `lighting_quality`, `local_shadow_quality`, `mirror_quality`, `particle_quality`, `reflection_quality`, `subsurface_scatter_quality`, `taa`, `tessellation`, `texture_quality`, `volumetrics_quality`, `water_quality`, `desired_fps`, `graphics_quality_preset`) |
| System -> `advancedGraphics` | `+0x4E0 .. +0x628` | 69+ advanced knobs (RT shadows, BVH quality, shadow features, grass/object/13x texture LOD scales, streaming limits, motion blur, POM, hair/fur, trees/imposters, vehicles, unclamped volumetric raymarch, water reflection/sim/waves/tessellation, async compute, transfer queues, VRS, map MSAA, timecycle, manual mip bias, scaling mode) |
| System -> `video` | `+0x628 .. +0x6F8` | Legacy UI flag (`+0x638`), legacy UI size (`+0x63C/+0x640`), output resolution (`+0x654/+0x658`), frame-rate limit (`+0x660`), sync interval (`+0x664`) |

### 2.1 Verified Retail Hook Points (Zero Conflict with Existing `VIctory-4090` Hooks)

Community `larp` (`larp-game/src/hooks.rs`, `larp-hle/src/settings.rs`) proves that **two** detours (plus one optional diagnostics counter) control the entire settings lifecycle cleanly:

| Hook | Retail RVA | Prologue Signature | RIP-Rel | Purpose |
|---|---|---|---|---|
| `frame_settings_mgr_apply(mgr, block, flag)` | `0x1D7_0C40` | 12 bytes (`push r15..rbx`) | none | **Sole writer** of the active settings block (boot preset, pending commit, restart-pending commit). Overwriting fields in `block` before calling the original applies all startup overrides before the renderer allocates any target, shadow map, or pool. |
| `frame_settings_mgr_needs_update(mgr) -> bool` | `0x04F_6C90` | 8 bytes (`mov edx, [rcx+840h]; mov al, 1`) | none | Polled once per frame by the title's job graph. Allows live runtime updates: copy `mgr + 0x848` (`0x6F8` bytes), mutate fields, invoke `vtable[+0x40]` (`frame_settings_mgr_set`) when `pending_flag` (`+0x2488`) and `restart_flag` (`+0x248B`) are both `0`. |
| `frame_settings_mgr_update(mgr)` *(diag)* | `0x0CA_B420` | 5 bytes (`push rsi; sub rsp, 20h`) | none | Optional diagnostics telemetry counter for committed updates. |

### 2.2 Compatibility Audit Against Existing `VIctory-4090` Infrastructure

1. **Detour engine already present**: `crates/victory-loader/src/detour.rs` is already adapted from `larp-loader/src/detour.rs` (exact byte-for-byte prologue validation, near relay pages, `FlushInstructionCache`). `KnownBuild` in `crates/victory-game/src/lib.rs` already models retail hooks with `HookFunction { rva, entry, rip_relative }`.
2. **Zero RVA collision**: The only nearby patched site in `VIctory-4090` is `apps/victory/src/native_1440p.rs` (`SETTINGS_COPY` at `0x01D7_0B98` inside `0x01D7_0750`), which runs *inside* `frame_settings_mgr_apply` and overwrites only `+0x638` (legacy UI flag), `+0x63C/+0x640` (legacy UI size), and `+0x654/+0x658` (output size). All 88 hidden graphics fields (`+0x490..+0x624` and `+0x664`) are completely disjoint.
3. **Frame-rate ownership**: `crates/victory-loader/src/frame_rate.rs` patches the three reads of `+0x210` (`+0x660` in block) via `VICTORY_FRAME_INTERVAL_*` / `VICTORY_TITLE_FPS`. Resolution (`+0x654/+0x658`) and FPS cap (`+0x660`) should remain owned by `LauncherConfig` so there is no split-brain conflict between `victory-launcher.toml` and `settings.ini`.
4. **Shader stage compatibility**: Both `victory-shader` and `larp-shader` translate the exact same four hardware stages (`VS`, `PS`, `CS`, `MS`). The title's tree/water/surface tessellation settings drive mesh/compute shader paths rather than legacy Hull/Domain stages.

---

## 3. Complete Field Classification (90 In-Block Title Settings)

In Larp's 103-entry catalog, 13 entries are layer-only options (`upscaler`, `frame_generation`, `reflex`, `exposure`, etc.) and **90 entries map directly to the `0x6F8` title settings block**:

- **2 owned by `VIctory-4090` Launcher / Loader**:
  - `resolution` (`+0x654/+0x658`, `OutputSize`, `Start`)
  - `frame_rate` (`+0x660`, `U32`, `Now`)
- **88 hidden title graphics fields to expose**:
  - **7 verified picture/renderer fields**: `gamma` (`+0x490`, U32, Now), `taa` (`+0x4CC`, I32, Reset), `motion_blur` (`+0x56C`, Bool, Reset), `motion_blur_limit` (`+0x570`, F32, Now), `motion_blur_scale` (`+0x574`, F32, Now), `scaling_mode` (`+0x594`, I32, Reset), `sync_interval` (`+0x664`, U32, Reset).
  - **81 advanced / quality fields** (`68` `When::Now` + `13` `When::Reset`):
    - **13 `When::Reset` fields** (recreate render targets/pools on live change): `directional_shadow_quality`, `global_illumination_quality`, `local_shadow_quality`, `mirror_quality`, `reflection_quality`, `subsurface_scatter_quality`, `decoration_texture_shift`, `deepsurface_quality`, `shadow_soft_shadows`, `volumetrics_lighting_quality`, `volumetrics_raymarch_resolution_unclamped`, `water_lighting_quality`, `water_simulation_quality`.
    - **68 `When::Now` fields**: lighting/particle/tessellation/texture/volumetrics/water quality, RT sun/local/LOD/dynamic shadows, BVH quality, alpha transmission, decals, fur, grass LOD, hair memory/sim, object LOD scale, 13 texture distance scales, small object cull threshold, texture upgrades/frame, texture streaming quality, lens flare res div, ped/prop/vehicle/weapon texture limits, POM quality, grass/long/alpha/particle shadows, SSRO sample count, tree quality/tessellation, imposter quality, vehicle LOD bias & HD count, water reflection res/SSR/waves/tessellation, world height shadow quality, async compute, transfer queues, map MSAA, VRS, timecycle quality, manual mip bias, etc.

### 3.1 Larp Key Alias Compatibility

Larp renamed 21 keys in PR #2309 (e.g., `lod_scale` -> `object_detail_distance`, `tex_lod_scale_*` -> `texture_distance_*`, `manual_mip_bias` -> `texture_level_bias`, `decoration_resolution_shift` -> `decoration_texture_shift`, `max_tex_upgrades_per_frame` -> `texture_upgrades_a_frame`, `ped/vehicle/weapon_max_texture_quality` -> `*_texture_limit`). Issue #1's attached `settings.log` uses the **older** key names. Our parser MUST accept **both** canonical and legacy Larp key names seamlessly, and ignore Larp's 13 layer-only keys with a single informative log line (telling the user those are configured in the VIctory Launcher) so users can drop an existing Larp `settings.ini` straight into `VIctory-4090`.

---

## 4. Critical Engineering Pitfalls & Risk Mitigations

### Pitfall 1 (CRITICAL): Stock Memory Budgets & `u32` Heap Truncation Bug
- **Symptom**: Enabling Ultra settings (`directional_shadow_quality=ultra`, `volumetrics_raymarch_resolution_unclamped=on`, `water_reflection_res=2048x1024`, `global_illumination_quality=ultra`, `reflection_quality=ultra`) increases dedicated render targets and aliased transient targets past the stock Series X `2,199 MiB` WC heap (`+0x2219650` break) and `710 MiB` scene/alias pool (`+0x2473e88` break) — even at 1440p or 4K DLSS Quality.
- **Hidden bug in existing `apps/victory/src/heap_budget.rs` / `launcher_config.rs`**:
  - `xmem_extheap_ctor` stores WC heap offsets and lengths as **`u32` (strictly < 4 GiB)**.
  - Passing `VICTORY_RT_HEAP_MB=6000` (`0x1_7700_0000`) truncates to `0x7700_0000` (**1,904 MiB**, *smaller* than stock `2,199 MiB`!), explaining why `heap_budget.rs:20` observed 6,000 MB running out while 8,000 MB (`0x1_F400_0000` -> `0xF400_0000` = **3,904 MiB**) worked!
  - Moreover, `LauncherConfig::build_launch_env()` currently auto-enables `RT_HEAP` / `SCENE_POOL` **only** for 4K DLAA.
- **Mitigation**:
  1. Fix `heap_budget.rs` to safely cap/default expanded WC heap to **`3,840 MiB` (`0xF000_0000`)** (and reject/warn on `>= 4096 MiB` `u32` wraparound, or map legacy `8000` to `3840`/`3904` with a clear log) and expand `SCENE_POOL` up to **`2,048 MiB` (`0x8000` pages)** (supporting both Series X and Series S unit counts at `0x1D4_88AC` / `0x1D4_88B1`).
  2. Automatically engage expanded `RT_HEAP` (`3,840 MiB`) + `SCENE_POOL` (`2,048 MiB`) whenever any non-default hidden graphics settings are active (cost is ~0 MiB idle RAM because `victory_gpu::wcdemand` commits on demand and `MEM_DECOMMIT`s on free).

### Pitfall 2: Inverted-Semantics Fields in "Max Everything" Configs
Three numeric settings work **inversely** (higher number = *lower* quality):
1. `decoration_texture_shift` / `decoration_resolution_shift` (`+0x504`): power-of-two shift **down** -> **`0` = Ultra (full res)**, `3` = 1/8 res.
2. `lens_flares_screen_res_div_exponent` (`+0x568`): screen divided by $2^n$ -> **`0` = Ultra (full res)**, `4` = 1/16 res.
3. `small_cull_threshold` (`+0x55C`): minimum drawn object size -> **`0` = Ultra (no small-object culling)**, `4` = aggressive culling.

Our Ultra preset, INI comments, and GUI tooltips MUST clearly mark `0` as highest quality for these three fields.

### Pitfall 3: Host/Driver/Feature-Specific Caveats
- **`taa` (`+0x4CC`) under DLSS**: Keep at `default` when DLSS is active (FidelityFX/DLSS mode 7 never instantiates the title's TAA2 pass; Larp commit `e6f4f6c` reverted forced `taa=0`).
- **`vrs_enabled` (`+0x619`)**: `victory-gpu/src/list.rs::shading_rate` is a documented no-op stub; setting it is harmless but produces no host VRS change.
- **`map_msaa` (`+0x618`)**: Several host paths (`compose.rs`, `mirror.rs`) expect `SampleDesc.Count == 1`. Keep `map_msaa = default` (off) in built-in presets and mark experimental until live-tested.
- **`async_compute_enabled` (`+0x4F0`) & `transfer_queues_enabled` (`+0x5C4`)**: Leave at `default` in presets; altering queue topology can interact with `VICTORY_SUBMIT_SPLIT` and HWRT compute-queue barriers.
- **NVIDIA blocky sun-shadow workaround**: Exposing `directional_screen_space_shadow_quality`, `rt_directional_shadows`, and `shadow_soft_shadows` also enables the known NVIDIA workaround (`0` / `low` / `low`).
- **HWRT & First-Run Shader Compilation**: Enabling Ultra RT/shadow/volumetric/tessellation/POM permutations activates new shaders in `shaders.rpf` and increases BLAS/TLAS/descriptor counts; monitor `perf summary` (`hwrt` AS budget, `ListViews` dynamic tail slots, VRAM headroom) during RTX 4090/5090 validation.

### Pitfall 4: Live Mid-Run `When::Reset` Synchronization Risk
- **Boot-time injection (`frame_settings_mgr_apply`)** runs *before* renderer creation: zero mid-frame resource teardown, zero Streamline watchdog risk, 100% deterministic.
- **Runtime `When::Now` updates (`frame_settings_mgr_needs_update`)** mutate scalar/shader-constant/LOD/streaming knobs without destroying render targets or swapchain resources.
- **Runtime `When::Reset` updates** trigger the title's 48-callback frame reset (tearing down and rebuilding aliased targets/pools). Under `VIctory-4090`'s Streamline DLSS-FG + `wcdemand` + HWRT stack, runtime `When::Reset` needs dedicated live stress testing (guarding Streamline present watchdog and `wcdemand` bulk decommits) before enabling unconditionally.

---

## 5. Proposed Architecture & Phased Implementation Plan

### Crate Placement (Respecting Workspace Boundaries & Zero `Cargo.lock` Churn)
- **`crates/victory-game/src/settings.rs`** *(new)* & **`crates/victory-game/src/lib.rs`**:
  - Define `BLOCK_SIZE = 0x6F8`, `FieldKind` (`Bool`, `U32`, `I32`, `F32`), `ApplyWhen` (`Now`, `Reset`), `Category` (Presets / Shadows / Lighting & GI / Ray Tracing / Textures & LOD / Water & Volumetrics / PostFX & Misc / Experimental), `GfxSetting` table (all 88 title graphics fields + 21 legacy Larp aliases), and curated presets (`Default`, `Performance`, `High`, `Ultra` — with correct `0` values for inverted fields and safe defaults for `map_msaa`/`async_compute`/`transfer_queues`).
  - Add `pub settings: Option<SettingsManagerHooks>` to `KnownBuild` with verified retail RVAs & prologue signatures (`0x1D7_0C40`, `0x04F_6C90`, `0x0CA_B420`, offsets `0x848` / `0x2488` / `0x248B`, `set_slot = 0x40`).
- **`crates/victory-hle/src/gfx_settings.rs`** *(new)*:
  - Comment-preserving `.ini` parser/writer (Larp-compatible format, UTF-8 BOM safe, supports legacy + canonical key names, gracefully logs & ignores Larp layer-only keys).
  - Default file location: `<data_dir>/<TitleId:08X>/gfx-settings.ini` (and also auto-detects/reads `settings.ini` if user drops a Larp file, or explicit `VICTORY_GFX_SETTINGS=<path>`).
  - Preset override switch: `VICTORY_GFX_PRESET=default|performance|high|ultra` (file overrides win over preset, or preset applies base + explicit file keys override).
  - `pub unsafe fn applying(block: *mut u8)`: captures title's stock values on first apply, logs concise diff summary (`key = new (stock old)`), writes active overrides into `block`.
  - *(Phase 2)* `pub unsafe fn asking(manager: usize)`: lock-free `QUEUED` flag + `frame_settings_mgr_set` invocation for live reload.
- **`apps/victory/src/run.rs`** & **`apps/victory/src/heap_budget.rs`**:
  - Load `gfx-settings.ini` right after `title.id` / `storage` is resolved (before `heap_budget` check or pass active-override flag from launcher/CLI).
  - Fix `heap_budget.rs` `u32` WC heap cap (`3,840 MiB` max safe ceiling) + auto-expand `RT_HEAP` (`3,840 MiB`) & `SCENE_POOL` (`2,048 MiB`) when hidden graphics overrides are enabled.
  - Install `frame_settings_mgr_apply` detour via `victory_loader::detour::detour` before `spawn_main`.
- **`crates/victory-core/src/launcher_config.rs`** & **`apps/victory/src/launcher.rs`**:
  - Add `gfx_preset: String` (`"default" | "performance" | "high" | "ultra" | "custom"`) and optional `gfx_settings_file: String` to `LauncherConfig` (`victory-launcher.toml`).
  - Add UI controls in the bilingual (zh/en) Win32 GUI Launcher:
    - Preset selector + quick buttons: **Generate / Open `gfx-settings.ini`**, **Import Larp `settings.ini`**, **Reset to Stock**.
    - Optional 5th Launcher tab (**游戏画质 / Game Quality**) exposing the most impactful ~15–20 quality dropdowns grouped cleanly (Shadows, GI/Lighting, RT Shadows & BVH, Volumetrics, Water, LOD/Textures, Motion Blur/Gamma) synchronized directly with `gfx-settings.ini` (preserving comments & all 88 keys).
- **Tests (`tests/unit/` strictly per `docs/testing-layout.md`)**:
  - Unit tests for all 88 field offsets (within `0x6F8`, no overlapping byte spans, aligned types), alias resolution, inverted-field Ultra preset assertions, BOM/comment-preserving INI round-trip, synthetic `0x6F8` block `applying()` mutation + stock-value capture, and `heap_budget` `u32`-safe ceiling enforcement.

### Phase Breakdown

| Phase | Scope | Risk | Deliverable |
|---|---|---|---|
| **Phase 1 (Core + INI + Budget Fix)** | `victory-game` 88-setting catalog & `KnownBuild` RVAs, `victory-hle` `gfx-settings.ini` loader (Larp-compatible + aliases), `frame_settings_mgr_apply` boot detour, `heap_budget` `u32` fix & auto-expansion for Ultra, `VICTORY_GFX_PRESET` / `VICTORY_GFX_SETTINGS` | Low | Users can drop Larp `settings.ini` or select Ultra/High preset and benchmark immediately with zero OOM crashes |
| **Phase 2 (Launcher GUI Integration)** | Bilingual Win32 Launcher preset selector, "Open/Import `settings.ini`", and structured "Game Quality" tab synced with `gfx-settings.ini` | Low | Full GUI accessibility without editing text files manually |
| **Phase 3 (Live Hot-Reload)** | `frame_settings_mgr_needs_update` (`0x04F_6C90`) detour + `gfx-settings.ini` mtime watcher / hotkey (`F8` reload), gated `When::Reset` support after live Streamline + `wcdemand` stress verification | Medium | Instant in-game A/B benchmarking without restarting the title |

---

## 6. Verification Plan (Once Implemented)

1. **Static & CI gates**:
   - `cargo xtask policy`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
   - `cargo test --workspace --locked`
2. **Live Hardware A/B Validation (RTX 4090 D / 5090)**:
   - Run 1 (**Stock defaults**, all keys `default`): verify `frame_settings_mgr_apply` logs title's stock values for all 88 fields, 0 visual/FPS regression.
   - Run 2 (**Ultra preset**, 1440p & 4K DLSS Quality/DLAA, HWRT on): verify no WC heap OOM (`+0x2219650`), no alias pool break (`+0x2473e88`), bounded HWRT AS/VRAM, clean 45s capture + unique-frame flicker scan.
   - Run 3 (**Larp `settings.log` direct import**): verify legacy keys map cleanly, Larp-only keys warn gracefully, and no crash occurs.

---

## 7. Implementation Milestone Log (2026-12-08)

All three planned phases have been implemented inside `feat/hidden-gfx-settings` with **zero `Cargo.toml` / `Cargo.lock` changes** (preserving `VICTORY_TRANSLATOR` and existing shader caches):

- **Phase 1a — `victory-game` hidden settings catalog & hooks**:
  - Added `SettingsManagerHooks` (`apply = 0x1D7_0C40`, `update = 0xCA_B420`, `needs_update = 0x4F_6C90`, `current_at = 0x848`, `pending_flag_at = 0x2488`, `restart_flag_at = 0x248B`, `set_slot = 0x40`) to `KnownBuild` in `crates/victory-game/src/lib.rs`.
  - Added `crates/victory-game/src/settings.rs`: all 88 hidden engine settings inside the `0x6F8`-byte settings block, 21 legacy Larp key aliases, 21 politely ignored launcher-managed Larp keys, and curated `Default` / `Performance` / `High` / `Ultra` presets (with inverted fields `decoration_texture_shift`, `lens_flares_screen_res_div_exponent`, and `small_cull_threshold` correctly set to `0` on `High`/`Ultra`, and `map_msaa`/`vrs_enabled`/`taa`/`async_compute_enabled`/`transfer_queues_enabled` left at `default`).
  - Added `crates/victory-game/src/settings/ini.rs`: UTF-8 BOM-safe, comment-preserving INI parser/writer with atomic saves enforced by `victory_core::ensure_outside_repo`, Larp import (`IniFile::import_from`), and preset writers.
  - Added `crates/victory-game/src/settings/runtime.rs`: boot-time `applying()`, live `asking()` / `reload_from_disk()`, diagnostics counters, and `LoadReport::needs_expanded_budget()`.
- **Phase 1b — `heap_budget` `u32` truncation fix & `run.rs` detours**:
  - Updated `apps/victory/src/heap_budget.rs`: added `SAFE_MAX_RT_HEAP_BYTES` (`3,840 MiB` = `0xF000_0000`, avoiding `xmem_extheap_ctor`'s 32-bit `< 4 GiB` wraparound), `AUTO_SCENE_POOL_UNITS` (`0x8000` = `2,048 MiB`), clamping in `rt_heap_asked()`, and Series S + Series X budget patching (`prepare_rt_heap_for` / `prepare_scene_pool_for`).
  - Updated `apps/victory/src/run.rs`: resolved `title.id` and `storage` prior to image budget patching, loaded `<data>/<TitleId>/settings.ini` + `VICTORY_GFX_PRESET`, auto-expanded RT heap and scene pool whenever hidden high/ultra overrides are active (`VICTORY_GFX_AUTO_BUDGET=0` opt-out), and installed verified detours for `frame_settings_mgr_apply`, `frame_settings_mgr_needs_update`, and diagnostics `frame_settings_mgr_update`.
- **Phase 2 — `LauncherConfig` & bilingual Win32 GUI Tab 5 (Full All-88 Browser & Inspector)**:
  - Extended `crates/victory-core/src/launcher_config.rs` with `gfx_preset` and `gfx_live_reset`, updated 4K DLAA & High/Ultra auto-budgets to `3840 MiB` / `2048 MiB`.
  - Extended `crates/victory-game/src/settings.rs` with `Category::ALL`, `legacy_alias_for`, and `preset_value_for` to back GUI category grouping, Larp alias search, and inverted-safe batch category presets.
  - Added pure presentation/filtering module `apps/victory/src/launcher_gfx.rs` with complete bilingual (Chinese + English) labels & descriptions for **all 88 hidden settings**, live multi-field search (canonical key, legacy Larp alias, zh/en label & description), category/customized-only filters, and inverted-safe batch preset helpers.
  - Built Tab 5 (`5. 引擎隐藏画质 (INI)` / `5. Engine Hidden Graphics`) in `apps/victory/src/launcher.rs` with:
    - Top bar: Global Preset selector, Write to INI / Open INI / Import Larp / Reset All buttons, `Allow F6 Live Reset` toggle, and live status/auto-budget bar.
    - Filter bar: 11-entry Category & `Customized Only` dropdown with live counts, instant search input with localized cue banner, Clear Filter button, and visible counter (`Showing N / 88`).
    - Split-pane master-detail browser: left scrollable `LISTBOX` listing all 88 settings (`●`/`○` modified markers, double-click row to cycle value, scroll-preserving in-place row edits); right Inspector showing bilingual title, canonical key + Larp alias + block offset/type, category + `Now`/`Reset` timing + inverted warning badge, full description, Value ComboBox + `< Prev` / `Next >` / `Default` buttons, and 4 batch buttons (`Perf` / `High` / `Ultra` / `Reset`) targeting only the currently filtered items.
- **Phase 3 — In-game `F6` live hot-reload seam**:
  - Added `on_gfx_reload` / `trigger_gfx_reload` in `crates/victory-gpu/src/host.rs` + `lib.rs` and `crates/victory-hle/src/lib.rs`, bound to `VK_F6` (`0x75`, unused across the workspace) in both `host.rs` and `crates/victory-hle/src/modules/lifecycle.rs`.
  - `When::Now` (71 fields) hot-reload immediately on `F6`; `When::Reset` (17 fields) defer to restart unless `VICTORY_GFX_LIVE_RESET=1` is opted in.
- **Unit tests (`tests/unit/` strictly separated from `src/`)**:
  - `crates/victory-game/tests/unit/settings.rs`
  - `crates/victory-core/tests/unit/launcher_config.rs`
  - `apps/victory/tests/unit/heap_budget.rs`
  - `apps/victory/tests/unit/launcher.rs` (7 unit tests validating all 88 zh/en entries, 9 category filters summing to 88, canonical/Larp-alias/zh/en search, modified-only tracking, inverted-safe batch category presets, and Inspector formatting)

### Verification Results (Offline / No Live Title Run)

- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**
- Unit & integration tests (all touched crates + non-GPU workspace suites):
  - `victory`: **60/60** (+ `cache_paths` 1/1, `census` 2/2; includes 7 `launcher::tests::*` tests covering all 88 zh/en entries, 9 category filters, Larp-alias/zh/en search, and inverted-safe batch presets)
  - `victory-core`: **31/31**
  - `victory-game`: **50/50** (including 6 `settings::tests::*` tests covering 88-field block layout/alignment, 21 legacy aliases + `Category::ALL` / `legacy_alias_for` / `preset_value_for`, presets & inverted fields, BOM/comment INI round-trip, boot `applying()`, and live `asking()` vtable dispatch)
  - `victory-gpu`: **929/929** (58 ignored)
  - `victory-hle`: **417/417** (5 ignored; + `no_dll_planting` 2/2)
  - `victory-loader`: **76/76** (+ `load_probe` 2/2, `title_dlls` 2/2)
  - `victory-formats`: **87/87**, `victory-pe`: **36/36**, `victory-pipeline`: **13/13**
  - *(Cancelled `victory-shader` on-GPU tests to avoid GPU contention while main-branch perf tuning runs; `victory-shader` was not modified.)*
- `cargo xtask policy`: **0 violations** on all new/modified files (including `test_layout` purity); only the pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs` violation on `main-4090` remains.
- `Cargo.toml` & `Cargo.lock`: **untouched** (zero shader cache invalidation).

---

## 8. Live Hardware Verification Matrix & Defect Fixes (2026-12-09, RTX 4090 D)

After merging `feat/hidden-gfx-settings` into `main-4090` (`399b7bcf`, migrating the `F6` reload hook into `crates/victory-gpu/src/host/buffers.rs`), an automated **32-run live verification matrix** (`2560x1440 DLAA 100%`, `HWRT ON`, `FG OFF`, Async NV12 HEVC 1440p60 recording ON, full-clip unique-frame motion-compensated 1f/2f flicker scan + parent & visual-QA subagent dual review) tested **all 88 hidden settings with guaranteed non-stock mutations**, all 4 built-in presets, Larp legacy alias import, and `F6` live hot-reload (`Now` and `VICTORY_GFX_LIVE_RESET=1`).

### 8.1 Series X Stock Defaults Census (`VICTORY_GFX_DUMP_STOCK=1`)
All `88/88` stock fields dumped cleanly on first `frame_settings_mgr_apply` (0 crashes, `1,841` unique frames, `0` flicker, `35.40 FPS`, `gpu_busy = 21.89 ms`, `VRAM = 15.1 GiB`):
- **Notable stock surprises uncovered only on live hardware**:
  - `volumetrics_quality` (`+0x4D8`) and `water_quality` (`+0x4DC`) both default to **`4`** (`custom`, delegating to individual volumetric/water sub-knobs) rather than `0..3` (`low..ultra`).
  - `people_texture_limit`, `people_props_texture_limit`, and `vehicle_texture_limit` are already **`ultra`** (`3`) at stock (whereas `weapon_texture_limit` is `medium`).
  - `decoration_texture_shift` (`+0x504`, inverted) is already **`0`** (full resolution) at stock, while `lens_flares_screen_res_div_exponent` (`+0x568`) is `2` and `small_cull_threshold` (`+0x55C`) is `1`.
  - Major headroom unlocked above Series X stock: `reflection_quality` (`low`), `rt_directional_shadows` (`low`), `rt_local_shadows` (`low`), `directional_screen_space_shadow_quality` (`0`), `world_height_shadow_quality` (`0`), `global_illumination_quality` (`medium`), `lighting_quality` (`medium`), `tree_quality` (`medium`), `pom_quality` (`medium`), `shadow_grass_shadows` (`medium`), `shadow_alpha_shadow_quality` (`medium`), `shadow_long_shadows` (`off`), `tree_tessellation_enabled` (`off`), `water_tessellation_quality` (`low`), `water_reflection_res` (`512x256`), `ssro_sample_count` (`2`).
  - Experimental defaults on Series X: `async_compute_enabled = on`, `transfer_queues_enabled = on`, `taa = 2`, `map_msaa = off`, `vrs_enabled = off`.

### 8.2 Category-Isolated Impact Matrix (All 88 Settings Covered)
Every category was pushed to non-stock overrides independently against Series X stock (`35.40 FPS / gpu_busy 21.89 ms / VRAM 15.1 GiB`):

| Test Case | Mutated Keys | FPS Avg | `gpu_busy` | Peak VRAM | Unique Frames | Confirmed Flicker / Artifacts |
|---|---:|---:|---:|---:|---:|---|
| `gfx-stock-dump` (Stock) | 0 (`88` dumped) | 35.40 | 21.89 ms | 15.1 GiB | 1,841 | **0** (clean baseline) |
| `cat-shadows` (all Ultra) | 10 (`8` vs stock) | 34.14 | 21.94 ms | 16.7 GiB | 1,752 | **0** (`+1.6 GiB` VRAM, softer penumbras) |
| `cat-lighting-gi` (all Ultra) | 8 (`8` vs stock) | 32.16 | 25.90 ms | 15.7 GiB | 1,572 | **Flat turquoise harbour water** (isolated to `global_illumination_quality=ultra`) |
| `cat-raytracing` (all Ultra) | 5 (`4` vs stock) | 29.60 | 24.91 ms | 16.0 GiB | 1,586 | **0** (`+3.02 ms` GPU, heaviest single RT group) |
| `cat-volumetrics` (all Ultra + unclamped) | 3 (`3` vs stock) | 32.79 | 21.92 ms | 15.3 GiB | 1,708 | **0** alone (severe artifact when combined with Ultra preset — see §8.3) |
| `cat-water` (all Ultra + `2048x1024`) | 8 (`7` vs stock) | 33.58 | 21.56 ms | 15.4 GiB | 1,735 | **0** (harbour water renders cleanly) |
| `cat-textures-lod` (all 4x + `mip=-1`) | 23 (`19` vs stock) | 34.75 | 20.92 ms | 15.5 GiB | 1,793 | 1 minor 1-frame door-trim mip swap (`sc=10.7`), 0 dropouts |
| `cat-world-detail` (all Ultra + `small_cull=0`) | 16 (`15` vs stock) | 34.68 | 21.15 ms | 16.2 GiB | 1,781 | **0** (single `t=11.8s` cut-edge residual; 0 geometry glitches) |
| `cat-postfx-display` (10 non-TAA keys) | 10 (`10` vs stock) | 33.06 | 20.90 ms | 15.5 GiB | 1,720 | **0** (DLAA cleanly overrides `scaling_mode=3/4`) |
| `cat-stock-max-toggles` (9 stock-maxed flipped) | 9 (`9` vs stock) | 33.85 | 20.96 ms | 15.3 GiB | 1,745 | **0** |
| `spec-nv-shadow-fix` (NVIDIA combo) | 3 (`1` vs stock) | 35.03 | 20.77 ms | 14.7 GiB | 1,794 | **0** (`-1.12 ms` GPU, `-0.4 GiB` VRAM) |
| `spec-larp-aliases` (BOM + 9 legacy keys + 3 launcher keys) | 10 (`10` vs stock) | 34.05 | 20.81 ms | 15.0 GiB | 1,755 | **0** (all legacy aliases resolved; 3 launcher keys politely ignored) |
| `exp-taa-0` (`taa=0` under DLAA) | 1 | 35.55 | 20.72 ms | 15.1 GiB | 1,803 | **0** |
| `exp-map-msaa` (`map_msaa=on`) | 1 | 35.01 | 21.36 ms | 15.2 GiB | 1,785 | **0** in regular roam (keep experimental for pause/radar map) |
| `exp-async-off` (`async_compute_enabled=off`) | 1 | 34.64 | 20.72 ms | 15.2 GiB | 1,775 | **0** |
| `exp-transfer-off` (`transfer_queues_enabled=off`) | 1 | 34.54 | 21.16 ms | 15.2 GiB | 1,790 | **0** |
| `exp-vrs-on` (`vrs_enabled=on`) | 1 | 34.90 | 20.73 ms | 15.0 GiB | 1,762 | **FAIL — 3-frame mass tree/foliage culling dropout (`sc=38.5`)** |

### 8.3 Root-Cause Isolation of 3 Live Rendering Defects & 5 Code Fixes
Automated bisection across `bisect-ultra-A/B`, `iso-refl-only`, `iso-gi-only`, `iso-lgi-other6`, `iso-ultra-lod2x`, `bisect-u4-unclamped`, and `bisect-u4-lod4x` pinpointed three real hardware rendering defects:
1. **`volumetrics_raymarch_resolution_unclamped = on` under Ultra presets (Severe)**:
   - *Symptom*: Original `PRESET_ULTRA` suffered massive stretched brown/black geometry explosions, blackened character torso/face, `+7.4–10.3 ms` extra GPU time, and `169–175` violent flickers (`canopy_max = 208.1`, reproduced twice).
   - *Single-parameter proof*: `bisect-u4-unclamped` (only `volumetrics_raymarch_resolution_unclamped = on` added onto clean Ultra) immediately reproduced `1f=72, 2f=103, canopy_max=208.08`, whereas `bisect-u4-lod4x` (keeping full 4x LOD + `small_cull_threshold=0` + `texture_upgrades_a_frame=40` with `volumetrics_raymarch_resolution_unclamped = off`) achieved **`1f=0, 2f=0, canopy_max=0.0`** (`28.06 FPS`).
   - *Fix*: Set `volumetrics_raymarch_resolution_unclamped` to `"off"` in `PRESET_ULTRA` and added bilingual warnings in `settings.rs` & `launcher_gfx.rs`.
2. **`global_illumination_quality = ultra` (High)**:
   - *Symptom*: Single-parameter run `iso-gi-only` proved `global_illumination_quality = ultra` alone flattens harbour water reflections into solid turquoise and triggers 2-frame storefront interior GI blackouts (`sc=24.1`), whereas `reflection_quality = ultra` and `global_illumination_quality = high` render cleanly.
   - *Fix*: Set `global_illumination_quality` to `"high"` in `PRESET_ULTRA` and added bilingual warnings.
3. **`vrs_enabled = on` (Medium)**:
   - *Symptom*: Contrary to the earlier static assumption that host stub `shading_rate` made `vrs_enabled` a no-op, enabling it in-title caused a confirmed 3-frame mass tree/foliage culling dropout (`sc=38.5`).
   - *Fix*: Updated bilingual descriptions in `settings.rs` & `launcher_gfx.rs` warning users to keep `vrs_enabled` off.
4. **Stock-value fidelity fixes (`volumetrics_quality`, `water_quality`, `PRESET_HIGH` texture limits)**:
   - Added `QUALITY_OR_CUSTOM` (`custom = 4`) for `volumetrics_quality` and `water_quality`, leaving both at stock `default` (`4`) in `PRESET_HIGH` and `PRESET_ULTRA`.
   - Updated `PRESET_HIGH` `people_texture_limit`, `people_props_texture_limit`, and `vehicle_texture_limit` from `"high"` to `"ultra"` so `High` never downgrades Series X stock `ultra` caps.
   - Added regression assertions in `crates/victory-game/tests/unit/settings.rs`.

### 8.4 `F6` Live Hot-Reload & Post-Fix Preset Sign-Off
- **`F6` `Now` live reload (`gfx-f6-now`)**: Stationary roadside 4-stage automated test verified live `PostMessageW(VK_F6)` commits with zero crashes and `0` flicker (`1,347` unique frames): Stage 0 stock (`38.7 FPS`, luma `109.8`) → Stage 1 bright/low-LOD (`44.8 FPS`, luma `125.5`) → Stage 2 dark/ultra-LOD + deferred `Reset` key (`25.7 FPS`, luma `90.2`, `directional_shadow_quality` cleanly deferred) → Stage 3 stock restore (`39.3 FPS`, luma `110.5`).
- **`F6` `VICTORY_GFX_LIVE_RESET=1` (`gfx-f6-reset`)**: Three consecutive full mid-run renderer resets (Stock → Ultra → Low → Stock) completed without crash/TDR/OOM (`0` flicker across `800` unique frames; brief ~2–3 s rebuild stall per reset as expected).
- **Final Built-In Presets Comparison (Rebuilt Release Binary, Auto `3840 MiB` RT Heap + `2048 MiB` Scene Pool)**:

| Built-In Preset | Overrides vs Stock | FPS Avg | `gpu_busy` | Peak VRAM | Unique Frames | Full-Clip Flicker & Dual QA |
|---|---:|---:|---:|---:|---:|---|
| `default` (Stock) | 0 | **35.40** | 21.89 ms | 15.1 GiB | 1,841 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `performance` | 39 | **37.33** | 20.68 ms | 13.2 GiB | 1,873 | **`0` real flicker (`-2.0 GiB` VRAM) — PASS** |
| `high` (fixed) | 47 | **26.89–31.46** | 26.14–27.38 ms | 16.2–16.7 GiB | 1,409 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `ultra` (fixed, Run 1) | 62 | **24.72** | 28.08 ms | 18.0 GiB | 1,344 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `ultra` (fixed, Run 2) | 62 | **27.43** | 27.29 ms | 17.5 GiB | 1,464 | **`1f=0, 2f=0, canopy=0.0` — PASS** |

Fixed `PRESET_ULTRA` achieved **`2,808` combined unique frames with `0` 1f/2f peaks (`canopy_max = 0.0`)** across two consecutive full-speed runs — down from `169` severe flicker/explosion peaks (`canopy_max = 208.1`) and `-13.65 ms` GPU time (`40.94 -> 27.29 ms`) before the fixes.
