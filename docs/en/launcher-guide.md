# Launcher: from first setup to a reproducible run

[简体中文](../launcher-guide.md) · [Docs](README.md)

This guide covers Night Drive, the native Windows launcher. Identify the same `victory.exe` and profile first. Old tabbed illustrations are historical only. See the [engineering journal](journal/engineering/2026-12-14-night-drive-native.md) for implementation and test coverage.

## First start

Double-click the [public release](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7) executable or run the first command from its folder. Select the game executable and then press Play. Change the executable, data, cache and home directories under Settings. Keep all outside the repository, with saves outside the cache. Switch language at the bottom left. Choose system, dark or light appearance. Scroll smaller windows with the wheel or Page Up / Page Down.

```powershell
.\victory.exe gui
.\victory.exe gui --config <profile.toml>
.\victory.exe launch --config <profile.toml>
```

By default `VICTORY_HOME` contains `victory-launcher.toml`. If unset, the root is `%LOCALAPPDATA%\victory`. Choices save automatically. Custom dimensions commit on focus loss. Malformed profiles are not silently replaced. Use different `--config` files for multiple setups.

## 1 · Home

Select the heading for Native 1440p, 4K Quality, 1440p Smooth or 1440p Quality. Quick controls include output, upscaling, frame generation, ray tracing and trainer. Start diagnosis with frame generation off. A shortcut leads to components and cache status.

## 2 · Graphics

- **Display**: console profile, output size, fullscreen, base cap, recording and HUD. Series S outputs 1920 × 1080. Internal resolution is an estimate. Check runtime sizes.
- **Scaling & RT**: select a DLSS mode and model or disable scaling. Choose hardware, software or no RT. See [upscaling and frame generation](dlss.md) and [ray tracing](fork-ray-tracing.md).
- **FG & MFG**: Off, 2×, 3×, 4×, 5×, 6×. This project's FSR 3 and experimental FSR 4 backends allow only 2× or Off. Auto selects a backend, not a dynamic multiplier. The native RTX 4090 reference limit is 2×. Higher requests do not establish actual presentation. The footer shows a recent DLSS presentation sample when available.
- **Advanced**: 9 categories, 88 fields. Search bilingual names, keys, descriptions or old aliases. Select names to expand and values to edit. Show all groups, only edits, or filter by timing. Batch affects all filtered pages without touching unspecified fields. Undo restores the previous edit. Default fields inherit presets.
- **Config**: global quality presets, INI editing and import, run modes, per-key overrides and a read-only environment preview. Review imported and ignored counts. Reload after external edits rather than overwriting newer data. `F6` (`F2` with the original trainer enabled) requests reload of 71 `Now` fields; 17 `Reset` fields normally require restart. Experimental rebuilds may stall. See [graphics settings](hidden-gfx-settings-research.md).

<a id="trainer-release"></a>

## 3 · Built-in trainer

**Players need only `victory.exe` from the single-file release.** Select Trainer → Enable at launch, start a supported build and press `F5` or `LB + ↑` for the original v13 menu. Offline single-player only. Off by default; use the Play dropdown to skip once. The runtime and menu are built in. No script folder is needed. The public executable omits title version data and reuses two validated local profiles. It automatically retrieves missing or invalid profiles from [VISE v0.4.0](https://github.com/letilav0/VISE/releases/tag/v0.4.0) only on actual use. Once prepared, it works offline. The title and optional graphics SDKs are separate.

| Original tab | Items | Examples |
|---|---:|---|
| Player | 11 | Restore health, unlimited stamina, movement |
| Vehicle | 10 | Repair and wash, flip, vehicle selection |
| World | 10 | Weather, time, environment and traffic |
| Teleport | 10 | Waypoint, undo, landmarks, 12 local bookmarks |
| Camera | 6 | Freecam, field of view, telemetry, snapshot |
| Settings | 3 | Language, units, restore defaults |

- **Entry and status**: the launcher shows the original labels. Preview never sends gameplay commands. On is a launch preference, Runtime started only confirms VISE startup, and Menu ready comes from this session's menu log. If the build is unsupported or startup fails, skip this launch rather than adding plugins.
- **Controls**: `Q / E` or `LB / RB` changes tabs. Use arrows or the D-pad to select and adjust, `Enter / A` to confirm, `Esc / B` to return and `F / Y` to restore defaults. `F6` toggles freecam and `F8` takes a snapshot. In sessions with the original trainer, graphics reload and vehicle camera recentring move to `F2` and `F11`; otherwise they remain on `F6` and `F8`.
- **Host**: retain 7 independent input, vibration, recentring, gamma and motion blur controls. Use `Insert` or `Home` to open that panel without competing with the original menu. Host session overrides do not change the preset. Original menu preferences and bookmarks still persist.
- **Migration and cache**: first opening a profile with `[script_runtime]` preserves a sibling `*.toml.pre-night-N.bak`. Previously enabled users confirm again. Neither GUI nor `launch --config` executes code from the old path. First actual use can carry over the previous menu's own preferences and bookmarks (including enabled options) from the same local data folder, never overwriting new data. The embedded runtime automatically expands to `VICTORY_HOME/trainer/v13` or the default user folder. A failed integrity check isolates the old cache and rebuilds it. No legacy installation, personal settings or logs ship in the release.
- **Check and prepare offline use**: `victory.exe trainer-check` checks 21 embedded files (including 13 Luau modules) and runtime exports without network access. If version data is pending, run `victory.exe trainer-check --prepare` while connected. After checking both profiles by content and length, expect 23 files, 6 tabs and 50 entries. Neither command executes plugins, launches a game or imports old preferences. Skip the trainer temporarily if offline. `victory.exe trainer-check --licenses` shows bundled notices. Self-checks do not establish in-game effects.
- **Maintainer release**: with the off-repo `trainer-v13` input, run `pwsh -NoProfile -File scripts/build-portable.ps1 -PublicRelease` for `dist-public/victory.exe`. The default release root is the sibling `victory-data/portable`, overridable with `VICTORY_PACKAGE_HOME`. Plain Cargo builds omit the menu; do not upload a local package built without the public switch. To reconstruct the inputs, use tagged source together with `licenses`, `plugins`, `scripts` (excluding `.data`), `vise.ini` and `vise_core.dll` from a verified cache. Do not copy profiles, logs or personal settings. Public builds read only the pinned manifest. See the [release record](journal/engineering/2026-12-14-night-drive-native.md#night-drive-007).
- **Restoring public inputs**: extract the [v13 trainer source](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory-trainer-v13-source.zip) into the off-repo release root. Add only `vise_core.dll` and `plugins/vise-luau.asi` from the [VISE 0.4.0 Windows Runner](https://github.com/letilav0/VISE/releases/tag/v0.4.0) under `trainer-v13` at their original relative paths. The build checks BLAKE3 over the complete manifest and stops on any mismatch.

## 4 · Input & HUD

Choose Auto, keyboard and mouse, gamepad or DualSense. Check capture and IME preferences. `F3` toggles the HUD. Preview uses the same renderer with illustrative rather than measured data. Select the anchor, logical or physical cores and telemetry modules. Inspect input with `victory.exe pads --seconds 15`.

## 5 · Components & cache

The NVIDIA check covers 8 DLLs, including the FG plugin and model. MFG Unlocker is a separate third-party add-on, not native MFG or the trainer. Confirm the source before downloading. The pinned version and SHA-256 are checked and the add-on is off after installation. Verified files, opt-in, successful loading in this process and actual presentation are distinct. FSR skips the add-on. Components cannot be replaced while playing. CLI commands: `get-dlss`, `get-mfg`, `get-fsr` and `get-d3d12`.

Clearing cache requires confirmation and targets generated shaders and pipelines only. Preloading used or all pipelines reuses graphics settings without enabling the trainer or third-party FG add-on.

## 6 · Settings

Manage executable and data locations, appearance, intro skipping, existing content preferences and advanced configuration. Resetting launcher preferences preserves paths and the separate INI. Use overrides only for deliberate comparisons. See [environment switches](env-switches.md).

## Starting profiles

These are starting points, not FPS guarantees or universal multiplier support. Confirm the runtime, output and logs before increasing load.

| Scenario | Baseline | Next comparison |
|---|---|---|
| 4090 / 4090 D at 4K | Quality and hardware DXR | Compare DLAA at a fixed view, then test 2× separately |
| 12–16 GB at 1440p | Quality or Balanced | Check local budget before enabling generation |
| Multi-frame generation supported | Keep base resolution fixed | Increase from 2× in steps and log the delivered multiplier |
| Low VRAM or no DLSS generation | Series S, 1080p, generation off | Compare SR or a supported FSR 3 path separately |

Consult [graphics settings](hidden-gfx-settings-research.md) for presets and live reload limits.

## Preload, scripts and Steam

Preload and launch with the same profile. `--used` restricts work to previously used pipelines; `--all` includes all known pipelines. They are mutually exclusive. An absent first-run usage list is not evidence of a warm cache.

```powershell
.\\target\\release\\victory.exe preload --config <profile.toml> --used
.\\target\\release\\victory.exe preload --config <profile.toml> --all
```

For headless launches use `launch --config`. In Steam select the same binary and supply those arguments as launch options. Quote paths containing spaces. See [troubleshooting](troubleshooting.md).

Implementation: [`apps/victory/src/main.rs`](../../apps/victory/src/main.rs) · [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs)
