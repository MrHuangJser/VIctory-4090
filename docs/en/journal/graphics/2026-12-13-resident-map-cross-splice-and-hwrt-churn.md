# 2026-12-13: `GPU_RESIDENT_MAP` Ownership & Initial-Refresh Guards, `mid_cross` Copy Barrier, and HWRT Auto-Compact Churn Fix

[简体中文](../../../journal/graphics/2026-12-13-resident-map-cross-splice-and-hwrt-churn.md) · [Journal](../README.md) · [Docs](../../README.md)

## Summary

- **Date / Baseline**: 2026-12-13, baseline commit `8022d4e6` (`main-4090`). `crates/victory-shader/` was intentionally left untouched so the warm shader cache (`VICTORY_SHADER_SOURCE_HASH`) remains 100% valid.
- **Context**: On `8022d4e6` live re-testing, character textures and writeback latency recovered (`36.7–38.7 FPS`, `BK 5.6–7.1 ms`, 0 texture flicker), while a stationary porch scene showed 1–3 frame binary dropouts of a potted palm's cast shadow (`25` flips / `4.32 s`, `87.6%` ON) alongside stationary HWRT rebuild↔compaction churn (`blas_builds +~30/s`, `compacted +~10/s`, `tbl_ups +~12/s`) and a `tlas_n % 600` logging blind spot. Code audit uncovered 6 zero-FPS-regression correctness bugs across `VICTORY_WC_NO_BACK` / `GPU_RESIDENT_MAP` / `VICTORY_CROSS_SPLICE` and `hwrt.rs`.
- **Fixes (6 Zero-FPS-Loss Correctness Bugs)**:
  1. **Bug 1B (`Shadow::drop` wiping newer shadow's `GPU_RESIDENT_MAP` entries)**: Added `gpu_resident_invalidate_owner(owner_id, lo, hi)` and switched `Shadow::drop` to it so async retirement on `victory-bury` removes only entries owned by `self.id` (or already-dropped `Weak`s) and never wipes a newer live shadow at the same VA.
  2. **Bug 1D (`mid_cross` missing `COPY`/`CLEAR_UAV` writer sync)**: Switched `op.writer`'s Enhanced Barrier in `cross::record_into` to retail-valid `D3D12_BARRIER_SYNC_ALL` + `D3D12_BARRIER_ACCESS_COMMON` (retail `D3D12Core.dll` forbids combining two write access bits on `D3D12_BUFFER_BARRIER` or pairing `SYNC_CLEAR_UNORDERED_ACCESS_VIEW` with `ACCESS_COMMON`), covering shading, `CopyBufferRegion`, and `ClearUAV` writes before cross-shadow copies.
  3. **Bug 1A (`taken == 0` initial refreshes wiping live `WC_NO_BACK` entries)**: Filtered `gpu_resident_invalidate_runs` in `Shadow::copy_stale` and `Shadow::copy_stale_lockfree` to `known == true` runs only (genuine post-initial CPU writes), preventing newly created/recycled views (`taken == 0`) from nuking live GPU-resident writers.
  4. **Bug 1C & 1E (`Step::GpuWriteResident` visibility & post-settle resident forwarding)**:
     - Marked `pre_front_written` and `SPAN_GIVEN` for `Step::GpuWriteResident` in `host/refresh.rs`.
     - Included non-carded (`WC_BAR`) `Step::GpuWriteResident` spans in `cross::collect_noncarded_reads` (keeping carded `WC_NO_BACK` excluded from CPU readbacks).
     - Preserved `GPU_RESIDENT_MAP` `CrossOp`s in `host.rs` after a settle drops `behind` to `false` (re-planning resident ops with cleared `waits`/`other_waits` instead of `cross_plan.clear()`).
  5. **Bug 2A (HWRT 5-TLAS log aliasing, `zero_host_va` & silent 0-tri fallback)**: Changed TLAS log stride from `600` (`600 % 5 == 0`) to coprime `599` to sample all 5 TLASes (including the 4,389-instance world TLAS), counted `pair[0] != 0 && pair[1] == 0` in `harvest` into `STATS[19]` with rate-limited warnings, and added `note_inactive_geom` rate-limited warnings on 0-triangle fallbacks.
  6. **Bug 2B (Stationary rebuild ↔ `drain_auto_compact` churn & exclusive lease)**: Added `should_auto_compact_new_blas(..., already_live)` so rebuilding an existing `!allow_update` BLAS at an already-live `console_va` does not re-attach `ALLOW_COMPACT`, and acquired `AsLease::try_acquire_exclusive` + re-checked `compact_seq` in `drain_auto_compact` so `CopyRTAS(COMPACT)` never races an in-place rebuild.

## Changes

| Files & Symbols | Summary |
|---|---|
| `crates/victory-gpu/src/shadow.rs` (`gpu_resident_invalidate_owner`, `Shadow::drop`, `copy_stale`, `copy_stale_lockfree`) | Owner-scoped `GPU_RESIDENT_MAP` invalidation on drop; restrict refresh invalidation to `known == true` CPU-written runs. |
| `crates/victory-gpu/src/host/cross.rs` (`collect_noncarded_reads`, `record_into`) | Track non-carded `Step::GpuWriteResident`; add `SYNC_COPY` / `SYNC_CLEAR_UNORDERED_ACCESS_VIEW` / `ACCESS_COPY_DEST` to `mid_cross` writer barrier. |
| `crates/victory-gpu/src/host/refresh.rs` (`Batch::copy_spans` paths) | Mark `pre_front_written` and `SPAN_GIVEN` for `Step::GpuWriteResident`. |
| `crates/victory-gpu/src/host.rs` (`Host::submit`) | Pass `runs` to `collect_noncarded_reads`; re-plan resident `CrossOp`s after settle when `has_gpu_resident()` is true. |
| `crates/victory-gpu/src/hwrt.rs` (`should_auto_compact_new_blas`, `harvest`, `record_tlas_build`, `record_blas_build`) | Coprime `599` TLAS log stride, `harvest` `zero_host_va` warning/counter, and `already_live` auto-compact suppression. |
| `crates/victory-gpu/tests/unit/shadow/merge_tests.rs`, `crates/victory-gpu/tests/unit/hwrt.rs` | Added `gpu_resident_invalidate_owner_preserves_newer_shadow_at_same_va` and `should_auto_compact_new_blas` unit assertions. |

## Verification Commands & Results

- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: passed, **0 warnings**.
- `cargo check -p victory-gpu --features diagnostics --locked`: passed.
- `cargo test --locked -p victory-gpu --lib -- gpu_resident_ auto_compact_selects_only_immutable_static_blases --test-threads=1`: passed.
- `codex exec -m gpt-6.3-astra --sandbox read-only`: reviewed full diff.
- `cargo xtask policy --staged`: 0 violations.
- `cargo build --release --locked -p victory`: `victory-shader` untouched; warm shader cache preserved.

## Open Items & Next Steps

- Re-test the stationary porch potted-palm scene on hardware (alongside the HWRT `RayQuery` audit) to confirm shadow stability and verify stationary `blas_builds`/`compacted`/`tbl_ups` churn drops cleanly.
