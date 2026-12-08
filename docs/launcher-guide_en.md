# VIctory Native GUI Launcher Guide

> **Language / 语言**: [简体中文](launcher-guide.md) | **English**  
> Back to project home: [README_EN.md](../README_EN.md)

> **Compliance Notice**: All annotated screenshots in this guide are captured directly from the open-source `VIctory Launcher` binary using synthetic placeholder paths (`D:\XboxTitles\MyTitle\...`, `D:\VictoryData\...`). They contain zero game files, gameplay frames, or personal paths.

---

## Quick Start (5 Steps for First-Time Setup)

1. **Open the Launcher**: Double-click `target\release\victory.exe` (or run `.\target\release\victory.exe gui`). To manage multiple isolated profiles (e.g., daily play vs. benchmarking), pass `victory.exe gui --config <profile.toml>`.
2. **Switch UI Language (Optional)**: Click **`EN / 中文`** (or **`中文 / EN`**) in the top-right corner for an instant, zero-restart switch between **English** and **简体中文**. Your choice is persisted automatically in `victory-launcher.toml` (`language = "en"` / `"zh"`).
3. **Set Paths & Fetch SDKs**: In **Tab 1**, choose your local title executable and off-repo cache/save directories. If the status bar reports `DLSS: Missing` or `D3D12: System` (Windows 10), click the corresponding fetch buttons to download official vendor DLLs.
4. **Pick Resolution, Upscaling, Frame Gen & RT**: In **Tab 2**, select your output resolution, DLSS mode (e.g., `4K + DLAA` or `4K + Quality`), Frame Generation multiplier, and `DXR 1.1` Hardware RT while checking the live internal render resolution readout.
5. **Preload & Launch**: After a new build or GPU driver update, click **`Preload Shaders`** in the footer to compile shaders and warm driver PSOs offline, then click **`▶ Launch Game`** (saves the TOML config, hands foreground focus to the title, and minimises the launcher).

---

## 1. Tab 1 — Paths, Console Profile & Input Controls

![Tab 1 Annotated: Paths, Console Profile & Input Controls](../examples/launcher-tab1-en.png)

| # | Section | Details & Usage Notes |
| :---: | --- | --- |
| **1** | **Hardware Status & Live Summary** | Auto-detects discrete GPU model and VRAM, checks whether `DLSS`, `FSR3`, and `D3D12 Agility` DLLs are ready, and shows shader cache size. Line 2 live-summarises the active `Console · Resolution · DLSS · FG · RT · HUD` profile. |
| **2** | **Instant Language Toggle (`EN / 中文`)** | Switches the window title, all 4 tabs, dropdowns, HUD preview captions, ENV list tags, and modal dialogs live with zero restart, saving `language` immediately to TOML. Clicking **Reset** preserves your language and paths. |
| **3** | **Path Settings (Isolated Outside Repo)** | Configure **Title Executable**, **Cache Directory**, **Save / Data Dir**, and **`VICTORY_HOME`**.<br>• **Safe isolation**: Save/data storage is strictly separate from shader caches—clicking **`Clear Cache`** removes only regeneratable shader/PSO caches and **never deletes saves or configs**.<br>• All paths must live outside the source repository (enforced by `victory_core::ensure_outside_repo`). |
| **4** | **Console & Display** | • **Console**: Choose **`Xbox Series X`** (recommended, 1440p–4K) or `Xbox Series S` (lightweight 720p–1080p).<br>• **GPU Adapter**: Defaults to `Auto (Primary / Max-VRAM GPU)` or lets you pin a specific GPU on multi-GPU systems.<br>• **Borderless Fullscreen**: Starts borderless fullscreen (toggle anytime in-game with **`Alt + Enter`**). |
| **5** | **Input & Controls** | • **Controller**: `Auto-Detect (Gamepad / KBM)`, `Keyboard & Mouse Only`, `Gamepad Only (XInput)`, or `DualSense Native`.<br>• **Enable Mouse & Keyboard (`VICTORY_MNK=1`)**: Enables native 1:1 mouse camera & key bindings.<br>• **Force English IME**: Prevents CJK input method editors from intercepting `WASD` / `Shift` movement keys.<br>• **Auto-Capture & Hide Cursor**: Confines and hides the cursor inside the window (toggle anytime with **`F9`**). |
| **6** | **Persistent Footer Actions** | Always accessible from any tab:<br>• **`Preload Shaders`**: Runs offline shader translation + PSO warm-up using the exact `VICTORY_*` environment built by the current config so cache fingerprints match launch 1:1.<br>• **`Get D3D12`**: Fetches Microsoft D3D12 Agility SDK (required on Windows 10 for SM 6.6; optional on Windows 11).<br>• **`Open Data Dir`**: Opens `VICTORY_HOME` (`logs/`, `victory-launcher.toml`) in Explorer.<br>• **`Reset`**: Restores graphics, HUD, and advanced settings to defaults (keeps language and paths).<br>• **`Save Config`** / **`▶ Launch Game`**: Saves TOML / saves and launches the title cleanly with foreground focus granted so NVIDIA DLSS-G stays active instead of dropping to 1×. |

---

## 2. Tab 2 — Resolution, DLSS, Frame Generation & Ray Tracing

![Tab 2 Annotated: Resolution, DLSS, Frame Generation & Ray Tracing](../examples/launcher-tab2-en.png)

| # | Section | Details & Usage Notes |
| :---: | --- | --- |
| **1** | **Resolution & Frame Rate** | • **Output Res**: Built-in `2560×1440`, `3840×2160 (4K UHD)`, `1920×1080`, `1080p → 1440p In-Title Upscale`, or **`Custom Resolution...`** (unlocks width/height inputs).<br>• **FPS Cap**: `Uncapped`, `144`, `120`, `60`, or `30 FPS` (console default).<br>• **Internal render resolution**: Live readout calculated from output size, DLSS scaling ratio, and Frame Generation coupling rules. |
| **2** | **NVIDIA DLSS Super Resolution** | • **Off (Native Rendering)**: Pure 100% native resolution. If Frame Generation is enabled alongside `Off`, the launcher automatically pairs it with **DLAA (100% native)** so Streamline FG works at true native resolution without silently downscaling to 67%.<br>• **DLAA (100% Native Anti-Aliasing)**: True native 4K sharpness with DLSS Transformer AA; this fork automatically expands the RT heap and uses on-demand WC heap + native sparse physical pages for 4K DLAA stability on 32 GB RAM / 24 GB VRAM hosts.<br>• **Quality (66.7%) / Balanced (58.0%) / Performance (50.0%) / Ultra Performance (33.3%)**: Trade internal render load for higher base FPS.<br>• **DLSS Model**: **`Auto (Match K/M/L by Mode)`** recommended, or select a specific preset (`Preset K Transformer`, `J`, `M`, `L`).<br>• Click **`Get / Update NVIDIA DLSS SDK`** to download and hash-verify official Streamline DLLs. |
| **3** | **Frame Generation** | • **Multiplier**: `Off`, `2×` (RTX 40+ / AMD FSR 3), or `3×–6×` (RTX 50 Multi-Frame Generation).<br>• **Backend**: `Auto` (DLSS FG on RTX 40+, FSR 3 elsewhere) or explicitly select `NVIDIA DLSS FG`, `AMD FSR 3`, or `AMD FSR 4 (Experimental)`.<br>• **Pause FG During Movies (`VICTORY_MOVIE_GATE`)**: Recommended ON to avoid frame-interpolation artefacts during pre-rendered cutscenes and hard scene cuts.<br>• **Enable MFG Unlocker**: Optional for RTX 20/30 with third-party mods. Use **`Get / Update AMD FSR 3 SDK`** to fetch FidelityFX DLLs. |
| **4** | **Ray Tracing & Built-in Defaults** | • **Hardware RT DXR 1.1 (`HW_RT=1`)**: Recommended on RTX 40/50 GPUs for native hardware ray-traced lighting.<br>• **Software BVH RT (`BVH_BUILDER=1`)**: Software BVH fallback when hardware DXR is unavailable.<br>• **Off**: Automatically engages tuned ambient lighting (`0.8` / fog ceiling `1.5`) for maximum frame rate.<br>• **Built-in defaults**: Water depth lighting, NaN/Inf blotch scrubbing, thin command-list threads, submit splitting, ReBAR direct upload, native sparse pages, and on-demand WC heap are enabled automatically—no manual checkbox hunting needed. |

---

## 3. Tab 3 — Performance HUD & 1:1 WYSIWYG Live Preview

![Tab 3 Annotated: Performance HUD & 1:1 WYSIWYG Live Preview](../examples/launcher-tab3-en.png)

| # | Section | Details & Usage Notes |
| :---: | --- | --- |
| **1** | **Master Toggle & Layout** | • **Show HUD on Startup**: Sets initial visibility; press **`F3`** anytime in-game to toggle the HUD live (legacy F1/F2 in-game menus have been removed in favour of this native launcher).<br>• **Anchor Corner**: `Top-Left`, `Top-Right`, `Bottom-Left`, or `Bottom-Right`.<br>• **CPU Core View**: Switch between **`Logical Core Bars + %`** (ideal for inspecting dual-CCD 3D V-Cache core isolation) and **`Physical Core Grid`**. |
| **2** | **6 Telemetry Modules** | Individually toggle:<br>1. `BASE FPS` (+ frame time ms) and `FG SHOWN` FPS + multiplier badge;<br>2. Ray Tracing / DLSS / Frame Gen feature badges;<br>3. Output resolution & DLSS internal render resolution + scale %;<br>4. GPU utilisation % & GPU frame time (ms);<br>5. **VRAM (+ shared `SH`), Real RAM (`RAM REAL` + `SYS`), and Windows Commit (`COMMIT` + `FREE`)**;<br>6. CPU frame time (ms) & per-core live load bars. |
| **3** | **1:1 Pixel Live Preview** | Driven by the exact same HUD bitmap rasteriser used in-game (`Scheme A`). Changing resolution, DLSS, FG, RT on Tab 2 or toggling corners/modules here updates the preview **1:1 in real time**. |

---

## 4. Tab 4 — Engine Run Mode & Custom Environment Overrides

![Tab 4 Annotated: Engine Run Mode & Custom Environment Overrides](../examples/launcher-tab4-en.png)

| # | Section | Details & Usage Notes |
| :---: | --- | --- |
| **1** | **Engine Run Mode** | • **Optimal (Recommended)**: Enables all verified CPU/GPU speedups, dual-CCD scheduling isolation, and 32 GB RAM memory safeguards.<br>• **Safe Mode (Debug)**: Disables thin command lists, ReBAR direct uploads, and fast-float optimisations to isolate driver or regression issues. |
| **2** | **Custom Environment Overrides** | • **Highest Priority**: Add any `VICTORY_*` key/value (such as `VICTORY_LOG=debug`, `VICTORY_PERF_SUMMARY=1`, or `VICTORY_GPU_RECORD=1`) to override any setting generated by Tabs 1–3.<br>• **Per-Entry Controls**: **`Add / Update`**, **`Toggle`** (`[ON]` / `[OFF]` without deleting entries), and **`Remove`**; clicking any row populates the Key/Val inputs for quick editing. |
| **3** | **Effective Launch Environment Preview** | Read-only live readout showing the exact set of `VICTORY_*` variables and `--console` flag injected when clicking **`▶ Launch Game`** or **`Preload Shaders`**—handy for verification or bug reports. |

---

## Recommended Hardware Presets

| Hardware & Goal | Output Res | DLSS Mode | Frame Gen | RT Mode | Notes |
| --- | --- | --- | --- | --- | --- |
| **RTX 4090 / 4090 D 24 GB (Max Clarity)** | `3840 × 2160` | `DLAA (100%)` | `2× (DLSS)` | `DXR 1.1 HWRT` | Native 4K sharpness + auto RT-heap expansion; 32 GB+ RAM & SSD pagefile recommended |
| **RTX 4090 / 4090 D 24 GB (Balanced High FPS)** | `3840 × 2160` | `Quality (66.7%)` | `2× (DLSS)` | `DXR 1.1 HWRT` | 1440p internal upscaled to 4K for higher base FPS & extra VRAM headroom |
| **RTX 4070 Ti / 4080 (12–16 GB)** | `2560 × 1440` | `Quality` / `Balanced` | `2× (DLSS)` | `DXR 1.1 HWRT` | Keep `VICTORY_MOVIE_GATE` enabled |
| **RTX 50 Series (144–240 Hz Displays)** | `3840 × 2160` | `Quality` / `DLAA` | `3× / 4× (MFG)` | `DXR 1.1 HWRT` | Requires Windows Hardware-Accelerated GPU Scheduling (HAGS) enabled |
| **RTX 20/30 or Non-RTX 40+ GPUs** | `2560 × 1440` / `1080p` | `Quality` / `Performance` | `2× (AMD FSR 3)` or Off | `Off` or `SW RT` | Fetch `AMD FSR 3 SDK` from Tab 2 |

---

## Headless Launch, Multiple Profiles & Steam Integration

Saved `victory-launcher.toml` files can be launched directly without opening the GUI:

```powershell
# 1. Open GUI or launch headless using the default profile
.\target\release\victory.exe gui
.\target\release\victory.exe launch

# 2. Maintain separate profiles (e.g. 4K DLAA vs. 1440p benchmark)
.\target\release\victory.exe gui    --config 'D:\VictoryData\profile-4k-dlaa.toml'
.\target\release\victory.exe launch --config 'D:\VictoryData\profile-4k-dlaa.toml'

# 3. Preload shaders matching a specific profile's exact cache keys
.\target\release\victory.exe preload 'D:\XboxTitles\MyTitle' --config 'D:\VictoryData\profile-4k-dlaa.toml'
```

- **Steam (Gamepad / Steam Input)**: Add `victory.exe` via **Add a Non-Steam Game**, then set Launch Options to `launch` (or `launch --config "D:\VictoryData\profile-4k-dlaa.toml"`).

---

## FAQ & Troubleshooting

1. **Top status bar says `DLSS: Missing` or `FSR3: Missing`?**  
   Closed-source vendor DLLs are never bundled in this repository. Click **`Get / Update NVIDIA DLSS SDK`** or **`Get / Update AMD FSR 3 SDK`** on **Tab 2** (or run `victory.exe get-dlss` / `get-fsr`) to fetch verified official DLLs.
2. **Frame Generation is set to `2×`, but the HUD still shows `1X`?**  
   Check: (1) Windows **Hardware-Accelerated GPU Scheduling (HAGS)** is enabled (Settings → System → Display → Graphics → Change default graphics settings, then reboot); (2) the game window has foreground focus (Streamline pauses FG when unfocused); (3) if a pre-rendered cutscene is playing with `VICTORY_MOVIE_GATE` on, FG resumes automatically afterward.
3. **High RAM/VRAM usage at Native 4K / 4K DLAA?**  
   Native 4K render targets allocate more memory than 1440p; the launcher automatically enables the on-demand WC heap and native sparse physical pages to keep peak RAM bounded. On 32 GB RAM hosts, keep a Windows system-managed SSD pagefile enabled or switch to `4K + DLSS Quality (66.7%)`.
4. **How do I isolate a crash or visual regression?**  
   In **Tab 4**, switch Run Mode to **`Safe Mode`**, toggle on `VICTORY_LOG=debug` in Custom ENV, and inspect the newest log in `VICTORY_HOME\logs\`. Switch back to **`Optimal`** once diagnosed.
5. **Does `Clear Cache` delete my saves?**  
   No. The `Cache` and `Data` directories are strictly separated; `Clear Cache` removes only regeneratable shader and driver PSO caches.
