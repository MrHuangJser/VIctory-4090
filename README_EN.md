# VIctory-4090

> **Language / 语言**: [简体中文](README.md) | **English**

> **Legal & Asset Policy Notice**: This repository is an open-source Xbox Series X|S → Windows native compatibility-layer and graphics-translation research project. It **contains zero copyrighted game files, executables, decryption keys, art/audio/shader assets, dumps, or screenshots**. Users must supply their own legally obtained title files outside this repository. See [Copyright Notice & Legal Compliance](#copyright-notice--legal-compliance) and [docs/asset-policy.md](docs/asset-policy.md).

---

## Table of Contents

- [Origin & Architecture](#origin--architecture)
- [Highlights of This Fork](#highlights-of-this-fork)
- [System Requirements](#system-requirements)
- [Building & Pre-Compiling](#building--pre-compiling)
  - [1. Building `victory.exe` from Source](#1-building-victoryexe-from-source)
  - [2. Fetching Third-Party Runtime SDKs (Optional)](#2-fetching-third-party-runtime-sdks-optional)
  - [3. Offline Shader & Pipeline Pre-Compilation](#3-offline-shader--pipeline-pre-compilation)
- [How to Launch](#how-to-launch)
  - [Option 1: PowerShell Primary Launcher (Recommended)](#option-1-powershell-primary-launcher-recommended)
  - [Option 2: 32 GB RAM + Hardware RT Dedicated Script](#option-2-32-gb-ram--hardware-rt-dedicated-script)
  - [Option 3: One-Click Batch Launchers](#option-3-one-click-batch-launchers)
  - [Option 4: Standalone `victory.exe` / Direct CLI](#option-4-standalone-victoryexe--direct-cli)
  - [Option 5: Launching via Steam (Steam Input / Controllers)](#option-5-launching-via-steam-steam-input--controllers)
- [Launch Parameters & Environment Variables](#launch-parameters--environment-variables)
  - [`play-foxhound.ps1` / `play-nvidia.ps1` Parameters](#play-foxhoundps1--play-nvidiaps1-parameters)
  - [`play-memory-rt.ps1` Parameters](#play-memory-rtps1-parameters)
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

- **Native DXR 1.1 Hardware Ray Tracing (`VICTORY_HW_RT=1`)**: fixes DXIL `RayQuery` matrix opcodes, guards Committed getters, hardens BLAS/TLAS lifetime & deferred reclamation, adds zero-materialize `hwrt` soft geometry reads (`-85% vq_ms`), and narrows HWRT barriers.
- **Bounded Memory Footprint for 32 GB RAM Hosts**: defaults `VICTORY_SOFT_VIEWS=1` with pageable CPU shadow mirrors (`VICTORY_CARD_CPU_HEAP=1`), `BarHeapPool` 64 MiB `GPU_UPLOAD` suballocation, `LOOSE_SPARE` recycling, and 1 MiB window gridding (`VICTORY_WINDOW_KB=1024`), holding native `2560x1440` + HWRT peak committed RAM around **`~26.4–27.5 GB`** with zero OOMs.
- **Visual Correctness & Streaming Texture Catch-Up**:
  - Eliminates character NaN blotches (`VICTORY_FAST_FLOAT=188` + `VICTORY_NAN_SCRUB=1` without `BINOP_FAST`/`FMAD`), adds SM 6.0 wave-shuffle `CARD_COMPARE`, and resolves cross-submission/barrier/UAV foliage dropouts;
  - Parallel streaming texture catch-up (`TEX-1`: multi-threaded prep + 4-worker / `192 MiB` async copy queue + `O(1)` pool/ahead bookkeeping & `GetResourceAllocationInfo` cache) eliminates prolonged untextured white-clay models at scene entry.
- **CPU Submit, Recording & Dual-CCD Scheduling (`CPU-10B` → `CPU-13B`)**:
  - Dual-CCD `vcache_all` isolation & thread priority hierarchy: isolates title threads on CCD0 V-Cache cores and `victory-submit` on a dedicated core while moving all Rust worker threads onto CCD1 (`VICTORY_CCD1_CORE_PIN=1`);
  - `SharedRootSrvs` persistent cross-list/cross-frame root SRV slot cache, 64B `ListView`, persistent `cbv_made`, `TLS_DYNAMIC_SLAB`, 256/2048-entry direct-mapped shadow caches, and `UPLOAD`-aware 6-slice `split_recording`;
  - Parallel `DeferredSummary`, O(1) `ComingBundle` attachment, async steady-state `Present`, `VICTORY_ASK_FIRST`, AVX2 `soft_read_wc`, 4 KiB guarded diff-copy, 8-lane AES-NI `texture::digest`, and AVX-512 BCPack/XMA decoders.
- **GPU Shader & Barrier Optimizations (`GPU-6A` / `GPU-6B`)**: batched draw/dispatch texture state barriers (`StateBarrierGuard`), bounded loop counter elision, and trimmed LDS write clamps.
- **Upscaling, Frame Generation & Built-in Tooling**: native Win32 GUI launcher, runtime-loaded NVIDIA Streamline (DLSS SR + DLSS FG 2x–6x) and AMD FSR 3 (2x), **F1** settings overlay, **F3** live telemetry HUD (with per-core CCD bars), direct-GPU NVENC recording (`VICTORY_GPU_RECORD`), native 1:1 mouse/keyboard, and Xbox / DualSense / HID gamepad support.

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

### 1. Building `victory.exe` from Source

```powershell
git clone git@github.com:MrHuangJser/VIctory-4090.git
cd VIctory-4090

# Release build (daily use & benchmarking -> target\release\victory.exe)
cargo build --release --locked -p victory

# Optional diagnostics build (DRED, frame capture/replay, fine-grained profiling -> target\diag\victory.exe)
cargo build --locked --profile diag -p victory --features diagnostics
```

> Verification gates for contributors:
> ```powershell
> cargo xtask policy
> cargo clippy --workspace --all-targets --locked -- -D warnings
> cargo test --workspace --locked
> ```

### 2. Fetching Third-Party Runtime SDKs (Optional)

Proprietary NVIDIA, AMD, and Microsoft SDK DLLs are **never** stored in this repository and are **not** required to compile. Fetch them on demand from their official upstream repositories (verified by signature / SHA-256):

```powershell
# NVIDIA Streamline / DLSS / DLSS Frame Generation (~70 MB -> nvidia-sdk\)
.\Get-NVIDIA-DLSS.cmd

# Optional: AMD FidelityFX FSR 3 Frame Generation (~30 MB -> amd-sdk\, for RTX 20/30 or FSR 3 preference)
.\Get-AMD-FSR.cmd

# Optional (Windows 10 only): Microsoft D3D12 Agility SDK (~22 MB -> target\release\D3D12\)
.\Get-D3D12.cmd
```

Equivalently via `victory.exe`: `victory.exe get-dlss`, `victory.exe get-fsr`, `victory.exe get-d3d12`.

### 3. Offline Shader & Pipeline Pre-Compilation

After building a new version, updating GPU drivers, or changing translation switches, compiling pipelines on the fly causes heavy initial stutter. Pre-warm the content-addressed shader cache and driver PSO cache offline:

#### Method A: Launcher Preload Flags (Recommended — inherits exact launch switches)

```powershell
# Translate all shaders + warm pipelines recorded by earlier runs, then exit
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -PreloadOnly

# Translate all shaders + warm EVERY known pipeline (slower, full coverage, resumable)
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -PreloadOnly -PreloadAll

# Add -HwRt when pre-compiling for Hardware Ray Tracing runs
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -HwRt -PreloadOnly

# Pre-compile and immediately start the title
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Preload

# Re-warm only previously used pipelines (fast recovery after a driver update)
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -WarmUsed
```

#### Method B: Direct `victory.exe` CLI Commands

```powershell
# 1. Translate all RDNA2/GFX10 shaders into cache_dir
.\target\release\victory.exe shaders 'D:\MyContent' --jobs 16

# 2. Warm host D3D12 pipelines from the pipeline book (--used = pipelines drawn in prior runs)
.\target\release\victory.exe warm --used --jobs 12

# 3. Combined shaders + warm step
.\target\release\victory.exe preload 'D:\MyContent' --used --jobs 12
# Or warm every known pipeline:
.\target\release\victory.exe preload 'D:\MyContent' --all --jobs 12

# 4. Validate emitted DXIL against dxil.dll
.\target\release\victory.exe translate 'D:\MyContent' --validate --jobs 16

# 5. Clear shader & pipeline caches (keeps settings, saves, and logs intact)
.\target\release\victory.exe clear-shaders
```

---

## How to Launch

> Run from a standard (non-Administrator) PowerShell or Command Prompt window.

### Option 1: PowerShell Primary Launcher (Recommended)

`scripts\play-foxhound.ps1` (also available as `scripts\play-nvidia.ps1`) is the main launcher and automatically runs `cargo build` on first launch if `victory.exe` does not exist yet:

```powershell
# 1. Default: Series X profile, native 2560x1440, DLSS Quality, uncapped frame pacing
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe'

# 2. DLSS Quality + DLSS Frame Generation (2x on RTX 40; 2x-6x on RTX 50)
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Dlss quality -FrameGen -FrameGenX 2

# 3. Native 1440p + DXR 1.1 Hardware Ray Tracing, no DLSS
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -HwRt

# 4. Recommended RTX 4090 / 32 GB RAM / 3D V-Cache high-performance native HWRT preset
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -HwRt -NoMenu -More @{
    VICTORY_SUBMIT_SPLIT      = '1'
    VICTORY_OFF_LINE          = '1'
    VICTORY_ASK_FIRST         = '1'
    VICTORY_SWEEP_AHEAD       = '1'
    VICTORY_TABLE_SAME        = '1'
    VICTORY_INDIRECT_BATCH    = '3'
    VICTORY_CARD_STEPS_JOIN   = '256'
    VICTORY_PLACED_FILLS      = '1'
    VICTORY_NARROW_BARRIERS   = '1'
    VICTORY_LAND_SKIP         = '1'
    VICTORY_SEND_BAR          = '1'
    VICTORY_SNAP_BESIDE       = '1'
    VICTORY_WC_BAR            = '1'
    VICTORY_WINDOWS_BAR_MB    = '6144'
    VICTORY_CARD_CPU_HEAP     = '1'
    VICTORY_WINDOW_KB         = '1024'
    VICTORY_WINDOW_TAILS      = '1'
    VICTORY_WAIT_SPIN         = '250'
    VICTORY_THIN_COALESCE     = '1'
    VICTORY_DUE_INDEX         = '1'
    VICTORY_CLOSE_LEAN        = '2'
    VICTORY_HW_RT_TUNE_FLAGS  = '1'
    VICTORY_SUBMIT_CORE_ALONE = '1'
    VICTORY_THIN_THREADS      = '8'
}

# 5. Series S lightweight profile (internal 1280x720, lower VRAM usage)
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -SeriesS -Dlss balanced
```

### Option 2: 32 GB RAM + Hardware RT Dedicated Script

`scripts\play-memory-rt.ps1` wraps `play-foxhound.ps1` with DXR 1.1 hardware ray tracing and bounded file-backed memory settings enabled by default (stores data under `VICTORY_HOME`, defaulting to `%LOCALAPPDATA%\victory\memory-rt`):

```powershell
# Default: Series X 4K output, DLSS Performance, 2x Frame Gen, HWRT, bounded memory
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe'

# Native 1440p, no DLSS / no Frame Gen, HWRT + bounded memory
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -NoFrameGen

# Diagnostics build + DRED device-removed tracing
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe' -Dred
```

### Option 3: One-Click Batch Launchers

- **`PLAY_FRAMEGEN.cmd`**: interactive preset menu (modes 1–6; `PLAY_FRAMEGEN.cmd check` inspects paths and SDK readiness; reads `game_dir.txt` if present).
- **`Play-MyRig.cmd`** (`scripts\play-rig.ps1`): inspects host RAM, VRAM, and CPU cores to pick safe defaults; supports `-Summary` to summarize frame rate, stutters, and memory from a run log.

### Option 4: Standalone `victory.exe` / Direct CLI

```powershell
# Double-clicking victory.exe inside your local content folder invokes `victory play`
.\target\release\victory.exe play --exe 'D:\MyContent\target.exe'

# Low-level runner (no launcher preset switches)
.\target\release\victory.exe run 'D:\MyContent\target.exe' --console series-x --execute

# Inspect resolved directories
.\target\release\victory.exe config
```

### Option 5: Launching via Steam (Steam Input / Controllers)

1. Build the Steam wrapper once: `scripts\build-steam-launcher.cmd` (produces `scripts\play-foxhound.exe`).
2. In Steam: **Games → Add a Non-Steam Game → Browse** → select `scripts\play-foxhound.exe`.
3. Under **Properties → Launch Options**, pass the title executable path and flags:
   ```text
   "D:\MyContent\target.exe" -HwRt -Dlss quality -FrameGen
   ```
   Alternatively, put one argument per line in `scripts\play-args.txt`. Multiple `-More` env overrides can be comma-separated: `-More VICTORY_GAMEPAD_LOG=1,VICTORY_AMBIENT=0`.

---

## Launch Parameters & Environment Variables

### `play-foxhound.ps1` / `play-nvidia.ps1` Parameters

| Flag | Values / Default | Description |
| --- | --- | --- |
| `-Exe <path>` | **Required** | Full path to the user-supplied title executable |
| `-Build` | `release` (default) / `diag` | Select release or diagnostics (`--features diagnostics`) binary |
| `-SeriesS` | Switch (off) | Use Series S profile (1280x720 internal, lower memory/VRAM) |
| `-Res` | `1440` (default) / `1080to1440` / `4k` | Series X resolution: native 2560x1440 / 1080p scene upscaled to 1440p / native 3840x2160 |
| `-Dlss` | `quality` (default) / `off` / `dlaa` / `balanced` / `performance` / `ultraperformance` | DLSS Super Resolution mode (`off` disables DLSS) |
| `-HwRt` | Switch (off) | Enable native DXR 1.1 hardware ray tracing (`VICTORY_HW_RT=1`, `VICTORY_AMBIENT=0`) |
| `-FrameGen` | Switch (off) | Enable Frame Generation from startup (requires DLSS) |
| `-FrameGenX` | `2`–`6` (default `2`) | Frame Generation multiplier (2x on RTX 40; up to 6x on RTX 50) |
| `-FrameGenReady` | Switch (off) | Initialize Streamline swapchain for live F1 toggling while starting off |
| `-FgType` | `auto` (default) / `dlss` / `fsr` | Frame Generation backend (`auto` picks DLSS on RTX 40/50 and FSR 3 on older cards) |
| `-Fps` | `1`–`1000` (default `1000`) | Target FPS cap (`1000` = uncapped with coupled simulation step; `30` = native console rate) |
| `-FixedStep` | Switch (off) | Override frame clock only (`VICTORY_FRAME_INTERVAL_US`) without changing simulation rate |
| `-Preload` | Switch | Run `victory preload` before launching the title |
| `-PreloadOnly` | Switch | Run `victory preload` and exit without launching the title |
| `-PreloadAll` | Switch | With `-Preload` / `-PreloadOnly`, warm every known pipeline (`victory preload --all`) |
| `-WarmUsed` | Switch | Run `victory warm --used` and exit |
| `-Splash <file\|URL>` / `-NoPreloadWindow` | String / Switch | Custom preload splash background / disable preload GUI window |
| `-NoMenu` | Switch | Ignore saved F1 menu settings (`victory-settings.txt`); ideal for controlled benchmarks |
| `-More` | Hashtable or `NAME=VAL,...` | Add or override any `VICTORY_*` env var (`NAME=` unsets it) |

### `play-memory-rt.ps1` Parameters

| Flag | Description |
| --- | --- |
| `-NoHwRt` | Disable DXR hardware ray tracing (for A/B comparisons) |
| `-NoMemory` | Disable file-backed pages and adaptive virtual view caches |
| `-Dred` | Use `diag` build with `VICTORY_D3D12_DRED=1` and synchronous logging |
| `-NoRtEvict` | Keep all built HWRT acceleration structures resident (`VICTORY_HW_RT_EVICT=0`) |
| `-RtCheck` | Enable BLAS/TLAS lifetime verification (`VICTORY_HW_RT_CHECK=1`) |
| `-SubmitSplit` | Enable two-thread prepare/send submission pipeline (`VICTORY_SUBMIT_SPLIT=1`) |
| `-PortConstants` | Enable experimental 32-bit in-place graphics heap (off by default under HWRT) |
| `-NoCardStepsJoin` | Disable coalescing adjacent GPU→GPU constant-ring copies |

### `victory.exe` Core Subcommands

| Subcommand | Purpose |
| --- | --- |
| `victory play` | Launch with built-in defaults (invoked automatically when double-clicking `victory.exe`) |
| `victory run <exe> --execute [--console series-x\|series-s]` | Prepare, map, bind, and execute a title binary |
| `victory preload [paths...] [--used \| --all] [--jobs N]` | Offline shader translation + D3D12 pipeline warming |
| `victory shaders [paths...] [--jobs N]` | Offline RDNA2→DXIL shader translation only |
| `victory warm [--used] [--jobs N] [--limit N] [--again]` | Pre-compile recorded pipelines into the GPU driver cache |
| `victory translate [paths...] [--validate] [--pipelines] [--jobs N]` | Translate shaders and validate DXIL via `dxil.dll` |
| `victory clear-shaders` | Remove cached translated shaders and pipeline libraries |
| `victory config` | Display and validate resolved paths (`VICTORY_HOME` / `victory.toml`) |
| `victory get-dlss` / `get-fsr` / `get-d3d12` / `get-mfg` | Fetch and verify optional third-party runtime files |
| `victory upscaler-check [--validate] [--validate-framegen]` | Verify DLSS / Frame Generation standalone without a title |
| `victory pads [--seconds N]` | Live gamepad input & button-index inspector |
| `victory inspect <file>` / `victory census` | PE inspection and HLE import coverage census |

### Common `VICTORY_*` Environment Switches

> Switches are read once at startup and cached (except `LIVE` items in the F1 menu).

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
| | `VICTORY_MENU_PAD` | `menu` or `1` | Navigate F1 menu via controller (`1` also binds `L3+R3` toggle) |
| | `VICTORY_KEEP_AWAKE` | `1` (default) / `0` | Prevent Windows display sleep while using a gamepad |
| | `VICTORY_D3D12_DRED` / `VICTORY_LOG` | `1` / `info` | Enable D3D12 DRED breadcrumbs (`diag` build) and log filter |

---

## In-App Hotkeys & Controls

| Hotkey | Action |
| --- | --- |
| **F1** | Toggle settings menu (arrow keys + Enter; saved to `victory-settings.txt`) |
| **F3** | Toggle real-time performance, GPU/CPU submit, RAM & VRAM HUD |
| **F8** | Toggle vehicle camera auto-center bypass live |
| **F9** | Manually toggle mouse cursor capture |
| **`[` / `]`** | Decrease / increase mouse sensitivity by 15% |
| **`Alt + Enter`** | Toggle borderless fullscreen |

---

## Further Documentation

- [docs/architecture.md](docs/architecture.md) — cross-crate architecture and execution flow
- [docs/asset-policy.md](docs/asset-policy.md) — Rule #1 zero-asset repository policy & enforcement
- [docs/dlss.md](docs/dlss.md) — DLSS, Frame Generation, and Streamline details
- [docs/memory-rt-journal.md](docs/memory-rt-journal.md) — 32 GB RAM, HWRT, and performance engineering journal
- [docs/troubleshooting.md](docs/troubleshooting.md) — common issues and fixes
- [docs/windows-memory.md](docs/windows-memory.md) — troubleshooting 32 GB RAM / 8 GB VRAM setups
- [docs/README-foxhound.md](docs/README-foxhound.md) / [docs/findings.md](docs/findings.md) — upstream foxhound notes & historical measurements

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
   - Compliance is statically enforced via `.githooks` and `cargo xtask policy` (see [docs/asset-policy.md](docs/asset-policy.md)).
2. **Interoperability Research & Legally Obtained Copies**:
   - This project is developed solely for **educational, interoperability, graphics API translation (D3D12 / DXR), shader-compilation, and performance engineering research**.
   - Users must supply their own legally obtained files and must comply with all applicable copyright laws in their jurisdiction. Maintainers do not provide or facilitate access to any copyrighted material.
3. **Separation of Third-Party Proprietary SDKs**:
   - Proprietary binaries from NVIDIA (Streamline / DLSS), AMD (FidelityFX FSR 3), Microsoft (Agility SDK `D3D12Core.dll`), or third-party mods are not included in this repository. When users fetch them via the helper scripts from official vendor sources, they are solely responsible for reviewing and accepting each vendor's applicable license agreement.
4. **No Affiliation & Trademark Disclaimer**:
   - This is an independent open-source project and is **not affiliated with, sponsored by, authorized by, or endorsed by** any game developer or publisher, Microsoft / Xbox, NVIDIA, AMD, or any other hardware/software company. All trademarks and brand names are the property of their respective owners and are used strictly for technical identification and compatibility description.
5. **Warranty Disclaimer & Exception Notice**:
   - This software is provided **"AS IS"**, without warranty of any kind, express or implied. Users assume full responsibility and risk for its use.
   - For the single historical format-table exception (`crates/victory-formats/src/bcpack-tables.bin`, excluded from the repository license), refer to [docs/asset-policy.md](docs/asset-policy.md).

---

## License

Licensed under **[GPL-3.0-or-later](LICENSE)**, following upstream VIctory and foxhound (excluding the single file documented in [docs/asset-policy.md](docs/asset-policy.md)).
