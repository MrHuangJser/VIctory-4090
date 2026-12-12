# Headlight bands: C1 retirement and C2 evidence

[简体中文](../../../journal/graphics/2026-12-12-headlights.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Freezes, VRAM and the D16 false positive](../stability/2026-12-12-freeze.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j113"></a>

## J113 · Wave 23.2 · Headlights and pixel quads

The fixed-depth C1 probe was removed. C2 makes selected branches quad-uniform. PID 15888 showed fewer repeated bands near the signs than 30136, not a same-build control. The later e8bd57f5 quad reduction was not validated by that earlier clip.

12-12 · [中文记录](../../../journal/graphics/2026-12-12-headlights.md#j113) · [J110](../stability/2026-12-12-freeze.md#j110) · [J112](../stability/2026-12-12-freeze.md#j112)

| Evidence window | What it shows |
| --- | --- |
| 15:14 · PID 28292 | Pickup at 4K with DLSS Quality. Adjacent strips each had eight troughs. Higher D16 bias did not remove the problem; the old sign-off was withdrawn. |
| C1 · PID 30136 | Fixed offset 0.003. Short bands remained near the road signs at 101.5–104 s. The temporary probe, key and dedicated test were removed. |
| C2 · PID 15888 | Native 1440p with hardware RT. At 66–68.5 s of the 68.9 s recording the seam remained but the repeated bands were much less apparent. Different views and lighting preclude a universal claim. |
| e8bd57f5 | Reduce via QuadReadAcrossX/Y and exclude candidates inside divergent parents. Regression checks address emitted instructions. A visual control still requires matching build, scene, vehicle and lights. |

<a id="source-j113"></a>

<details>
<summary>J113 · Original field notes (historical, not current defaults)</summary>

## 2026-12-12 (Wave 23.2): True Root-Cause Fix for Nighttime Headlight Striped Shadow Acne (`structure_wide_host` Zero-UB Convergent Pixel Quad-Swizzle Widening) & Full Fence Watchdog Coverage

### 1. Eliminating Hardware `D16_UNORM` Rasterizer DepthBias & Proving `SV_Depth` Software Slope Bias
- **Manual Probe A (`PID 26220`, `BIAS=200, SLOPE=8.0` on Family A) & Probe B (`PID 18624`, `ALL=1, BIAS=200, SLOPE=8.0` on Family A+B)**: Both headlight asphalt stripes AND thin lamp-pole/signpost shadows moved **`0` pixels** despite rebuilding 49 + 73 PSOs (`0` `View::Sampler` comparison warnings).
- **Exact Root Cause**: All 92 local-light (headlight) shadow-caster pixel shaders (`dsv55_famB_df4`: `D16_UNORM`, `NumRT=0`, `DepthFunc=LESS_EQUAL`, `DepthClipEnable=1`, `DepthBias=0`, `Slope=0.0`) explicitly export **`SV_Depth` (`Target::Depth`)**. Per D3D12 spec, whenever a PS writes `SV_Depth`, GPU hardware completely ignores rasterizer `DepthBias` and `SlopeScaledDepthBias`.
- Instead, those 92 PSs compute **manual software slope-scaled depth bias** inside an IGN dither branch (`v_cmpx_*` + `s_cbranch_execz`) using 3 quad-local `ds_swizzle_b32` reads (`ddx`/`ddy` -> `slope = max(|ddx|, |ddy|)` -> `SV_Depth = saturate(z0 + slope * |s1|)`). Because the branch body had `!all_lane_blocks`, `victory-shader`'s `quad_read_guarded` gated every `quadReadLaneAt` with `waveActiveBallot(true)` (which excludes pixel helper lanes in DXIL), zeroing out `ddx`/`ddy` software slope bias on `50–75%` of triangle-edge quads!
- **Causal Proof (`Probe C1`, `PID 30136`, `VICTORY_SVDEPTH_BIAS=0.003`)**: Signpost/bollard base shadows visibly detached and 0–8m near-field stripes cleared, while 10–20m far grazing ripples survived (matching the $d^2$ texel-footprint signature of missing software slope bias).

### 2. Spec-Legal Zero-UB Fix (`structure_wide_host`, Default ON via `VICTORY_QUAD_HELPER`)
- **Files**: `crates/victory-shader/src/emit/{mod.rs, lower.rs, lower/analysis.rs}`, `crates/victory-shader/tests/unit/emit/mod.rs`, `crates/victory-gpu/src/{pipeline/host.rs, shader_cache.rs, host.rs, host/buffers.rs, sync_util.rs}`, `crates/victory-gpu/tests/unit/{pipeline/host.rs, shader_cache.rs}`.
- Removed the ineffective `D16_UNORM` rasterizer bias code from `pipeline/host.rs` and the temporary `VICTORY_SVDEPTH_BIAS` probe.
- Added `pixel_quad_host_branches` + `all_host_lane_blocks` in `emit/lower/analysis.rs`: widens pure-ALU, non-loop, `wave_any`-known pixel branches containing quad-local `ds_swizzle_b32`/quad-DPP via existing `structure::structure_wide_host` into **wave-uniform `dx.op.waveAllTrue` convergent blocks**. All 4 quad lanes (covered + helper + dithered-out) execute in 100% convergent lockstep with exact RDNA2 `EXEC` predication — **zero inactive-lane `QuadReadLaneAt` UB per Microsoft HLSL spec**, zero sun-glare NaNs, and zero side-effect/loop shaders touched.
- Wrapped the remaining 4 bare `WaitForSingleObject(..., INFINITE)` sites (`host.rs:4272, 8554`, `host/buffers.rs:1180`, `sync_util.rs:70`) with `wait_event_watchdog`.

### 3. Live Manual Verification (`PID 15888`, `manual-night-headlight_probeC2_20261212-1822.mp4`, 2× Native Zoom)
- **0–8m near-field & 10–20m far grazing asphalt/curb/dirt**: **`0%` stripes** (even clearing the 3–4 far ripples that survived `Probe C1 +0.003`).
- **Contact shadows**: `5 5` signpost, square lamp pole, curb, tires, and pedestrians **100% flush** (`0` peter-panning).
- **Stability & Perf**: `0` errors, `0` watchdog stalls, `0` bloom/NaN artifacts, `34.1–40.6 FPS`.
- **Targeted Pre-Commit Gate**: `quad_helper` (`dxil.dll`-validated) pass, `shader_cache::tests::every_switch` pass, `clippy -p victory-shader -p victory-gpu --lib --tests --locked -- -D warnings` (`0` warnings), `cargo xtask policy --staged` pass.

### 4. Independent recording check, 2026-12-12 18:22 UTC+8 — improvement in this clip, not a general sign-off

- Matched the renamed 18:22 C2 clip to `102031-15888` by configuration, creation time (18:21:02.893 vs encoder start 18:21:02.611) and HUD, not the earlier 17:58 recording. Native 1440p, HWRT, `VICTORY_QUAD_HELPER=1`, no SV-depth override in the header. In the comparable 17:58 C1 clip (`095544-30136`), the header specified `VICTORY_SVDEPTH_BIAS=0.003`. The current `4b2412b6` default postdates the recording. No title launch or rendering changes by this review.
- Offline only: `ffprobe` and `ffmpeg` decoded all 4,134 frames (60 Hz HEVC, 68.9 s). Luma-change deduplication on 384×216 RGB, excluding the HUD region, retained an estimated 2,269 distinct frames, including 1,000 from 00:40 onward. Checked overlapping tiles for 1/2-frame reversals after horizontal motion compensation, including the horizon and road. Seven native 8-frame peak strips: late peaks at 52.88/60.78/65.60 s follow parked cars and pedestrians, an oncoming car and road markings. Also scanned vertical profiles at native row spacing and reviewed six spatial peaks. Neither method alone proves absence of persistent stripes.
- The primary and independent visual reviews agree: the series of dark rungs is much less apparent at the paired route signs and palm island. At 101.5–104 s in C1, multiple short bands lie on both sides of the road seam. At 66–68.5 s in C2 the seam remains but those rows are not apparent. Across six samples per clip, detrended row-luma RMS just beyond the seam (234×70 px, 3- vs 15-row means) was 1.67–1.82 vs 0.22–0.28 on an 8-bit scale. Brightness, viewpoint and traffic differ. No comparable moving ladder pattern seen across the C2 painted crossing or turn. Capture-relative 40 s to end: 28 performance summaries, median ≈34 FPS, no logged errors or failed presents; these are not visual criteria.
- **C1 removal check, 2026-12-12 18:35.** The temporary C1 prototype appears in the saved working diff, but the non-Markdown HEAD search and live crates/apps/scripts search find no C1 switch, output bias injection, cache entries or dedicated test. Ordinary depth export remains. At inspection the 18:31 release and runner matched by SHA-256 with the C2 name only; the 13:01 launcher contained neither name. C2 defaults on in `emit/mod.rs`. No game launch or renderer edits.
- This evidence supports a scene-specific improvement. It does not establish which shader took the widened path, guarantee helper semantics or demonstrate parity on the original 4K DLSS pickup scene. A matched same-build off/on comparison would isolate the switch. Review changes confined to this journal. Journal-only policy passed; tree policy still reports the existing loader issue.

### 5. Codex Review Hardening (P1 SM 6.6 Helper-Lane `quadOp` + P2 Exact Quad Predicate)
- **P1 Fixed (`crates/victory-shader/src/emit/lower.rs:6139`, `analysis.rs:145`)**: In SM 6.6 pixel shaders (without SM 6.7 `[WaveOpsIncludeHelperLanes]`), `dx.op.waveAllTrue` / `dx.op.waveAnyTrue` exclude helper lanes and return spec-undefined values on helper lanes. `wave_wide` for `host_wide` pixel branches now lowers the branch condition via SM 6.0+ **`dx.op.quadOp.i32` (`QuadReadAcrossX` + `QuadReadAcrossY`)**, which includes helper lanes by spec and produces a bit-identical quad-uniform boolean across all 4 quad lanes; `pixel_quad_host_branches` also iteratively prunes any candidate nested inside an unwidened per-lane branch so `quadOp.i32` always executes in quad-uniform control flow.
- **P2 Fixed (`crates/victory-shader/src/emit/lower/analysis.rs:68`)**: Aligned `is_quad_swizzle` verbatim with `lower.rs` (`ds_swizzle_b32` quad-permute `offset & 0x8000 != 0` OR bitmode quad-local `offset & 0x1C == 0x1C && offset & 0x380 == 0 && (offset >> 10) & 0x1F < 4`; DPP restricted to `Dpp::Row { ctrl: 0..=0xFF, .. }`, excluding non-quad DPP8 and row shifts).
- **Verified**: `cargo test --locked -p victory-shader --lib -- quad_helper` (`2 passed`, `dxil.dll`-validated, asserts `dx.op.quadOp.i32` and zero `waveAllTrue`/`waveAnyTrue`/`waveActiveBallot`/`isHelperLane`, plus bitmode `0x041F` match and non-quad DPP `0x101` rejection), `cargo clippy -p victory-shader --lib --tests --locked -- -D warnings` (`0` warnings).

</details>
