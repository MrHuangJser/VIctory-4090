# External research and visual QA

[简体中文](../ai-research-guide.md) · [Docs](README.md)

Distinguish an API question, implementation fault, bottleneck or observation error. For each hypothesis specify one variable, its predicted effect and a falsifying observation.

## 1. When to research

Use primary specifications for undocumented behaviour, unfamiliar errors, two failed attempts or a performance plateau. Research both bugs and optimisations. Search only public APIs, generic errors, public instructions and symptoms. Never send paths, private symbols, offsets, bytes, dumps or screenshots.

## 2. Primary references

- D3D12, DXR, barriers and residency: [Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/direct3d12/) and [DirectX specs](https://microsoft.github.io/DirectX-Specs/). Separate API guarantees from driver observations.
- DXIL, wave operations and ISA: [DXC](https://github.com/microsoft/DirectXShaderCompiler), [LLVM](https://llvm.org/docs/) and [GPUOpen](https://gpuopen.com/). Check opcodes, operands, helper lanes and target shader model.
- Frame generation and upscaling: [Streamline](https://github.com/NVIDIA-RTX/Streamline), [DLSS](https://github.com/NVIDIA/DLSS) and [FidelityFX SDK](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK). Record SDK and driver versions.
- Windows memory and Rust bindings: [Win32 memory management](https://learn.microsoft.com/en-us/windows/win32/memory/memory-management) and [windows](https://docs.rs/windows/).

## 3. Performance isolation

Split CPU lock waits, submission and landing. Distinguish GPU draw work, transfers and idle periods. Log commit, working set, budget and shared memory. Check shader register pressure, convergence and numerical parity together.

## 4. Comparing forks

Start with local history and [measurements](findings.md), then compare upstream and sibling branches. Port isolated, testable mechanisms. Do not extrapolate across devices, operating systems or schedulers.

## 5. Query examples

Use `D3D12 enhanced barrier sync access validation` or `SM 6.6 helper lane quad read divergence` rather than pasting raw logs into search.

## 6. Evidence and records

In the [topic journal](journal/README.md) record date, build, run, hypothesis, change, commands, outcome and unresolved questions. Link specifications with their scope. Write Chinese first and mirror in English. Run `cargo xtask policy` after documentation edits.

## 7. Recording and full-clip visual QA

1. Use off-repository storage, the HUD and direct GPU recording. Prefer `VICTORY_GPU_RECORD` at 60 FPS around CQ 20, or `ddagrab` with `h264_nvenc`. Cover a stationary hold, a fixed route and a 360° pan. Analyse offline only after exit.
2. The parent decodes the full clip, deduplicates adjacent frames and masks the HUD. Use overlapping tiles and horizontal motion compensation for A-B-A and A-B-B-A, tracking skyline and canopy separately. Persistent bands also need a spatial check.
3. Pick 5–8 peaks separated by at least 1.5 seconds. Save eight consecutive distinct native 512×512 crops and a marked overview for each. The parent reviews all peaks and reuses an independent reviewer to distinguish foreground occlusion.
4. Align logs with encoder start and HUD. Check pipeline creation, HWRT and frame times. A zero-flicker claim needs two consecutive full-speed runs of about 45 seconds, roughly 2,000 or more distinct rendered frames in total and no confirmed dropouts. Report the observation window if unmet.
