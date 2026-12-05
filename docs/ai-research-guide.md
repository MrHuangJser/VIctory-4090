# AI External Research & Online Search Guide

When investigating unfamiliar hardware behaviour, API edge cases, shader translation failures, driver faults, **or performance bottlenecks (CPU, GPU, memory, shader occupancy)** in VIctory-NVIDIA, **use web search and external specification lookup early** instead of guessing from memory or iterating blindly across multiple runs. Section 7 documents the **subagent video-capture and `ffmpeg` visual QA loop** for long live gameplay checks.

> **Policy boundary (`docs/asset-policy.md`, Rule #1):** Never include game assets, executable bytes, proprietary addresses/disassembly, shader dumps, extracted tables, screenshots, or machine-local game paths in search queries, URLs, or tracked notes. Formulate queries using generic API, hardware, DXIL/ISA, Win32, D3D12, or optimization-pattern descriptions only.

## 1. Triggers to Search Online Immediately

Search external primary sources before implementing a speculative workaround or micro-optimization whenever you hit any of these signals:

1. **Opaque `HRESULT`, `DXGI_ERROR_*`, or Debug Layer failures**: Device removal (`0x887A0005`, `0x887A0006`), out-of-memory / commit failures (`0x8007000E`), DRED breadcrumb/page-fault semantics, or specific D3D12 Debug Layer message IDs (e.g., `id=538`, `id=1047`).
2. **D3D12 / DXR 1.1 specification subtleties**: Enhanced Barriers sync/access/layout scopes, cross-queue decay/promotion rules (`DIRECT` vs. `COMPUTE` vs. `COPY`), descriptor heap/SM 6.6 `ResourceDescriptorHeap` rules, BLAS/TLAS alignment, `BuildRaytracingAccelerationStructure` scratch/update constraints, or residency/`MakeResident` guarantees.
3. **DXIL bitcode & `dxil.dll` validation errors (`victory-shader`)**: LLVM 3.7 bitcode records, DXIL intrinsic opcode indices, overload signatures, `dxil.dll` validator rules, `RayQuery` state-machine preconditions (`Proceed()`, `CommittedStatus()`, `Committed*` getters), or wave/quad/helper-lane semantics.
4. **RDNA2 / GFX10 ISA semantics**: Instruction encodings, `EXEC` mask interactions, wave32 vs. wave64 divergence (`v_readfirstlane_b32`, `v_cndmask_b32`, VGPR pressure), or console-native ray-test instructions (`image_bvh*_intersect_ray`).
5. **NVIDIA / AMD SDKs & driver-specific behaviour**: Streamline (`sl.*`), DLSS Super Resolution / Frame Generation / Reflex requirements, FidelityFX FSR 3 constraints, Windows HAGS (Hardware-accelerated GPU Scheduling), TDR (`Display 4101` / `nvlddmkm`), or NVIDIA context-switch preemption issues (`Xid 109` / high-priority `COPY` queues).
6. **Windows internals & `windows-rs` bindings**: `GetWriteWatch`, `MEM_RESERVE_PLACEHOLDER` / `MEM_REPLACE_PLACEHOLDER`, sparse files, `MapViewOfFile`, Windows commit vs. physical RAM accounting, or `windows` crate safety invariants.
7. **Designing or unblocking performance optimizations**: Before inventing a custom CPU/GPU/memory optimization — or whenever throughput plateaus, an optimization regresses, or you face multi-thread scalability, barrier, shader-occupancy, or memory-budget walls — search online for D3D12/DXR/DXIL/NVIDIA/Windows optimization best practices and proven upstream/fork techniques.
8. **After >= 2 failed local hypotheses**: Pause local code-tweaking, form explicit questions about spec, bottleneck, or driver assumptions, and search external primary docs plus public upstream/sister VIctory forks.

## 2. Primary Source Matrix by Subsystem

| Area / Crate | Topics to Check Online | High-Trust Online Sources |
|---|---|---|
| `victory-gpu` (core runtime, `host.rs`, `hwrt.rs`, `descriptor/`) | D3D12 barriers & promotion/decay, DRED, DXR 1.1 BLAS/TLAS/RayQuery, SM 6.6 `ResourceDescriptorHeap`, `CopyDescriptors` batching, residency, Debug Layer IDs | Microsoft Learn (`learn.microsoft.com/en-us/windows/win32/direct3d12`), `microsoft/DirectX-Specs` (Enhanced Barriers, Raytracing, HLSL Dynamic Resources, DRED), NVIDIA DX12 & RTX Best Practices ("Do's and Don'ts"), `microsoft/DirectX-Headers`, Agility SDK release notes |
| `victory-gpu` (`streamline*`, upscalers) | Streamline initialization, command-queue hooks, DLSS/DLFG/Reflex presets & NGX error codes, FSR 3 swapchain/dispatch/frame-pacing rules | `NVIDIA-RTX/Streamline`, `NVIDIA/DLSS`, NVIDIA Driver Release Notes & Developer docs, `GPUOpen-LibrariesAndSDKs/FidelityFX-SDK` |
| `victory-gpu` / Win32 memory (`shadow.rs`, `watch.rs`, `land.rs`, `pool.rs`) | `GetWriteWatch` granularity & reset costs, sparse-file view caching, page-guard vs. write-watch batching, write-combined (WC) upload rules, commit vs. working set | Microsoft Learn Win32 Memory Management, PIX / Intel / NVIDIA upload-heap & staging best practices, multi-chiplet CPU cache-line & lock-sharding notes |
| `victory-shader` | DXIL opcodes (`DxilConstants.h`), DXIL metadata/validator (`DXIL.rst`), LLVM 3.7 optimization passes, VGPR/occupancy tuning, RDNA2/GFX10 ISA, Wave32 vs. Wave64 | `microsoft/DirectXShaderCompiler` (headers, docs, passes, tests), LLVM 3.7 bitcode docs, NVIDIA Ada/Ampere shader occupancy & register guides, AMD RDNA 2.0 Shader ISA & GPUOpen Wave32 guides |
| `victory-hle`, `victory-loader` | Win32 memory/file/threading APIs, XMem allocation/placeholder patterns, Xbox GDK public surface, PE TLS/CRT, Zen 2 ISA, `windows` crate | Microsoft Learn Win32 / WDK / GDK public docs, `docs.rs/windows`, AMD Zen 2 Software Optimization / ISA docs, Rust performance & `std`/MSVC ABI docs |
| Cross-fork bugs, bottlenecks & fixes | Prior root-cause findings, stability patches, CPU/GPU throughput PRs, memory reductions, NVIDIA vs. AMD regressions | Public GitHub repositories/PRs/issues (see Section 4) after checking local git history & worktrees |

## 3. Performance Optimization Ideas & Research Directions

When searching online to generate concrete performance-optimization hypotheses, target the measured bottleneck layer directly:

- **CPU command recording & descriptor bottlenecks (`host.rs`, `draw.rs`, `descriptor/host.rs`, `list/`)**:
  - Research `ID3D12Device::CopyDescriptors` coalescing, CPU-only staging descriptor heaps vs. shader-visible writes, epoch/ring COM resource pinning (eliminating per-slot mutex & cross-CCD `AddRef`/`Release` cache-line bouncing), wait-free/sharded descriptor lookup caches, and `ExecuteCommandLists` submission batching vs. multi-queue fence overhead on Windows WDDM.
- **CPU memory tracking & read-back (`shadow.rs`, `watch.rs`, `land.rs`, `xmem.rs`)**:
  - Research Win32 `GetWriteWatch` batch sizing, lazy guard/landing deferrals, sub-page filtering, avoiding `MapViewOfFile` kernel lock contention, cache-friendly sequential stores to write-combined (`UPLOAD`) heaps, and AVX2 bulk diffing/copying patterns.
- **GPU execution & DXR 1.1 HWRT (`hwrt.rs`, `indirect.rs`, `host/card_steps.rs`)**:
  - Research NVIDIA RTX Best Practices for DXR (`PREFER_FAST_TRACE` vs. `PREFER_FAST_BUILD`, `ALLOW_UPDATE` refit vs. periodic rebuild/compaction), incremental GPU-side BLAS/instance table updates, replacing pipeline-wide legacy UAV barriers with narrow Enhanced Barriers, compute prefix-sum / indirect-dispatch coalescing, and async compute vs. copy-queue contention on NVIDIA WDDM drivers.
- **DXIL codegen & GPU shader occupancy (`victory-shader`)**:
  - Research compiler techniques for lowering VGPR count / register spilling (rematerialization, live-range splitting, sink/hoist balance), removing redundant lane-mask/`EXEC` branches, Wave32-native simplifications, typed/raw load vectorization, and avoiding divergent descriptors (`NonUniformResourceIndex` waterfalls).
- **System commit & VRAM footprint (`residency.rs`, `pool.rs`, `tiles.rs`)**:
  - Research D3D12 heap aliasing / placed resource pooling, hysteresis-backed idle eviction, sparse-file virtual mapping budgets, and Windows commit-charge vs. DXGI local/nonlocal budget management under 32 GiB host RAM.

## 4. Public Upstream & Sister Repositories to Reference

When checking whether an issue or optimization has prior art, check both local git worktrees/remotes (if present) and public upstream/sister repositories documented in [docs/findings.md](findings.md) and [README.md](../README.md):

- `Marvisak/VIctory` (upstream)
- `readmet3xt-lab/foxhound` (base fork)
- `trustno1-coder/VIctory-NVIDIA` (this NVIDIA fork)
- `dakisback2/VIctory-Nvidia-Linux` (Linux/Proton + HWRT/NVIDIA driver & CPU/GPU throughput findings)
- `Leslie-d-a/VIctory-NVIDIA-HWRT` (HWRT and descriptor optimizations)
- `fxceless/victory-fork`, `DexNom/VIctory`, `Belobug/VIctory-Belobug-AMD`, `FQY55kai/ZJOU-VICTORY`

## 5. Query Crafting & Sanitization Examples

Keep searches focused on concrete technical mechanisms rather than title-specific names:

- **Good — debugging & specs**:
  - `"DirectX-Specs Enhanced Barriers COPY queue promotion decay COMMON"`
  - `"DxilConstants.h RayQuery_CommittedObjectToWorld3x4 opcode"`
  - `"D3D12_COMMAND_QUEUE_PRIORITY_HIGH COPY queue NVIDIA preemption Xid 109 DXGI_ERROR_DEVICE_REMOVED"`
  - `"D3D12 ResourceDescriptorHeap non-uniform index SM 6.6 Wave32 helper lanes"`
- **Good — performance optimization research**:
  - `"NVIDIA DirectX 12 Do's and Don'ts CopyDescriptors staging descriptor heap"`
  - `"NVIDIA RTX best practices DXR BLAS ALLOW_UPDATE refit rebuild threshold"`
  - `"DirectX-Specs Enhanced Barriers avoid redundant UAV barriers split barriers"`
  - `"Win32 GetWriteWatch overhead batching virtual memory dirty tracking"`
  - `"DirectXShaderCompiler DXIL reduce VGPR spilling occupancy LLVM optimization"`
  - `"AMD Ryzen dual CCD atomic refcount false sharing cache line bouncing"`
- **Forbidden**: Any query containing executable paths, title filenames/archives, raw disassembly, game object/shader identifiers from dumps, or captured memory addresses.

## 6. Verification & Documentation Rules

1. **Primary specs and matched measurements outrank everything else**: Blog posts, Q&A threads, and even sister forks frequently carry subtle bugs, outdated API versions (e.g., sister forks retaining swapped DXIL `RayQuery` opcodes `187`/`188` until verified locally against `DxilConstants.h` and `dxc.exe` SM 6.6), or platform-specific wins (a Linux/RADV or Proton win such as extra `COPY` queues can regress on native Windows/NVIDIA WDDM due to cross-queue fence stalls).
2. **Verify locally right after researching**:
   - Shader/DXIL changes: check against `dxil.dll` validation and hardware/WARP `victory-shader` tests (`cargo test --locked -p victory-shader --lib`).
   - D3D12/DXR ordering & hazards: check with `VICTORY_D3D12_DEBUG=1` + targeted `victory-gpu` tests (`hwrt`, `wbi`, `descriptor::host`).
   - Performance ideas: test **isolating variables with matched A/B runs** (`fps`, `ft_p50`/`p95`, `cpu_submit`/`gpu_busy`, commit/VRAM, and screenshot visual parity) rather than blindly merging multiple speculative optimizations at once.
3. **Record the external evidence**:
   - Cite verified spec documents, URLs, error definitions, benchmark trade-offs, or upstream commit hashes in module `//!` docstrings and in the active worktree journal (`docs/memory-rt-journal.md` for `memory-rt`).
   - Always run `cargo xtask policy` after updating documentation.

## 7. Subagent Video Capture & Full-Clip Flicker QA Workflow

For end-to-end visual verification covering stationary holds, deterministic movement, and wide 360° camera panning, pair direct GPU back-buffer / hardware NVENC recording with **mandatory full-clip unique-frame motion-compensated flicker scanning**, **native-resolution consecutive-frame ROI strips**, and **`flash` `research` subagent triage + parent visual verification** instead of relying solely on sparse snapshots or 1-fps `.mp4` playback.

### 7.1 Key Constraints & Failure Modes Observed in Practice

1. **1-fps `read_file` MP4 sampling blind spot**: Calling `read_file` directly on an `.mp4` samples at roughly `1` frame per second (~45 frames for a 45s clip). That catches macro freezes, HUD FPS collapses, persistent missing geometry, material corruption, or lighting blowout, **but routinely misses 1-frame and 2-frame transient pop/flicker (such as single-frame foliage/prop culling dropouts)**, leading visual subagents to falsely report "no flicker".
2. **Stationary-only checks miss panning/streaming defects**: Checking only the initial 3–4s stationary window misses foliage/culling, descriptor-heap, and barrier glitches that appear mid-walk or during wide camera sweeps.
3. **Low-FPS / short-clip Poisson false negatives**: Rare per-frame hazards (e.g., 1–3% per rendered frame) can produce `0` events by chance in a short or throttled 15s / 8-FPS clip (~120 unique frames). Declaring "zero flicker" requires **two consecutive full-speed (~45s, >=20–24 FPS, ~2,000+ unique rendered frames total)** runs across varied camera paths/seeds.
4. **`research` subagents are read-only**: A `TypeName: "research"` subagent can inspect `.mp4` files, ROI contact strips, and logs via `read_file`, **but cannot execute shell commands or `ffmpeg`**. All video decoding, unique-frame deduplication, motion-compensated oscillation scoring, and ROI contact-sheet generation must be executed offline by the parent harness/agent first.
5. **Storage & CPU isolation**: Keep logs, shader caches, raw captures, compressed videos, and extracted frames strictly outside the repo (under an off-repo `VICTORY_HOME` / scratch volume), and run offline scanning/extraction strictly after the title exits so benchmark FPS is never perturbed.

### 7.2 Four-Phase Closed Loop

1. **Phase 1 — Direct GPU / Hardware NVENC Capture (Parent)**:
   - Record gameplay (recommended: ~4s stationary baseline + ~45s deterministic patrol & 360° camera sweep with in-game HUD enabled) via direct GPU back-buffer readback + NVENC (`VICTORY_GPU_RECORD`, CQ ~`20`, 60fps container) or `ffmpeg` `ddagrab` + `h264_nvenc` (CQ `20–24`) stored strictly outside the repo.
2. **Phase 2 — Full-Clip Unique-Frame Motion-Compensated Flicker Scan (Parent, Mandatory)**:
   - After the title exits, decode the **entire** `.mp4` into downscaled RGB frames and **deduplicate consecutive identical frames** (dropping 60fps container duplicates when gameplay runs at 20–45 FPS) so every adjacent pair represents true consecutive rendered frames `u[k-1], u[k], u[k+1], u[k+2]`.
   - Across an overlapping tile grid (excluding the HUD overlay region), compute horizontal motion-compensated **1-frame A-B-A** and **2-frame A-B-B-A** per-pixel oscillation scores: `A` and `A'` agree while `B` diverges sharply (`|B - A|` and `|B - A'|` large while `|A - A'|` small). Track both full-frame peaks and horizon/canopy-band peaks (where foliage/sky contrast exposes culling dropouts immediately).
   - Automatically extract the top temporally separated peak windows (`TopN = 5..8`, >=1.5s apart) at **native full resolution**, deduplicate to **8 consecutive unique rendered frames** centered on the peak, and stitch a zoomed `512×512` ROI strip + full-frame overview with a red bounding box (`*_peak1.jpg .. *_peakN.jpg`).
3. **Phase 3 — Parent + Persistent `flash` Subagent Dual Visual Verification**:
   - **Never trust an unverified "no flicker" verdict from a `.mp4`-only subagent review.** Inspect the top extracted native-resolution ROI peak strips directly via `read_file` to distinguish true 1–2 frame rendering dropouts (vanishing foliage, black sign flashes, corrupted skin/textures) from benign high-contrast foreground motion (signposts, poles, passing birds/vehicles sweeping across the sky).
   - For broad clip-wide regression triage (macro lighting, shadows, reflections, HUD collapses, freezes, and A/B visual parity vs. baseline), send the `.mp4` **together with the extracted ROI peak strips** to a persistent `research` subagent (`Model: "flash"`), reusing its `conversationId` via `send_message` across consecutive runs.
4. **Phase 4 — Log Correlation & Two-Run Zero-Flicker Sign-Off**:
   - Correlate any confirmed artifact timestamp (`t=ss.ss`, `src=<frame>`) with runtime telemetry (`perf summary`, shader compiles, `hwrt` rebuilds, residency warnings).
   - Require **two consecutive full-speed 45s runs (~2,000+ unique rendered frames total, preferably with two distinct patrol seeds)** to show `0` confirmed dropouts on both automated full-clip scans and manual ROI strip inspection before declaring a flicker bug resolved.

### 7.3 Rule #1 & Disk Hygiene Checklist

- Never store captured `.mp4` files, extracted `.jpg`/`.png` frames, or machine-local data/game paths inside the repository (`docs/asset-policy.md`) or in web search queries.
- Prune stale off-repo videos and intermediate peak strips regularly after verification, and run `cargo xtask policy` whenever documentation is updated.
