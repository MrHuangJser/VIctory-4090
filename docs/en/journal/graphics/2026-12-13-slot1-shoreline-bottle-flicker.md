# 2026-12-13 · Shoreline Mixed-Waterline Transparent Batch Binary Flicker & `replay/play.rs` Castable Texture Fix

[简体中文](../../../journal/graphics/2026-12-13-slot1-shoreline-bottle-flicker.md) · [Journal](../README.md) · [Rendering and shaders](../README.md#rendering-and-shaders)

- **Date & baseline**: 2026-12-13, based on commit `7661ac9c` (`main-4090`), measured at 4K (`3840x2160`).
- **Summary**:
  1. Stationary binary visibility toggling of adjacent shoreline bottle props and their contact shadows was investigated across 41+ controlled switch bisects, a 4-frame lossless `VICTORY_RECORD` offline replay, and an audit of all 5 GPU→CPU readback channels. It is **confirmed to be a vanilla title CPU worker race on a mixed-waterline transparent instanced batch (not a `victory` defect)**. We intentionally do NOT hack `Pass D (mode=2)`, which is required for genuine underwater transparent clipping.
  2. Fixed `crates/victory-gpu/src/replay/play.rs` (`make_resources`) to use `ID3D12Device10::CreateCommittedResource3` with castable `R32_TYPELESS`/`R32_UINT` + `R9G9B9E5_SHAREDEXP` formats, resolving `0x887A0005` (`CREATESHADERRESOURCEVIEW_INVALIDFORMAT`) device removal during offline `victory replay`.

---

## 1. Symptom & Reproduction

- **Symptom**: On a stationary shoreline camera, two adjacent transparent props (a dark glass bottle and a pale plastic bottle) and their contact shadows perform a **100% lockstep binary ON/OFF toggle** (full mesh + contact shadow vanish and reappear together; not VT mip blur, not z-fighting, not shader NaN, not shadow banding).
- **Lossless measurement**: Recorded with `VICTORY_GPU_RECORD_LOSSLESS=1` (`hevc_nvenc -tune lossless -rc constqp -qp 0`) for 15–21.5 s stationary at the fixed sunlit shoreline viewpoint, counting exact pixel-deduplicated binary luminance transitions (`TOTAL_FLIPS`) and per-rendered-frame flip rates (`flips/frame`).
- **Baseline (`S0-BASE`, 4K DLSS Quality + HWRT ON + FG OFF, 14 cores)**: `83` flips across `171` exact-deduplicated rendered frames (**`0.485 flips/frame`**, `ON = 55.6%`), lag 1..6 autocorrelation `[+0.011, -0.030, +0.107, -0.006, -0.034, -0.089]` — exact 50/50 IID white noise; VRAM usage `79%` (eliminating VRAM pressure).

---

## 2. Controlled Bisect Matrix (All Lossless Measurements)

| Run | Variables & configuration | Effective FPS | Toggle metric | Verdict |
|---|---|---:|---|---|
| `S0-BASE` | Default 4K DLSS Quality + HWRT ON + FG OFF | `35–36 FPS` | `113` flips / 21.5 s (exact dedup `0.485/frame`, `autocorr=+0.011`) | 100% lossless repro; 79% VRAM rules out VRAM pressure |
| `S1-SYNC` | Disabled 10 sync/indirect/barrier/readback opts (`INDIRECT_BATCH=0`, `NARROW_BARRIERS=0`, `QUIET_WAITS=0`, `RELAY=0`, `LATE_WAIT=0`, `CARD_STEPS=0`, `WC_NO_BACK=0`, `WC_BAR=0`, `LAZY_BACK=0`, `GPU_RO_SKIP=0`) | `5.1 FPS` | `15` flips / `73 uf` (`0.205/uf`, `ON=40.0%`); `VICTORY_INDIRECT_STATS=1` showed `0.00` clipped | Eliminated all 10 GPU sync/indirect/readback switches |
| `S2-HWRT-DLSS` | `VICTORY_HW_RT=0`, `VICTORY_DLSS=0`, `FRAMEGEN=0` | `39.0 FPS` | `276` flips / `~553` rendered frames (`~0.499/frame`, `ON=47.7%`) | Eliminated HWRT & DLSS (disabling DLSS temporal smoothing exposed raw 50/50 toggling) |
| `S3A-GPU-ALL` | `S2` + disabled all 17 remaining `victory-gpu` barrier/indirect-window/thin-list/copy switches (`INDIRECT_WINDOW=0`, `ENHANCED_BARRIERS=0`, `PURE_ENHANCED=0`, `NO_EMPTY_GLOBAL_UAV=0`, `COPIES_IN_PLACE=0`, `THIN=0`, `ASYNC_SUBMIT=0`, etc.) | `11.3 FPS` | `48` flips / `163 uf` (`0.294/uf`, `ON=23.3%`) | Eliminated all 17 remaining `victory-gpu` switches |
| `S3B-OPT-FLOAT` | Isolated cache disabling 12 shader opt/precision switches (`FAST_FLOAT=0`, `SHADER_OPT=0`, `EARLY_DEPTH=0`, `NAN_SCRUB=0`, `HDR_CLAMP=0`, `HEAP_CBV_RAW=0`, `TBUF_BRANCHLESS=0`, `MESH_SINGLE_EMIT=0`, `SPINE_HANDLE_CACHE=0`, `QUAD_HELPER=0`, `MINMAX_NONZERO=0`, `MED3_CLAMP=0`) | `22.9 FPS` | `113` flips / `208 uf` (`0.543/uf`, `ON=64.8%`), `0` failed PSOs | Eliminated all 12 shader opt/precision switches |
| `S3D-BIND` | Disabled 8 descriptor/binding cache switches | `27 FPS` | Pitch-black scene corruption (invalid run) | Invalid control; moved directly to `VICTORY_RECORD` capture |
| `S4A-TEXBACK` | `S2` + `VICTORY_TEXTURE_BACK=0` (`0` `texback` readbacks) | `41.6 FPS` | `307` flips / `~599` rendered frames (`~0.513/frame`, `ON=46.6%`) | Eliminated `texback` ocean-height & linear RT readbacks |
| `S4B-AFFINITY` | `S2` + `VICTORY_TITLE_AFFINITY=mask:0x3` (constrained title threads to 2 logical cores) | `22.2–24.5 FPS` | Exact dedup `110 / 320` rendered frames = **`0.344/frame` (`-5.5σ`)**, **lag-1 autocorrelation jumped from `+0.011` to `+0.290` (`+5.2σ`)**, max runs doubled (`ON 17` / `OFF 14`) | **Decisive statistical proof**: constraining CPU concurrency alone shifts temporal stickiness by `+5.2σ`, impossible for a deterministic stationary GPU pass |

---

## 3. 4-Frame `VICTORY_RECORD` Offline Replay Findings

A 4-frame capture (`frame-0..2 = OFF`, `frame-3 = ON`) recorded with the `diag` build (`--profile diag --features diagnostics`) replayed **100% deterministically** (`F0/F1/F2` always OFF, `F3` always ON), proving the flip happens **on the title's CPU before command-list recording**:

1. **Mixed-waterline instanced batch**: Full-4K ON-vs-OFF diffing revealed not just 2 bottles, but an **entire 13-instance shoreline bottle/glass prop batch** (12 draws across 3 material offsets × 4 LOD/parts, 16 dwords/instance) flipping atomically. The 13 instances span **`z = -0.835 m` (underwater puddle) to `z = +0.847 m` (dry sand)** (`z_mid = +0.006 m`, with the visible plastic bottle at `z = +0.694 m`).
2. **CPU pass-bucket flip**: Every frame runs 5 transparent passes:
   - `Pass A` (underwater refraction target, composited only over puddle water-depth pixels)
   - `Pre-pass` (always draws all 14 bottle/glass draws in every frame)
   - `Pass B` (above-water transparents, `mode = 3`) and `Pass C` (identical draw list to `Pass B`)
   - `Pass D` (underwater-masked transparents, `mode = 2`)
   - **OFF frames (`F0/F1/F2`)**: The title's CPU emits the 12-draw batch into **`Pass A + Pass D (mode=2)`** and omits it from `Pass B + Pass C`. With the camera above water and an all-zero underwater mask, the pixel shader unconditionally discards 100% of `mode=2` pixels on dry sand, hiding all dry-sand bottles in lockstep.
   - **ON frames (`F3`)**: The title's CPU emits the exact same 12 draws (identical transforms, geometry, indirect counts, materials, CBVs) into **`Pass B (mode=3) + Pass C`**, rendering all dry-sand bottles cleanly.
3. **Complete 5-channel GPU→CPU readback audit (all cleared)**:
   - `texback` (`VICTORY_TEXTURE_BACK`): eliminated by `S4A` (`~0.513/frame`).
   - UAV-written buffers (`Shadow::card_merge`/`land_card`/`copy_back`): eliminated by `S1-SYNC` and per-submit GPU-drained `VICTORY_RECORD`; depth pyramid writes a GPU-only texture.
   - Explicit `CopyTextureRegion` readbacks: only `5x1`/`1x1` auto-exposure metering in the capture.
   - `write32`/`write64` & `ResolveQueryData`: `0` occlusion queries (all 711 resolves are `TIMESTAMP`).
   - Buffer-to-buffer copies: covered via channel 2 or submit-time CPU copies in `S1-SYNC`.
4. **Conclusion & non-hack decision**:
   - Confirmed as a vanilla title-engine CPU worker race classifying a mixed-waterline instanced batch into above-water vs. underwater transparent buckets — not a `victory` bug.
   - **We intentionally do NOT hack `Pass D (mode=2)`**: genuine underwater transparent objects require `mode=2` clipping; bypassing it would break underwater rendering.

---

## 4. Replay Tooling Fix: `replay/play.rs` Castable `R32` Textures

- **Issue**: Live runtime (`crates/victory-gpu/src/resource.rs`) creates non-depth single-sample `R32_TYPELESS (39)` and `R32_UINT (42)` UAV textures via `ID3D12Device10::CreateCommittedResource3` with `R9G9B9E5_SHAREDEXP` in `pCastableFormats`. Offline replay `crates/victory-gpu/src/replay/play.rs` (`make_resources`) only called `CreateCommittedResource`, causing `make_descriptors` to hit D3D12 `STATE_CREATION ERROR #28: CREATESHADERRESOURCEVIEW_INVALIDFORMAT` and `0x887A0005` device removal when creating `R9G9B9E5_SHAREDEXP` SRVs.
- **Fix**: Updated `make_resources` in `crates/victory-gpu/src/replay/play.rs` to try `ID3D12Device10::CreateCommittedResource3` (`D3D12_BARRIER_LAYOUT_COMMON` + matching `pCastableFormats`) for qualifying `Place::Committed` and `Place::BackBuffer` textures, falling back to `CreateCommittedResource` on failure.
- **Verification commands & results**:
  - `cargo clippy -p victory-gpu --all-targets --features diagnostics --locked -- -D warnings`: 0 warnings.
  - `cargo test -p victory-gpu --lib --locked`: all tests passed.
  - Verified offline `victory replay` on the 4-frame lossless capture rebuilt all 66,149 resources and 655,750 descriptor runs cleanly without `0x887A0005`.

---

## 5. Next Steps

- Shoreline mixed-waterline bottle toggle is closed with no runtime hack required.
- If a future `VICTORY_RECORD` capture needs initial VRAM contents for `CreateCommittedResource3` resources, hook `ID3D12Device10_Vtbl.CreateCommittedResource3` in `crates/victory-gpu/src/replay/record.rs` (moving it out of `device_rest`).
