# 2026-12-13 · HWRT `RayQuery` Negative-`TMin` Clamping and Pure-Integer Subnormal Extent Ordering

[简体中文](../../../journal/graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md) · [Journal](../README.md) · [Rendering and shaders](../README.md#rendering-and-shaders)

- **Date & baseline**: 2026-12-13, based on commit `126c34ee` (branch `rayquery-tmin-fix`), verified via code review, synthetic DXIL IR / `dxil.dll` validation, and host hardware GPU + WARP full binary32 matrix execution tests (no live title recording was run in this isolated `share` worktree; deferred to post-merge integration QA).
- **External specification**: [Microsoft DirectX-Specs — DXR 1.1 Ray Extents](https://microsoft.github.io/DirectX-Specs/d3d/Raytracing.html#ray-extents) (requires `0.0 <= TMin <= TMax`, no `NaN` endpoints, permits ordered `+Inf`, and specifies inclusive bounds at `TMin == TMax` for procedural geometry).
- **Summary**:
  1. Identified and fixed three classes of DXR 1.1 ray-extent boundary defects in `Lower::sanitize_ray_desc` (`crates/victory-shader/src/emit/rayquery.rs`): (a) dynamic `TMin < 0.0` (e.g. ray-origin bias subtraction, FP rounding, or negative sentinels) failed `fcmp oge(tmin, 0.0)` and dropped valid console rays whose Xbox RDNA2 `image_bvh[64]_intersect_ray` traversal has no hardware `tmin` operand and an exact effective hit range of `[0.0, tmax)`; (b) float `OGE`/`OLE` compares under GPU subnormal flush-to-zero (FTZ) accepted `(-subnormal, >= 0)`, `(+0.0, -subnormal)`, `(+subnormal, +0.0)`, and `(+sub_hi, +sub_lo)`, passing negative `TMin` or `TMin > TMax` to `TraceRayInline` (DXR 1.1 undefined behaviour); and (c) `-0.0` (`0x8000_0000`) was left uncanonicalized and `(+Inf, +Inf)` was rejected by `tv_fin`.
  2. Rather than copying the community patch verbatim (which retains `fcmp ord` checks vulnerable to `nnan`/driver fast-math folding that let `+qNaN` pass `SLE`, leaves `TMax = -0.0` uncanonicalized, and lacks `origin`/`dir` finiteness and non-zero direction guards), implemented **pure-integer bit-level validation and canonicalization in `emit_sanitize_ray_desc` with zero `fcmp` and zero `FMax`**, immune to FTZ and `VICTORY_FAST_FLOAT` (`0xbc` / `0x1ff`), while preserving the `TMin::Zero` fast path (saving 1 ALU op, eliminating all `fcmp`s, and removing dead pre-call float bitcasts).
  3. Added 4 externalized unit tests (`crates/victory-shader/tests/unit/emit/rayquery.rs`) covering 0-`fcmp` / 0-`binary.f32` IR assertions and `dxil.dll` validation for both `TMin::Zero` and `TMin::Value`, `opt.rs` constant folding, hardware GPU + WARP execution across a 50-case IEEE-754 binary32 matrix, and `VICTORY_FAST_FLOAT=0` / `0xbc` / `0x1ff` bit-exact and runtime parity.

---

## 1. Symptoms, Reproduction & RDNA2 Reference Semantics

- **Trigger conditions** (code review & synthetic shader reproduction): With `VICTORY_HW_RT=1`, any BVH traversal loop lifted by `rayquery.rs` into SM 6.6 `RayQuery` whose `TMin` (`TMin::Zero` or loop-invariant register `TMin::Value(tv)`) or `TMax` takes a negative finite value, `±0.0`, `±subnormal`, `±Inf`, or `±qNaN/±sNaN`.
- **Xbox RDNA2 native semantics audit** (`crates/victory-shader/src/bvh.rs:89-95, 206, 267`, `crates/victory-shader/src/emit/intersect.rs:566-569, 717-724`, `crates/victory-shader/src/emit/rayquery.rs:2908-2963`):
  - RDNA2 hardware `image_bvh_intersect_ray` / `image_bvh64_intersect_ray` **has no `tmin` operand**: box slab tests check `leave >= max(enter, 0.0) && enter < ray.extent`, triangle tests enforce `t = t_num / det >= 0.0` (returning `MISS = [+Inf, 1.0, 0.0, 0.0]` otherwise), and shader code tests `t >= tmin && t < tmax` post-hit.
  - On Xbox hardware, every non-`NaN` `tmin <= 0.0` (including `-finite`, `-0.0`, `-subnormal`, `-Inf`) paired with `tmax >= 0.0` therefore has exact effective hit interval `[0.0, tmax)` — clamping non-`NaN` negative `TMin` to `+0.0` (`0x0000_0000`) is exact RDNA2 semantic fidelity, and rejecting `tmax < 0.0` (`-subnormal`, `-finite`, `-Inf`) or any `NaN` endpoint is likewise exact.
- **Hypotheses & ruled-out alternatives**:
  - **Ruled out `FMax(tmin, 0.0)`**: Some drivers lower DXIL `FMax(0.0, -0.0)` to instructions that preserve `-0.0`, and IEEE `maxNum(NaN, 0.0)` returns `0.0`, masking `NaN` if `fcmp ord` is folded under fast-math.
  - **Ruled out `fcmp ord` + `fcmp ogt`/`ole`**: Float compares suffer from GPU subnormal FTZ (`OLE(+subnormal, +0.0)` flushes to `true`, passing `TMin > TMax` to `TraceRayInline`), and `fcmp ord` can fold under `VICTORY_FAST_FLOAT` `BINOP_FAST` (`nnan`) or driver fast-math backends.
  - **Ruled out rejecting `TMin == TMax`**: DXR 1.1 permits `0.0 <= TMin <= TMax`, and queries without `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` evaluate procedural AABBs over the inclusive interval `[TMin, TMax]`; inclusive unsigned `IULE` preserves this invariant.

---

## 2. Files, Symbols & Pure-Integer Implementation

- **`crates/victory-shader/src/emit/rayquery.rs`**:
  - Extracted pure helper `emit_sanitize_ray_desc` called by `Lower::sanitize_ray_desc`, and removed dead pre-sanitization `self.as_float(...)` bitcasts on `tmax_i32` and `TMin::Value(v)` in `Lower::emit_ray_query`.
  - **Endpoint logic (0 `fcmp`, 0 `FMax`)**:
    - `TMax`: `max_key = select(tmax_i32 == 0x8000_0000, 0, tmax_i32)` canonicalizes `-0.0 -> +0.0`; a single unsigned compare `max_ok = IULE(max_key, 0x7F80_0000)` accepts `{+0.0, canonicalized -0.0, +subnormal, +normal, +Inf}` while rejecting all `±sNaN/±qNaN`, `-subnormal`, `-normal`, and `-Inf`.
    - `TMin::Zero` (`tmin_i32 = None`) fast path: sets `safe_tmin = +0.0` directly (5 integer ALU ops + 1 `bitcast`; 1 fewer ALU op than baseline and 0 `fcmp`).
    - `TMin::Value(tv)` (`tmin_i32 = Some(tv)`): `min_not_nan = IULE(tv & 0x7FFF_FFFF, 0x7F80_0000)` rejects all `±sNaN/±qNaN`; `clamped_tmin_i32 = select(IULE(tv, 0x7F80_0000), tv, 0)` clamps `-finite`, `-0.0`, `-subnormal`, and `-Inf` to `+0.0` while preserving `+subnormal`, `+normal`, and `+Inf`; because `clamped_tmin_i32` and valid `max_key` both lie in `0x0000_0000..=0x7F80_0000`, unsigned integer order matches exact IEEE-754 real order (including subnormals and `+Inf`), checked via `in_order = IULE(clamped_tmin_i32, max_key)`.
    - Retains integer `finite` (`(bits & 0x7FFF_FFFF) < 0x7F80_0000`) and non-zero `dir_nz` checks on `origin`/`dir`; invalid rays still become the safe dummy ray (`mask = 0, origin = (0,0,0), dir = (0,0,1), tmin = tmax = +0.0`) on `!can_skip_invalid`, and miss paths preserve raw `tmax_i32` for `CommittedRayT` via `done_blk` `select` (`L7544`) and `ray_merge_blk` PHI (`L7641`).
  - **`opt.rs` & cache fingerprint audit**: `crates/victory-shader/src/emit/bitcode/opt.rs` (`f32_abs_of` `L2718-2746`, `Op::Cmp` `L3247-3289`) only folds unsigned magnitude compares when `F_NONNEG | F_FINITE` is proven across all `2^32` bit patterns, folding compile-time constants while never stripping dynamic `NaN`/subnormal guards; modifying `rayquery.rs` automatically updates `VICTORY_SHADER_SOURCE_HASH` and `VICTORY_TRANSLATOR`.
- **`crates/victory-shader/src/emit/bitcode.rs`**:
  - Added `#[cfg(test)] pub(super) fn has_float_cmp(&self) -> bool` so white-box unit tests assert 0 `fcmp` across reachable blocks.
- **`crates/victory-shader/tests/unit/emit/rayquery.rs`**:
  - `sanitize_ray_desc_emits_zero_fcmp_zero_fmax_and_validates_for_both_tmin_paths`
  - `sanitize_ray_desc_constant_folds_cleanly_in_opt`
  - `sanitize_ray_desc_binary32_matrix_on_gpu_and_warp`
  - `sanitize_ray_desc_fast_float_prod_and_all_parity`

---

## 3. Commands & Actual Results

- `cargo clippy -p victory-shader --all-targets --locked -- -D warnings`: **0 warnings**.
- `cargo test --locked -p victory-shader --lib -- rayquery`: **all passed** (including `dxil.dll` validation, hardware GPU + WARP execution across `TMin::Zero` / `TMin::Value` × 50 binary32 edge cases, and `VICTORY_FAST_FLOAT=0` / `0xbc` / `0x1ff` parity).
- `cargo xtask policy --staged`: **0 violations**.

---

## 4. Regressions, Reverts, Open Questions & Next Steps

- **Regressions & reverts**: None. The `TMin::Zero` fast path saves 1 ALU op and removes `fcmp`; touching `victory-shader` triggers one expected shader-cache rebuild.
- **Open questions & next steps**: Run unified warm-cache live HWRT QA after merging this branch with the parallel GPU/memory fixes on the main integration branch.
