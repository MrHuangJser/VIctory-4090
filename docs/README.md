# VIctory-4090 Documentation Index

> Back to project home: **[README.md (简体中文)](../README.md)** | **[README_EN.md (English)](../README_EN.md)**

All tracked documentation in `docs/` obeys **Rule #1** ([asset-policy.md](asset-policy.md)): zero copyrighted game assets, executable bytes, shader disassembly, dumps, screenshots, or machine-local paths.

---

## 1. User Guides & Configuration

| Document | Description |
| --- | --- |
| [launcher-guide.md](launcher-guide.md) | 原生双语 GUI 启动器完整图解操作指南（简体中文，含 4 标签页说明与推荐配置） |
| [launcher-guide_en.md](launcher-guide_en.md) | Illustrated Native GUI Launcher walkthrough (English, 4-tab guide & hardware presets) |
| [env-switches.md](env-switches.md) | Complete `VICTORY_*` environment switches & built-in production defaults reference |
| [troubleshooting.md](troubleshooting.md) | Common startup, controller, DLSS/FG, and visual troubleshooting guide |
| [windows-memory.md](windows-memory.md) | Memory & VRAM troubleshooting for 32 GB RAM / 8 GB VRAM Windows hosts |
| [linux-proton.md](linux-proton.md) | Experimental Linux / Proton cross-compilation notes |

## 2. Architecture & Core Subsystems

| Document | Description |
| --- | --- |
| [architecture.md](architecture.md) | Cross-crate architecture, execution data flow, and console import resolution |
| [loose-pipelines.md](loose-pipelines.md) | Loose-part pipelines handed over by the title (`0x1c8` and `0x218`) |
| [wave64-folded.md](wave64-folded.md) | Running Wave64 shader programs on 32-lane hosts (two console lanes per host lane) |
| [replay.md](replay.md) | Recording a single frame and replaying it offline (`diagnostics` build) |
| [module-decomposition-plan.md](module-decomposition-plan.md) | Large-file decomposition and module reuse plan |

## 3. Graphics, DLSS, Ray Tracing & Validation

| Document | Description |
| --- | --- |
| [dlss.md](dlss.md) | DLSS Super Resolution, Frame Generation, and NVIDIA Streamline integration |
| [fork-ray-tracing.md](fork-ray-tracing.md) | Ray tracing architecture, DXR 1.1 HWRT, and ambient light estimate |
| [upscaler-validation.md](upscaler-validation.md) | Deterministic DLSS Super Resolution validation harness |
| [vn03e-combined.md](vn03e-combined.md) | Combined Super Resolution and Frame Generation validation |
| [shader-memory-validation.md](shader-memory-validation.md) | Synthetic shader correctness and memory-pressure reclamation tests |
| [native-graphics-proposal.md](native-graphics-proposal.md) | Upstream Native Graphics controls design proposal |
| [hidden-gfx-settings-research.md](hidden-gfx-settings-research.md) | Hidden graphics settings research and implementation plan |

## 4. Policy, Testing & Contributor Standards

| Document | Description |
| --- | --- |
| [asset-policy.md](asset-policy.md) | **Rule #1** — zero-asset repository policy and `cargo xtask policy` enforcement |
| [testing-layout.md](testing-layout.md) | Mandatory 3-tier workspace test separation standard (`src/` production-only + `<crate>/tests/unit/`) |
| [ai-research-guide.md](ai-research-guide.md) | External spec lookup matrix, sanitized search rules, and video/visual QA workflow |

## 5. Engineering Journals, Audits & Optimization Plans

| Document | Description |
| --- | --- |
| [memory-rt-journal.md](memory-rt-journal.md) | Primary VIctory-4090 engineering journal: 32 GB RAM, DXR 1.1 HWRT, and Wave-by-Wave performance logs |
| [bug-journal.md](bug-journal.md) | Historical GPU residency bug investigation journal |
| [findings.md](findings.md) | Cross-GPU hardware measurements (RX 7900 XTX, RTX 5070 Ti Laptop, RTX 5080, RTX 5090 D) |
| [crash-addresses.md](crash-addresses.md) | Known crash stops indexed by offset |
| [unified-memory-audit.md](unified-memory-audit.md) | Audit: the road to a console-level experience |
| [memory-optimization-test-plan.md](memory-optimization-test-plan.md) | 32 GiB memory budget, commit-cliff optimization & 3-tier fast screening test plan |
| [cpu-serial-gap-plan.md](cpu-serial-gap-plan.md) | CPU serial gap (`lane_wait`) deep optimization & offline/live test plan |
| [gpu-low-frame-replay-plan.md](gpu-low-frame-replay-plan.md) | Rotation low-frame GPU frame-time optimization & offline replay plan |
| [research/resource-retention.md](research/resource-retention.md) | D3D12 resource lifetime and Linux reclaim research |

## 6. Upstream & Historical Archives

| Document | Description |
| --- | --- |
| [README-foxhound.md](README-foxhound.md) | Archived upstream `readmet3xt-lab/foxhound` README (historical context) |
| [README-fxceless.md](README-fxceless.md) | Archived upstream `fxceless/victory-fork` README (historical context) |
