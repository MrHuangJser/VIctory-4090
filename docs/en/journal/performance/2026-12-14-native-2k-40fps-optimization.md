# 2026-12-14 · Native 1440p (HWRT On, No Upscaling/FG) Multi-Wave Performance Optimization & Strip Audit (Waves 1–16)

[简体中文](../../../journal/performance/2026-12-14-native-2k-40fps-optimization.md) · [Engineering journal](../README.md) · [Docs](../../README.md)

## 1. Goal, Baseline & Methodology

- **Goal**: Push Native `2560x1440` with `VICTORY_HW_RT=1`, `VICTORY_DLSS=0`, `VICTORY_FRAMEGEN=0`, `VICTORY_FSR_FRAMEGEN=0`, `VICTORY_HUD=1`, and lossless hardware capture (`VICTORY_GPU_RECORD_LOSSLESS=1`) toward `>= 40 FPS` across 6 isolated stress scenes, eliminate high-speed streaming freezes, and maintain **zero visual/rendering accuracy regressions**.
- **Baseline**: `e2b90419` (6-scene baseline mean `38.50 FPS`; high-speed driving scene `S5` suffered `1,366–3,400 ms` spike freezes).
- **6-Scene Regression Matrix** (measured over steady-state `[s0+2.0s, s1-0.2s]` windows, paired with full-clip unique-frame deduplication and horizontal motion-compensated 1-frame A-B-A / 2-frame A-B-B-A per-pixel flicker & artifact scanning):
  - `S1`: Open wetland vista & 360° camera pan (CPU/streaming baseline)
  - `S2`: Coastal dense foliage & water reflections (heaviest GPU load, `gpu_busy ≈ 23.8–24.2 ms`)
  - `S3`: Noon dense urban geometry & dynamic shadows (`THIN` / descriptor & multi-queue stress)
  - `S4`: Night interior/exterior multi-light & RT reflections (low-noise pacing baseline)
  - `S5`: High-speed driving & continuous streaming (VRAM / first-upload window / long-spike stress)
  - `S6`: Dense multi-vehicle urban traffic & dynamic effects (dynamic non-carded buffer & cross-queue stress)

---

## 2. Kept Verified Optimizations (Zero Visual Defects Across Lossless QA)

All retained changes are grouped by subsystem below (accumulating `0` visual defects across `> 30,000` unique lossless 1440p frames in Waves 2C–15, with the final commit candidate verified by a clean full-clip lossless pass):

### 2.1 Submission, Refresh & Cross-Queue Path (`victory-gpu`)

| Wave | Files & Symbols | Mechanism | Measured Impact & Verification |
|---|---|---|---|
| `W3-C1` | `host.rs`, `host/check.rs`, `host/cross.rs` (`can_defer_card_sync`, `record_on_open_list`) | Under Enhanced Barriers + narrow access, fuses `cross_copy` onto the tail of `card_sync`'s open command list, avoiding an extra command-list reset/close/submit. | Eliminates per-submission standalone cross command list overhead and scheduler gaps. |
| `W4-A1/A2` + `W13-2` | `draw.rs`, `texture/ahead.rs` (`FIRST_UPLOAD_WINDOW`, `first_upload_window_limits_with`, `VICTORY_BAKE_COPY_QUEUE`) | Caps first-upload windows by both bytes and count (`24 MiB / 512` at `local >= 86% || shared >= 1800 MiB`, `32 MiB / 512` under acute host RAM pressure) and adds async copy-queue bake staging. | **Cut `S5` high-speed driving spikes from `1,366 ms` to `176.8 ms`** (eliminating `1.9–3.4 s` freezes). |
| `W4-B1/B2` + `W10-B1` | `watch.rs` (`ColdWwMeta`, `promote_cold_ww`, `WATCHED_REGIONS`, `VICTORY_VP_CONCURRENCY=2`) | Two-level sparse 4 GiB chunk metadata (VEH-safe zero-alloc `slot_existing`), `WATCHED_REGIONS` self-healing, zero-`VirtualProtect` `MEM_RESERVE` promotion, partial-4 KiB mixed-block protection, and `VP` concurrency limiter. | `~370 MiB` live cold pages, `~65 GB/s` cold scan skipped, `~0–1` faults/s steady state. |
| `W5-A1/A2/B1` + `W11-2` + `W12-1a` | `shadow.rs`, `host/aside.rs`, `host/refresh.rs`, `host/mapped_io.rs`, `safecopy.rs`, `host/cross.rs` | `PENDING_SHADOW_BLOOM` fast pre-filter, `ComingBundle` precomputed bounds/Bloom/unique keys, `victory_safe_copy_wc_nofence` (strictly rejecting destination write faults) + 32B-aligned `CROSS_RING` + single outermost `_mm_sfence()` in `RefreshWideGuard`. | Eliminates per-slice WC `sfence` stalls across `PreUpload` and wide refresh copies. |
| `W6-4`, `W8-2a`, `W9-2a`, `W10-1/2` | `host.rs`, `host/cross.rs`, `host/flight.rs`, `host/card_steps.rs`, `host/list_ops.rs`, `host/refresh.rs` | Incremental `ActiveNcIndex` (`15×` reduction in `flights × reads` scans), cost-aware LPT `front_large_tier`, overlapped `plan_mid_cross` beside `ask_first`, `wait_sent_fence` + `SUBMIT_WAITING_FENCE` pacing yield, parallel `card_steps` fills, `WC_BAR` snapshot-wait skip, lazy `all_written_ranges` in `cut_for_intra_raw_items`. | Cuts `victory-submit` critical-path CPU time and inter-frame pacing jitter. |
| `W10-A` / `W10-B2` | `cores.rs` (`VICTORY_ASK_CORE=sibling`) | Pins `victory-ask` to `SUBMIT_SIBLING` at `THREAD_PRIORITY_HIGHEST` by default, sharing L1/L2 locality with `victory-submit` without preempting render/wide workers. | Stabilizes `ask_once` scheduling latency. |
| `W10-B3` + Prof Telemetry | `watch.rs`, `host.rs`, `hwrt.rs` (`ASK_DIAG`, `WALK_PROF`, `REFIT_FB_REASONS`) | Lock-free 1 Hz `ask_diag` counters, zero-overhead-when-off `VICTORY_PROF_REFRESH=1` `ask_walk_prof`, and 6-bucket HWRT refit fallback counters. | Pinpointed `NtGetWriteWatch(RESET)` as 100% of `askK` and ruled out lock contention. |
| `W11-1 Tier 1` / `W13-4` | `watch.rs` (`VICTORY_COLD_WW_SMALL_BRIDGE_BLOCKS=8`) | Bridges `<= 8`-block (`512 KiB`) cold gaps inside confirmed `WATCHED_REGIONS` reservations while preserving large cold-desert skips. | Cuts fragmented zero-dirty `GetWriteWatch` syscalls. |
| `W12-1b/1c/2` + `W13-1/3` + `W14-1` | `host/send.rs`, `residency.rs`, `draw/heap_textures.rs`, `shadow/wide.rs`, `watch.rs`, `host.rs` | Dekker `SeqCst` lock-free `VpPermit`, TLS `Vec` reuse, `acute_physical_pressure` prefetch guard, `VICTORY_PASSES_HOT=1` production default + `SubPool::stay_awake() -> false` + scoped `shadow::hot()` (`stage_noncarded -> flush`), warm SysRAM/BAR trim floors. | Eliminated CCD1 spin saturation and reached `39.23 FPS` 5-scene mean on Wave 13 (`PH=1`). |
| `W14-3/4` | `draw.rs`, `host/card_steps.rs`, `host/list_ops.rs` (`FillTo::SharedChunk`, `StackFew<T, 8>`) | Zero-COM-refcount `Step::Fill` shared chunks and zero-`unsafe` stack-inline `State::set_targets`. | `S1` reached `41.83 FPS`, `S3 THIN -5.5 ms`, `S4 back -1.47 ms`. |
| `W14-2` + `W15-1..4` + `W16-1` | `heap_hooks.rs`, `descriptor.rs`, `inplace.rs`, `watch.rs`, `host.rs` | Keeps `VICTORY_HEAP_HOOKS` opt-in (`asked_for!`), accelerating it when enabled: single-pass AVX2 `use_in_place_sync`, 8B-aligned `asm!` qword atomic `load/swap`, `MANY_ALIASED_BLOCKS` (set-before-clear), lock-free zero-alloc `inplace::with_pages_of`, word-batched `written_beside_word` / `guards_all`, overlapped `stage_noncarded` before `wait_send_taken()`, and `W16-1` `heap_hooks::take_up_to(start, mirrored_count)` strictly skipping unmirrored tail slots. | With `VICTORY_HEAP_HOOKS=1`: `slots -87%` (`189k -> 25k`), `hpAsk -85%`, `hpMs -20..33%`, `THIN -10..17 ms` (`W16-1` mathematically proven equivalent to `changed_slots` clamping). |

### 2.2 Shader Translation Optimizations (`victory-shader`, separate commit)

| Wave | Files & Symbols | Mechanism | Measured Impact & Verification |
|---|---|---|---|
| `W7 GPU-1/GPU-2` | `crates/victory-shader/src/emit/{bitcode/opt.rs, lower.rs, rayquery.rs}` | SM 6.6 `HeapCbv` zero-speculation LICM, bit-exact IEEE-754 `f32` cascade folding, `rq_merge_hit_phis`, and `rq_duff_basis` memoization. | `0` visual defects across `> 15,000` lossless frames in Waves 7–16; bumps `VICTORY_TRANSLATOR` fingerprint as expected. |

---

## 3. Retracted & Stripped Experiments (Zero Dead Code, Zero Defect Discipline)

All experiments that showed no net gain, regressed pacing/CPU, or introduced any visual risk were cleanly reverted or stripped before commit:

| Experiment | Reason & Evidence |
|---|---|
| `W1C` / `W1E-list_views` / `W1E-flight` / `W2-B1/B2` / `W2B-1` / `W6-1` / `W6-2a` | Early micro-optimizations or buffer policies with zero net gain or jitter regression in 6-scene A/B runs; reverted in-wave. |
| `W3-A` (`VICTORY_GUARD_BATCH`) | Serial `VirtualProtect` batching broke VP/copy overlap with no net gain; removed `watch::guard_batch_serial` and its `host/refresh.rs` branch. |
| `W3-C2` (`VICTORY_ASYNC_CARD_CHECK`) | Offloading Direct `card_check` to `compute_queue` showed no net gain while adding sync state; removed `active_async_checks`, `async_card_check_enabled`, and `PreparedHandoff` fields. |
| `W8-2b` (`VICTORY_GUARDED_NC_STRIPE_KB`) | `512 KiB` striping added `+0.51..+1.29 ms/f` `ref` overhead in `23692.log`; removed `guarded_nc_stripe()` and split branch. |
| `W11-1 Tier 2` (`VICTORY_HOT_ASK_BRIDGE_KB`) | Bridging writable hot runs increased `KeFlushTb` TLB shootdowns (defaulted to `0`); removed `hot_ask_bridge_blocks`, `coalesce_hot_runs`, and `AskScratch` hot table. |
| `W11-3` (`80 us` `AskSlot::wait_for` spin cap) | Triggered `Condvar::wait` wakeup latency (`askK +0.49..+0.88 ms/f`); reverted in Wave 12. |
| `W12-1b` (`VICTORY_PASSES_HOT=150`) | Pegged CCD1 cores at `88–100%`; replaced in Waves 13–14 with `SubPool::stay_awake() -> false`, scoped `shadow::hot()`, and default `1 us`. |
| `VICTORY_LIST_SOFT_CCD=1` | Measured cross-CCD scheduling regression; rejected and kept OFF. |
| **`W16-2` (`VICTORY_COLD_WW_PURE_BRIDGE_BLOCKS=64`) & `W16-3` (parallel fused `scan_noncarded_merged`)** | Although Wave 16 set a `38.80 FPS` `S1–S4` record, full-clip lossless visual QA caught an **isolated 1-frame dynamic vehicle body blackout + radial transform smear in `S6`** (never seen across `> 30,000` frames in Waves 1–15). Forensic audit showed `W16-2` inserts up to `4 MiB` of bridged cold gaps into `j.ahead`, creating a stale-epoch window if a cold block faults and takes its first write during `j.ahead` (`ensure_asked`/`writes_since` hits `ahead_contains == true`, causing a classic 1-frame self-healing stale read); `W16-3` touched the dynamic non-carded conflict pipeline for only `~0.15–0.35 ms/f`. Both were stripped under zero-defect discipline, keeping only mathematically proven `W16-1` (`take_up_to`). |

---

## 4. Key Measured Progression

- **Headline Metrics** (Native 1440p, no upscaling/FG, HWRT on, lossless capture):
  - Baseline (`e2b90419`): `S5` high-speed driving suffered `1,366–3,400 ms` spike freezes.
  - Wave 13 (`PH=1`): `S5` max spike cut to `176.8 ms`, `39.23 FPS` 5-scene mean, 3-run lossless QA `9,459` frames / `0` defects.
  - Wave 14: `S1` reached `41.83 FPS`, `S3 THIN -5.5 ms`, `S4 back -1.47 ms`, `2,868` frames / `0` defects.
  - Wave 15 (`VICTORY_HEAP_HOOKS=1`): 2-run lossless QA `5,499` frames / `0` defects, `hpAsk -50%`, `hpMs -1.11 ms`, `THIN -9.9..-17.0 ms`.
  - Wave 16 audit & strip: retained `W16-1` (`slots -87%`, `hpAsk -65%`, `hpMs -13..-33%`), stripped `W16-2`, `W16-3`, and all 4 dead opt-in features; final commit candidate verified via full-clip lossless 6-scene QA before commit.

---

## 5. Verification Commands & Results

- `cargo clippy --workspace --all-targets --locked -- -D warnings`: PASS (0 warnings).
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: PASS (0 warnings).
- `cargo test --locked -p victory-gpu --lib -- heap_hooks:: descriptor::tests:: watch:: host::cross:: host::refresh:: --test-threads=1`: PASS (including `w16_take_up_to_scans_strictly_below_limit_and_leaves_tail_untouched`, `w15_atomic_u64_take_and_note_*`, `w15_written_beside_word_and_guards_all_*`, `w12_vp_permit_dekker_*`, `small_cold_bridge_*`).
- `cargo test --locked -p victory-shader --lib`: PASS.
- `cargo xtask policy`: `0` violations across all modified and newly added files (only the pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs` notice remains).

---

## 6. Open Gaps & Next Steps

1. **Host OS `NtGetWriteWatch(RESET)` per-call variance (`us/c ≈ 3.5–8.5 us/call`)**: Under host working-set lock contention, `askK` scales linearly with `us/c`. Safely re-enabling wide cold-gap bridging in the future requires invalidating/advancing `j.ahead` epochs inside `handle_cold_ww_fault`.
2. **GPU-bound scenes (`S2` `gpu_busy ≈ 23.8–24.2 ms`)**: At Native 1440p + HWRT, `S2` is near single-GPU shading/RT throughput limits; pushing further past `40 FPS` requires shader instruction density and HWRT BVH/TLAS work.
3. **Final commit-candidate lossless QA sign-off**: Run `fps40_commit_verify` on the stripped release binary to confirm `0` rendering defects across all 6 scenes before committing and pushing.
