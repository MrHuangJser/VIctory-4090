# VIctory-4090 documentation

[简体中文](../README.md) · [Project home](../../README_EN.md)

Start with the [launcher](launcher-guide.md), [troubleshooting](troubleshooting.md) or the [engineering journal](journal/README.md). Read the [asset policy](asset-policy.md) before contributing.

## Setup and troubleshooting

| Document | Use it for |
| --- | --- |
| [Launcher: from first setup to a reproducible run](launcher-guide.md) | Night Drive, graphics, trainer, components, HUD and headless launch |
| [Troubleshooting by symptom](troubleshooting.md) | Start with symptoms and match logs by PID |
| [Windows commit and VRAM diagnosis](windows-memory.md) | Distinguish commit, physical RAM and VRAM pressure |
| [Environment variables by source](env-switches.md) | Browse grouped literals and source references |
| [Linux and Proton: experimental notes](linux-proton.md) | Cross-build and compatibility experiments only |

## Runtime and rendering

| Document | Use it for |
| --- | --- |
| [Architecture and data flow](architecture.md) | Native execution, imports, shaders and display |
| [DLSS, FSR and frame generation](dlss.md) | Separate SR evaluation from generated presentation |
| [Ray-tracing paths and structure lifetime](fork-ray-tracing.md) | Hardware, software and acceleration structure lifetime |
| [Graphics settings: application and evidence](hidden-gfx-settings-research.md) | Application timing, presets and known regressions |
| [Loose pipeline parts and fallbacks](loose-pipelines.md) | Graphics versus compute fallbacks |
| [Wave64 on a 32-lane host](wave64-folded.md) | Wave sizes, masks and helper lanes |

## Contribution and validation

| Document | Use it for |
| --- | --- |
| [Asset policy: keep the repository for engineering](asset-policy.md) | Rule 1, allowlist and external data |
| [Test layout and acceptance](testing-layout.md) | Three test tiers, CI and common acceptance |
| [External research and visual QA](ai-research-guide.md) | Sources, safe queries and full-clip review |
| [Upscaling and frame generation: validation guide](upscaler-validation.md) | Unified SR, FG, lifecycle and negative controls |
| [Shader correctness and pressure reclamation](shader-memory-validation.md) | Synthetic shader and pressure checks |
| [Single-frame capture and replay](replay.md) | Capture one frame and identify divergent draws |

## Performance analysis and plans

| Document | Use it for |
| --- | --- |
| [CPU serial gaps: a comparison plan](cpu-serial-gap-plan.md) | S1–S5: submission, scheduling and locks |
| [GPU slow frames: isolate, replay and verify](gpu-low-frame-replay-plan.md) | G1–G5: GPU spike experiments |
| [Memory experiments on a 32 GiB host](memory-optimization-test-plan.md) | M1–M5: memory pressure experiments |
| [Unified memory audit: why copies persist](unified-memory-audit.md) | Aliasing, visibility and copy costs |
| [Resource lifetime and Linux reclaim](research/resource-retention.md) | Synthetic buffers and Linux reclaim |
| [Large modules: boundaries and acceptance](module-decomposition-plan.md) | Module boundaries and refactoring criteria |

## Journal and historical sources

| Document | Use it for |
| --- | --- |
| [Engineering journal](journal/README.md) | Continue by topic; read corrections first |
| [Historical timeline](journal/timeline.md) | Trace the original 113 entries by stable ID |
| [Historical investigation: residency and texture admission](journal/stability/2026-11-residency.md) | Separate November investigation |
| [2026-12-12 · Documentation cleanup and journal migration](journal/engineering/2026-12-12-docs.md) | Consolidation decisions, scope and checks |
| [Reading cross-device measurements](findings.md) | Interpret results by device, workload and revision |
| [Historical crash locations](crash-addresses.md) | Compare historical locations within a build |
| [Archived proposal: in-game graphics menu](native-graphics-proposal.md) | Prototype, not a feature guide |
| [Upstream archive: foxhound](README-foxhound.md) | Base fork and differences |
| [Upstream archive: fxceless](README-fxceless.md) | Implementation context and credits |

Each page links to the Chinese original. Legacy routes: [memory and RT](memory-rt-journal.md), [residency](bug-journal.md) and [combined validation](vn03e-combined.md).
