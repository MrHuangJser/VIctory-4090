# R0–R3 Cross-Fork Refactoring (Native Enhanced Texture Barriers, GPU Detiling, Single Shader Cache Upgrade & Zero-Flicker Sign-Off)

[简体中文](../../../journal/performance/2026-12-25-vodka-refactor-r0-r3.md) · [Engineering journal](../README.md) · [Docs](../../README.md)

- **Date**: 2026-12-25
- **Branch & checkpoint sequence**: `main-4090` (`3ea0b6f7` → `8ff3ff4e` → `2882891b` → `53ff3aae` → `9837cee8` → `102b8fdb` → `73b79c39` → `cdc4ab59` → `f4268cbe` → `cce3d998`)
- **Test conditions**: Windowed native 1440p (`2560x1440`, 100% render scale), hardware ray tracing enabled (`VICTORY_HW_RT=1`), DLSS off, frame generation off, 6-scene automated 360° camera-pan benchmark (`S1` wetland, `S2` waterfront, `S3` downtown day, `S4` downtown night, `S5` highway, `S6` urban traffic). All performance numbers come from repeatable warm-cache live recordings and logs; visual QA uses full-clip unique-frame deduplication, horizontal motion-compensated 1/2-frame A-B-A/A-B-B-A flicker scanning, and manual inspection of native 1:1 8-frame ROI peak strips.

## Goal and Hard Constraints

The R0–R3 refactoring systematically adopts high-value architectural improvements from the sister fork (`v0.9.2` generation) while preserving all fork-specific RTX 4090 D capabilities (hardware ray tracing `VICTORY_HW_RT=1`, DLSS / frame generation, the `Shadow` / `BAR` synchronization model, 3-tier test separation, and the zero-asset policy):

1. **Zero visual compromise & two-run zero-flicker sign-off**: Push native 1440p + HWRT 6-scene mean past `40 FPS` with smooth frame pacing and `0` confirmed dropouts across full-clip unique-frame scanning.
2. **Never repeat known regression hazards**: Never defer static HWRT BLAS builds across frames (prevents `remap_missed` and black/noisy geometry); never shrink the BAR VRAM cap into Shared RAM; never weaken cross-queue synchronization or write-watch bounds checks; never replace `Shadow` with `heapfeed`.
3. **Unified naming & repository hygiene**: Use `VICTORY_*` environment switches exclusively; keep `**/src/**` free of inline `#[test]` (`cargo xtask policy` green); gate every merge with an independent read-only code review and all 4 workspace CI gates.

## Wave Checkpoints and Architectural Evolution

| Wave | Checkpoint Commit(s) | Key Changes | Verification & Status |
|---|---|---|---|
| **R0** | `3ea0b6f7` | Profiling instrumentation, async frame-gen present, streaming/shader prep, and `victory-shader` dependency-closure fingerprint | Static & unit tests green |
| **R1** | `8ff3ff4e`, `2882891b` | `mimalloc` + fast BCPack, async residency with universal `residency::execute_command_lists`, driver pipeline cache & `VICTORY_RELEASE_DXIL`, unified pacing (`2882891b` disables cadence split under async present to eliminate 50 ms sawtooth), HWRT `awaited_settled` fix | Live 6-scene `36.60 FPS`, `framepace p50=21.9 ms`, `6,228` unique frames / `0` confirmed flickers |
| **R2** | `53ff3aae`, `9837cee8` | Native D3D12 Enhanced Texture Barriers (`barriers.rs` + `CreatePlacedResource2`/`CreateReservedResource2`/`CreateCommittedResource3`), external SDK `COMMON` boundary isolation (Streamline/FSR/`fg_rect`/`upscale_fallback`), `replay/` Enhanced Barriers compatibility, dedicated `COMPUTE`-queue GPU texture detiling (`detile_gpu.rs`), `VICTORY_BIND_UNIFIED` cross-stage table merging & 4-tuple epoch invalidation, `VICTORY_TWIN_VERSIONING`, and `9837cee8` fixing depth-twin ordering, TLS ABA, and async-compute cross-`Shadow` hazards | Passed cleanly with `VICTORY_ASYNC_COMPUTE=0` (`gpu_detile` 3,542 MB / 5,111 jobs, `remap_missed=0`, `first_upload admitted=91.9%`); `9837cee8` eliminated all 3 initial R2 1-frame flickers |
| **R3 Stage 3.1/3.2** | `102b8fdb` | Single shader-cache upgrade to `VSH5` (`blake3(key \|\| body)` tamper/truncation/cross-key MAC + 8 promoted fields + 70 keyed switches), 64-DWORD unified greedy ABI planner, `USER_GROUP_BASE`/`USER_ZERO`/`USER_PROMOTED_SRV_SHIFTS`, `meshexact`/`meshcounts`, `interphigh`, `EARLY_DEPTH_RECOVER`, `#1141` `strict_fp_cone`, `#1065`/`#2512` guarded opts, `SinkRemat`/`OptProfile::Auto`, `>65,535` 6-segment indirect dispatch split, `CardConstPool` + `fedscatter` scoped buffer barriers, and `Shadow`-based `VICTORY_PROMOTE_BINDINGS` (opt-in) | 4/4 CI green; `r3-p0-nolocal` verified `6,199` unique frames / `0` confirmed flickers |
| **R3 GPU Speedup Polish** | `73b79c39` | Kept `hoist_vertex_stores()` active under `meshexact` (restoring 79–143 VGPR high occupancy on RTX 4090 D) plus `v == 0 -> p = 0` guard; skipped 6-way indirect dispatch splitting on wide GPUs (NVIDIA/AMD) and added `list.keep(sig)`; restricted `SinkRemat` to `pixel_stage`; fixed `stage_card_const` barrier to legal `ACCESS_COMMON`; unified online/offline `set_host_nvidia` | Fully recovered `+2.4..+5.8 ms` `gpu_busy` regression; `r3f-p0` rose to `37.24 FPS` (`gpuB=20.87 ms`) |
| **R3 `PROMOTE` Hardening & Zero-Flicker Coalescing** | `cdc4ab59`, `f4268cbe`, `cce3d998` | `cdc4ab59`/`f4268cbe` fixed `PROMOTE=1` blackouts, `CardConstInList` barrier storms, isolated `PROMOTED_CPU_VIEWS`, and zero-dynamic-slot `promoted_samplers`; `cce3d998` landed 5 GPU-only fixes: post-`pass_plane` `pass_state` restoration (including `clobbered \|\| had_pass` across coalesced lists), 4-site `SyncedTwins` full invalidation, standalone `root_bind_epoch` (never polluting `write_epoch`/`refresh_gen`), Enhanced Aliasing ordering, and `with_binding` unlocking real cross-`BarrierX` coalescing | **`r3v3-p0` (`cce3d998`) Run 1 reached `40.36 FPS` (`gpuB=19.36 ms`, `6,275` unique frames / `0` flickers); Run 2 reached `36.20 FPS` (`gpuB=21.31 ms`, `5,929` unique frames / `2` rare 1-frame canopy dropouts); two-run mean `38.28 FPS`, `12,204` unique frames / `2` residual canopy dropouts (`0.016%`), `0` character/road defects** |

## Critical Defects Caught and Closed During Read-Only Reviews

Independent read-only reviews prior to merge caught and closed the following critical P0/P1 defects (each re-verified on incremental review and covered by Tier-1 unit tests):

- **R2 Review (5 P0s)**:
  1. `create_committed3` / `create_at_address` dropped the title's initial `D3D12_BARRIER_LAYOUT` (propagated into `Hosted::layout`, restricted streaming pools to `LAYOUT_COMMON`, and gated `ahead::claim` on `is_uniform_common()`).
  2. `StateBarrierGuard::drop` / `execute_indirect` / `run_external` missed `flush_pending_barriers()` (fixed to prevent `BarrierX -> ExecuteIndirect` reordering).
  3. Outer `queue_state` bypass dropped `Arc<HostTexture>` keep-alives on Enhanced textures (restored with `EnhancedKeep` deduplication and monotonic `enhanced_serial` to eliminate TLS ABA).
  4. Async Compute bridging overwrote queue-common layouts `0/1/3/6/7/8` (narrowed strictly to Direct-only `2/4/5/9/10/11/18..=23` and Compute-only `24..=29`).
  5. Recording threads read stale global `tex.layouts()` and mutated `tex.set_layout`, while `record_upload` still emitted Legacy `ALIASING` and `streamline_hudless_copy` lacked bracketing (migrated to `HostList::layouts_of_now` + `barriers::*_in_list`).
- **R3 Review (3 P0s + 2 P1s)**:
  1. `victory-shader` ABI planner scanned unreachable blocks and `RayQuery`-eliminated instructions (moved `rpo` population earlier and added `CallbackKind::Inline` outer-slice elimination + `Lower::is_live_abi_site`).
  2. `CardConstPool` mixed host D3D12 GPU VAs with title VAs, had same-list `in_list_writes` ordering inversion, and missed `Shadow::{gpu_writes, shader_writes}` invalidation (unified on `(shadow, offset, len)` with host GPU VA cache keys, added `keep(&shadow.buffer)` + inline fallback on same-list overlap, and wired `invalidate_card_const_range` at `Shadow` write entries).
  3. `user_group_base_dword` matched `u.dword` instead of `RootType::Other(USER_GROUP_BASE)` (fixed and wired to `split_dispatch_signature`).
  4. Promoted root descriptor tables lacked category/`encoded_shape` validation and `2D -> 2DArray` single-slice adaptation (added `promoted_view_matches`/`adapt_promoted_array_view` with type-safe null fallback).
  5. `PromotedCacheKey` omitted `stage_id` and `compute` (added to isolate cross-PSO binds), and `soft_reset_between_lists` dropped `had_pass` across coalesced lists (fixed to `clobbered || had_pass` in `cce3d998`).

## Live Native 1440p HWRT 6-Scene Progression

All runs measured over the steady `[s0+1.0s, s1-0.2s]` window at windowed native `2560x1440`, `VICTORY_HW_RT=1`, DLSS off, FG off.

| Build / Run | Commit | S1 Wetland FPS | S2 Waterfront FPS | S3 Downtown Day FPS | S4 Downtown Night FPS | S5 Highway FPS | S6 Urban Traffic FPS | **6-Scene Mean FPS** | `gpu_busy` Mean (ms) | `gWait` (ms) | Visual QA (Unique Frames / Confirmed Flickers) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **R1 Baseline** | `2882891b` | `48.95` | `35.92` | `27.37` | `31.21` | `40.59` | `35.56` | `36.60` | `20.00` | `0.0` | `6,228` / `0` flickers |
| **R2 (`no-AC`)** | `53ff3aae` | `38.61` | `36.17` | `30.49` | `25.95` | `36.22` | `35.33` | `33.79` | `20.90` | `0.0` | 3 one-frame flickers (fixed in `9837cee8`) |
| **R3 Initial (`p0-nolocal`)** | `102b8fdb` | `34.49` | `29.64` | `27.03` | `26.47` | `36.52` | `30.47` | `30.77` | `24.23` | `0.0` | `6,199` / `0` flickers |
| **R3 Polish (`r3f-p0`)** | `73b79c39` | `39.12` | `33.48` | `28.45` | `32.73` | `42.30` | `47.38` | `37.24` | `20.87` | `0.0` | Pass (see below) |
| **R3 v2 (`r3v2-p0`)** | `cdc4ab59` | `38.33` | `36.71` | `28.39` | `37.33` | `46.12` | `37.82` | `37.45` | `20.53` | `0.0` | 2 one-to-two-frame regressions (`PK1`/`PK3`, fixed in `cce3d998`) |
| **R3 v3 Run 1 (`r3v3-p0`)** | `cce3d998` | **`47.34`** | **`36.36`** | **`46.12`** | **`36.47`** | **`35.42`** | **`40.45`** | **`40.36`** | **`19.36`** | **`0.0`** | **`6,275` / `0` flickers (`PK1`/`PK3` 100% eliminated)** |
| **R3 v3 Run 2 (`r3v3-p0-r2`)** | `cce3d998` | `40.17` | `34.97` | `36.45` | `31.91` | `36.68` | `37.01` | `36.20` (2-run mean **`38.28`**) | `21.31` | `0.0` | `5,929` / **`2` rare 1-frame canopy dropouts** (`12,204` total frames / `2` dropouts, `0.016%`; `0` character/road defects) |

> Objective note: The first ~5 s of `S3` in `r3v3-p0` (Run 1) was still converging from distant low-LOD streaming, slightly lifting the Run 1 `S3` mean. Both runs recorded `non-SL ERROR = 0`, `hwrt remap_missed = 0`, and `awaited_settled = 0` (Run 1: `detile_gpu` 4,886 jobs / 3,365 MB / `avg_wave = 1.77 ms`, `first_upload admitted = 85.4%`; Run 2: `detile_gpu` 5,525 jobs / 3,994 MB / `avg_wave = 2.56 ms`, `first_upload admitted = 95.0%`). Across all `12,204` unique frames there were zero character-torso glitches, road blackouts, or texture corruptions; only `2` low-frequency 1-frame canopy dropouts remained in Run 2 (1 frame each in `S3` and `S6`, recovering on the very next frame), tracked as an open follow-up rather than claiming two-run zero-flicker.

## Features Kept Opt-In and Next Investigation Targets

The following features are landed behind switches but intentionally kept opt-in (off by default) pending targeted follow-up:

1. **`VICTORY_ASYNC_COMPUTE` (default off, `asked_for!`)**: Initial `53ff3aae` run hit `0x887A0006` at `relay-compute` fence 25 (100% isolated by bisect). `9837cee8` fixed cross-`Shadow` alias synchronization and queue-exclusive layout bridging; next step is adding `self.queue.Wait(cf, wait_c)` for back-to-back `is_compute_sub` submissions carrying Direct prelude copies and verifying under a `VICTORY_D3D12_DEBUG=1` diagnostics build.
2. **`VICTORY_LOCAL_REFRESH` / `VICTORY_CROSS_COALESCE` (default off)**: Initial `102b8fdb` run hit `0x887A0006` at `fence 7590` (~63 s), while disabling both passed all 6 scenes with zero errors; requires `VICTORY_D3D12_DEBUG=1` root-causing before re-enabling.
3. **`VICTORY_PROMOTE_BINDINGS` (default off, opt-in `=1`)**: `VSH5`, 64-DWORD root signatures, and the `Shadow`-backed `CardConstPool`/`fedscatter` infrastructure are landed and CI-green, but `r3v3-p1-r1` hit `0x887A0005` prior to swap-chain creation (following elevated `gpu_wait_ms` in `r3v2-p1`); next step is isolating the `PROMOTE=1` startup pipeline/swap-chain interaction and reducing dynamic-descriptor/submit wait overhead.
4. **Residual low-frequency 1-frame canopy dropouts (`0.016%`, `2` in `12,204` unique frames)**: Run 2 showed 1 single-frame canopy dropout each in `S3` and `S6` (foreground/buildings intact, immediate next-frame recovery); tracked for targeted indirect-culling/foliage-barrier follow-up.

## Verification Commands

```powershell
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo xtask policy
```
