# 2026-12-13 · Terrain Virtual Texture (VT) Helper-Lane `quad_active_mask` Fix

[简体中文](../../../journal/graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md) · [Journal](../README.md) · [Rendering and shaders](../README.md#rendering-and-shaders)

- **Date & baseline**: 2026-12-13, based on commit `7963ba07` (`main-4090`), measured at 4K (`3840x2160`) DLSS Quality + HWRT ON + FG OFF.
- **Summary**:
  1. Root-caused and fixed stationary and panning left-side Terrain Virtual Texture (VT) rectangular tile mip-collapse and sharp↔blur popping: `quad_read_guarded` in `crates/victory-shader/src/emit/lower.rs` used SM 6.6 `WaveActiveBallot(true)` inside divergent pixel branches containing memory loads/stores. By DXIL spec, `WaveActiveBallot` always zeroes pixel helper lanes, forcing `ddx/ddy = 0` and `mip = 0` on every 2×2 edge quad, flooding the 25-tile/frame physical VT atlas baker with bogus far-horizon `mip 0` requests and starving/evicting near-camera terrain tiles.
  2. Implemented spec-compliant SM 6.0 top-level quad-uniform 4-bit active masks (`quad_active_mask`, `M(d) == 0b1111`) in `crates/victory-shader/src/emit/lower/analysis.rs` and `crates/victory-shader/src/emit/lower.rs`, combined with `res.waterfall.compares` statically-dead edge filtering and O(1) Euler-tour dominance queries. All 12/12 Terrain VT sampling and feedback blocks dropped to `0` `waveActiveBallot`, bogus far-horizon `mip 0` requests plunged `63 -> 0` (100% eliminated), and total unique VT tile requests dropped `126 -> 26` (5× reduction).
  3. Verified across two consecutive 100%-warm full-speed lossless (`cq=0`) live runs (Run 2 + Run 3 totaling **`2,145`** warm unique rendered frames; `2,570` including Run 1): left-side terrain is 100% razor-sharp with `0` VT tile collapses, `0` non-Streamline errors, and net **`+1.5` to `+2.3 FPS` / `-2.5 ms` GPU speedup** (Run 2 `35.2–37.3 FPS` / `gpu_busy 24.0–25.4 ms`, Run 3 `36.6–37.9 FPS` / `gpu_busy 23.6–24.5 ms` vs. baseline `34.7–35.6 FPS` / `26.2–27.0 ms`).

---

## 1. Symptom & Reproduction

- **Symptom**: In 4K DLSS Quality + HWRT ON + FG OFF lossless recordings (`VICTORY_GPU_RECORD_LOSSLESS=1`), axis-aligned rectangular Terrain VT tiles on the left half of the shoreline viewpoint collapsed to flat muddy-tan low-mip smears while 3D grass tufts on top remained razor-sharp:
  - `FAR_LEFT` (`4K x=0..600, y=1040..1500`, sharp rectangular seam at `x≈560`): collapsed for the entire 21.5 s clip (`Sobel 19–20`).
  - `T7_4` (`4K x=650..1100, y=660..1120`): oscillated across 4 runs (`SHARP 10.78 s [sob 28–31]` → 1-frame drop to `BLUR 2.32 s [sob 15–17, ×1.94]` → brief `SHARP 9f` bounce → `BLUR 8.25 s`).
- **Ruled out**: Across all 8 existing lossless experiments covering 41+ switches (`S1-SYNC`, `S2-HWRT-DLSS`, `S3A-GPU-ALL`, `S3B-OPT-FLOAT`, `S4A-TEXBACK`, `S4B-AFFINITY`, and per-submit GPU-drained `VICTORY_RECORD`), every run reproduced the exact same collapsed `FAR_LEFT` and `T7_4` tiles, ruling out GPU sync/barriers, DLSS, HWRT, shader opt flags, readbacks, and CPU affinity.

---

## 2. Offline 2-Frame Capture Root-Cause Proof

A 2-frame lossless `VICTORY_RECORD` capture recorded with the `diag` build captured both the collapsed tile (`300,1200`) and adjacent sharp terrain (`500,1920`) across the seam on the same frame:

1. **VT feedback & atlas pipeline**: A 1/16th-screen feedback UAV (`240×135 R32_UINT`) scatters and compacts requests into a 25-tile/frame baker writing 3 × `5808×5808 BC1_UNORM` physical atlases (`484` physical slots) and updating the `256×256 R16_UINT 6-mip` indirection table.
2. **`WaveActiveBallot` zeroing pixel helper lanes in `quad_read_guarded`**:
   - All 6 Terrain G-Buffer pixel shaders compute VT mip inside a per-pixel branch containing buffer/texture loads and stores (both for sampling the indirection table and for writing the feedback UAV).
   - Because the branch body has memory side effects, `pixel_quad_host_branches` (pure-ALU widening) skips it; `quad_read_guarded` (`crates/victory-shader/src/emit/lower.rs`) fell back to `dx.op.waveActiveBallot(true)`.
   - Per Microsoft's DirectX SM 6.6 specification, `WaveActiveBallot` always clears helper-lane bits to `0` even when all 4 lanes of the 2×2 quad (covered + helper) entered the branch together. Every edge quad with any helper lane falsely substituted self, yielding `du/dx = 0, du/dy = 0 -> log2(0) = -inf -> mip = 0`.
3. **Binary proof (raw `240×135 R32_UINT` feedback UAV dump)**:
   - Far horizon (`y < 60`, true mip `3..5`) requested **`63`–`64` unique `mip 0` tiles** across just `115`–`117` scattered edge pixels (`1.8 px/tile`), accounting for **`84.2%`** of all `mip 0` requests.
   - Because the feedback pixel jitter rotates across each `16×16` block every frame, a fresh wave of `64+` bogus far-horizon `mip 0` tiles saturated the 25-tile/frame baker nonstop even while stationary, starving/evicting near-camera tiles (only `6` mapped `mip 0` tiles remained in the indirection table).

---

## 3. Fix Architecture & Code Review

### Key Changes

- **`crates/victory-shader/src/emit/lower/analysis.rs`**:
  - Added `QuadMaskSource` (`All` / `Branch { branch, taken }` / `Fallback`), `QuadMaskPlan`, and `pixel_quad_mask_plan(p, st, res, order, rpo)`.
  - **Strict SM 6.0 quad-uniform compliance**: Emits `QuadReadLaneAt` 4-bit masks ONLY at **top-level quad-uniform branches** (`source[d] == QuadMaskSource::All`, `M(d) == 0b1111`), guaranteeing all 4 quad lanes are active when `QuadReadLaneAt` executes. Nested divergent arms, multi-arm cross-merges (`a || b`), and divergent loops cleanly fall back to `waveActiveBallot`; reconverged joins inside a top-level branch automatically restore the top-level mask.
  - **Waterfall dead-edge evaluation**: Passes `res: &crate::resource::Resources`, collects `Atom::Lane` values forced statically `true` by `res.waterfall.compares`, and uses memoized `eval_const_bool` to omit statically-dead edges on non-wide constant/waterfall branches when building `succ` (unlocking all 6/6 Terrain VT sampling blocks containing bindless waterfall self-edges) while preserving live capped loop back-edges.
  - **O(1) dominance queries**: Precomputes dominator-tree Euler-tour intervals `(tin, tout)` to avoid linear `idom` walks inside the block × branch loop.
- **`crates/victory-shader/src/emit/lower.rs`**:
  - Invokes `pixel_quad_mask_plan` in `Lower::run` when `self.s.pixel && super::quad_helper_on()` (covered by existing `VICTORY_QUAD_HELPER` toggle and automatic `VICTORY_TRANSLATOR` source-hash cache invalidation).
  - Emits 4× `quadReadLaneAt.i32` -> 4-bit `m_t` and `m_f = m_t ^ 0b1111` right before `Term::CondBr(cond, t, f)` in `emit_quad_branch_masks(b, cond, taken != orig_taken)` (preserving exact polarity under negated-atom swaps).
  - Uses a 2-op constant-lane fast path `(mask & (1 << k)) != 0` in `quad_read_guarded` (zero `waveGetLaneIndex`, zero `waveActiveBallot`) and `(mask >> pick) & 1 != 0` for varying lanes.
- **Unit tests (`crates/victory-shader/tests/unit/emit/mod.rs`)**:
  - Added `quad_active_mask_replaces_wave_ballot_in_non_pure_divergent_branch_and_validates` (non-pure divergent branch, `dxil.dll` validation, `0` `waveActiveBallot` when enabled, fallback when `VICTORY_QUAD_HELPER=0`).
  - Added `quad_active_mask_nested_if_restores_outer_mask_and_falls_back_on_loops` (nested divergent arm fallback, outer reconverged join restore, real divergent loop fallback, and statically-dead `Bool::TRUE` self-loop acceptance).

### Independent Review (`codex exec -m gpt-6.3-astra`)

- First pass caught P1 (potential inactive-lane contamination in nested `QuadReadLaneAt`) and P2 (O(N³) dominance walks). After restricting mask emission strictly to top-level `QuadMaskSource::All` branches and switching to O(1) Euler-tour dominance intervals, final review returned **0 P0 / 0 P1** (confirming both waterfall constant-folding and quad-uniform mask emission are sound).

---

## 4. Offline & Live Verification Results

### Unit Tests & Static Gates

- `cargo test --locked -p victory-shader --lib -- quad_`: **10 passed, 0 failed**.
- `cargo clippy -p victory-shader --all-targets --locked -- -D warnings`: **0 warnings**.

### Offline 2-Frame Replay Proof

- Retranslated all `1337/1337` shaders; `1141/1152` pipelines created with **0 refusals**.
- **12/12 Terrain VT blocks** across all 6 Terrain G-Buffer pixel shaders (6 sampling + 6 feedback) dropped to **`0` `waveActiveBallot`** and **`0` `waveGetLaneIndex`**.
- Far-horizon (`y < 60`) bogus `mip 0` feedback requests dropped **`63` tiles (`115` px) → `0` (100.0% eliminated)**, far-horizon `mip 1` dropped `21` → `1` tile (`y=59` ridge boundary), and total unique VT tile requests across the 4K screen dropped **`126` → `26` (5× reduction)**, fitting the 25-tile/frame baker in a single frame while preserving all `7` solid near-camera `mip 0` tiles.

### Live Full-Speed Lossless Verification (4K DLSS Quality + HWRT ON + FG OFF + `VICTORY_GPU_RECORD_LOSSLESS=1`, 25s stationary + 10s left-right pan)

| Run | Cache state | Unique rendered frames | `FAR_LEFT` Sobel | `T7_4` Sobel | Left-half collapses (208 tiles) | Steady FPS / `gpu_busy` | Non-Streamline errors |
|---|---|---:|---|---|---:|---|---:|
| Baseline (`7661ac9c`) | Warm | `1,290` video frames | `19–20` (collapsed) | `15–31` (4-run collapse) | Persistent collapse | `34.7–35.6` / `26.2–27.0 ms` | `0` |
| Run 1 | Cold-boot -> warm steady | `399+` stationary unique | `mean 111.0` (×5.5) | `mean 97.9` (×4.0) | **`0`** | `35.5–35.9` (peak `37.4`) / `22.2–25.3 ms` | `0` |
| Run 2 | 100% warm | `1,182` (800 stat + 382 pan) | `mean 110.8` (`mj=1`) | `mean 98.3` (`mj=1`) | **`0 / 208`** | `35.2–37.3` / `24.0–25.4 ms` | `0` |
| Run 3 | 100% warm | `963` (603 stat + 360 pan) | `mean 114.4` (`mj=1`, ×5.7) | `mean 99.3` (`mj=1`) | **`0 / 208`** | **`36.6–37.9`** / **`23.6–24.5 ms`** | `0` |

- **Two-consecutive-warm-run sign-off (Run 2 + Run 3)**: **`2,145`** total unique rendered frames (`1,182 + 963`) with **`0` VT tile collapses, `0` visual artifacts, and `0` non-Streamline errors**; all 6 target terrain VT tiles (`FAR_LEFT_300/200`, `T7_4`, `T8_4`, `T9_1`, `T10_2`) locked at `max_1f_jump = 1`, with pan-window left-half mean Sobel `99.8–100.9`.

---

## 5. Open Issues & Next Steps

- Terrain VT helper-lane `mip 0` feedback flood and left-side tile collapse are fully resolved, with net-faster rendering performance (`+1.5` to `+2.3 FPS` / `-2.5 ms` `gpu_busy` from eliminating redundant physical atlas bakes and `waveActiveBallot` overhead).
- Verified through unit tests, Clippy, Codex review, asset policy, and two-consecutive-warm-run lossless QA; committed locally.
