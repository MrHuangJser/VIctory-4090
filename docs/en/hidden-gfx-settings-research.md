# Graphics settings: application and evidence

[简体中文](../hidden-gfx-settings-research.md) · [Docs](README.md)

Live testing was originally deferred. The 2026-12-09 record covers 88 settings integrated at `399b7bcf`. Distinguish parsing, application and visual verification.

## Applying settings

`victory-game/src/settings.rs` defines fields, types, ranges and application timing. The launcher displays and saves them. Start from stock values and add one category at a time. Do not clamp a custom stock value to the highest named preset.

- `Now`: use F6 where supported and check both value and image.
- `Reset`: may recreate targets and pools. Defer by default; reserve `VICTORY_GFX_LIVE_RESET=1` for controlled experiments.
- For restart-only fields, save and relaunch, then confirm the startup log.

`VICTORY_GFX_SETTINGS` can select an off-tree settings file. `VICTORY_GFX_PRESET` accepts `default`, `performance`, `high` and `ultra`. Check `victory-game/src/settings/runtime.rs` for resolution rules rather than relying on prototype shortcuts.

## Three regression cases

1. Enabling `volumetrics_raymarch_resolution_unclamped` caused stretched geometry and dark characters. The Ultra preset disabled it.
2. `global_illumination_quality=ultra` caused water artefacts and brief blackouts. The tested preset used high instead.
3. `vrs_enabled` produced a three-frame foliage dropout. A stub in the host does not imply no upstream effect.

## Verification

Test one key, restore stock and then try combinations. The F6 control covered 1,347 distinct frames and the reset test 800. Rebuilds still took about 2–3 seconds. See [J094](journal/engineering/2026-12-09-launcher.md#j094). This is distinct from the [native menu proposal](native-graphics-proposal.md).

<a id="evidence"></a>

<details>
<summary>Historical evidence · old instructions and estimates are not current guidance</summary>

| Block Region | Offset Range | Contents |
|---|---|---|
| Profile | `+0x010 .. +0x450` | User/profile settings |
| System -> `graphics` | `+0x460 .. +0x4E0` | 16 core quality & display knobs (`gamma`, `directional_shadow_quality`, `global_illumination_quality`, `lighting_quality`, `local_shadow_quality`, `mirror_quality`, `particle_quality`, `reflection_quality`, `subsurface_scatter_quality`, `taa`, `tessellation`, `texture_quality`, `volumetrics_quality`, `water_quality`, `desired_fps`, `graphics_quality_preset`) |
| System -> `advancedGraphics` | `+0x4E0 .. +0x628` | 69+ advanced knobs (RT shadows, BVH quality, shadow features, grass/object/13x texture LOD scales, streaming limits, motion blur, POM, hair/fur, trees/imposters, vehicles, unclamped volumetric raymarch, water reflection/sim/waves/tessellation, async compute, transfer queues, VRS, map MSAA, timecycle, manual mip bias, scaling mode) |
| System -> `video` | `+0x628 .. +0x6F8` | Legacy UI flag (`+0x638`), legacy UI size (`+0x63C/+0x640`), output resolution (`+0x654/+0x658`), frame-rate limit (`+0x660`), sync interval (`+0x664`) |

| Phase | Scope | Risk | Deliverable |
|---|---|---|---|
| **Phase 1 (Core + INI + Budget Fix)** | `victory-game` 88-setting catalog & `KnownBuild` RVAs, `victory-hle` `gfx-settings.ini` loader (Larp-compatible + aliases), `frame_settings_mgr_apply` boot detour, `heap_budget` `u32` fix & auto-expansion for Ultra, `VICTORY_GFX_PRESET` / `VICTORY_GFX_SETTINGS` | Low | Users can drop Larp `settings.ini` or select Ultra/High preset and benchmark immediately with zero OOM crashes |
| **Phase 2 (Launcher GUI Integration)** | Bilingual Win32 Launcher preset selector, "Open/Import `settings.ini`", and structured "Game Quality" tab synced with `gfx-settings.ini` | Low | Full GUI accessibility without editing text files manually |
| **Phase 3 (Live Hot-Reload)** | `frame_settings_mgr_needs_update` (`0x04F_6C90`) detour + `gfx-settings.ini` mtime watcher / hotkey (`F8` reload), gated `When::Reset` support after live Streamline + `wcdemand` stress verification | Medium | Instant in-game A/B benchmarking without restarting the title |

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

| Built-In Preset | Overrides vs Stock | FPS Avg | `gpu_busy` | Peak VRAM | Unique Frames | Full-Clip Flicker & Dual QA |
|---|---:|---:|---:|---:|---:|---|
| `default` (Stock) | 0 | **35.40** | 21.89 ms | 15.1 GiB | 1,841 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `performance` | 39 | **37.33** | 20.68 ms | 13.2 GiB | 1,873 | **`0` real flicker (`-2.0 GiB` VRAM) — PASS** |
| `high` (fixed) | 47 | **26.89–31.46** | 26.14–27.38 ms | 16.2–16.7 GiB | 1,409 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `ultra` (fixed, Run 1) | 62 | **24.72** | 28.08 ms | 18.0 GiB | 1,344 | **`1f=0, 2f=0, canopy=0.0` — PASS** |
| `ultra` (fixed, Run 2) | 62 | **27.43** | 27.29 ms | 17.5 GiB | 1,464 | **`1f=0, 2f=0, canopy=0.0` — PASS** |

</details>

Implementation: [`crates/victory-game/src/settings.rs`](../../crates/victory-game/src/settings.rs) · [`crates/victory-game/src/settings/runtime.rs`](../../crates/victory-game/src/settings/runtime.rs)
