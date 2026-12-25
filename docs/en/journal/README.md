# Engineering journal

[简体中文](../../journal/README.md) · [Docs](../README.md) · [Project home](../../../README_EN.md)

Start with a symptom or topic. The [timeline](timeline.md) preserves the order of all 113 entries. Each ID links a new account to its original evidence in the English edition.

## Where to resume

- **R0–R3 cross-fork refactoring (native 1440p HWRT past 40 FPS & two-run live sign-off)**: [2026-12-25 R0–R3 refactoring measurements & review record](performance/2026-12-25-vodka-refactor-r0-r3.md) (native Enhanced Texture Barriers, dedicated `COMPUTE`-queue GPU detiling, `VSH5` single cache upgrade, retained `hoist_vertex_stores`, and cross-`BarrierX` coalescing; `cce3d998` Run 1 `40.36 FPS` / Run 2 `36.20 FPS` (`38.28 FPS` 2-run mean), `12,204` unique frames with `2` residual low-frequency 1-frame canopy dropouts in Run 2 and `0` character/road/texture defects).
- [Mirror TAA weights](graphics/2026-12-16-mirror-taa.md) — R14 null-weight guard; R15 merges 0.7.6 and PSO warmup; R16 covers the fork push, build and in-place update. [R17 loading worker measurements](performance/2026-12-16-vodka-pso.md).
- [Dark areas on the reflected character](graphics/2026-12-16-mirror-dark.md) — R1–R11 cover stage capture and the current-frame comparison.
- [Vodka comparison](engineering/2026-12-15-vodka-review.md) — next: matched first-run checks.
- [Night Drive · 0.0.7 public release](engineering/2026-12-14-night-drive-native.md#night-drive-007): single-file publication, first use, version verification and rollback. The same chapter retains the N1 and N2 implementation records.
- [Sidebar launchpad R3](engineering/2026-12-14-launcher-design.md#launcher-mfg-r3): review MFG download, verification and load status. The same entry retains R2’s 88 advanced options and multipliers.
- [Integer divide exception in GPU unit tests](stability/2026-12-14-gpu-ci-divide.md): WARP crashed executing the empty TLAS build. Check the actual adapter before hardware RT and verify software and hardware separately.
- **Native 1440p (HWRT on, no upscaling/FG) multi-wave optimization & strip audit (Waves 1–16)**: [2026-12-14 Native 1440p optimization & strip record](performance/2026-12-14-native-2k-40fps-optimization.md) (retains verified Waves 1–15 + `W16-1` & `W7` shader wins; strips 4 dead opt-in features plus `W16-2`/`W16-3` after 1-frame defect audit).
- [PR #2 merge review](memory/2026-12-14-pr2-wc-merge.md) · [Reservation release and write-combined memory reuse](memory/2026-12-13-wc-release.md). Follow up on streaming cost and readback.
- **HWRT `RayQuery` negative-`TMin` & subnormal extent ordering**: [2026-12-13 pure-integer `emit_sanitize_ray_desc` hardening](graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md) (0 `fcmp` / 0 `FMax`, `-0.0` canonicalization & unsigned subnormal bit ordering, verified on `dxil.dll`, hardware GPU + WARP 50-case binary32 matrix, and `VICTORY_FAST_FLOAT`).
- **Terrain VT helper-lane collapse**: [2026-12-13 `quad_active_mask` fix](graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md) (12/12 Terrain VT blocks `0` `waveActiveBallot`, far-horizon bogus `mip 0` `63 -> 0`, signed off across 2 consecutive warm lossless runs with 0 collapses and net-faster FPS).
- **Shoreline mixed-waterline bottle flicker**: [2026-12-13 shoreline transparent batch binary toggle & `replay/play.rs` castable texture fix](graphics/2026-12-13-slot1-shoreline-bottle-flicker.md) (confirmed vanilla title CPU worker race on a mixed-waterline batch, not a `victory` defect; fixed offline replay `CreateCommittedResource3`).
- **Grass terrain VT flicker**: [2026-12-13 bindless UAV enhanced barriers, RDNA2 `d16` integer image & HWRT barrier fix](graphics/2026-12-13-terrain-vt-barrier-flicker.md) (signed off across 2 consecutive lossless runs / 4,200 frames, 0 defects, 0 FPS regression).
- **Per-shader audit**: [missing join input and three offline comparisons](graphics/2026-12-13-shader-audit.md). Next, record the fallback actually selected.
- [Night headlight bands](graphics/2026-12-15-headlight-comparison.md) — next: matched scene.
- **Headlight bands**: [J113 evidence](graphics/2026-12-12-headlights.md#j113). C1 is gone. C2 improved the signpost scene; there is no matched toggle comparison for the later quad reduction.
- **Long-session freeze**: [2026-12-13 torn-fetch direct rescue & byte-granular merge hardening](stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md) · [2026-12-13 `texback::TICKETS` ↔ `xmem::PHYSICAL` deadlock fix & `hang_watch`](stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md) (see also [J112 lock order, residency and watchdog](stability/2026-12-12-freeze.md#j112)).
- **Long-play `Close()` 0x80070057**: [2026-12-13 cross-family `CopyTextureRegion` & `placed_twins` bridge](stability/2026-12-13-close-copy-invalidarg.md).
- **Documentation**: [migration and checks](engineering/2026-12-12-docs.md); [new entry rules](../../../AGENTS.md#journal-rules).

## Stability and failures

- [12-14 · Integer divide exception in GPU unit tests and WARP comparison](stability/2026-12-14-gpu-ci-divide.md)
- [2026-11 · Early residency cases](stability/2026-11-residency.md)
- [J001–J005 · Milestones 1–5: reuse, views and submission](stability/early-hwrt.md)
- [J006–J010 · Streaming crashes: acceleration structures and descriptors](stability/device-removed.md)
- [J011–J016 · Async faults: submission order and DRED](stability/async-dred.md)
- [J068–J073 · List close, UI, readback and page protection](stability/2026-12-08-runtime.md)
- [J110–J112 · Freezes, VRAM and the D16 false positive](stability/2026-12-12-freeze.md)
- [12-13 · Long-play `Close()` 0x80070057: cross-family `CopyTextureRegion` & `placed_twins` bridge](stability/2026-12-13-close-copy-invalidarg.md)
- [12-13 · `texback::TICKETS` ↔ `xmem::PHYSICAL` silent deadlock fix, `victory-send` pre-prep guard & `hang_watch`](stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md)
- [12-13 · Async copy-queue torn-fetch direct rescue, byte-granular partial-dword `victory_safe_merge`, and locked `beside` / remap hardening](stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md)
- [12-14 · Six-item audit hardening (seqlock remap pruning, `wait_fence_checked`, specialized `mid_cross` barriers & HWRT generation check)](stability/2026-12-14-codex-six-fixes-hardening.md)

## Rendering and shaders

- [12-16 · Mirror TAA: shadow cutoff and constant binding](graphics/2026-12-16-mirror-taa.md)
- [12-16 · Dark areas on the reflected character: comparing two render paths](graphics/2026-12-16-mirror-dark.md)
- [12-13 · HWRT `RayQuery` negative-`TMin` clamping and pure-integer subnormal extent ordering](graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md)
- [12-13 · Terrain Virtual Texture (VT) helper-lane `quad_active_mask` fix](graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md)
- [12-13 · `GPU_RESIDENT_MAP` ownership & initial-refresh guards, `mid_cross` copy barrier & HWRT auto-compact churn fix](graphics/2026-12-13-resident-map-cross-splice-and-hwrt-churn.md)
- [12-13 · Shoreline mixed-waterline transparent batch binary flicker & `replay/play.rs` castable texture fix](graphics/2026-12-13-slot1-shoreline-bottle-flicker.md)
- [12-13 · Grass terrain VT tile blurry↔sharp flicker: bindless UAV enhanced barriers & DLSS planes](graphics/2026-12-13-terrain-vt-barrier-flicker.md)
- [12-13 · Per-shader audit: default translation misses a missing join input](graphics/2026-12-13-shader-audit.md)
- [12-12 · Daylight shadows and character blackouts (buffer ownership corrected; visual link open)](graphics/2026-12-12-daylight-flicker.md)
- [J022–J028 · Outdoor flicker, character rendering and the launcher](graphics/early-visuals.md)
- [J049–J055 · Indoor flashes, RT state and floor regressions](graphics/2026-12-06-interiors.md)
- [J113 · Headlight bands: C1 retirement and C2 evidence](graphics/2026-12-12-headlights.md)

## Memory and VRAM

- 2026-12-14 · [PR #2: retain write-combined memory hardening and reconcile history](memory/2026-12-14-pr2-wc-merge.md)
- 2026-12-13 · [Reservation release and write-combined memory reuse](memory/2026-12-13-wc-release.md)

- [J063–J067 · Long-session commit, controls and reverts](memory/2026-12-07-commit.md)
- [J074–J078 · 32 GiB watermarks, CPU and shader costs](memory/2026-12-09-watermarks.md)
- [J096–J098 · High-speed streaming and VRAM churn](memory/2026-12-10-streaming.md)
- [J105–J109 · VRAM pressure, residency and long runs](memory/2026-12-11-pressure.md)

## Performance and scheduling

- [J017–J021 · Native 1440p baselines and research methods](performance/first-baselines.md)
- [J029–J034 · CPU 10–12D: uploads, submission and landing](performance/cpu-10-12.md)
- [2026-12-16 · VODKA PSO replay](performance/2026-12-16-vodka-pso.md)
- [J035–J040 · CPU 12E–12H: scheduling and caches](performance/cpu-12-13.md)
- [J056–J062 · Road workloads and dual-CCD scheduling](performance/2026-12-07-road.md)
- [J079–J084 · Barriers, transfers, mapping locks and GPU gaps](performance/2026-12-09-transfer.md)
- [J099–J104 · Frame pacing, foliage and write-watch](performance/2026-12-11-pacing.md)
- [12-14 · Native 1440p (HWRT on, no upscaling/FG) multi-wave optimization & strip audit (Waves 1–16)](performance/2026-12-14-native-2k-40fps-optimization.md)
- [12-25 · R0–R3 cross-fork refactoring (native Enhanced Texture Barriers, GPU detiling, single shader cache upgrade & zero-flicker sign-off)](performance/2026-12-25-vodka-refactor-r0-r3.md)

## Engineering and tools

- [J041–J048 · CPU 13, compile caches and test layout](engineering/2026-12-06-workspace.md)
- [J085–J090 · Module splits, recording and pipeline libraries](engineering/2026-12-09-modules.md)
- [J091–J095 · Draw modules and graphics settings integration](engineering/2026-12-09-launcher.md)
- [12-13 · Native GUI generic external script runtime toggle](engineering/2026-12-13-script-runtime-gui.md)
- [12-14 · Launcher review: Night Drive, built-in trainer, graphics settings and MFG components](engineering/2026-12-14-launcher-design.md)
- [12-14 · Native Night Drive launcher](engineering/2026-12-14-night-drive-native.md)
