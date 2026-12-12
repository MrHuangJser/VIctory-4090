# Launcher: from first setup to a reproducible run

[简体中文](../launcher-guide.md) · [Docs](README.md)

First identify the exact `victory.exe`. Binaries with the same name may be different builds. Record the version, timestamp and profile rather than trusting the window title. The four figures show only the open-source launcher with synthetic paths.

## First start

On Windows start the program directly or use the first command from the checkout. Choose a language, then the executable, data and cache folders. Save a baseline and add upscaling, ray tracing and frame generation individually.

```powershell
.\\target\\release\\victory.exe gui
.\\target\\release\\victory.exe gui --config <profile.toml>
.\\target\\release\\victory.exe launch --config <profile.toml>
```

Replace the placeholder with an actual off-tree profile. The default is `victory-launcher.toml` under `VICTORY_HOME`. Profiles may share the binary; label the baseline before comparing.

## 1 · Paths, console and input

![Paths and devices](../../examples/launcher-tab1-en.png)

Point the title, saves, cache and working directory to separate off-tree locations. With limited VRAM start with Series S and then compare Series X. Check focus after changing window mode. Mouse capture and controller mapping are separate. Inspect input with `victory.exe pads --seconds 15`.

Check the destination before clearing shader caches. `clear-shaders` targets generated shaders and pipelines; do not delete saves. Fetch missing components using the buttons or the corresponding `get-d3d12`, `get-dlss` and `get-fsr` commands.

## 2 · Resolution, upscaling and ray tracing

![Graphics settings](../../examples/launcher-tab2-en.png)

Output resolution sets display size; internal resolution drives much of the workload. For example, 4K Quality may reconstruct from 2560×1440. Verify live dimensions in the log. DLAA and native rendering are different paths.

Read base FPS before the displayed multiplier. Choose DLSS or FSR 3 frame generation according to support; do not force both. Hardware DXR and software BVH are alternative paths. See [upscaling](dlss.md) and [ray tracing](fork-ray-tracing.md).

## 3 · Performance HUD

![HUD preview](../../examples/launcher-tab3-en.png)

Choose position, scale, core layout and modules. Check overlap in the preview and toggle the HUD with F3. For diagnosis show frame time, features, resolution and memory. Separate VRAM budget, shared memory and system commit.

## 4 · Advanced overrides

![Advanced settings](../../examples/launcher-tab4-en.png)

Prefer built-in profiles. Add one `VICTORY_*` override for a stated hypothesis and compare the preview with the log header. Most switches are cached at first read and require a restart. See [environment switches](env-switches.md).

## Starting profiles

These are starting points, not FPS guarantees or universal multiplier support. Confirm the runtime, output and logs before increasing load.

| Scenario | Baseline | Next comparison |
|---|---|---|
| 4090 / 4090 D at 4K | Quality and hardware DXR | Compare DLAA at a fixed view, then test 2× separately |
| 12–16 GB at 1440p | Quality or Balanced | Check local budget before enabling generation |
| Multi-frame generation supported | Keep base resolution fixed | Increase from 2× in steps and log the delivered multiplier |
| Low VRAM or no DLSS generation | Series S, 1080p, generation off | Compare SR or a supported FSR 3 path separately |

The graphics quality controls go beyond the four illustrated panels. Consult [graphics settings](hidden-gfx-settings-research.md) for presets and F6 reload limits.

## Preload, scripts and Steam

Preload and launch with the same profile. `--used` restricts work to previously used pipelines; `--all` includes all known pipelines. They are mutually exclusive. An absent first-run usage list is not evidence of a warm cache.

```powershell
.\\target\\release\\victory.exe preload --config <profile.toml> --used
.\\target\\release\\victory.exe preload --config <profile.toml> --all
```

For headless launches use `launch --config`. In Steam select the same binary and supply those arguments as launch options. Quote paths containing spaces. See [troubleshooting](troubleshooting.md).

Implementation: [`apps/victory/src/main.rs`](../../apps/victory/src/main.rs) · [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs)
