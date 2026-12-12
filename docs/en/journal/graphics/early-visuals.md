# Outdoor flicker, character rendering and the launcher

[简体中文](../../../journal/graphics/early-visuals.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Native 1440p baselines and research methods](../performance/first-baselines.md) · [Next: CPU 10–12D: uploads, submission and landing](../performance/cpu-10-12.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j022"></a>

## J022 · M7 · Cross-copy races and one-sided flicker

Separate three overlap cases between pre-upload and pending writes. Rejecting every pre-upload in a69b raised waits per frame from 1.43 to 2.65 and was rejected.

12-04 · [中文记录](../../../journal/graphics/early-visuals.md#j022)

<a id="source-j022"></a>

<details>
<summary>J022 · Original field notes (historical, not current defaults)</summary>

## Milestone 7: Cross-Shadow & Single-Sided Flicker Root-Cause Fix, P1 CPU Wins, and P2 High-VGPR Shader Fix (2026-12-04)

### 1. Root Cause & Fix — Foliage / Building Dropout (`840019b6`, `1fcb7ebb`)
- **Root cause (two interacting races under `VICTORY_LATE_WAIT=3`)**:
  1. *Cross-shadow read-before-land*: A title submission writes GPU culling/skinning output through one `Arc<Shadow>` (174 MiB carded GPU heap, confirmed by `upcheck::reads` in `a58n`/`a58p`), while a subsequent submission refreshes a second overlapping `Arc<Shadow>` (`Step::Refresh`) before `victory-relay` has landed the first flight. Because `blocked_with` skips `Step::Refresh` and `stale_under_flights` only checks `writes_pending()` on the reader copy, the reader refreshes stale bytes and drops foliage for single frames proportional to relay landing latency (`a58m`: slowing `relay_land` `12.1 -> 31.9 ms` tripled drops `27 -> 92`).
  2. *Single-sided (non-carded) live-read overwrite*: Under `VICTORY_WINDOWS_BAR_MB=6144` / `VICTORY_WC_BAR=1` / `<64 KiB` buffers / title views (`card == None`), `Shadow::data` **is** the live GPU-read `Shadow::buffer`. Submission `F2` prepared on CPU while `F1` was still executing on GPU (`host_done < F1.fence`) overwrote `F1`'s live GPU buffers mid-flight, causing massive entire-forest/building dropouts (`15` dropouts in 20 s on full 28-switch repro `a68t-full28`). Additionally, direct-title landings outside `VICTORY_LAND_BESIDE` could race `VICTORY_ASK_FIRST=1`, and `WriteEvent::Other` / `back_copy_ranges` needed explicit overlap tracking.
- **Fix**:
  - `crates/victory-gpu/src/host/cross.rs` (wired into `host.rs` and `host/card_steps.rs`, `VICTORY_CROSS_SHADOW_SYNC`, default on via `toggled!`):
    - Tracks active `flight.back` writers and `WriteEvent::Other` non-`Back` writes (`back_copy_ranges`, `texture_back_ranges`, `card_steps` GPU copies, `Late::Write`) across `line.landing` and `line.line`, resolves chronological latest non-self writers (`resolve_latest_writers` / `query_latest_writers`, 6 unit tests), merges concurrent CPU writes into coalesced writer spans, and executes a standalone `cross_copy` command list (`CopyBufferRegion` + explicit `COMMON <-> COPY_DEST` barriers + 64 KiB `card_before` rehash) strictly after `card_sync` and before `own.list()` / title `runs` / `card_check`.
    - Records zero-alloc, zero-`Arc::clone` `Flight::noncarded_reads` (`Arc<[(usize, usize, usize)]>`) and protects live single-sided buffers in `stage_noncarded_conflicts` + `stage_deferred_preuploads` using one pooled `UPLOAD` buffer per submission (`CROSS_UPLOADS`, `MAX_POOLED_UPLOADS = 8`, `<= 4 MiB`) covering Case A (front-only read-only shadows) and Case B (post-`Step::Copy` deferred shadows via `DeferredSummary::spans` bitflags and `Batch::deferred_preupload`), while Case C protects `Step::GpuWrite` shadows. Cuts `non-carded fence waits` to `0.00/f` and `gpu_wait_ms` to `1.10 ms`.
  - `crates/victory-gpu/src/watch.rs`, `land.rs`, `shadow.rs`, `texback.rs`: added `watch::landed_direct` / `watch::landed_direct_range` (unit-tested) to close `VICTORY_ASK_FIRST=1` vs direct-title landing races, and `Shadow::dirty_free_runs` / `commit_dirty_runs` (`DirtyRuns`) so pooled pre-uploads copy only dirty non-pending pages once.
  - `crates/victory-gpu/src/host.rs`: fixed newest-to-oldest evaluation in `late_met_in` / `late_met_by_in` (unit-tested), moved `detached.release_scratch()` after `overlap_work()` in `Host::relay_land`, added `back_copy_ranges` to `Line::joined`/`flight_touches`/`relay_land`, and kept `popwatch::take` (`#[cfg(feature = "diagnostics")]` only) hooked on two-plane composed backbuffers.
- **Verification**:
  - Full 28-switch repro causality proof (`a68t-full28` -> `a68x-pop-full28`): `15` forest/building dropouts -> **`0` dropouts**, `popwatch` `0/204` blips (`0` 16×16 blocks).
  - Final codebase 2 consecutive 20 s pier/storefront lossless backbuffer QA passes (`a69h-pop1`: `0/161` `popwatch` blips, `0/200` 3D-frame reversals/dips; `a69i-pop2`: `0/202` `popwatch` blips, `0/256` 3D-frame reversals, 1 low-score dark-tile string-light shimmer visually confirmed false alarm): independent Video QA subagent verdict **PASS (0 tree/building dropouts)** on both runs.

### 2. Kept CPU & Shader Wins (`0124af5c`, `831f10da`, `b906379e`)
- **Lock-free watch/shadow & HWRT probe (`0124af5c`)**:
  - `watch.rs` + `shadow.rs`: `WATCHED_BLOCKS` + `all_known_watched` initializes known write-watched shadows with `watched = 1` (`a64b`: `24.34 -> 25.34 FPS`, `p50 39.68 -> 38.40 ms`); `PageEpochs::any_after` lock-free fast path in `writes_since` (`a65h`).
  - `shadow.rs`: flat RCU `BUFFERS_SNAP` / `LOOSE_SNAP` with 8-entry per-thread `TlsBufSnap` validity-interval MRU and `let_go_idle` read-lock fast path (`a65b` + `a66c`: `26.36 FPS`, `p50 36.48 ms`, `mem 28,873 MB`, 4 RCU unit tests); single-pass AVX2 `safecopy::changed` in `Shadow::take_landed` (`a65f`: `refreshes_ms 10.03 -> 9.70 ms`, unit-tested).
  - `hwrt.rs`: user-space 4 KiB SEH `safecopy::copy` page probe in `readable_len` + tight meshlet `max_base_vi` bound (`a65g`: `24.59 -> 25.10 FPS`, `p50 42.17 -> 39.28 ms`, eliminates Windows VAD-lock `VirtualQuery` stalls, unit-tested).
  - `descriptor.rs`: gated `watch::guarded` stat counter in `sync_heaps` under `#[cfg(feature = "diagnostics")]` (`a60e`/`a64a`).
- **ListViews fusion, hoisted deferred refreshes, and `AskSlot` (`831f10da`)**:
  - `descriptor/host.rs` + `draw.rs`: extended `ListViews` epoch (`frame >> 5`, `SLOTS = 65536`) and fused `FreshTableBatch::stage_listed_with` (`a65c`: `24.68 -> 26.57 FPS`, `cpu_submit 32.79 -> 29.09 ms`); removed unused `note_listed`.
  - `host.rs` + `texture.rs`: pre-coalesced `DeferredSummary::{hoist_spans, post_steps, has_local_post_refresh}` (`a65d`: `cpu_submit 29.09 -> 27.44 ms`, `refreshes_ms 10.87 -> 10.03 ms`, unit-tested); folded `Staging::asks_watch()` pre-front textures into `ask_first` (`a65h`: `25.10 -> 25.65 FPS`, `2nd 28.03`).
  - `watch.rs` + `host.rs`: persistent zero-alloc bounded-spin `AskSlot` for `ask_first(&[(usize, usize)])` (`a67c`: `27.59 -> 28.27 FPS`, `2nd 29.85`, `p50 33.61 ms`, `mem 28,061 MB`).
- **DXIL shader optimizations & high-VGPR wave64 fold deferral (`b906379e`)**:
  - `emit/bitcode/opt.rs` + `emit/lower.rs`: immutable root-SRV CSE/LICM (`MAX_HOISTED_SRV_LOADS_PER_PREHEADER = 6`), mutually-exclusive guarded buffer/CBV lowering (`begin_guarded_either`), and `fuse_guarded_diamonds` (`a63d`: `gpu_busy 22.96 -> 22.37 ms`, `24.46 -> 24.81 FPS`, 2 new unit tests).
  - `emit/mod.rs`: fixed `FOLD_BEFORE_WIDE_MAX_VGPRS = 112` so `>112`-VGPR compute shaders (whose folded form exceeds NVIDIA's 255-VGPR limit and spills to local memory for ~49 ms/frame) defer folding until after exact `deep` / `widen`, and allowed forward widened loop exits in `safe_single_wave_widen` (`a67a`: `20.70 -> 27.59 FPS (+33.3%)`, `gpu_busy 44.58 -> 21.33 ms`, `victory-shader` 476/476 tests pass).

### 3. Performance Progression (Native `2560x1440`, `-Dlss off`, `VICTORY_HW_RT=1`, 30 s Open-World)

| Stage / Run | Key Change | Avg FPS (`1st/2nd`) | `ft_p50` / `p95` (ms) | `cpu_submit` / `refreshes` (ms) | `gpu_busy` (ms) | Peak Commit (MB) | Errors / Flicker |
|---|---|---:|---:|---:|---:|---:|---|
| Baseline (`A38`, `77090ca5`) | Pre-flicker-fix Wave 5A baseline | `27.94` (`26.80/29.01`) | `35.68` / `61.51` | `23.93` / `8.40–9.07` | `23.20` | `29,455` | `0` err / drops leaves |
| Post-fix 1 (`a60e`) | Cross-shadow GPU sync (`cross.rs`, carded heap race) | `24.46` (`22.72/26.08`) | `40.73` / `69.46` | `27.02` / `10.04` | `22.96` | `29,165` | `0` err / `0` carded drops |
| P2 Wave 1 (`a63d`) | Root-SRV LICM + guarded-either + diamond fusion | `24.81` (`24.49/25.11`) | `39.95` / `66.51` | `27.44` / `10.61` | `22.37` | `29,541` | `0` err |
| P1 mid (`a64b` -> `a65d`) | `WATCHED_BLOCKS`, RCU snap, `ListViews` 32f/64k, `hoist_spans` | `26.23` (`24.96/27.42`) | `36.98` / `68.70` | `27.44` / `10.03` | `22.80` | `29,092` | `0` err |
| P1 + RCU MRU (`a66c`) | AVX2 `take_landed`, HWRT `safecopy`, `any_after`, `TlsBufSnap` MRU | `26.36` (`25.32/27.33`) | `36.48` / `65.78` | `29.20` / `10.54` | `24.30` | `28,873` | `0` err |
| P2 Wave 2 (`a67a`) | High-VGPR (`>112`) wave64 fold deferral + widened loop exits | `27.59` (`27.29/27.87`) | `35.22` / `59.90` | `27.70` / `10.38` | `21.33` | `29,026` | `0` err (49 ms spill gone) |
| Pre-cleanup (`a67c`) | Zero-alloc bounded-spin `AskSlot` (`ask_first`) | `28.27` (`26.57/29.85`) | `33.61` / `59.73` | `27.01` / `10.18` | `20.89` | `28,061` | `0` err (single-sided race unguarded) |
| **Final (`a69g`)** | **Full single-sided + cross-shadow pooled `PreUpload` fix (clean baseline save)** | **`29.28`** (`28.81/**29.72**`) | **`32.98`** / **`55.00`** | **`25.35`** / **`9.13`** | **`20.69`** | **`28,488`** | **`0` err / `0` drops (`a69h`+`a69i` 2/2 PASS)** |
| **Post-cleanup (`a70a`)** | **Milestone 8 cleanup (`-16,704` net LOC, 58 files, shader cache untouched)** | **`29.56`** (`28.32/**30.71**`) | **`33.18`** / **`52.32`** | **`25.80`** / **`9.28`** | **`21.51`** | **`28,699`** | **`0` err / `0` drops (`a70b` pier+walk PASS)** |

### 4. Falsified & Eliminated Hypotheses (Do Not Re-Enable)
- `a41a`/`a41b`/`a61a`: Excluding `submit_core` (LP 10/11) from `TitleAffinity::Fast` (`mask:0x3ff`) starved title threads and regressed FPS (`26.95`/`25.98`/`24.36`).
- `a44`–`a48d`, `a56b`–`a58k`: Flicker was NOT caused by Wave 1–5A switches, launcher flags, `VICTORY_HW_RT`, `VICTORY_WAVE_FOLDED`, `SLOT_STRIDES` eviction, `INDIRECT_BATCH`, cross-submission barriers, occlusion query latency, `card_steps` CBV fills, or Copy-Queue torn reads.
- `a58p`: `VICTORY_CROSS_SHADOW_SYNC=small` (`<= 1 MiB` writers only) still dropped foliage (`28/317` reversals), proving the 174 MiB heap -> placed-buffer path is mandatory.
- `a61b`/`a61c`: `VICTORY_NOT_ZEROED=2` and `VICTORY_LATE_WAIT_LISTS=512` increased peak commit (`29.5–30.2 GB`) without sustained FPS gain.
- `a62a`/`a62b`: Unvalidated Wave 1 submission micro-tweaks and `pb` cache variant regressed FPS (`23.75`/`23.02`).
- `a64d`: `BUF_SPANS` / `ANY_CELLS` shadow cache regressed (`24.62 FPS`).
- `a65a`: Slicing `>= 8 MiB` spans inside `refresh_front` regressed (`24.69 FPS`).
- `a65e`: `VICTORY_CARD_STEPS_JOIN=4096` regressed (`24.51 FPS`).
- `a65i`: Lock-free CAS `Shadow::landed` + `copied.fetch_max` showed no `cpu_back` win (`10.81 -> 11.35 ms`, `23.56 FPS`); reverted.
- `a66a`: Raising `AHEAD_GAP` to `32 MiB` regressed (`17.76 FPS`; Windows 11 microbench break-even is `7.2 MiB`); reverted to `8 MiB`.
- `a66b`: Merging `land::Notes` across worker jobs showed no `cpu_back` win (`10.81 -> 11.46 ms`, `20.09 FPS`); reverted.
- `a66d`: `draw.rs` `table_entry_resolved` + 64-slot stack word cache showed no `victory-thin` win vs `a65h` (`20.70 FPS`); reverted.
- `a66e`: `wide_each_scoped` inside `send::take` regressed (`21.12 FPS`); reverted.
- `a67d` (P1.10 disjoint large-shadow spans, `29.58 FPS`) & P1.11 (`SpanRef`): deferred/removed during repository cleanup; resume only after baseline regression sign-off.
- `a68z`: Per-shadow transient `host.upload_buffer` allocations (`108/f`) and per-flight `shown_elsewhere_in` calls inflated commit `+1,054 MB` and added `9.7 ms` CPU; replaced by single pooled `CROSS_UPLOADS` buffer + lazy alias computation.
- `a69b`: Unconditionally rejecting `PreUpload` via `front_title_writes` doubled non-carded fence waits (`1.43 -> 2.65/f`); replaced by Case A/B/C split + `stage_deferred_preuploads`.
- `a69e`: Parallelizing `PreUpload` `copy_mapped` with `shadow::run_wide` added thread-wake contention (`+1.1 ms` in `card_copies_ms`); removed.
- `a68z`–`a69f` monotonic commit/FPS drift (`29.6 -> 32.0 GB`): caused by cumulative in-game autosave progression across repeated walk benchmarks rather than code regression; restoring the clean baseline save slot before each walk run eliminated the drift (`a69g`: `28,488 MB`, `29.28 FPS`).

---

</details>

<a id="j023"></a>

## J023 · M8 · Retire obsolete experiments

Audit obsolete modules, switches and references by commit. This removed a net 16,704 lines. Follow static checks with pier and parking-lot visual checks.

12-04 · [中文记录](../../../journal/graphics/early-visuals.md#j023)

<a id="source-j023"></a>

<details>
<summary>J023 · Original field notes (historical, not current defaults)</summary>

## Milestone 8: Dead-Experiment & Environment-Switch Cleanup (2026-12-04)

### 1. Scope & Commits (`61da067e..HEAD`, `-16,704` net LOC across 58 files)
- `dd6a2d38`: Removed 14 dead experiment modules and broken slot bitmap (`-7,421` net LOC).
- `8799c519`: Removed falsified `VICTORY_LAZY_LAND` demand-readback experiment (`-2,708` net LOC).
- `18b70284`: Retired ~55 settled internal A/B switches in `host.rs`, `host/card_steps.rs`, `host/send.rs`, `queue/behind.rs`, `list.rs`, `fence.rs`, `safecopy.rs`, and `cores.rs` (`-2,838` net LOC).
- `1c3e75f9`: Retired settled internal A/B switches in `shadow.rs`, `watch.rs`, and `draw.rs` (`-2,478` net LOC).
- `24086960`: Retired settled internal A/B switches in `descriptor.rs`, `descriptor/host.rs`, `texture.rs`, `texture/ahead.rs`, `resource.rs`, `pool.rs`, `pipeline/{make,library,host,samplers}.rs`, `compilemem.rs`, `book.rs`, and `upload.rs` (`-1,259` net LOC).
- `docs/env-switches.md`: Generated complete machine-verified catalog of all 660 remaining active `VICTORY_*` switches across 9 domains (including 60 F1-menu-managed switches).
- `crates/victory-shader/` and `Cargo.lock` were intentionally untouched so `VICTORY_TRANSLATOR` and warm shader caches remain valid; all M5.1–M5.11 DXR/RayQuery/BlasPool/NVIDIA safety fixes and Milestone 7 `cross.rs` flicker fixes are preserved intact.

### 2. Static & Unit-Test Gate Verification
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test --workspace --locked` (with Windows Kits `dxil.dll`): **PASS** across all workspace crates (`victory` 80/80, `victory-gpu` 955/955, `victory-hle`, `victory-loader`, `victory-shader` 476/476); the only `xtask` test failure is the pre-existing untouched upstream `crates/victory-loader/src/heap_sites/frame_users.rs` policy exception.
- `cargo test --locked -p victory-gpu --features diagnostics --lib -- hwrt wbi descriptor::host`: **PASS (100/100)**.
- `cargo xtask policy --staged`: **PASS (0 violations across every cleanup commit)**.

### 3. Live Regression Verification (2026-12-04)
- **`a70a-cleanup-rel30s`** (`release`, 30 s open-world walk, `-NoVideo`, warm shader cache `made=0`, `loaded=4048`, clean baseline save):
  - **`fps_avg = 29.56 FPS`** (`1st = 28.32`, `2nd = 30.71`, min `23.3`, max `34.2`), **`ft_p50 = 33.18 ms`**, **`ft_p95 = 52.32 ms`**, **`ft_p99 = 64.11 ms`**, **`cpu_submit = 25.80 ms`** (`refreshes = 9.28 ms`, `card_copies = 3.46 ms`, `cpu_back = 10.40 ms`), **`gpu_busy = 21.51 ms`** (`gpu_util = 64.9%`), **`mem_committed_peak = 28,699 MB`** (VRAM peak `13,800 MB`), **`error_count = 0`**, `remap_missed = 0`, `0` pipeline failures.
  - Beats pre-cleanup baseline `a69g` (`29.28 FPS`, `ft_p95 55.00 ms`) and `a67c` (`28.27 FPS`).
- **`a70b-cleanup-pierqa`** (`diag`, 20 s pier + storefront/parking-lot QA with `popwatch` lossless PNG dump + 60 fps NVENC capture + `-AnalyzeFlicker` + independent `Video Visual QA Reviewer` subagent audit):
  - **0 real errors / 0 panics** (the 6 harness grep hits are benign `diag`-build `copystat` backtrace lines containing `anyhow::Error` in `main`'s signature, identical to `a69h`/`a69i`).
  - **Pier segment (`111` lossless frames)**: **0 `popwatch` blips, 0 3-frame reversals, 0 dips**; marina palms, distant island silhouettes, bridge, skyline, and water reflections 100% solid.
  - **Storefront / parking-lot walk (`00:12–00:21`)**: **0 foliage/prop dropouts, 0 wall/shadow pops, 0 black flashes**; automated `scan_pngs` REV3 hits (`368..375`, `389..396`) and `f141..f148` strip were visually verified as smooth camera-orbit railing sweeps and post-cut fade-in/MIP sharpen. Subagent verdict: **PASS**.

---

</details>

<a id="j024"></a>

## J024 · M9 · Downtown baseline and rejected trials

Use a read-only save to compare conflict staging and landing. Mandatory 64-byte alignment inflated small BAR writes and was reverted. 40 FPS was the target.

12-04 · [中文记录](../../../journal/graphics/early-visuals.md#j024)

<a id="source-j024"></a>

<details>
<summary>J024 · Original field notes (historical, not current defaults)</summary>

## Milestone 9: 40 FPS Native 1440p HWRT Sprint (Daytime Downtown Golden Save, 2026-12-04)

### 1. Fixed Read-Only Golden Save Baseline (`69a845de`)
To eliminate cross-run autosave drift, the external benchmark harness now restores a read-only golden save snapshot before every run. This daytime downtown scene is significantly heavier than the Milestone 8 nighttime save (`7,409–9,241` draws/frame, `~58.5K` list calls/frame, `~14.9K` buffer refreshes/frame), exposing both the 32 GB RAM commit cliff and daytime CPU/GPU bottlenecks.

- **`a72a-golden-base`** (`69a845de`, `release`, 30 s, native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, no `VICTORY_SHADOW_FILE`):
  - **`fps_avg = 26.08 FPS`** (`1st = 26.39`, `2nd = 25.80`), `ft_p50 = 37.06 ms`, `ft_p95 = 57.18 ms`, `cpu_submit = 29.67 ms` (`refreshes = 9.57 ms`, `card_copies = 3.78 ms`), `gpu_busy = 23.26 ms` (`gpu_util = 62.97%`), `mem_committed_peak = 31,123 MB`, `error_count = 0`.
- **Falsified — `a71b-p110-disjoint` (reverted)**: Splitting `>= 4 MiB` shadows into disjoint `1 MiB` sub-spans fragmented upload ranges from `13.6K` to `31.7K/frame`, increasing `copy_lock` / `ranged[0]` / `GetWriteWatch` contention (`25.12 FPS`, `cpu_submit = 29.32 ms`); fully reverted.

### 2. P1.11 (`cb7abea7`) & P1.12 (`cross.rs` Parallel Conflict Staging + `file_cpu::MIN = 64 KiB`)
- **P1.11 (`cb7abea7`)**: Added lock-free `Shadow::merge_under_writes_with` (fast-path `nothing_new_with` + `lockfree_known_epoch`/`for_each_written_epoch`), reused a single `batch.ahead_snap` across `stale_under_flights_with` / `stage_noncarded_conflicts` / `refresh_front`, and reused TLS scratch buffers in `cross::stage_noncarded_conflicts`.
  - **`a72d-p111-warm`** (`VICTORY_SHADOW_FILE=1`, `VICTORY_SHADOW_VIEW_CACHE_MB=2048`, `made=1`): `25.76 FPS`, `cpu_submit = 28.08 ms` (`-1.59 ms` vs `a72a`), `mem_committed_peak = 30,586 MB` (`-1,149 MB` vs `a72e` without file backing at `31,735 MB`), `100.0%` view cache hit rate.
- **P1.12 (`crates/victory-gpu/src/host/cross.rs`, `crates/victory-gpu/src/shadow/file_cpu.rs`)**:
  - Parallelised read-only `dirty_free_runs` across `>= 4` dirty conflict jobs via `shadow::wide_each_scoped` and parallelised `copy_mapped` into the single pooled upload buffer when `total_upload_bytes >= 64 KiB && copies.len() >= 2`.
  - Lowered `shadow::file_cpu::MIN` from `256 KiB` to `64 KiB` (matching `ALIGN = 64 KiB`), migrating `64–256 KiB` carded CPU mirrors onto sparse file-backed views to keep private commit under the `< 30,500 MB` budget.
  - **`a72f-p112-cross-par`** (`release`, 30 s, warm `made=0`, `VICTORY_SHADOW_FILE=1`, `VICTORY_SHADOW_VIEW_CACHE_MB=2048`):
    - **`fps_avg = 26.55 FPS`** (`1st = 26.64`, `2nd = 26.45`, min `22.9`, max `29.7`), `ft_p50 = 37.17 ms`, `ft_p95 = 54.78 ms`, `ft_max = 89.8 ms`.
    - **`cpu_submit = 27.23 ms`** (`-0.85 ms` vs `a72d`, **`-2.44 ms`** vs `a72a`; `refreshes = 9.05 ms`, `card_copies = 3.55 ms`, `cpu_back = 10.76 ms`), `gpu_busy = 23.87 ms` (`gpu_util = 64.4%`).
    - **`mem_committed_peak = 30,447 MB`** (avg `30,050 MB`, `< 30,500 MB` goal met; `file-backed` `hit_pct = 100.0%`, `evictions = 0`, `fallbacks = 0`, `cached_mb = 836–926 / 2048`).
    - **`error_count = 0`**, `remap_missed = 0`.

### 3. P1.13 (Watch/Land/Unfold/Copy Hygiene + `JOIN_PARTS=16 / JOIN_LISTS=96`) & Falsified Hypotheses
- **P1.13 (`watch.rs`, `land.rs`, `queue/behind.rs`, `host.rs`)**:
  - `watch::unguard_set`: coalesces contiguous guarded 64 KiB blocks into a single `VirtualProtect(..., PAGE_READWRITE)` per run with safe per-block fallback (mirroring `protect_here`).
  - `watch::open_landing` + `land::Notes::flush`: decouples direct-landing guard opening from `descriptor::host::remapped`, flushing all landed direct spans under one `REMAPPED` lock via `remapped_ranges` after bytes land.
  - `queue::behind::Lane::step`: runs `entry.what.unfold()` outside `Lane.state`'s lock while `state.running = Some(entry.queue)` preserves ordering.
  - `host::copy_mapped` & `Batch::fill`: skips unused `watch::changes()` `SeqCst` load for host destinations (`~13K/frame`) and fixes `Batch::fill` chunking (`FEW = 48`, `part = (len/8).clamp(8, 32)`).
  - **`a73c-prof-join16`** (`release`, `VICTORY_PROF_REFRESH=1`, `VICTORY_JOIN_PARTS=16`, `VICTORY_JOIN_LISTS=96`, golden save):
    - Matched pre-walk stationary camera: `cpu_submit` dropped **`27.84 -> 25.20 ms` (`-2.64 ms` vs `a72f`)**, `ms[1]` `3.7–4.4 -> 2.5–3.0 ms`, `cpu_back` `10.1–10.4 -> 8.9–9.8 ms`.
    - Heavy walk segment (`gpu_busy = 23.39 ms`): **`cpu_submit = 24.55 ms` (`-2.68 ms` vs `a72f`, `-5.12 ms` vs `a72a`)**, `cpu_back = 9.44 ms`, `mem_committed_peak = 29,608 MB`, `0` errors; up to `23.3/40` submissions joined per frame.
- **Falsified — `a73a` `send.rs` 64-byte BAR alignment (reverted)**: aligning `~10.4K` small dirty ranges/frame to 64 B padded BAR layout 2–3× and forced partial WC flushes (`card_copies 3.55 -> 4.59 ms`, `+1.04 ms`); reverted to 16 B.
- **Falsified — `a73d` multi-threaded shard-parallel `watch::guard_ahead` (reverted)**: dispatching `VirtualProtect` concurrently across `victory-wide` workers hit Windows' process-wide VAD lock convoy and TLB-shootdown storms (`prot 2.3 -> 4.9 ms`, `plain 8.0 -> 14.6 ms`, `fps 26.26 -> 24.05`), even though `refreshes_ms` dropped `8.36 -> 6.92 ms`; reverted.

---

</details>

<a id="j025"></a>

## J025 · Launcher · Move from scripts to native UI

Slim shaders and move launch settings to Win32. A control refresh can re-enter the window procedure synchronously, so release mutable borrows before it.

12-04 · [中文记录](../../../journal/graphics/early-visuals.md#j025)

<a id="source-j025"></a>

<details>
<summary>J025 · Original field notes (historical, not current defaults)</summary>

## 2026-12-04: Shader Pack 1 Slimming, Debug Menu & Legacy Script Removal, Native Win32 Launcher GUI & Scheme A Per-Core Performance HUD

### 1. Shader Pack 1 Slimming (`crates/victory-shader`, `crates/victory-gpu/src/shader_cache.rs`)
- **Consecutive LDS read / constant-write `meet_pair()` elision** (`crates/victory-shader/src/emit/lower.rs`, `lower/pair.rs`): under `!self.half_meet`, consecutive `ds_read*` runs and consecutive identical-constant `ds_write*` runs (`LdsRun::ConstWrite`, resolving lane-guarded `v_mov_b32` constants via `const_vgpr_bits`) omit redundant per-instruction `meet_pair()` barriers, and when `!had_pair_meet && group_blocks[b]` degrade to a single hardware `group_sync`.
  - Measured on a heavy LDS-clear compute shader: DXIL `20,662 -> 5,899` ops (`-71.5%`), atomics `1,227 -> 30` (`-97.6%`), barriers `1,636 -> 40` (`-97.6%`).
- **Dead `lds_tally` gating & offset folding** (`lower/pair.rs`, `shader_cache.rs`): gated debug `lds_tally` atomic increments behind `VICTORY_DEFRAG_TALLY=1` (registered in `shader_cache.rs::KEYED`) and folded constant offsets.
- **Zero-LDS high-VGPR large compute shader single-wave priority** (`emit/mod.rs`): for large zero-LDS compute shaders (`vgprs >= 64 && code.len() >= 16384 && threads % 64 == 0 && !cs_uses_lds`), prefer `SafeSingleWave` + `pair_meetings` without folding (falling back safely to folded wave-wide when needed), reducing emitted DXIL by `~56%` and texture-read ops by `50%` on the largest compute shaders.
- **Verification**:
  - `cargo test --locked -p victory-shader --lib`: `476 passed, 0 failed`.
  - `cargo test --locked -p victory-gpu --lib -- shader_cache`: `11 passed, 0 failed`.
  - Offline `dxil.dll` validation + host pipeline creation passed on top target shaders; `victory warm --used --jobs 16` warmed `3,982 / 3,982` pipelines cleanly (`0` failures, `607` pipelines refreshed).

### 2. Complete Removal of In-Game Debug Menus & Legacy Launch Scripts
- **Removed in-game debug overlays & hotkeys**:
  - Deleted `crates/victory-gpu/src/host/menu.rs`, `crates/victory-gpu/src/host/panel.rs`, and `crates/victory-hle/src/modules/gameinput/menu_pad.rs`.
  - Stripped F1 (settings menu), F2 (bottleneck advisor), and F3 (legacy stats panel) key hooks, `SETTINGS_MENU_OPEN`, `VICTORY_MENU_*`, `MNK_BINDINGS_CHANGED`, and dead counter helpers (`list.rs::draws_ever`, `copystat.rs::peek`, `draw.rs::dropped_now`, `streamline.rs::framegen_live`) across `victory-gpu` (`host.rs`, `lib.rs`, `list.rs`, `resource.rs`, `start_notice.rs`, `streamline.rs`, `copystat.rs`, `draw.rs`) and `victory-hle` (`lib.rs`, `gameinput.rs`, `lifecycle.rs`, `mnk.rs`, `mousehook.rs`).
- **Removed legacy launch scripts & console prompt flow**:
  - Deleted 7 root `.cmd` launchers (`PLAY_FRAMEGEN.cmd`, `Play-VIctory.cmd`, `Play-MyRig.cmd`, `PLAY_FACES_FIX.cmd`, `Get-AMD-FSR.cmd`, `Get-D3D12.cmd`, `Get-NVIDIA-DLSS.cmd`) and 11 `scripts/` launcher helpers (`play*.ps1`, `play-steam.rs`, `build-steam-launcher.cmd`, `preload-window.ps1`, `fullscreen.ps1`, `watch-rig.ps1`), keeping only embedded `scripts/get-*.ps1` fetchers.
  - Reduced `apps/victory/src/play.rs` from `1,928` lines to `386` lines of SDK fetchers, shader cache helpers, mod loading, working-set reservation, and log rotation.

### 3. Native Zero-Dependency Win32 Launcher GUI & Scheme A Performance HUD
- **Zero `Cargo.lock` churn guarantee**: built the GUI purely on existing `windows-sys` + minimal Win32 FFI (`comctl32` / `gdi32` / `comdlg32` / `shell32` / `ole32`) and MSVC `/MANIFESTDEPENDENCY` ComCtl32 v6 manifest embedding in `apps/victory/build.rs`. `git diff Cargo.lock` is empty, preserving the `VICTORY_TRANSLATOR` hash and all warmed shader/pipeline caches.
- **Persistent launcher configuration (`crates/victory-core/src/launcher_config.rs`)**:
  - `LauncherConfig` persists to `victory-launcher.toml` (under `VICTORY_HOME` or `%LOCALAPPDATA%\victory`), computes output & DLSS internal render resolutions, provides 3 performance presets (`Rtx4090`, `Balanced`, `Safe`), and builds the exact `VICTORY_*` launch environment map with custom per-entry enabled/disabled overrides taking highest precedence.
- **Native Windows Launcher GUI (`apps/victory/src/launcher.rs`, `apps/victory/src/main.rs`)**:
  - Running `victory.exe` with no arguments (or `victory gui`) launches the Per-Monitor V2 DPI-aware native Win32 GUI *before* `reserve_upload_space()` / `reserve_title_spare()`, preventing shell file-picker extensions from fragmenting the title's reserved virtual address space.
  - Clicking Launch spawns a clean child `victory.exe run <exe> --console <model> --execute` with inherited stale `VICTORY_*` stripped and exact GUI settings injected.
  - 5 tabs: (1) Game paths, cache/data isolation, console mode, DXGI discrete GPU selector (`streamline::enumerate_adapters`), display & input; (2) Resolution, FPS cap, DLSS mode/preset, Frame Generation (DLSS/FSR3/MFG), Ray Tracing & lighting; (3) Performance HUD configuration + live double-buffered `VictoryHudPreview` 1:1 WYSIWYG canvas; (4) Performance presets & engine acceleration switches; (5) Custom `VICTORY_*` overrides editor + live read-only effective environment preview.
- **New Scheme A In-Game Performance HUD (`crates/victory-gpu/src/host/hud.rs`, `host/font.rs`)**:
  - Controlled exclusively by launcher env switches (`VICTORY_HUD`, `VICTORY_HUD_POS`, `VICTORY_HUD_CPU_MODE`, `VICTORY_HUD_ITEMS`) with 4-corner docking.
  - Displays Base FPS + frame time, Frame Gen FPS + multiplier, Ray Tracing state (wired to `hwrt::requested()` -> `HWRT ON` / `SW RT` / `OFF`), DLSS mode/preset, Frame Gen state, Output & DLSS internal render resolution, GPU utilisation % + ms, VRAM (including shared) & RAM commit, and per-core real-time CPU utilisation sampled via `ntdll!NtQuerySystemInformation(8)` (logical-core colour heat-bars + numeric percentages by default, toggleable to physical-core dual-column bars).
  - Software pixel rasteriser (`render_preview_bgra`) is shared 1:1 between `victory-gpu` swap-chain compositing (`R8G8B8A8` / `B8G8R8A8` / `R10G10B10A2` / `R16G16B16A16_FLOAT`) and the launcher GUI's live preview pane.
- **Verification**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: pass (0 warnings).
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: pass (0 warnings).
  - `cargo test --locked -p victory-core --lib -- launcher_config`: `3 passed, 0 failed`.
  - `cargo test --locked -p victory-gpu --lib -- host::hud`: `4 passed, 0 failed`.
  - `cargo test --workspace --locked`: all crate suites passed (`victory` `52/52`, `victory-gpu` `880/880`, `victory-shader` `476/476`, plus all other crates; note pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs` triggers `xtask` policy length check).
  - `cargo build --release --locked -p victory`: succeeded cleanly; `target\release\victory.exe` launched on real desktop and visually verified across all 5 tabs and live Scheme A HUD preview canvas (4 minor Chinese label truncations caught on first screenshot pass and fixed, rebuilt, and re-verified).
- **Win32 `WndProc` `RefCell` re-entrancy fix (`apps/victory/src/launcher.rs`)**:
  - **Root cause**: `handle_command` held `STATE.borrow_mut()` while calling `refresh_dynamic_views()` -> `SetWindowTextW`, which synchronously dispatched `WM_CTLCOLORSTATIC` back into `main_wnd_proc`, causing `STATE.borrow()` to panic (`RefCell already mutably borrowed`) across the `extern "system"` boundary; modal dialogs (`browse_exe`/`browse_folder`/`msg_box`) and `EN_CHANGE` echo could also re-enter `STATE`.
  - **Fix**: separated `BG_BRUSH`/`UI_FONT`/`UI_DPI`/`SUPPRESS_EVENTS` into lock-free `Cell` TLS slots and `PREVIEW` into its own `RefCell<PreviewState>` (updated purely in memory before `InvalidateRect`), introduced RAII `SuppressGuard` around programmatic control updates, detached all modal dialogs and external spawns from any `STATE` borrow via `with_state(...)`, and replaced every `.borrow()`/`.borrow_mut()` in the module with `try_borrow()`/`try_borrow_mut()`.
  - **Verification**: `cargo clippy -p victory --all-targets --locked -- -D warnings` + `cargo build --release --locked -p victory` passed cleanly; full 12-step interactive desktop QA on `target\release\victory.exe` (toggling checkboxes across Tabs 1/2/4, toggling HUD off/on, switching HUD CPU view to physical dual-column & top-right dock live, adding/toggling/deleting custom ENV entries on Tab 5, resetting defaults, and closing) passed `12/12` with zero panics.

---

</details>

<a id="j026"></a>

## J026 · Recording · Capture the back buffer

Combine GPU capture with full-clip checks when verifying cross-copy hazards and foliage. Limit fast-float changes to verified cases.

12-05 · [中文记录](../../../journal/graphics/early-visuals.md#j026)

<a id="source-j026"></a>

<details>
<summary>J026 · Original field notes (historical, not current defaults)</summary>

## 2026-12-05: Direct GPU Recorder, Cross-Shadow Flicker Elimination, CPU/Texture Hot-Path Optimisation, Exact Fast-Float Whitelist & Dual-Run 45s Sign-Off

### 1. Direct GPU Back-Buffer Recorder & Full-Clip Visual QA Methodology
- **Async D3D12 back-buffer video recorder (`crates/victory-gpu/src/host/recorder.rs`, `host.rs`, `apps/victory/src/run.rs`)**:
  - Added `VICTORY_GPU_RECORD=<off-repo.mp4>` (enforced via `victory_core::ensure_outside_repo`) with a 3-slot `D3D12_HEAP_TYPE_READBACK` ring and background `victory-record` thread piping raw RGBA frames into `ffmpeg` (`h264_nvenc` / `libx264` fallback), gated optionally by `VICTORY_GPU_RECORD_TRIGGER`, `VICTORY_GPU_RECORD_CQ`, and `VICTORY_GPU_RECORD_FPS`.
  - Captures exact post-composition/post-HUD swap-chain frames at full speed without desktop-capture focus interference or manual UI automation.
- **Documented visual QA standard (`AGENTS.md`, `docs/ai-research-guide.md`)**:
  - Replaced ~1 fps `.mp4`-only subagent spot checks with mandatory offline full-clip unique-frame deduplication, horizontal motion-compensated 1-frame A-B-A / 2-frame A-B-B-A tile scanning (`CanopyScan`), native-resolution 8-consecutive-unique-frame ROI peak strips, dual verification (parent inspection + persistent `flash` `research` subagent), and a two-run full-speed ~45s (~2,000 unique frames) zero-dropout sign-off bar.

### 2. Cross-Shadow RAW & Foliage Dropout Elimination (`host/cross.rs`, `host.rs`, `draw.rs`, `list.rs`, `list/thin.rs`, `queue/behind.rs`, `descriptor/host.rs`)
- **Root cause of 1–2 frame foliage/geometry dropouts**: intra-submission cross-list and same-list cross-shadow RAW hazards (`Step::GpuWrite(writer)` followed by `Step::Refresh(reader)` where `!Arc::ptr_eq(writer, reader)`) allowed a second shadow aliasing the same guest buffer range to read stale bytes before CPU relay write-back.
- **Fixes**:
  - Added `cross::cut_for_intra_raw` to split submissions when a later list reads an overlapping range written by another shadow or non-shadow write, letting `cross::plan` emit GPU-to-GPU copies without stalling on CPU relay.
  - Added `cross::resolve_same_list_overlaps` / `resolve_same_list_writes` and `cross::record_same_list_sync` (on by default; `VICTORY_SAME_LIST_SYNC=0` disables) to record inline GPU-to-GPU copies bracketed by Enhanced `D3D12_BUFFER_BARRIER`s (or legacy Aliasing + UAV barriers) inside the same open command list, excluding self-overwrites on sub-ranges.
  - Blocked submission joins (`joinable` / `note_join_cross_raw`) across cross-shadow RAW overlaps and eliminated per-flight `Arc` clones / map allocations in flight range tracking via deduplicated TLS merge buffers.
  - Added unit test `same_list_overlaps_resolve_latest_and_exclude_self_overwrites` in `crates/victory-gpu/src/host/cross.rs`.

### 3. CPU Submission, Recording, Memory & Texture Hot-Path Optimisations (Steps 5A, 5B-1, 5B-2)
- **Soft-view sharding & single-pass AVX2 diff-copy (`crates/victory-hle/src/modules/xmem.rs`, `crates/victory-gpu/src/safecopy.rs`)**:
  - Sharded `LAZY` into 64 independent 4 MiB `RwLock` buckets (`LAZY_SHARDS_MAP`) plus a fast-path-skipped `LAZY_SPANNING` map, eliminating contention between `FRONT wide` workers and title map/unmap traffic.
  - Added `victory_safe_page_diff_copy` in `safecopy.rs` to compare 128 B chunks via AVX2 and stream-copy immediately upon the first mismatch without re-reading title memory.
- **Descriptor table & draw-path hot spots (`descriptor/host.rs`, `descriptor.rs`, `draw.rs`, `pipeline/host.rs`)**:
  - Added 2-frame idle retention on `ListView`, `with_listed_entries`, `FreshTableBatch::with_session`, monotonic `span_uav_writes` cursor, and batched `plan.direct` writes.
  - Added `HostPipeline::is_bake_shader` + `State::targets_square_mrt4` reducing `is_bake_draw` to O(1).
  - Upgraded `RootSlot` to track `ready_epoch` / `uav_written_epoch` (skipping redundant `Arc::clone`, `refresh`, and `shader_writes` within the same `write_epoch`) and added `State::root_view_cache` for aligned direct root CBV/SRV bindings.
- **Texture hashing & staging consistency (`texture.rs`, `shadow.rs`, `host.rs`, `queue/behind.rs`)**:
  - Added `sub_pool_each_isolated`, parallel `digest_tex` (`>= 2 MiB`), adaptive cold-texture blind-check backoff (`clean_blinds >= 4` -> `hash_every * 4`), `INITIAL_HOT_FRAMES = 4` (extended to `64` only on `found_blind`), `PRELUDE_WORKERS = 2`, and early-out on `check_intra_raw` outside `diagnostics` builds.
  - Fixed a hash-algorithm mismatch where `Staging::note_held` stored `digest_tex` hashes while `texture::unchanged()` hashed with single-threaded `digest`, forcing `>= 2 MiB` textures to re-upload every check; unified both on `digest_tex` with a non-blocking in-place read-lock fast path (`title_memory_reading_of_now`), cutting 5 s `heap_textures` time from `836 ms` to `498 ms` (`unchanged`: `313 -> 113 ms`).
- **Falsified & reverted (`a89f-5b2`)**: outer parallel scheduling around `stale_of_with` combined with `sub_wide_threads = clamp(2, 6)` regressed `cpu_submit` by `+1.8 ms` due to worker wakeups on small clean spans and core oversubscription; cleanly reverted to single-layer `merge_under_writes_with` and `clamp(2, 4)`.

### 4. Exact Fast-Float Whitelist & Character NaN Blotch Root Cause (Step 5C)
- **Mathematical soundness hardening (`crates/victory-shader/src/emit/bitcode.rs`, `lower.rs`, `emit/mod.rs`, `valu_tests/cost_checks.rs`)**:
  - Removed the heuristic 2-level `is_risky_inf_source` blacklist in `bitcode.rs`.
  - Replaced `LEGACY_SAFE (4)` gating with an exact mathematical whitelist `legacy_mul_proven_safe` (`a == b || not_zero_finite(a) || not_zero_finite(b) || (bounded(a, 12).is_some() && bounded(b, 12).is_some())`) plus exact single-sided `bounded` / two-sided `FMin(FAbs(a), FAbs(b)) == 0.0` fast paths inside `legacy_mul`.
  - Guarded `F16_RTZ (32)` direct `legacyF32ToF16` emission behind `bounded(x, 12) <= 15.0` (`|x| <= 32768`), routing unbounded HDR inputs through `f16_toward_zero` so values `> 65504` clamp to `±65504` instead of turning into `±Inf`.
  - Expanded `fast_float_validates_shrinks_and_protects_zero_times_log_zero` to verify 6 unbounded `0 * ±Inf` / `0 * NaN` cases and `v_cvt_pkrtz_f16_f32(±70000.0) == 0xFBFF_7BFF` on both host DX12 and WARP (passed in `1.80s`).
- **Character clothing/skin 20×20 dark-blotch bisection**:
  - `a90a-ff53-exact` (`VICTORY_FAST_FLOAT=53`) still showed character clothing/arm dark NaN blotches.
  - `a90b-ff0` (`VICTORY_FAST_FLOAT=0`) was 100% blotch-free (confirming always-on Wave64 `had_pair_meet` + `LdsRun` is visually clean).
  - `a90c2-ff52` (`VICTORY_FAST_FLOAT=52` = `LEGACY_SAFE(4) | MINMAX_MED3(16) | F16_RTZ(32)`, omitting `BINOP_SAFE(1)` `nsz|arcp` / `FMad` fusion) after warming `3,935` active shaders and `4,019` used PSOs was **100% blotch-free** (`CanopyScan max=3.15, >=5: 0`).
  - Set `VICTORY_FAST_FLOAT=52` as the default for non-Safe presets in `crates/victory-core/src/launcher_config.rs` (overridable via `custom_env`).

### 5. Temporary Probe Cleanup & Final Dual-Run 45s Sign-Off (Step 6)
- **Cleanup**: removed temporary `crates/victory-gpu/src/tree_probe.rs` and all hooks (`lib.rs`, `draw.rs`, `host.rs`, `list.rs`, `descriptor/host.rs`), retired temporary diagnostic switches (`VICTORY_HEAP_BUF_CULL`, `VICTORY_HEAP_BUF_ALL`, `VICTORY_PRESENT_SETTLE`, `VICTORY_CROSS_WAIT_ONLY`, `VICTORY_LOG_SAME_LIST_RAW`) and unused `shadow.rs::is_write_combined`, and fixed remaining clippy lints (`spin_loop` in `shadow.rs`, redundant `return` in `host/cross.rs`). `Cargo.lock` remained untouched (`git diff Cargo.lock` empty).
- **Dual-run 45s full-speed verification (`release`, native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, default launcher config with `VICTORY_FAST_FLOAT=52`, HUD enabled, direct GPU 60 fps NVENC capture)**:
  - **Run 1 (`a91a-final-45s-s42`, Seed 42)**: `status=PASS`, `error_count=0`, `walk_freeze_count=0`, `remap_missed=0`, `gpu_record_frames=984 (dropped=14)`, `unique_frames=980`, `fps_avg=19.61` (`1st=20.62`, `2nd=18.59`; 78 newly visited area PSOs compiled mid-walk and cached into the `691 MB` library), `cpu_submit=29.76 ms`, `gpu_busy=26.01 ms`, `mem_committed_peak=30,220 MB (< 30,500 MB)`. `CanopyScan`: `canopy_max_score=14.57 (>=15: 0)`; all top-5 peak strips verified as foreground sign/pole/HUD parallax false positives — **0 foliage dropouts, 0 character blotches**.
  - **Run 2 (`a91b-final-45s-s137`, Seed 137)**: `status=PASS`, `error_count=0`, `walk_freeze_count=0`, `remap_missed=0`, `gpu_record_frames=1,040 (dropped=17)`, `unique_frames=1,000`, `fps_avg=20.80` (`1st=21.46`, `2nd=20.14`), `cpu_submit=27.00 ms`, `gpu_busy=25.78 ms`, `mem_committed_peak=29,901 MB (< 30,500 MB)`. `CanopyScan`: `canopy_max_score=25.92`; all top-5 peak strips verified as foreground sign pole / van rear-window specular glint / passing seagull / foreground signage parallax false positives — **0 foliage dropouts, 0 character blotches**.
  - **Combined visual coverage**: `1,980` unique rendered frames (`2,024` recorded frames) across two distinct patrol seeds; both parent native-resolution inspection and the independent `Video Visual QA Reviewer` (`flash`) subagent signed off **PASS** (`10/10` top peaks confirmed as foreground sign/pole/van glint/seagull/HUD parallax false positives; `0` foliage dropouts, `0` character NaN blotches, `0` texture or HUD artefacts).
- **Final static, unit-test & policy gate sign-off (2026-12-05)**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test --workspace --locked`: **PASS** across all workspace crates (`victory` `52+3`, `victory-core` `27`, `victory-formats` `87`, `victory-game` `43`, `victory-gpu` `889`, `victory-hle` `416+2`, `victory-loader` `75+4`, `victory-pe` `36`, `victory-pipeline` `13`, `victory-shader` `477`, all `0 failed`; only the pre-existing untouched upstream `crates/victory-loader/src/heap_sites/frame_users.rs` triggers `xtask`'s hex-run policy check).
  - `cargo test --locked -p victory-gpu --features diagnostics --lib -- hwrt wbi descriptor::host cross` (with Windows Kits `dxcompiler.dll` on `PATH`): **PASS (`119 passed, 0 failed`)**.
  - `cargo xtask policy`: **0 violations** across all modified/added files and documentation (sole remaining hit is the pre-existing untouched `frame_users.rs`); `git diff Cargo.lock` is empty.

---

</details>

<a id="j027"></a>

## J027 · Characters · Hair and limb smearing

Isolate FMAD and approximate reciprocal behaviour visually. Assess floating-point allowances separately from faster CPU uploads; speed cannot justify rendering errors.

12-05 · [中文记录](../../../journal/graphics/early-visuals.md#j027)

<a id="source-j027"></a>

<details>
<summary>J027 · Original field notes (historical, not current defaults)</summary>

## 2026-12-05 (Phase 2): Hair-Smudge `FMAD`/`RCP_ARCP` Fix, CPU-8A..8D / CPU-9A / GPU-3A Hot-Path Optimisations & Pre-Commit Cleanup

### 1. Hair/Limb Smudge Root Cause & Clean `FMAD` / `RCP_ARCP` Bit Split (`victory-shader`, `launcher_config.rs`)
- **Root cause proven by visual bisection**: comparing spotless `a118c3-bisect-ff52` (`VICTORY_FAST_FLOAT=52`) against smudged runs (`a90a` `ff53`, `a97b` `ff124`, `a118a/b` `ff118`) isolated the jumping hair/limb black-smudge artefact to `ALLOW_RECIPROCAL` (`arcp`) emitted on `v_rcp_f32` / `v_rcp_iflag_f32`. Relaxing reciprocals broke RDNA2's integer-division scale (`0x4f7ffffe`) and stripped `precise` in NVVM on `v_div_scale_f32` + `v_rcp_f32` + `v_div_fixup_f32` sequences.
- **Fix (`emit/mod.rs`, `emit/lower.rs`, `emit/bitcode.rs`, `emit/bitcode/opt.rs`, `valu_tests/cost_checks.rs`)**:
  - Split `fast_float::FMAD_RCP (64)` into `FMAD (64)` (pure `FMad` + `mark_fmad_candidate`, strict IEEE reciprocals) and opt-in `RCP_ARCP (128)` (`arcp` on `v_rcp_f32` only; `v_rcp_iflag_f32` is now unconditionally strict IEEE `1.0 / a`), raising `ALL` to `255`.
  - Updated `cost_checks.rs` test #5 to `ff116` (`LEGACY_SAFE(4) | MINMAX_MED3(16) | F16_RTZ(32) | FMAD(64)`) and added host DX12 + WARP bit-exact regression checks for `v_rcp_f32` under `ff116` and `v_rcp_iflag_f32` under `ff::ALL`.
  - Fixed `collapsible_if` lint in `emit/bitcode/opt.rs`.
- **Launcher defaults (`crates/victory-core/src/launcher_config.rs`)**:
  - Persisted spotless `VICTORY_FAST_FLOAT=116` for non-Safe presets, plus `VICTORY_HW_RT_TUNE_FLAGS=1` (under `RtMode::HwRt`), `VICTORY_OFF_TITLE_CCD=vcache` & `VICTORY_WIDE_THREADS=6` (under `submit_split`), and `VICTORY_NARROW_ACCESS=1` (under `narrow_barriers`).

### 2. CPU-8A..8D, CPU-9A & GPU-3A Hot-Path Optimisations (`victory-gpu`)
- **Lock-free shadow staleness & cached UAV flags (`shadow.rs`)**: added `desc_info: OnceLock<(u64, bool)>` caching `allow_uav()`, lock-free `copy_stale_lockfree` (`fetch_max(now, Release)`), and atomic `Shadow::landed`.
- **L2-resident descriptor views & batched dynamic/table copies (`descriptor/host.rs`)**:
  - Flattened `ListViews` into `made: HashMap<[u32; 3], u32>` + `entries: Vec<Option<ListView>>` (storing `view: None` whenever `buf_copy.is_some()`).
  - Added zero-clone `stage_listed_with` (`with_view_at`) and `HostHeap::mirror_with` (`quick` fast path), plus `view_home_exact` skipping `resource::element(format)` when `raw || stride > 0`.
  - Added cross-draw `PendingTableCopies` (`CHUNK = 256`, caching `dst_heap` across flushes until `flush_and_release()`).
  - Added `HostHeap::raw_srv_batched`, `raw_uav_batched`, and `null_raw_batched` backed by `ListViews::raw_made` (`RAW_SLOTS = 8192`, `CBV_SLOTS = 8192`) + lock-free `pin_dynamic_ref_with`, eliminating `GetDesc()`, per-slot `self.kept[index]` locking, and global `RETIRED` mutex contention on dynamic root SRVs/UAVs.
- **Draw-path & table-cache compaction (`draw.rs`)**:
  - Compacted `FreshTable` to a 40-byte inline-1 `ReadyStorage` union (`size_of::<((u64, u32, u64), FreshTable)>() <= 64`, 0 heap allocations for 0/1-reader tables) populated immediately on table miss.
  - Compacted `SameEntry` (`(u64, u64, ResourceType, usize, u8)`), keyed `SAME_BUF_ENTRIES` on `write_epoch`, switched `tables.direct` to zero-clone `mirror_with`, added per-list `RootCache` bitmask deduplication of root SRV/CBV/UAV GPU VA and root descriptor table COM calls, and skipped redundant non-bake `early_textures` passes once `host.buffer_frame != 0`.
  - Added fine-grained `ROOTS_PROF` and `TABLES_PROF` counters gated strictly behind `VICTORY_PROF_TABLES=1`.
- **Submit/list teardown & Enhanced Barrier upgrades (`host.rs`, `host/send.rs`)**:
  - Removed false `changed_something()` on `Vacant` in `HostList::transition`/`settle`; added `HostList::has_coming` / `has_prelude` atomic guards and fast-path skips in `HostList::reset()`/`close()` to avoid locking empty `BATCH_SPARES`/`twins`/`coming`/`prelude`/`pipelines` structures.
  - Gated synchronous `land()` behind `VICTORY_SUBMIT_LAND_ASYNC` (toggled on) and upgraded `Own::record` in `host/send.rs` to emit stage-scoped Enhanced `D3D12_BUFFER_BARRIER`s when `enhanced_barriers()` is active.

### 3. Measurements & Falsified Experiments Cleanup
- **Controlled benchmarks (native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`)**:
  - `a120b` (30 s baseline pre-8B): `27.10 FPS`, `submit = 22.35 ms`, `gpu_busy = 23.06 ms`, `gpu_util = 60.72%`, `THIN = 203.7 ms`, `early = 539 ms`.
  - `a120c` (CPU-8B + GPU-3A): stationary reached `34.9 FPS` (`gpu_util = 89%`, `THIN = 139.7 ms`, `submit = 19.6 ms`); walk sec 4–9 held `31.0–31.5 FPS` (`submit = 18.1–20.0 ms`, `THIN = 147–155 ms`, `gpu_busy = 20.6–22.3 ms`, `early = 0 (0 ms)`); full 30 s average (`25.72 FPS`) only dipped because 13 cold `-mask` PSOs compiled mid-walk (`make_ms_each = 2,373 ms`).
  - `a121a-xray-8c` (15 s heavy X-Ray post-8C vs `a119a-xray`): `24.55 FPS` vs `20.53 FPS` (`+4.02 FPS` under profiling), `mem_peak = 28,730 MB` (`-678 MB`), `bind_early: 15.1 -> 6.0 ms`, `tables.direct: 11.0 -> 6.8 ms`, `flush: 3.9 -> 1.3 ms`, `reset_close: 18.3 -> 16.6 ms`, `after_send: 3.4 -> 0.2 ms`.
- **Falsified & removed experimental plumbing (`watch.rs`, `shadow.rs`, `host.rs`)**:
  - Removed unused `GuardedBatch`, `guard_batch_disjoint`, `is_view_hint`, `Shadow::is_guarded`, `update_with_ahead_guarded`, `update_with_guarded`, `VICTORY_SPLIT_LARGE_MB` (regressed guarded shadows in `a120a`), and `VICTORY_ALIAS_HOT_MS` / `alias_hot` (regressed `stale_under_flights`), deleting `~500` lines of dead code.
- **View-guard linearizability fixes caught by pre-commit stress testing (`watch.rs`, `host.rs`)**:
  - Unified `ensure_asked`'s fallback view-guard path onto `guard_and_commit` (removing dead `publish_known`), eliminating a race where a concurrent reader hitting the `known_view` fast path could bypass `Asking::hold` and observe `g.clean` before the slow path wrote `WRITTEN_EPOCHS`.
  - Fixed `guard_stripe`'s `deferred_aliases` re-lock path to commit a fresh `deferred_now = next_asking()` into `WRITTEN_EPOCHS` *after* all cross-shard aliases are verified `PROTECTED && ALIASED && !OPENING` and *before* marking the parent block clean/published, eliminating lost writes during cross-shard alias protection (`no_write_through_another_view_is_lost_between_askers`).
  - Shared `watch::one_submission_test()` between `watch.rs` and `host.rs` `ask_once`/`ask_once_end` unit tests so parallel test execution cannot stomp another test's active `JOURNAL.ahead` window.
- **Pre-commit CI & policy verification (2026-12-06)**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - Workspace unit & integration tests: **PASS** across every workspace crate (`victory` `52+3`, `victory-core` `27`, `victory-formats` `87`, `victory-game` `43`, `victory-gpu` `895` × 3 consecutive runs + `watch::many_askers_tests` `50/50` stress runs, `victory-hle` `416+2`, `victory-loader` `75+4`, `victory-pe` `36`, `victory-pipeline` `13`, `victory-shader` `484`, all `0 failed`).
  - `cargo test --locked -p victory-gpu --features diagnostics --lib -- hwrt wbi descriptor::host cross`: **PASS (`124 passed, 0 failed`)**.
  - `git diff Cargo.lock`: empty; `cargo xtask policy --staged`: **PASS (0 violations)**.
- **Open leads for next optimisation pass**:
  - Benchmark CPU-8D (`raw_srv_batched` / `ListViews::raw_made`) against `a121a`'s `bind_roots.rsrv` (`9.9–78.0 ms`).
  - Investigate guarded-alias `VirtualProtect` convoy (`glock = 15.19 ms`, `pcov = 6.14 ms`, `hot = 340–371`; candidate `VICTORY_GUARD_HOT` tuning).
  - Profile top-10 GPU shaders and remaining legacy barriers in `record_prelude`.

---

</details>

<a id="j028"></a>

## J028 · Marina · Skin artefacts and late textures

Separate non-finite colours from the marina texture backlog and test the SM 6.0 comparison path. Report loading drain time and walking frame rate separately.

12-06 · [中文记录](../../../journal/graphics/early-visuals.md#j028)

<a id="source-j028"></a>

<details>
<summary>J028 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 (Batch #1): Zero Character NaN Blotches, Marina Dock Texture Catch-Up Fix, SM 6.0 `CARD_COMPARE` Wave-Shuffle & CPU-8E/9A Stabilisation

### 1. Root-Causing & Eliminating Character Skin/Cloth Black NaN Blotches (`victory-shader`, `launcher_config.rs`)
- **Hypothesis & elimination**: `a127a` (`VICTORY_FAST_FLOAT=374`, enabling `BINOP_FAST(2)`, `FMAD(64)`, and `SAFE_DOMAIN(256)`) re-introduced black NaN blotches on character limbs and clothing. Isolating the shader transforms proved three separate causes:
  1. `BINOP_FAST(2)` (`nnan ninf fast`) and `FMAD(64)` allow NVVM to contract/reassociate expressions that produce NaN on skin/cloth lighting paths.
  2. `SAFE_DOMAIN(256)` previously clamped negative inputs on `v_rsq_*` and `v_log_*` to `0.0`, turning `NaN` into `±Inf`.
  3. `scrub_nan` in `emit/lower.rs` used float `FAbs + fcmp uge`, which NVIDIA's fast-math backend could fold away.
- **Fix (`crates/victory-shader/src/emit/lower.rs`, `emit/mod.rs`, `valu_tests/cost_checks.rs`, `crates/victory-core/src/launcher_config.rs`)**:
  - Rewrote `scrub_nan` to an integer bit-test `(bitcast(f) & 0x7FFF_FFFF) >= 0x7F80_0000` (`pred::IUGE`), immune to fast-math elimination.
  - Restricted `SAFE_DOMAIN` clamping strictly to `v_sqrt_f32`/`v_sqrt_f16` (`op == 24`).
  - Decoupled `fast_mad` strictly to `FMAD(64)` and limited `v_rcp_f32` under `RCP_ARCP(128)` to `ALLOW_RECIPROCAL` only.
  - Promoted spotless defaults in `launcher_config.rs`: `VICTORY_FAST_FLOAT="180"` (`LEGACY_SAFE(4) | MINMAX_MED3(16) | F16_RTZ(32) | RCP_ARCP(128)`) and `nan_scrub: true` (matching unit tests updated).

### 2. Fixing Slow Marina Dock White-Clay Texture Streaming (`launcher_config.rs`, `descriptor/host.rs`, `draw.rs`)
- **Root cause (`a128a` took ~21 s to finish initial dock textures)**: three stacked throttles starved initial scene-load uploads on 32 GiB RAM + 24 GiB VRAM hosts:
  1. `launcher_config.rs` defaulted `VICTORY_TEXTURE_CATCHUP="0"` and `VICTORY_TEXTURE_STAGE_MS="32"`.
  2. `Due::ordered` (`descriptor/host.rs`) interleaved tens of thousands of already-uploaded speculative `recheck` entries ahead of never-uploaded `fresh` textures (~49.9 K wasted rechecks during initial scene load).
  3. `draw.rs` gated `texspk_cap_ms` and `catchup_active` on soft `residency::pressured()` (`avail_phys <= 3 GiB`, which latches permanently true ~11 s after boot on 32 GiB RAM despite ample commit headroom and >10 GiB free VRAM), slashing the pass budget to `8 ms` and capping bytes at `64 MiB`.
- **Fix**:
  - Enabled `VICTORY_TEXTURE_CATCHUP="1"` and `VICTORY_TEXTURE_STAGE_MS="64"` in `launcher_config.rs`.
  - Partitioned `Due::ordered` during fresh-scene backlogs (`fresh.len() >= 64`) so already-uploaded `recheck` entries (`checked_pos != NO_CHECKED`) yield behind streaming `again` and never-uploaded `fresh` slots (`49,879 -> 0` wasted rechecks).
  - Switched `texspk_cap_ms` and `catchup_active` in `draw.rs` from soft `pressured` to `critical_commit()`, gated `catchup_active` on fresh-texture backlog (`fresh_due >= 512 && on_time >= 512 && room && !critical`), scaled `> 12 GiB` VRAM catch-up cap to `12x` (`96 ms` while catching up, returning to `16 ms` once drained), and floored `bytes_at_most` during `catchup_active && !critical && live_staging_bytes < 256 MiB` to `192 MiB/frame`.
- **Verified result (`a130a`/`a130b`/`a130c`)**: initial scene load drains `41,342` textures / `1,359 MiB` in ~2–3 s with `0` byte-limit stops (`a128a`: ~21 s); visual storyboard confirms fully textured trees, boats, and piers with zero white clay models.

### 3. SM 6.0 Wave-Shuffle `CARD_COMPARE` & Enhanced Barrier Overhead Reduction (`host.rs`, `list.rs`)
- **GPU card-compare (`crates/victory-gpu/src/host.rs`)**: added `CARD_COMPARE_SM6` and `CARD_COMPARE_BATCH_SM6` compiled via `hlsl::compile_compute_sm6` (`cs_6_0`, `-O3`, fallback to `cs_5_1`), halving `groupshared` from `parts[256]` (4 KiB) to `parts[128]` (2 KiB) with race-free disjoint phases, cutting `GroupMemoryBarrierWithGroupSync()` barriers from `9` to `3`, and folding the final 32 lanes inside Wave 0 with register-only `WaveReadLaneAt` (portable fallback when `WaveGetLaneCount() < 32`, bit-identical to `torn::hash`).
- **Barrier hot path (`crates/victory-gpu/src/list.rs`)**: replaced per-barrier COM `list.cast::<ID3D12GraphicsCommandList7>()` with cached `list.enhanced_list7()` and stack `[D3D12_BARRIER_GROUP; 2]`.
- **Verified result**: `cardmeter` compare lists dropped from `~1.1–1.2 ms` (`a127a` sync+compare `1.7 ms`) to `0.4–0.6 ms` (`sync+compare 0.9–1.1 ms`, `-0.7 ms` GPU).

### 4. CPU-8E Lock-Free Hot Paths & CPU-9A Regression Reverts (`descriptor/host.rs`, `draw.rs`, `cores.rs`, `watch.rs`, `inplace.rs`, `pipeline/library.rs`)
- **Kept CPU wins**:
  - `descriptor/host.rs` + `draw.rs`: lock-free `HostHeap::is_quick_key`, `FreshTableSession::frame()`, and `ListViews::placed_buf_keys` idle retention (`+4` frames).
  - `cores.rs`: `carve_last_core` (keeps `victory-submit` off Core 0 interrupts) and `keep_ask_core` (`THREAD_PRIORITY_HIGHEST` for `victory-ask`).
  - `watch.rs` + `inplace.rs`: default `ahead_gap()` = `8 MiB`, `victory-ask` pinned via `keep_ask_core`, unified `guard_stripe` onto single `cover_in_shard_mask` pass (`-143` lines), removed unused `inplace::aliased_any`.
- **Eliminated regressions caught by `a127a`/`a129a`**:
  - Reverted `victory-list-*` (`THIN`) thread priority demotion from `NORMAL (0)` back to `helper_priority()` (`+1`) in `cores.rs` (`THIN=0` starved the 8 command-list translators `163 -> 291..730 ms` and dropped `gpu_util` from `74% -> 40%`).
  - Kept `VICTORY_LIBRARY_KEEP_MB=1024` in `pipeline/library.rs` (`2048` kept a `1.27 GiB` library mapped on 32 GiB RAM, triggering `65–73 ms` NVMe hard faults on `refreshes`; `1024` compacted `1.27 GiB -> 339.6 MiB` on exit).

### 5. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 60 fps GPU NVENC + HUD)
| Run | Configuration | Marina Drain | Walk FPS | `cpu_submit` | `gpu_busy` (`compare`) | `mem_peak` | Visual QA |
|---|---|---|---:|---:|---:|---:|---|
| `a124b` | `ff=180`, `THIN=+1` baseline | ~15 s | `26.37` | `26.34 ms` | `27.48 ms` | `28,600 MB` | Spotless |
| `a129a` | `+catchup (96 ms) + SM6`, `THIN=0`, `1.27 GiB` lib | ~5 s (`18` byte stops) | `15.45` | `26.41 ms` | `25.86 ms` (`0.4–0.6 ms`) | `28,440 MB` | 0 blotches, `canopy_ge_5=0` (`THIN=0` + pagefile regressed walk) |
| `a130a` | `+THIN=+1 + 192 MiB catchup + compact` (start `1.27 GiB` -> exit `340 MiB`) | **~2–3 s (`0` byte stops, 41.3 K tex / 1.36 GiB)** | `25.79` | **`20.01 ms`** | **`23.46 ms`** (`0.4–0.6 ms`) | `28,302 MB` | 0 blotches, `canopy_max=4.84` (`>=5: 0`), `0` freezes |
| `a130c` | Hot compacted library (`loaded=4173, made=11, load=5 ms`), `nan_scrub=true` | **~2–3 s (fully textured)** | **`26.30`** (`1st=27.04`, stationary `31.1`) | **`20.49 ms`** (`-5.85 ms` vs `a124b`) | **`23.55 ms`** (`-3.93 ms` vs `a124b`) | `28,610 MB` | **PASS**: 0 blotches, 0 white models, `canopy_max=5.32` (only 1 hit >= 5: flying seagulls), `0` errors |

- **Next bottlenecks exposed for Batch #2 (`CPU-10A`) & Batch #3 (`GPU-5B`)**:
  - **CPU (`20.49 ms -> <= 14 ms`)**: single-threaded giant shadow refresh straggler inside `FRONT wide` (`tail_sum = 5.27 ms`, `peak = 5.46 ms` on one `174 MiB` shadow while 5 worker threads idle) + synchronous `ask_more = 5.5/frame` (`~2.4 ms`) + `WATCH_SUM` `pcov` (`vp = 259 / 3.20 ms`).
  - **GPU (`23.55 ms -> <= 16–18 ms`)**: top 6 compute shader families = `10.3 ms/frame` (check Wave64 `folded` vs `widen`/`half_meets` occupancy cliff on `64..112` VGPR shaders, `bitcode/opt.rs` LICM, `nonuniform_handles`, and `list.rs` barriers).

---

</details>
