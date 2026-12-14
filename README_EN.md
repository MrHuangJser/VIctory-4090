# VIctory-4090

> **Language / 语言**: [简体中文](README.md) | **English**

**[Download for Windows x64 · victory.exe](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory.exe)** · [0.0.7 release notes](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7) · [Night Drive guide](docs/en/launcher-guide.md)

> **Legal & Asset Policy Notice**: This repository is an open-source Xbox Series X|S → Windows native compatibility-layer and graphics-translation research project. It **contains zero copyrighted game files, executables, decryption keys, art/audio/shader assets, dumps, or screenshots**. Users must supply their own legally obtained title files outside this repository. See [Copyright Notice & Legal Compliance](#copyright-notice--legal-compliance) and [docs/en/asset-policy.md](docs/en/asset-policy.md).

---

## Table of Contents

- [Origin & Architecture](#origin--architecture)
- [Highlights of This Fork](#highlights-of-this-fork)
- [System Requirements](#system-requirements)
- [Building & Pre-Compiling](#building--pre-compiling)
  - [0. Download the Windows executable](#0-download-the-windows-executable)
  - [1. Building `victory.exe` from Source](#1-building-victoryexe-from-source)
  - [2. Fetching Third-Party Runtime SDKs (Optional)](#2-fetching-third-party-runtime-sdks-optional)
  - [3. Offline Shader & Pipeline Pre-Compilation](#3-offline-shader--pipeline-pre-compilation)
- [How to Launch](#how-to-launch)
  - [Option 1: Native Launcher GUI (Recommended)](#option-1-native-launcher-gui-recommended)
  - [Option 2: Headless Launch from Config (`victory launch`)](#option-2-headless-launch-from-config-victory-launch)
  - [Option 3: Low-Level CLI (Debugging)](#option-3-low-level-cli-debugging)
  - [Option 4: Launching via Steam (Steam Input / Controllers)](#option-4-launching-via-steam-steam-input--controllers)
- [Launch Parameters & Environment Variables](#launch-parameters--environment-variables)
  - [`victory.exe` Core Subcommands](#victoryexe-core-subcommands)
  - [Common `VICTORY_*` Environment Switches](#common-victory_-environment-switches)
- [In-App Hotkeys & Controls](#in-app-hotkeys--controls)
- [Further Documentation](#further-documentation)
- [Upstream Credits & Acknowledgements](#upstream-credits--acknowledgements)
- [Copyright Notice & Legal Compliance](#copyright-notice--legal-compliance)
- [License](#license)

---

## Origin & Architecture

**VIctory-4090** is a Windows-focused fork of the VIctory compatibility layer tuned specifically for **NVIDIA GeForce RTX 40/50 GPUs (especially RTX 4090 / 4090 D 24 GB) on 32 GB RAM and multi-core / AMD Ryzen 3D V-Cache hosts**.

It executes a user-supplied Xbox Series X|S x86-64 executable **natively on Windows with no CPU emulation**:

```text
User-supplied x86-64 title executable (outside repo)
        │
        ▼  victory-loader (PE prep / image mapping / import binding / TLS redirect)
   Native x86-64 execution
        │
        ├──► victory-hle (console OS, memory, audio, storage & input HLE services)
        │
        └──► victory-gpu (D3D12.X → host Direct3D 12, DXR 1.1 HWRT, DLSS / FSR 3)
                   │
                   ▼  translated on pipeline creation from shader container bytes
             victory-shader (RDNA2 / GFX10 ISA → PC DXIL SM 6.6) ◄──► content-addressed cache
```

This repository builds directly upon the work of several open-source projects (see [Upstream Credits & Acknowledgements](#upstream-credits--acknowledgements)):

- **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)**: original loader, HLE services, D3D12 backend, and RDNA2→DXIL shader recompiler;
- **[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)** and **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**: high-throughput NVIDIA base, Series X 1440p path, Streamline/DLSS & Frame Generation integration, F1 overlay menu, and F3 telemetry panel;
- **[dakisback2/VIctory-Nvidia-Linux](https://github.com/dakisback2/VIctory-Nvidia-Linux)** and **[Leslie-d-a/VIctory-NVIDIA-HWRT](https://github.com/Leslie-d-a/VIctory-NVIDIA-HWRT)**: native DXR 1.1 hardware ray tracing, SIMD format decoders, and GPU/CPU optimization leads verified and adapted for native Windows D3D12.

---

## Highlights of This Fork

- **Native DXR 1.1 Hardware Ray Tracing (`VICTORY_HW_RT=1`)**: fixes DXIL `RayQuery` matrix opcodes, guards Committed getters, hardens BLAS/TLAS lifetime & deferred reclamation, adds zero-materialize `hwrt` soft geometry reads (`-85% vq_ms`), narrows HWRT barriers, and fixes shadow-buffer WAR barriers (`id=1332`) plus D3D12 Enhanced Barrier `HostList::close() -> 0x80070057` validation failures.
- **Bounded 32 GB RAM Footprint & Native 4K DLAA**: defaults native sparse file-backed physical pages (`VICTORY_FILE_BACKED_PAGES=native`), on-demand write-combined heap (`wcdemand`), `VICTORY_SOFT_VIEWS=1`, pageable CPU shadow mirrors (`VICTORY_CARD_CPU_HEAP=1`), `BarHeapPool` 64 MiB `GPU_UPLOAD` suballocation, and `LOOSE_SPARE` recycling; auto-expands the RT heap with on-demand commit for true Native 4K / **4K DLAA** and resolves the re-entrant `VIEW_SHARDS` `RwLock` deadlock under heavy scene streaming.
- **Visual Correctness & Streaming Texture Catch-Up**:
  - Eliminates character NaN blotches (`VICTORY_FAST_FLOAT=188` + `VICTORY_NAN_SCRUB=1` without `BINOP_FAST`/`FMAD`), adds SM 6.0 wave-shuffle `CARD_COMPARE`, and resolves cross-submission/barrier/UAV foliage dropouts;
  - Parallel streaming texture catch-up (`TEX-1`: multi-threaded prep + 4-worker / `192 MiB` async copy queue + `O(1)` pool/ahead bookkeeping & `GetResourceAllocationInfo` cache) eliminates prolonged untextured white-clay models at scene entry.
- **CPU Submit, Recording & Dual-CCD Scheduling (`CPU-10B` → `CPU-13B`)**:
  - Dual-CCD `vcache_all` isolation & thread priority hierarchy: isolates title threads on CCD0 V-Cache cores and `victory-submit` on a dedicated core while moving all Rust worker threads onto CCD1 (`VICTORY_CCD1_CORE_PIN=1`);
  - `SharedRootSrvs` persistent cross-list/cross-frame root SRV slot cache, 64B `ListView`, persistent `cbv_made`, `TLS_DYNAMIC_SLAB`, 256/2048-entry direct-mapped shadow caches, and `UPLOAD`-aware 6-slice `split_recording`;
  - Parallel `DeferredSummary`, O(1) `ComingBundle` attachment, async steady-state `Present`, `VICTORY_ASK_FIRST`, AVX2 `soft_read_wc`, 4 KiB guarded diff-copy, 8-lane AES-NI `texture::digest`, and AVX-512 BCPack/XMA decoders.
- **GPU Shader & Barrier Optimizations (`GPU-6A` / `GPU-6B`)**: batched draw/dispatch texture state barriers (`StateBarrierGuard`), bounded loop counter elision, and trimmed LDS write clamps.
- **Bilingual Native GUI Launcher, Upscaling, Frame Generation & Live HUD**: native Win32 GUI launcher with instant **简体中文 / English** switching and `victory gui --config <toml>` multi-profile support (guide in [docs/en/launcher-guide.md](docs/en/launcher-guide.md)), runtime-loaded NVIDIA Streamline (Native 4K DLAA / DLSS SR + RTX 40 native FG 2× / RTX 50 MFG up to 6×) and AMD FSR 3 (2×), **F3** live telemetry HUD (with 1:1 WYSIWYG preview in the launcher and per-core CCD bars), direct-GPU NVENC recording (`VICTORY_GPU_RECORD`), native 1:1 mouse/keyboard, and Xbox / DualSense / HID gamepad support.

---

## System Requirements

| Component | Requirement / Recommendation |
| --- | --- |
| OS | Windows 10 22H2 (requires D3D12 Agility SDK for SM 6.6) or **Windows 11 x64 (recommended)** |
| CPU | x86-64 CPU with AVX2 (8+ cores recommended; AVX-512 / 3D V-Cache supported) |
| RAM | **32 GB or more** (SSD pagefile recommended; enable memory switches on 32 GB hosts) |
| GPU | **NVIDIA GeForce RTX 20/30/40/50** supporting D3D12 Shader Model 6.6 and Mesh Shaders (`D3D12_OPTIONS7`; **RTX 4090 / 4090 D 24 GB** recommended; DLSS FG requires RTX 40+ with HAGS enabled; 3x–6x MFG requires RTX 50) |
| Storage | Fast NVMe SSD for shader/pipeline caches and user-supplied title files |
| Build Toolchain (from source) | [Rust](https://rustup.rs) (pinned via `rust-toolchain.toml`) + [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with *"Desktop development with C++"* |

---

## Building & Pre-Compiling

> **Recommended**: keep logs, shader caches, and saves on a spacious SSD outside this repository (and off the OS drive if space is tight):
>
> ```powershell
> # Current PowerShell session
> $env:VICTORY_HOME = 'D:\victory-data'
> # Persist for future terminals (reopen terminal after running)
> setx VICTORY_HOME "D:\victory-data"
> ```
>
> Alternatively, copy `victory.example.toml` to `victory.toml` (git-ignored) and set `game_dir`, `cache_dir`, and `data_dir` to paths strictly outside the repository.

### 0. Download the Windows executable

1. Download [victory.exe for 0.0.7](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory.exe) to a writable folder outside the repository. **You only need this executable**. No source checkout, Rust installation or trainer script folder is required. The optional Windows ZIP on the [release page](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7) contains the same program, a sample configuration, both READMEs and the licence.
2. Double-click to open Night Drive and select your legally obtained title executable. No game is included. Install DLSS, frame generation, FSR or the Agility SDK from Components & cache only when needed.
3. **The trainer is off by default and for offline single-player only.** Select Trainer → Enable at launch. Press `F5` or `LB + ↑` in game. The original v13 menu, all 6 tabs and 50 items, 12 bookmark slots and the runtime are built in. On first use, two missing version profiles are retrieved from a pinned [VISE](https://github.com/letilav0/VISE/releases/tag/v0.4.0) revision and verified. A valid cache requires no further network access. Prepare it in advance with the commands below before playing offline.

Open PowerShell in the program folder. Compare the hash with the `victory.exe` entry in [SHA256SUMS.txt](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/SHA256SUMS.txt). Only the last command may use the network.

```powershell
Get-FileHash .\victory.exe -Algorithm SHA256
.\victory.exe trainer-check
.\victory.exe trainer-check --prepare
```

Quit the old version and replace `victory.exe` to upgrade. Legacy profiles are backed up before you confirm the trainer again. Local bookmarks and preferences are never packaged. `F6` toggles freecam and `F8` records a snapshot. With the trainer enabled, graphics reload and vehicle recentring move to `F2` and `F11`. See the [launcher guide](docs/en/launcher-guide.md#trainer-release).

The commands below use the source build path `target\release\victory.exe`. For a downloaded build, run them from the program folder and replace `.\target\release\victory.exe` with `.\victory.exe`.

### 1. Building `victory.exe` from Source

**A plain source build is not the single-file release above.** It provides the launcher and host controls but omits the separately packaged trainer resources. Use the release for the original menu. See the [maintainer notes](docs/en/launcher-guide.md#trainer-release) for packaging.

Developers can get launcher source from the [0.0.7 tag](https://github.com/MrHuangJser/VIctory-4090/tree/0.0.7) and the matching Luau sources and notices from the [trainer source archive](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory-trainer-v13-source.zip). Players do not need either download.

```powershell
git clone git@github.com:MrHuangJser/VIctory-4090.git
cd VIctory-4090

# Plain source build -> target\release\victory.exe
cargo build --release --locked -p victory

# Optional diagnostics build (DRED, frame capture/replay, fine-grained profiling -> target\diag\victory.exe)
cargo build --locked --profile diag -p victory --features diagnostics
```

> Verification gates for contributors (test separation standard: [docs/en/testing-layout.md](docs/en/testing-layout.md)):
> ```powershell
> cargo xtask policy
> cargo clippy --workspace --all-targets --locked -- -D warnings
> cargo test --workspace --locked
> ```

### 2. Fetching Third-Party Runtime SDKs (Optional)

Due to licensing, this repository ships no NVIDIA, AMD, or Microsoft closed-source DLLs, and the build does not need them. The launcher fetches them on demand, or you can fetch them manually (hash/signature verified) with the built-in `victory.exe` commands:

```powershell
# NVIDIA Streamline / DLSS / DLSS Frame Generation (~70 MB -> nvidia-sdk\)
.\target\release\victory.exe get-dlss

# Optional: AMD FidelityFX FSR 3 Frame Generation (~30 MB -> amd-sdk\, for RTX 20/30 or FSR 3 preference)
.\target\release\victory.exe get-fsr

# Optional, Windows 10 only: Microsoft D3D12 Agility SDK (~22 MB -> D3D12\ beside victory.exe)
.\target\release\victory.exe get-d3d12
```

### 3. Offline Shader & Pipeline Pre-Compilation

After **a new build, a driver update, or a change of shader-translation switches**, compiling new pipelines in the driver causes noticeable hitches. Pre-compile them into the content-addressed cache ahead of time:

- **Launcher GUI (recommended)**: click **Preload** in the native launcher. It applies the shader/runtime switches of the current launcher config so cache keys match the real launch; the same window also offers **Clear Shader Cache**.
- **Command line**:

```powershell
# 1. Preload (shaders + warm); --config keeps cache keys identical to `victory launch`
.\target\release\victory.exe preload 'D:\MyContent' --config "$env:VICTORY_HOME\victory-launcher.toml"

# 2. Warm every known pipeline (most complete; long the first time, resumable)
.\target\release\victory.exe preload 'D:\MyContent' --all --jobs 12

# 3. Step by step: translate shaders only / warm only previously drawn pipelines (fast after a driver update)
.\target\release\victory.exe shaders 'D:\MyContent' --jobs 16
.\target\release\victory.exe warm --used --jobs 12

# 4. Developer validation: check translated DXIL with dxil.dll
.\target\release\victory.exe translate 'D:\MyContent' --validate --jobs 16

# 5. Clear shader & pipeline caches (settings, saves and logs are kept)
.\target\release\victory.exe clear-shaders
```

> **Tip**: caches are keyed by translator fingerprint, GPU, and driver version; run `victory.exe clear-shaders` to free space or rule out cache issues.

---

## How to Launch

> Run as a **normal user**; do not launch as Administrator, to avoid path and input permission issues.

### Option 1: Native Launcher GUI (Recommended)

> [Night Drive launcher guide](docs/en/launcher-guide.md) · [中文指南](docs/launcher-guide.md)

Double-click the downloaded `victory.exe` (equivalent to `victory.exe gui`). Select your title on first launch. Use `victory.exe gui --config <profile.toml>` for separate profiles.

- **Home**: select a profile at the top, preload or launch at the bottom. Preferences save automatically. Switch languages at the bottom left.
- **Graphics**: shared display, DLSS, RT and FG preferences. Request 2×–6×; actual presentation depends on runtime support. Advanced has 9 categories and 88 options with search, batch edits, INI import and undo.
- **Components & cache**: separate native NVIDIA and optional MFG Unlocker checks. The third-party add-on requires confirmation and explicit activation, with no guarantee of a higher multiplier.
- **Trainer**: the [single-file release](docs/en/launcher-guide.md#trainer-release) bundles the original v13 menu, all 6 tabs and 50 entries, and its runtime in `victory.exe`. Off by default. Enable it and press `F5` or `LB + ↑`. No script folder. Offline single-player only. Plain source builds omit private release inputs.
- **Input & HUD / Settings**: configure controllers, preview HUD layout or change paths and appearance. The launcher uses `victory-launcher.toml` in `VICTORY_HOME` (default `%LOCALAPPDATA%\victory`).

### Option 2: Headless Launch from Config (`victory launch`)

Reuse the launcher's saved TOML config without opening the GUI — ideal for scripting and automated benchmarks:

```powershell
# Default config (VICTORY_HOME\victory-launcher.toml)
.\target\release\victory.exe launch

# A specific config file (e.g. several configs for A/B comparisons)
.\target\release\victory.exe launch --config 'D:\victory-data\bench-launcher.toml'
```

### Option 3: Low-Level CLI (Debugging)

```powershell
# Raw launch without presets; all switches come from VICTORY_* environment variables
$env:VICTORY_HW_RT = '1'
.\target\release\victory.exe run 'D:\MyContent\target.exe' --console series-x --execute

# Show the resolved cache/save/data directory configuration
.\target\release\victory.exe config
```

### Option 4: Launching via Steam (Steam Input / Controllers)

For the Steam overlay or Steam Input controller mapping: in Steam choose **Add a Non-Steam Game → Browse**, select `victory.exe`, and set the launch options to `launch` (optionally `--config <path>`) to start straight from the saved config without the GUI.

---

## Launch Parameters & Environment Variables

### `victory.exe` Core Subcommands

| Subcommand | Purpose |
| --- | --- |
| `victory gui [--config <toml>]` | Open the bilingual native GUI launcher (default when `victory.exe` runs without arguments; optional profile path) |
| `victory launch [--config <toml>]` | Launch the title headless from a launcher TOML config |
| `victory trainer-check` | Check offline. Separately use `--prepare` to obtain and verify missing profiles, or `--licenses` for notices. |
| `victory run <exe> --execute [--console series-x\|series-s]` | Prepare, map, bind and execute the title (low-level debugging entry) |
| `victory preload [paths...] [--config <toml>] [--used \| --all] [--jobs N]` | Translate shaders offline and pre-build D3D12 driver pipeline caches |
| `victory shaders [paths...] [--jobs N]` | Translate shaders into the content-addressed cache only |
| `victory warm [--used] [--jobs N] [--limit N] [--again]` | Warm the driver PSO cache from the recorded pipeline book |
| `victory translate [paths...] [--validate] [--pipelines] [--jobs N]` | Batch-test shader translation and validate with `dxil.dll` |
| `victory clear-shaders` | Delete generated shader & pipeline caches |
| `victory config` | Print and check the resolved directory configuration (`VICTORY_HOME` / `victory.toml`) |
| `victory get-dlss` / `get-fsr` / `get-d3d12` / `get-mfg` | Fetch and verify runtime components from official upstreams |
| `victory upscaler-check [--device] [--present]` | Check DLSS / Frame Generation on this PC without the title |
| `victory pads` | Show connected pads and live button numbers for `VICTORY_PAD_BUTTONS` |
| `victory inspect <file>` / `victory census` | Inspect PE structure, imports and HLE coverage |

### Common `VICTORY_*` Environment Switches

> Switches are read once at startup and cached; proven performance and memory safeguards are built into production defaults so most users need no manual overrides.

| Category | Variable | Example Value | Purpose |
| --- | --- | --- | --- |
| **Paths & GPU** | `VICTORY_HOME` | `D:\victory-data` | Root folder for logs, cache, saves, and settings (must be outside repo) |
| | `VICTORY_CONFIG` | `D:\victory-data\victory.toml` | Custom `victory.toml` path |
| | `VICTORY_CACHE_DIR` / `VICTORY_DATA_DIR` / `VICTORY_GAME_DIR` | Absolute path | Override individual cache, save-data, or title directories |
| | `VICTORY_ADAPTER` | `RTX 4090` | Select GPU adapter by case-insensitive name substring |
| **Visuals & RT** | `VICTORY_NATIVE_1440P` / `VICTORY_RENDER_1080P` | `1` | Native 2560x1440 / 1080p scene upscaled to 1440p |
| | `VICTORY_HW_RT` / `VICTORY_AMBIENT` | `1` / `0` | Enable native DXR 1.1 HWRT and disable fake ambient lighting |
| | `VICTORY_DLSS` / `VICTORY_DLSS_MODE` | `1` / `quality` | Enable DLSS (`dlaa` / `quality` / `balanced` / `performance` / `ultraperformance`) |
| | `VICTORY_FRAMEGEN` / `VICTORY_FRAMEGEN_X` | `1` / `2`–`6` | Enable DLSS Frame Generation and multiplier |
| | `VICTORY_FSR_FRAMEGEN` | `1` | Enable AMD FSR 3 Frame Generation (2x) |
| | `VICTORY_FRAME_INTERVAL_MS` / `VICTORY_TITLE_FPS` | `0` / `59` | Uncap 30 Hz frame interval with coupled simulation rate |
| **Memory & Perf** | `VICTORY_CARD_CPU_HEAP` | `1` | Store two-sided shadow CPU mirrors in pageable process memory (saves commit on 32 GB hosts) |
| | `VICTORY_FILE_BACKED_PAGES` / `VICTORY_SHADOW_FILE` | `native` / `1` | Enable sparse file-backed physical pages and shadow mirrors |
| | `VICTORY_WINDOW_KB` / `VICTORY_WINDOW_TAILS` | `1024` / `1` | 1 MiB host window granularity & tail trimming for lower RAM usage |
| | `VICTORY_WC_BAR` / `VICTORY_SEND_BAR` / `VICTORY_WINDOWS_BAR_MB` | `1` / `1` / `6144` | Use ReBAR / `GPU_UPLOAD` VRAM pools for write-combined copies & sends |
| | `VICTORY_SUBMIT_SPLIT` / `VICTORY_ASK_FIRST` / `VICTORY_CARD_STEPS` | `1` / `1` / `2` | Split submit prepare/send, overlapped write-watch queries, GPU-side constant fills |
| | `VICTORY_SUBMIT_CORE_ALONE` / `VICTORY_THIN_THREADS` | `1` / `8` | Dedicated V-Cache core for `victory-submit` on dual-CCD X3D CPUs + 8 list translators |
| | `VICTORY_WAIT_SPIN` | `250` | Worker pool spin-wait (microseconds) to cut submit wake latency |
| **Input & Debug** | `VICTORY_NATIVE_MOUSE` / `VICTORY_MOUSE_SENS` | `1` / `0.0015` | Native 1:1 raw mouse aiming & sensitivity |
| | `VICTORY_HUD` / `VICTORY_HUD_POS` | `1` / `top-left` | Show F3 performance HUD on startup and choose corner (`top-left` / `top-right` / `bottom-left` / `bottom-right`) |
| | `VICTORY_KEEP_AWAKE` | `1` (default) / `0` | Prevent Windows display sleep while using a gamepad |
| | `VICTORY_D3D12_DRED` / `VICTORY_LOG` | `1` / `info` | Enable D3D12 DRED breadcrumbs (`diag` build) and log filter |

---

## In-App Hotkeys & Controls

| Hotkey | Action |
| --- | --- |
| **F3** | Toggle real-time performance, GPU/CPU per-core, RAM & VRAM HUD |
| **F5** / **LB + ↑** | Toggle the original trainer; change tabs with `Q / E` or `LB / RB` |
| **F6** | Reload graphics by default; toggles freecam with the trainer enabled, moving reload to **F2** |
| **Insert** / **Home** | Open the input and picture panel with the key selected in the launcher |
| **F8** | Toggle vehicle camera auto-center bypass live; moves to **F11** when the original trainer uses **F8** for snapshots |
| **F9** | Manually toggle mouse cursor capture |
| **`[` / `]`** | Decrease / increase mouse sensitivity by 15% |
| **`Alt + Enter`** | Toggle borderless fullscreen |

---

## Further Documentation

See **[docs/en/README.md](docs/en/README.md)** for the bilingual documentation and journal index. Key guides:

| Category | Document | Description |
| --- | --- | --- |
| **Guides & Config** | [docs/en/launcher-guide.md](docs/en/launcher-guide.md) / [docs/launcher-guide.md](docs/launcher-guide.md) | Night Drive: sidebar, graphics, components and profile migration |
| | [docs/en/env-switches.md](docs/en/env-switches.md) | Complete `VICTORY_*` environment switches & built-in production defaults reference |
| | [docs/en/troubleshooting.md](docs/en/troubleshooting.md) / [docs/en/windows-memory.md](docs/en/windows-memory.md) | Common issues and 32 GB RAM / 8 GB VRAM troubleshooting |
| **Architecture & GFX** | [docs/en/architecture.md](docs/en/architecture.md) | Cross-crate architecture, execution flow, and import resolution |
| | [docs/en/dlss.md](docs/en/dlss.md) / [docs/en/fork-ray-tracing.md](docs/en/fork-ray-tracing.md) | DLSS / Frame Generation / Streamline and DXR 1.1 HWRT details |
| | [docs/en/replay.md](docs/en/replay.md) / [docs/en/wave64-folded.md](docs/en/wave64-folded.md) | Single-frame capture/replay (`diag` build) and Wave64 folding |
| **Policy & Testing** | [docs/en/asset-policy.md](docs/en/asset-policy.md) | Rule #1 zero-asset repository policy & `cargo xtask policy` enforcement |
| | [docs/en/testing-layout.md](docs/en/testing-layout.md) | Mandatory 3-tier test layout standard (`src/` production-only + `<crate>/tests/unit/`) |
| | [docs/en/ai-research-guide.md](docs/en/ai-research-guide.md) | External spec matrix, sanitized search rules, and video/visual QA workflow |
| **Journals & Archives** | [docs/en/journal/README.md](docs/en/journal/README.md) | Primary 32 GB RAM, DXR 1.1 HWRT, and Wave-by-Wave performance engineering journal |
| | [docs/en/findings.md](docs/en/findings.md) / [docs/en/README-foxhound.md](docs/en/README-foxhound.md) | Cross-GPU measurements and archived upstream foxhound notes |

---

## Upstream Credits & Acknowledgements

This fork stands on the shoulders of many open-source contributors with full git history preserved. Sincere thanks to:

- **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)** (Marvisak and contributors): foundational loader, HLE runtime, Direct3D 12 backend, and RDNA2→DXIL shader recompiler.
- **[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)**: high-performance NVIDIA foundation, Series X 1440p pipeline, Streamline/DLSS integration, and core GPU runtime refinements.
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**: Windows NVIDIA distribution, F1 menu, F3 stats panel, multi-frame generation integration, launchers, and PR curation.
- **[dakisback2/VIctory-Nvidia-Linux](https://github.com/dakisback2/VIctory-Nvidia-Linux)** and **[Leslie-d-a/VIctory-NVIDIA-HWRT](https://github.com/Leslie-d-a/VIctory-NVIDIA-HWRT)**: native DXR 1.1 hardware ray tracing, shader compiler optimizations, AVX-512 decoders, and performance engineering leads.
- Sister forks and community contributors: **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)**, **[avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX)**, **[codec-d/cool_fox](https://github.com/codec-d/cool_fox)**, **[DexNom/VIctory](https://github.com/DexNom/VIctory)**, **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**, and all upstream PR/issue contributors.
- Third-party runtime technologies (owned by their respective vendors, never bundled in this repository, fetched by users under each vendor's own license):
  - **NVIDIA Streamline / DLSS / Reflex** (NVIDIA Corporation)
  - **AMD FidelityFX SDK / FSR 3** (Advanced Micro Devices, Inc.)
  - **Microsoft DirectX 12 Agility SDK & DirectX Shader Compiler (DXC)** (Microsoft Corporation)

---

## Copyright Notice & Legal Compliance

Please read and comply with the following terms before building, using, or redistributing this project:

1. **Zero Copyrighted Assets Policy (Rule #1)**:
   - This repository contains only open-source compatibility-layer code, build/launch scripts, and technical documentation.
   - Neither this repository nor any build/release artifact **contains, hosts, or distributes** any copyrighted game executables, decryption keys, firmware, models, textures, audio, video, text, shader dumps, disassembled code, or screenshots.
   - Compliance is statically enforced via `.githooks` and `cargo xtask policy` (see [docs/en/asset-policy.md](docs/en/asset-policy.md)).
2. **Interoperability Research & Legally Obtained Copies**:
   - This project is developed solely for **educational, interoperability, graphics API translation (D3D12 / DXR), shader-compilation, and performance engineering research**.
   - Users must supply their own legally obtained files and must comply with all applicable copyright laws in their jurisdiction. Maintainers do not provide or facilitate access to any copyrighted material.
3. **Separation of Third-Party Proprietary SDKs**:
   - Proprietary binaries from NVIDIA (Streamline / DLSS), AMD (FidelityFX FSR 3), Microsoft (Agility SDK `D3D12Core.dll`), or third-party mods are not included in this repository. When users fetch them via the helper scripts from official vendor sources, they are solely responsible for reviewing and accepting each vendor's applicable license agreement.
4. **No Affiliation & Trademark Disclaimer**:
   - This is an independent open-source project and is **not affiliated with, sponsored by, authorized by, or endorsed by** any game developer or publisher, Microsoft / Xbox, NVIDIA, AMD, or any other hardware/software company. All trademarks and brand names are the property of their respective owners and are used strictly for technical identification and compatibility description.
5. **Warranty Disclaimer & Exception Notice**:
   - This software is provided **"AS IS"**, without warranty of any kind, express or implied. Users assume full responsibility and risk for its use.
   - For the historical format-table exception (`crates/victory-formats/src/bcpack-tables.bin`, excluded from the repository license) and the narrow allowlist of self-captured GUI launcher documentation PNGs (`examples/launcher-tab*.png`, zero game content), refer to [docs/en/asset-policy.md](docs/en/asset-policy.md).

---

## License

Licensed under **[GPL-3.0-or-later](LICENSE)**, following upstream VIctory and foxhound (excluding the single file documented in [docs/en/asset-policy.md](docs/en/asset-policy.md)).
