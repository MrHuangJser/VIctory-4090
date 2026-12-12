# 32 GiB watermarks, CPU and shader costs

[简体中文](../../../journal/memory/2026-12-09-watermarks.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: List close, UI, readback and page protection](../stability/2026-12-08-runtime.md) · [Next: Barriers, transfers, mapping locks and GPU gaps](../performance/2026-12-09-transfer.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j074"></a>

## J074 · Wave 4C-1 · Boolean expressions

Share BoolExpr nodes in a compact DAG and simplify under known conditions to avoid repeated expansion during translation.

12-09 · [中文记录](../../../journal/memory/2026-12-09-watermarks.md#j074)

<a id="source-j074"></a>

<details>
<summary>J074 · Original field notes (historical, not current defaults)</summary>

## 2026-12-09 — Wave 4C-1: `victory-shader` Compact `BoolExpr` DAG, Coudert-Madre Care Minimization, Left-Associative BDD Prefix Sharing & `opt.rs` `select i1` / `Cmp` Passes (`-2.70 ms` p50 / `-3.19 ms` avg GPU)

### 1. Eliminated `victory-gpu` Micro-Optimisations (Isolated Out of Wave 4C-1)
- `SharedPbViews` (64-shard L2 placed-buffer CPU descriptor cache in `descriptor/host.rs`): passed 51/51 unit/GPU tests and `0` flicker (`opt40a`, `canopy_max=0.0`), but matched back-to-back A/B (`opt40a` ON vs `opt40b` OFF) regressed `VICTORY_THIN` by `+3.8 ms` (`149.5` vs `145.7 ms`) because the `~16.4K` cold `pb` misses/frame are largely single-use per-frame transient ring views with low cross-thread reuse; reverted.
- `opt40b` (`FillTo::SharedChunk`, `SpansL1`, `rw_sig` in `host.rs`, `host/card_steps.rs`, `host/cross.rs`): stripped back to `d63a5780` so Wave 4C-1 lands as a pure `victory-shader` commit without confounding `victory-gpu` CPU edits.
- `VICTORY_LIST_SOFT_CCD=1` + `VICTORY_THIN_THREADS=10` (verified from `opt05-softccd-bar` log): regressed FPS (`28.76`, min `17.1`, `cpu_submit 23.9 ms`, `refreshes 11.35 ms`) by stealing CCD0 V-Cache cores from title threads; kept disabled.

### 2. Wave 4C-1 (`victory-shader`: Compact `BoolExpr` DAG, Coudert-Madre Care Minimization, Left-Associative BDD Prefix Sharing & `opt.rs` `select i1` / `Cmp` Passes)
- **Root-cause diagnosis from 85-shader RTX 4090 D `cardmeter` census**:
  - Profiling the top 85 unique GPU shaders (weighted by `cardmeter` ms/frame) revealed `413,725` console instructions expanding to `800,984` DXIL instructions (`1.94x`), with `120,248` `select` instructions — dominated by pure `i1` boolean ROBDD blowups (`28.7%` of top heavy material pixel shaders, `41.6%` of the top folded compute shader at `26,547` `i1` ops, `30.5%` of the top barrier-heavy compute shader, `21.6%` of sibling folded compute shaders).
  - Three structural causes drove the explosion:
    1. `structure.rs::Bools` materialized canonical fixed-order ROBDDs directly as DXIL even when the original boolean circuit (`s_and`/`s_or`/`s_not`/`s_xor`) had an exponentially smaller algebraic DAG (e.g., 18 atoms expanding to `560` `select i1` instructions in a single pixel block), and `Bools::given` only restricted single forced atoms rather than simplifying modulo multi-atom care sets.
    2. `lower.rs::boolean` emitted right-associative ROBDD conjunction/disjunction chains (`a0 & (a1 & (... & tail))`), preventing `opt::REUSE` from CSE'ing shared prefixes (`a0 & !a1 & a2 & ...`) across multiple guards within and across dominated blocks (`13,677` distinct `and i1` pairs in one compute shader).
    3. `opt.rs::learn` (`FACTS`), `bool_implies`, and `bool_disjoint` did not inspect `Op::Select` with constant `i1` arms (`!c & f`, `!c | t`) or constant-on-left integer comparisons (`icmp eq K, x`), and single-use `xor(cmp(p, x, y), true)` left trailing `xor i1` instructions.
- **Implemented (`crates/victory-shader/src/structure.rs`, `emit/lower.rs`, `emit/bitcode/opt.rs`)**:
  - `structure.rs`: added `VarSet` (128-bit inline / heap-overflow exact variable support bitset), acyclic `BoolExpr` arena (`Const | Atom | Not | And | Or | Xor | Ite`) attached to ROBDD nodes strictly when `expr_vars ⊆ bdd_vars` (preserving exact SSA dominance), `restrict_expr` constant-folding during `given`, and exact Coudert-Madre `simplify_care(f, c)` gated monotonically on `min_lowering_cost(cand) < cur_cost` with `support(r) ⊆ support(f)`.
  - `emit/lower.rs`: upgraded `Lower::boolean` to emit the lower-cost representation between `best_expr` DAG and ROBDD (memoized via `expr_vals`), and flattened ROBDD conjunction/disjunction chains in `boolean_bdd` left-to-right (`And`/`Or` + 1-op left-associative `Select(va, false, acc)` / `Select(va, acc, true)`) so shared guard prefixes CSE across entire shaders via `opt::REUSE`.
  - `emit/bitcode/opt.rs`: taught `learn`, `bool_implies`, and `bool_disjoint` about `Op::Select` constant `i1` arms and symmetric `Cmp(EQ, k, x)`; canonicalized integer `Cmp(const, var) -> Cmp(swap_pred(p), var, const)`; added `i1` `And`/`Or`/`Select` implication/disjointness folds and single-use `xor(cmp(p, x, y), true) -> cmp(opposite(p), x, y)`.
  - Added Tier-1 unit tests: `compact_bool_expr_and_care_minimization_match_truth_table` (`crates/victory-shader/tests/unit/structure.rs`, exhaustive 4096-entry truth-table + care-minimization proof) and `bool_select_facts_cmp_canon_and_single_use_not_fold` (`crates/victory-shader/tests/unit/emit/bitcode/opt.rs`).

### 3. Verification (`opt41-wave4c1-bools`, 1440p Native DLAA, HWRT ON, FG OFF)
- **Offline 85-shader DXIL census & `dxil.dll` validation (`VICTORY_HOST_MAX_WAVE=32`)**:
  - **85/85 translated & validated by `dxil.dll` (0 errors)**; full `preload` translated **25,790** shaders and warmed **5,293** pipelines (`0` failures, `0` crashes).
  - Total DXIL instructions across top 85 GPU shaders: **`800,984 -> 741,707` (`-59,277`, `-7.40%`)**; `select`: **`120,248 -> 84,174` (`-36,074`, `-30.00%`)**; `arith`: **`336,621 -> 313,549` (`-23,072`, `-6.85%`)**; `68/85` shaders shrunk (`-25.8%` on top folded compute shader, `-19.6% to -25.0%` across all 5 heavy material pixel shaders, `-18.3%` on top barrier-heavy compute shader, `-874 to -1,379` instructions across every RT compute shader).
- **Unit tests & static gates**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test -p victory-shader --lib --locked`: **498/498 PASS** (including hardware RTX 4090 D `valu_tests`, `folded_tests`, `crosslane_tests`, `wave64_tests`, `ray_query_tests`, plus 2 new Wave 4C-1 unit tests).
  - `cargo test -p victory-gpu --lib --locked -- card_steps cross`: **43/43 PASS**.
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.
- **Live RTX 4090 D Road Benchmarks (`opt41-wave4c1-bools`, `opt42-wave4c1-pure` vs matched dirty-VRAM `opt40b-w4b1` & clean-VRAM `opt24-stripe1024`)**:
  - **GPU busy median (`opt41`)**: `24.30 ms` (`opt40b`) -> **`21.60 ms`** (`opt41`, **`-2.70 ms` / `-11.1%` GPU**; benchmark-window avg **`20.83 ms`**, beating even clean-VRAM `opt24`'s `22.80 ms` p50 / `22.99 ms` avg despite `1,626 MB` shared-VRAM spill from background desktop apps).
  - **Pure Wave 4C-1 confirmation (`opt42-wave4c1-pure`, after stripping `opt40b`)**: `0` shader translations and `0` runtime pipeline builds (`loaded=5329, made=0`), `0` flicker (`1,503` unique frames, `canopy_max=0.0`, `ge10=0`, `1f=0`, `2f=0`). Total run FPS (`22.67`, `refreshes` spiking `20–38 ms`) was dominated by a physical-RAM paging cliff (`RAM REAL SYS 30.1–30.6 / 31.6 GB`, idle OS + background desktop holding `9.04 GB` RAM + `4.2 GB` VRAM so `VRAM budget = 19.7 GB` with `1.5 GB` shared-RAM spill); during non-paging intervals `gpu_busy_ms` dropped to `15.4–21.3 ms`.
- **Dual Visual QA (`opt41-wave4c1-bools` & `opt42-wave4c1-pure` vs `baseline.mp4`)**:
  - Full-clip motion-compensated scan: `opt41` `1,569` unique frames (`canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`); `opt42` `1,503` unique frames (`canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`).
  - Parent storyboard + HUD inspection and independent `flash` Visual QA Reviewer (`opt41-wave4c1-bools.mp4`, storyboard, HUD crop) both confirmed **PASS** (100% parity on HUD, foliage, sky, RT reflections, shadows, lighting, and character; `opt41` recording retained off-repo).

---

</details>

<a id="j075"></a>

## J075 · CPU Cut 1 · Batch page protection

Batch VirtualProtect outside the lock to shorten critical sections. Screen synthetically before checking live waits.

12-09 · [中文记录](../../../journal/memory/2026-12-09-watermarks.md#j075)

<a id="source-j075"></a>

<details>
<summary>J075 · Original field notes (historical, not current defaults)</summary>

## 2026-12-09 — CPU Cut 1: Out-of-Lock Batched `VirtualProtect` (`VICTORY_GUARD_UNLOCKED_VP`) & Elimination of `HOT_DIFF` Sleep

### 1. Synthetic Bench Pre-Screening & Live Elimination of `VICTORY_GUARD_HOT_DIFF`
- **Synthetic `--release` throughput bench (`crates/victory-gpu/tests/unit/watch.rs::bench_watch_guard_throughput`, `VICTORY_PROF_REFRESH=1`, 4 concurrent guard threads + 2 writer threads over aliased 2 MiB views)**:
  - **Same-shard contention (`A1_same_shard_plain`)**: `VICTORY_GUARD_UNLOCKED_VP=1` vs `0` cut `guard_round` avg **`152.1 -> 103.8 us` (`-31.8%`)**, `p50` `150 -> 96 us`, `p95` `259 -> 196 us`, and slashed `GUARDS[shard]` mutex wait (`glock`) by **`-89.0%` (`266.6 -> 29.5 us/round`)**.
  - **Mixed L3-resident workload (`B/C_mixed`, 80% `diff_guarded` + 20% `plain_guarded` with AVX2 `page_diff_copy`)**: `UNLOCKED_VP=1` cut `glock` `-49%` (`72.6 -> 37.2 us/f`); `HOT_DIFF=150ms` looked favorable in the 8 MiB L3-resident bench (`frame_work` `-11.1%`, writer stall `-72.1%`).
- **Live RTX 4090 D A/B falsified `HOT_DIFF=150ms` (`opt43-watch-diffhot-uvp`)**:
  - On live `data-road` (`10–14` intra-frame submissions across hundreds of MiB of cold DRAM `file_cpu` buffers), keeping `diff_guarded` blocks writable for `150 ms` (~5 frames / ~60 submissions) doubled `copies` from **`85–100 MB/f` -> `174–193 MB/f`** and regressed `refreshes_ms` from `~10–11 ms` to `14–18 ms` (walk `29–32 FPS`, orbit `22–27 FPS`).
  - Per the zero-overhead elimination rule, `VICTORY_GUARD_HOT_DIFF`, `DIFF_GUARDED`, and `PLAIN_GUARDED` were cleanly stripped out of `watch.rs`, `shadow.rs`, and `host.rs` (regressed `opt43` recording deleted).

### 2. Implemented Changes (`crates/victory-gpu/src/watch.rs`, `tests/unit/watch.rs`)
- Added `VICTORY_GUARD_UNLOCKED_VP` (default on via `toggled!`), lock-free `PENDING_PROTECT: Bits`, and `GUARD_VP_GATE: RwLock<()>` (strict lock hierarchy `GUARD_VP_GATE -> GUARDS[0..N] -> SHARD_PENDING -> LEFT_ALONE.read()`).
- Added per-shard `Guards::pending_protect: Blocks` + monotonic `pending_tokens: Vec<(usize, u64)>` (`begin_pending`, `take_pending`, `cancel_pending`) so Pass 1 marks blocks pending under `GUARDS[shard]`, drops the shard lock, executes coalesced `VirtualProtect(..., PAGE_READONLY)` outside all `GUARDS` locks (`protect_runs_unlocked` and cross-shard coalesced `protect_alias_runs_unlocked`), and commits results in Pass 2 only if the token was not cancelled by a concurrent VEH fault (`settle_shard`) or `open_range` / `views_mapped` / `title_memory_unmapping`.
- Held `GUARD_VP_GATE.read()` across Pass 1 -> `VirtualProtect` -> Pass 2 in `guard_stripe` and across Phase 1A -> 1B -> 1C in `finish_deferred_aliases` (compile-time enforced by passing `&RwLockReadGuard<()>` to `protect_*_unlocked`), eliminating an ABA token-recycling race caught by our new multi-threaded stress test (`unlocked_vp_concurrent_guard_open_and_kernel_writing_never_leaks_readonly`) where `open_range` could cancel a pending token and another thread could re-allocate `PENDING_PROTECT` before the first thread executed `VirtualProtect`.
- Checked `!PENDING_PROTECT.any(ob, ob + 1)` on cross-shard lock-free alias fast paths in `cover_in_shard_plan`, `cover_in_shard_mask`, and `finish_deferred_aliases`, and added a lock-free parent-shard skip in `finish_deferred_aliases` Pass 2 when no parent has all aliases protected.
- Fixed `title_memory_changed` to remove unmapped/remapped blocks from `g.opened` unconditionally (avoiding stale hot-fault timestamps on Windows-recycled virtual addresses).
- Added Tier-1 unit test `unlocked_vp_concurrent_guard_open_and_kernel_writing_never_leaks_readonly` (passed 50/50 consecutive runs + 20/20 post-strip) and `#[ignore = "benchmark"]` `bench_watch_guard_throughput` in `crates/victory-gpu/tests/unit/watch.rs`.

### 3. Verification (`opt43b-uvp-only`, 1440p Native DLAA, HWRT ON, FG OFF)
- **Live `data-road` benchmark (`opt43b-uvp-only`, `VICTORY_GUARD_UNLOCKED_VP=1`)**:
  - **Overall FPS: `31.29`** (`1st half = 33.01`, steady walk **`35.8–37.0 FPS`**, **`2nd half (dual 360° orbit) = 29.60`** vs `opt39b`'s `28.44` / **`+1.16 FPS`**, **`max = 37.2`** vs `35.6` / **`+1.6 FPS`**).
  - `copies` restored to **`82.9–111.5 MB/f`**, `refreshes_ms = 8.4–9.4 ms` steady walk / `9.5–12.9 ms` orbit (`11.61 ms` run avg including spawn transition), `cpu_submit_ms = 18.6–20.7 ms` steady (`23.65 ms` run avg), `gpu_busy_ms = 23.12 ms`, `gpu_util = 68.2%` (`75–85%` steady), `commit = 30,400 MB`, `vram = 14,549 MB`, `0` D3D12 errors (only the normal frame-0 Streamline `presentCommon` notice).
- **Dual Visual QA (`opt43b-uvp-only` vs `baseline`)**:
  - Full-clip motion-compensated scan: `1,748` unique frames (`38.07 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0` (`0` peak strips).
  - Both parent inspection (`opt43b-uvp-only_hud.jpg`, `opt43b-uvp-only_storyboard.jpg`) and persistent `flash` Visual QA Reviewer (`opt43b-uvp-only.mp4`, storyboard, HUD) signed off **PASS** (`100%` visual/HUD/RT/foliage parity; `opt43b-uvp-only.mp4` retained off-repo).
- **Static & Unit Gates**:
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings` + `--all-features`: **PASS (0 warnings)**.
  - `cargo test -p victory-gpu --lib --locked -- watch::tests`: **40/40 PASS** (+ 20/20 stress loop).
  - Pre-push full-workspace `watch::many_askers_tests` caught a linearizability window where `guard_stripe` consumed `BESIDE.take(block)` and inserted `g.clean` before dropping `GUARDS[shard]` for out-of-lock `VirtualProtect` (or before re-verifying cross-shard aliases after `protect_alias_runs_unlocked`). Fixed by keeping `pending_clean_mask` local, deferring `BESIDE.take` and `g.clean.insert` until after all out-of-lock VPs and `advance_journal_committed` complete under `g`, and re-verifying both `need_same` and `need_cross` aliases after re-acquiring `g`; verified **10/10 consecutive runs (`80/80`)** of `watch::many_askers_tests` PASS plus full workspace `cargo clippy --workspace --all-targets --locked -- -D warnings`, `--all-features`, and `cargo test --workspace --locked --exclude xtask` 100% PASS.
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

</details>

<a id="j076"></a>

## J076 · CPU Cut 2 · Merge and steal small jobs

Coalesce small direct lists by weight and let ReadyPool steal heavy leading work. Check for extra queueing downstream.

12-09 · [中文记录](../../../journal/memory/2026-12-09-watermarks.md#j076)

<a id="source-j076"></a>

<details>
<summary>J076 · Original field notes (historical, not current defaults)</summary>

## 2026-12-09 — CPU Cut 2 / Plan S3-B: Adaptive Weighted Small Direct `HostList` Coalescing (`SOFT_RESET`) & Head-Weight `ReadyPool` Stealing

### 1. Synthetic Bench Pre-Screening & Eliminated Candidates
- **CCD1 cluster affinity (`0xfff000` + `IdealProcessor` / `+2` priority burst, `docs/cpu-serial-gap-plan.md` S3-A) — FALSIFIED & ELIMINATED**:
  - 8-round × 200-submission real-hardware 7900X3D synthetic bench (`4` CCD0 title threads, `4` CCD1 helpers, `8` CCD1 list workers on 512 KiB L2 working sets):
    - `hard_pin` (existing): **`813.7 us`** avg (`p99 = 979 us`, all 12 CCD1 LPs active `0xfff000`)
    - `cluster_ideal` (`0xfff000` + `IdealProcessor`): `827.4 us` (**`+1.7%` slower**, intra-CCD1 L2 thrashing)
    - `cluster_prio2` (+2 burst): `832.2 us` (**`+2.3%` slower**, `p99 = 1,001 us`, `max = 1,216 us`)
  - Eliminated immediately before touching live runs; `cores.rs` kept untouched.
- **S1 aggressive/calibrated `split_recording_weighted` (`MIN_WEIGHT=240` / `360`, `opt45` / `opt45b`) — FALSIFIED & ELIMINATED**:
  - Real-hardware synthetic scheduler bench (`bench_thin_scheduler_makespan`) showed lower CPU makespan, and live `opt45` lowered `card_idle` (`6.04 -> 4.18 ms`, 1st half `5.46 -> 2.90 ms`), **but** live RTX 4090 D A/B exposed a severe GPU & cross-shadow penalty from splitting additional compute/indirect lists beyond the legacy `2400/240` floor:
    - `opt45` (`MIN_WEIGHT=240` with bogus `max_command_count` scaling on O(1) `execute_indirect`): `lists/f = 261.0`, `cross-shadow +100 ops / +7.7 MB`, `title_gpu = 20.68 -> 25.85 ms` (`+5.17 ms`), `27.86 FPS`.
    - `opt45b` (calibrated O(1) `execute_indirect = 3`, `MIN_WEIGHT=360`): `lists/f = 167.3`, `title_gpu = 20.68 -> 22.42 ms` (`+1.74 ms`), `THIN thread_ms = 133.1 -> 140.5 ms`, `29.77 FPS`.
  - Cleanly reverted `split_recording_weighted` and `StageGate` back to the proven `2400/240` splitter (deleted `opt45`/`opt45b` recordings).
- **Real-GPU `HostList` coalescing pre-screen (`tests/unit/list.rs::bench_hostlist_coalescing`, RTX 4090 D)**:
  - `unmerged_220` (`220` lists/f): `rec_wall = 1.14 ms/f`, `rec_thread = 1.71 ms/f`, `ExecuteCL = 0.50 ms/f`, `gpu_wait = 1.99 ms/f`
  - `coalesced_100` (`100` lists/f): `rec_wall = 0.71 ms/f` (`-37.7%`), `rec_thread = 0.81 ms/f` (`-52.6%`), `ExecuteCL = 0.41 ms/f` (`-18.0%`), `gpu_wait = 1.55 ms/f` (`-22.1%`)
  - `coalesced_60` (`60` lists/f): `rec_wall = 0.41 ms/f` (`-64.0%`), `rec_thread = 0.31 ms/f` (`-81.9%`), `ExecuteCL = 0.21 ms/f` (`-58.0%`), `gpu_wait = 0.97 ms/f` (`-51.3%`)
- **Unweighted vs Adaptive Graham-Bound Coalescing (`opt44` vs `bench_thin_scheduler_makespan`)**:
  - Initial unweighted `opt44` (`MAX_SINGLE_WORK_OPS=48`, `MAX_MERGED_WORK_OPS=112`, `PARALLEL_FLOOR=6`) cut `lists/f` (`218.8 -> 123.5`), `cpu_submit` (`23.65 -> 22.12 ms`), `commit` RAM (`-1,036 MB`), and boosted 2nd-half 360° orbit (`29.60 -> 30.14 FPS`) with `0` visual regressions (`SOFT_RESET` verified PASS by dual visual QA), but serialized medium `Dispatch`/`ExecuteIndirect` lists onto 1 worker (causing `over50` spikes in `s06..s10` and `+51%` makespan in `bench_thin_scheduler_makespan`).
  - Switching to calibrated O(1) weighted cost (`Draw=1`, `Mesh=2`, `ExecuteIndirect=3`, `Dispatch=3/5`) + adaptive Graham-bound bucket cap (`max(total_cost / W, max_rec / 2)` clamped to `[10, 48]`, `MAX_SINGLE_COST=30`, `PARALLEL_FLOOR=8`) + head-weight `ReadyPool` stealing eliminated the Dispatch serialization regression in `bench_thin_scheduler_makespan` while preserving `-40%+` `HostList` reduction.

### 2. Implemented Changes (`host.rs`, `draw.rs`, `list.rs`, `list/thin.rs`, `tests/unit/list.rs`, `tests/unit/list/thin.rs`)
- `crates/victory-gpu/src/host.rs`: added `HostList::soft_reset_between_lists(&self) -> bool` (`leave_mesh`, `commit_in_list_writes`, `twins_to_depth(false)` returning whether depth-twin restoration clobbered host bindings).
- `crates/victory-gpu/src/draw.rs`: added `State::stale_host_targets: bool` and `State::soft_reset_between_lists(list, pipeline, clobbered)` resetting all guest D3D12 bindings (restoring non-default blend/stencil/depth-bounds and unbinding stale RTVs/DSV before any graphics draw without `OMSetRenderTargets`) while preserving `dynamic`, `fresh_tables`, `list_cbv_cache`, `bound_psos`, `shared_root_ready`, `root_view_cache`, `bound_view_heap`, `heap_buffers_ready`, `heap_strides_ready`, `ambient_tables`, and valid `host_*` shadow caches.
- `crates/victory-gpu/src/list.rs`: added `pub(super) fn soft_reset(this: This, pipeline: This)`.
- `crates/victory-gpu/src/list/thin.rs`: added `SOFT_RESET` opcode, `VICTORY_THIN_COALESCE_LISTS` (`toggled!`), O(1) `Front::pending_cost` + `work_op_weight`, lock-free `Recording::weight: AtomicUsize` for cost LPT & head-weight `ReadyPool::pop_for` stealing, and `coalesce_recordings` (`CoalescePolicy::WEIGHTED` with Graham-bound adaptive cap, O(1) `VecDeque::append`, barrier/duplicate-list guards, and `THIN_COALESCED` telemetry).
- `crates/victory-gpu/tests/unit/{list.rs, list/thin.rs}`: added real-GPU test `soft_reset_between_lists_resets_guest_state_cleanly_on_gpu`, `bench_hostlist_coalescing`, `coalesce_recordings_merges_small_direct_lists_with_soft_reset_and_respects_barriers`, `weighted_coalesce_never_merges_heavy_dispatch_or_indirect_lists`, `ready_pool_steals_heaviest_head_before_longer_tiny_lane`, and `bench_thin_scheduler_makespan`.

### 3. Verification (`opt46-adaptive-coal-only`, 1440p Native DLAA, HWRT ON, FG OFF)
- **Live `data-road` benchmark (`opt46-adaptive-coal-only` vs `opt43b-uvp-only`)**:
  - **Overall FPS: `31.40`** vs `31.29` (`+0.11 FPS`; **`1st half = 34.77` vs `33.01` / `+1.76 FPS`**; **`max = 37.7` vs `37.2`**; `2nd half = 28.08` with heavier passing semi-truck GPU load `gpu_busy = 23.94` vs `23.12 ms`).
  - **All-time CPU efficiency records**: `cpu_submit_ms = 22.41 ms` (`-1.24 ms` vs `23.65`), `refreshes_ms = 10.97 ms` (`-0.64 ms`), `THIN lists/f = 136.8` (`-37.5%` vs `218.8`), `THIN thread_ms = 125.0 ms` (`-8.1 ms` vs `133.1`, max `177.5` vs `191.7`), `take_under_lock = 0.73 ms` (`-30.5%` vs `1.05`), `send_put_on_queue = 1.76 ms` (`-8.3%`), `card_idle 1st = 3.32 ms` (`-2.14 ms` vs `5.46`), `gpu_util = 70.35%` (`+2.17%`), `commit = 30,028 MB` (`-372 MB`), `cross-shadow = 378.8 ops` (lower than `opt43b`'s `381.9`), `0` D3D12 errors.
- **Dual Visual QA (`opt46-adaptive-coal-only` vs `baseline`)**:
  - Full-clip motion-compensated scan: `1,759` unique frames (`37.84 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0` (`0` peak strips).
  - Parent HUD/storyboard inspection + persistent `flash` Visual QA Reviewer: **PASS** (100% parity; `opt46-adaptive-coal-only.mp4` retained off-repo; intermediate `opt44`/`opt45`/`opt45b` recordings deleted).
- **Static & Unit Gates**:
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings` + `--all-features`: **PASS (0 warnings)**.
  - `cargo test -p victory-gpu --lib --locked -- list::`: **PASS** (`list::thin` 10/10 + `soft_reset_between_lists_resets_guest_state_cleanly_on_gpu` real-GPU PASS).
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

</details>

<a id="j077"></a>

## J077 · M1–M5 · The 32 GiB limit

Separate file contention, sparse snapshots, allocator trimming and watermarks. Consider commit and physical memory together.

12-09 · [中文记录](../../../journal/memory/2026-12-09-watermarks.md#j077)

<a id="source-j077"></a>

<details>
<summary>J077 · Original field notes (historical, not current defaults)</summary>

## 2026-12-09 — 32 GiB Memory-Cliff Sprint (`M1`–`M5`): Zero-FCB-Contention `file_cpu`, `SparseSnapshot`, 1-by-1 NVIDIA `CommandAllocator` Trim & Dual-Metric Smooth Watermark

### 1. Root-Cause Findings & Kernel / Driver Discoveries
- **NTFS `FSCTL_SET_ZERO_DATA` empirical verification & exclusive `FCB` lock discovery**:
  - Empirical probing on Windows 11 NTFS confirmed `FSCTL_SET_ZERO_DATA` (`0x980C8`) succeeds at exact `64 KiB` (`ALIGN`) granularity even while `CreateFileMappingW` and disjoint dirty neighbor views remain mapped (`GetCompressedFileSizeW` drops immediately to live bytes only, neighbor dirty bytes untouched).
  - However, live testing (`opt47-m1-m5`, `opt48-m5-calibrated`) exposed a critical NTFS concurrency hazard: punching holes inside a shared `256 MiB` arena holds the file's exclusive NTFS `FCB` lock for `310–1,398 ms`, stalling concurrent `MapViewOfFile` (`148–313 ms`) and page faults (`refreshes` spiking to `20.7 ms`) on unrelated live shadows sharing that `256 MiB` file.
  - Switching `>= 1 MiB` shadows (`M1-v2`) to dedicated `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` sparse files eliminated all `FSCTL_SET_ZERO_DATA` `FCB` stalls (`reap_punch_ms`: `386–1,398 ms -> 9–42 ms`; Tier 2 12.96 GiB rotation churn bench sped up **`21.3×`**: `57.54s -> 11.40s -> 2.70s`, `reap_punch = 0.0 ms`).
  - Adding a 32-slot background pre-warm pool (`spares_4m`) on `victory-unmap` for untouched `4 MiB` sparse files (`0` RAM, `0` disk clusters, `0` commit) eliminated `CreateFileW` frame-thread spikes during rotation bursts (`opt49` `ft_p99 = 70.1 ms` -> `opt50` **`49.05 ms` `p95`** / **`map_ms = 0.1–2.5 ms`**).
- **NVIDIA `nvwgf2umx.dll` `ID3D12CommandAllocator` high-water pool doubling (`M4` Tier 2 discovery)**:
  - Real-GPU Tier 2 probing (`bench_d3d12_allocator_spike_and_settle`, 256 `HostList`s on RTX 4090 D) showed each `HostList` commits `~848 KiB` (`+212 MiB` for 256 lists), and that NVIDIA's user-mode driver retains its peak simultaneous allocator pool (`PrivateUsage`) permanently.
  - The legacy `allocator_refresh` retired old allocators via deferred `retire()` while creating fresh ones first, doubling simultaneous live allocators from `N -> 2N` (`+228 MiB` permanent bloat on 256 lists: `335 -> 562 MiB`).
  - Returning the old `ID3D12CommandAllocator` from `allocator_refresh_with` and dropping it 1-by-1 immediately after `list.Reset(&new, None)` detaches it kept simultaneous allocators at `N + 1`, slashing `settled PrivateUsage` from `562 -> 355 MiB` (**`-207 MiB` saved**) and speeding lightweight recording by **`-30.2%`** (`1.49 -> 1.04 ms/frame`).
- **`M5` dual-metric watermark calibration (`opt47` vs `opt48` vs `opt49`/`opt50`)**:
  - `opt47` (`RED_COMMIT = 27.0 GiB`, `0 ms` Red-zone age floor) dropped peak commit `-2,177 MB` (`30,028 -> 27,851 MB`), but thrashed `0.12s`-old walk windows every `500 ms`; `opt48` (`RED_COMMIT = 28.5 GiB`) let commit climb to `28,660 MB` and `file_cpu live_mb` to `1,617 MB`, re-triggering the 32 GiB cliff (`18.7 FPS`).
  - Sweet-spot calibration (`26.5 / 27.5 GiB` + `4.0 / 2.5 GiB` + `500 ms` Red-zone minimum age floor) kept peak commit at **`27,573 MB`** (`-2,455 MB` vs `opt46`) while boosting BOTH 1st-half walk (`34.77 -> 35.57 FPS`) and 2nd-half 360° orbit (`28.08 -> 31.34 FPS`).

### 2. Implemented Changes (`M1`–`M5`)
- **`M1` + `M2` (`crates/victory-gpu/src/shadow/file_cpu.rs`, `tests/unit/shadow/file_cpu.rs`)**:
  - Introduced RAII `Arc<Extent>` shared by `View` and `Mapping` so views and queued worker `MappingLease`s stay valid across unmap/teardown; offloaded `UnmapViewOfFile`, `CloseHandle`, and hole-punching to persistent low-priority `victory-unmap` thread (`keep_off_the_frames_cores` + `THREAD_PRIORITY_BELOW_NORMAL`) with `2 ms` burst coalescing.
  - Routed `>= 1 MiB` shadows onto dedicated `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` sparse files backed by a 32-slot `victory-unmap` pre-warm pool (`spares_4m` for `1–4 MiB` shadows); routed `64 KiB .. < 1 MiB` shadows into compact `16 MiB` arenas with `FSCTL_SET_ZERO_DATA` hole-punching, best-fit coalescing freelist, and high-water tail pullback.
  - Raised `VICTORY_SHADOW_VIEW_CACHE_MB="auto"` VA caps from `512/1536/3072 MiB` to `1024/8192/16384 MiB` (eliminating `1,536 MiB` LRU thrashing while preserving lazy `4 MiB` sub-window mapping on huge shadows).
- **`M3` (`crates/victory-gpu/src/shadow.rs`, `tests/unit/shadow/window_tests.rs`)**:
  - Replaced dense `Shadow::before: Mutex<Option<Vec<u8>>>` with title-aligned `64 KiB` `SparseSnapshot` (`BTreeMap<usize, Box<[u8; PIECE]>>`) backed by a bounded `CHUNK_POOL` (`64 MiB` normal / `16 MiB` Yellow / `8 MiB` Red), saving `99.8%` commit on partial GPU writes inside large loose windows (`128 KiB` vs `64 MiB`) with zero chunk-boundary straddling across `find_all`, `differing`, `copy_back_with`, `relay_merge`, `land_back`, and `merge_page_under_writes`.
- **`M4` (`crates/victory-gpu/src/host.rs`, `list.rs`, `list/thin.rs`, `tests/unit/list.rs`, `tests/unit/list/thin.rs`)**:
  - Added per-`HostList` `last_reset_calls` high-watermark tracking (`ALLOCATOR_PEAK_CMDS = 2_048`) triggering immediate `allocator_refresh_with` + 1-by-1 post-`list.Reset` drop of the old `ID3D12CommandAllocator`.
  - Tightened `list::IDLE` (`1024 -> 256`) and `list/thin::BACKS` (`512 -> 192`) on `<= 32 GiB` hosts (`limited_host_ram()`), added `thin::trim_backs()` draining cold LIFO bottom entries, and routed idle host-list drops asynchronously through `host::drop_async` (`victory-bury`).
- **`M5` (`crates/victory-gpu/src/host.rs`, `shadow.rs`, `tests/unit/host/batch.rs`, `tests/unit/shadow/window_tests.rs`)**:
  - Added dual-metric (`process_committed_bytes()` + `avail_phys`) `MemoryZone::{Green, Yellow, Red}` smooth watermark (`ram_watermark_for`: `8,000 ms` Green, linear `5,000 -> 2,000 ms` Yellow, `1,500 ms` Red + `500 ms` sweep cadence).
  - Added Red-zone incremental LRU cold-window eviction (`select_red_zone_lru`, capped at `256 MiB`/sweep, `>= 500 ms` & `>= 4` frames idle), Yellow/Red trimming of `BAR_HEAPS` / `EXACT` / `CHUNK_POOL` / `LOOSE_SPARE`, and single-lock batched async `Shadow` retirement.

### 3. Three-Tier Verification Results
- **Tier 1 (Deterministic Unit Tests)**:
  - `shadow::file_cpu` (`10/10` in `0.29s`): `punches_holes_and_reuses_extents_within_single_arena` (`arenas == 1`, 100% zeroed reuse, `GetCompressedFileSizeW <= 128 KiB`), `dedicated_large_views_reclaim_via_delete_on_close_with_zero_punch_ioctls`, `prewarm_pool_hands_out_4m_sparse_files_without_blocking`, `async_unmap_reaper_never_blocks_caller_and_drains_cleanly`, plus all existing tests.
  - `shadow::` (`79/79` in `4.53s`): `sparse_before_snapshot_allocates_only_touched_chunks_and_merges_exact_dwords` (`128 KiB / 64 MiB`, bit-exact `back_piece` & `merge_piece`), `red_zone_lru_evicts_oldest_cold_windows_up_to_256mb_cap`.
  - `list::` (`29/29` in `0.34s`) & `host::batch` (`26/26` in `0.27s`): `backs_cap_tightens_on_32gb_hosts`, `allocator_peak_trigger_detects_spike_above_2048_commands`, `ram_watermark_transitions_smoothly_across_green_yellow_and_red`.
- **Tier 2 (`--release` Offline Stress & Real-Hardware Benchmarks)**:
  - `bench_file_cpu_rotation_churn` (`20` waves × `648 MiB` + `800 MiB` pinned = `12.96 GiB` churn): **`2.70s`**, `assigned/live = 1.000x`, `compressed_on_disk = 0 MiB`, `evictions = 0`, `reap_punch = 0.0 ms`, caller `drop p50 = 1.3 us / p99 = 49.4 us`.
  - `bench_d3d12_allocator_spike_and_settle` (`256` real RTX 4090 D `HostList`s × `8,000` cmds -> `120` light frames): `peak_trims = 256`, `settled PrivateUsage` cut from `562 -> 355 MiB` (**`-207 MiB`**), `light_rec = 1.04 ms/frame`, `0` D3D12 errors.
  - `bench_under_synthetic_32gb_ram_balloon` (`19,520 MiB` `VirtualAlloc` balloon squeezing `avail_phys` `21,713 -> 2,291 MiB`, `watermark = Red / 1,500 ms`): `10` waves × `384 MiB` completed in **`1.15s`**, `ratio = 1.000x`, `evictions = 0`, `avail_after_waves = 2,342 MiB` (`+51 MiB` net free RAM, zero cache creep), caller `drop p99 = 29.3 us`, clean balloon release.
- **Tier 3 Live `data-road` Benchmark (`opt50-prewarm-m5` vs `opt46-adaptive-coal-only`, 1440p DLAA, HWRT ON, FG OFF)**:
  - **Overall FPS: `33.39`** vs `31.40` (**`+1.99 FPS` / `+6.3%`**); **`1st half = 35.57`** vs `34.77` (`+0.80 FPS`); **`2nd half (360° orbit) = 31.34`** vs `28.08` (**`+3.26 FPS` / `+11.6%`**); **`min = 27.4`** vs `20.6` (**`+6.8 FPS`**, cliff eliminated); **tail peak `40.2 FPS`** (first-ever `40+ FPS` at 1440p DLAA + HWRT ON!).
  - **Frame-time & CPU/GPU**: `ft_p50 = 31.06 ms` (`-3.51 ms`), `ft_p95 = 49.05 ms` (`-6.46 ms`), `cpu_submit_ms = 20.76 ms` (`-1.65 ms`), `refreshes_ms = 9.83 ms` (`-1.14 ms`), `gpu_busy_ms = 21.97 ms`, `gpu_util = 71.11%` (orbit peaks `90–92%`).
  - **Memory & `file_cpu`**: `committed` peak **`27,573 MB`** vs `30,028 MB` (**`-2,455 MB` / `-2.40 GiB`**), `vram` **`14,101 MB`** vs `15,331 MB` (`-1,230 MB`), `file_cpu evictions = 0` (vs `2,561`), `map_ms = 0.1–2.5 ms` (vs `159–491 ms`), `unmap_ms = 0.0–0.2 ms` (vs `88–390 ms`), `file_capacity_mb = 481 MB` (vs `2,560 MB`), `assigned_mb == live_mb` (`1.000x`, `0 MB` zombie cache), `0` D3D12 errors.
  - **Dual Visual QA (`opt50-prewarm-m5` vs `baseline` / `opt46`)**: `1,848` unique frames (`40.14 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 1` (`peak1_t16.0s_sc10.2` verified as character arm-swing motion parallax); parent `read_file` inspection + persistent `flash` Visual QA Reviewer (`0606d204`) both **PASS** (`0` dropouts, `0` corruption/NaN blotches, exact 1440p DLAA + HWRT ON + FG OFF HUD parity; `opt50-prewarm-m5.mp4` retained off-repo; intermediate `opt47`/`opt48`/`opt49` videos deleted).

---

</details>

<a id="j078"></a>

## J078 · Wave 4C-2 · Calibrate watermarks

Review shader changes, the M5 watermark and the 9 GiB BAR cap together. The opt54 result of 34.24 FPS and 47.10 ms P95 was combined.

12-09 · [中文记录](../../../journal/memory/2026-12-09-watermarks.md#j078)

<a id="source-j078"></a>

<details>
<summary>J078 · Original field notes (historical, not current defaults)</summary>

## 2026-12-09 — Wave 4C-2 (`victory-shader`), `A1`/`A2`, `M5` Watermark Calibration & 9 GiB `BarHeapPool` Cap (`opt54`: `34.24 FPS`, `min=29.8`, `ft_p95=47.10 ms`)

### 1. Post-M5 Diagnostics & Eliminated Regressions
- **Post-M5 live profiling (`prof-post-m5`, `prof-tables-bars` on `c55e62c8`)**:
  - `VICTORY_BARRIER_STATS=1`: `ResourceBarrier` `660`/f (`global UAV 4`, `per-resource UAV 484`, `transition 1,624`, `aliasing 28`); Enhanced `Barrier` `503`/f (`global 24`, `buffer 2,898`, `texture 0`).
  - `draw_prof/f` & `tables_prof/f`: `bind_tables = 91–125 thread-ms/f` (`listed = 47–67 ms` with `cold = 15.5–21.3 ms` from ~`16,000` placed-buffer cold misses/f and `rd = 6.1–19.3 ms`), `bind_roots = 15–37 ms` (`rsrv = 5.2–24.9 ms` in `with_shared_root_srv`), `lane_wait: rec = 6.3–11.7 ms`, `FRONT wide = 8.8–11.2 ms`.
  - Offline `victory replay` capture of a rotation peak frame (`67` submits, `278` lists, `65,006` resources, `49` `BuildRaytracingAccelerationStructure`) is unsupported (`replay` omits HWRT builds and Enhanced Barriers and fails with `DXGI_ERROR_DEVICE_REMOVED` `0x887A0005` in replay descriptor heap creation); cleaned up capture cleanly and continued with live telemetry + real-hardware `victory-shader` tests.
- **`A3` (ELIMINATED & REVERTED in `opt51-sprint-a`, `26.85 FPS`, `min=7.9`, `map_ms=393.8`)**:
  - Expanding `file_cpu` prewarm pools to `128 × 4 MiB` + `24 × 16 MiB` (`152` sparse files) triggered a `victory-unmap` `CreateFileW`/`CreateFileMappingW` storm under the host filesystem HIPS minifilter (`HipsDaemon`), inflating `MapViewOfFile` 10× (`21 -> 393.8 ms`) and starving `UnmapViewOfFile` (`reap_unmap_ms = 197.6 ms`). Reverted `file_cpu.rs` cleanly back to `32 × 4 MiB` (`c55e62c8`).
- **Root cause of `234–279` `dedicated_files` spillover (`opt51`–`opt53` vs `opt50`)**:
  - `BAR window heap pool` logs in `prof-post-m5` showed `heap_mb` hitting the hardcoded `6,144 MiB` (`96 × 64 MiB`) `window_mapped_most()` ceiling at spawn/orbit (`live_window_mb = 5,328–5,866 MiB`), spilling `~234–279` `4 MiB` loose windows (`~1,000 MiB`) out of `BarHeapPool` (`GPU_UPLOAD` BAR) into two-sided `window_card_for` (`file_cpu` NTFS churn: `map_ms = 183–313 ms`, `reap_unmap_ms = 192–261 ms`, `cpu_back = 15.9–16.3 ms`, `ref = 11.5–15.9 ms`).
  - Simultaneously, `M5`'s `GREEN_COMMIT = 26.5 GiB` / `RED_COMMIT = 27.5 GiB` fired 500 ms `MemoryZone::Red` `LOOSE_CHANGED` eviction storms whenever `PagefileUsage` crossed `27.5 GiB` even while `14.7 GiB` physical RAM (`16.9 / 31.6 GiB` used) remained free.

### 2. Landed Changes
- **`A1` (`crates/victory-gpu/src/host/card_steps.rs`)**: Replaced `D3D12_GLOBAL_BARRIER` in `card_steps::record` with per-buffer `D3D12_BUFFER_BARRIER` over `&sources` (skipping completely when `sources.is_empty()`, falling back to global if `> 64`).
- **`A2` (`crates/victory-gpu/src/host.rs`, `shadow.rs`, `tests/unit/host/refresh_tests.rs`)**: Added `Deferred::in_list_writes_bounds` O(1) union bounding box and enabled `DEFER_REFRESH_TLS` caching across committed `in_list_writes` (`bench_defer_refresh_with_in_list_writes`: `80,000` calls in `0.375 ms` = `4.7 ns/call`, >25× faster; `54/54` refresh unit tests passing).
- **Wave 4C-2 (`crates/victory-shader/src/emit/{lower.rs, shader.rs, bitcode/opt.rs}`, `tests/unit/emit/{mod.rs, valu_tests.rs}`)**:
  - Native 32-bit `mul_hi` via DXIL `dx.op.binaryWithTwoOuts.i32` (`IMul = 41`, `UMul = 42`, lazy `%dx.types.twoi32 = type { i32, i32 }`, extract field `0`) without setting `flags::INT64` (verified against `microsoft/DirectXShaderCompiler` `hctdb.py`/`DxilOperations.cpp`, `dxil.dll` validator 1.6, RTX 4090 D, and WARP).
  - Native `dx.op.binary.i32` (`IMax = 37`, `IMin = 38`, `UMax = 39`, `UMin = 40`) for `v_max_*32`, `v_min_*32`, `v_min3_*32`, `v_max3_*32`, `v_med3_*32`, and `v_pk_{min,max}_{i,u}16`, hooking directly into `opt.rs` bounds/known-bits analysis.
  - Native `dx.op.tertiary.i32` (`Ibfe = 51`, `Ubfe = 52`) + constant-parameter 0–2 op fast path in `Lower::bfe` and `s_bfe_*` (`opt.rs` `known_bits`/`max_u32_bound` wired for `Ubfe`).
  - Constant-shift folding for `v_alignbit_b32` / `v_alignbyte_b32` (`shift == 0` -> `b`, `1..=31` -> `LShr + Shl + Or`) and bit-exact `And(x, 0x00FF_FFFF)` masking for `v_mul_u32_u24`, `v_mul_hi_u32_u24`, and `v_mad_u32_u24`.
  - Pattern-matched 9-instruction RDNA2 IEEE `f32` division macro (`v_div_scale_f32` ×2 -> `v_rcp_f32` -> `v_fma_f32`/`v_fmac_f32`/`v_fmaak_f32` -> `v_mul_f32` -> `v_div_fmas_f32` -> `v_div_fixup_f32`, chasing plain `v_mov_b32`/`s_mov_b32`/`s_mov_b64` copies) collapsed to strict IEEE `Bin::SDiv` (`fdiv f32 %num, %den`) while preserving standalone `v_div_fixup_f32` (`div_fixup_corner_program_executes_on_gpu ... ok`).
  - Preloaded `25,790` shaders (`0` new failures) and `9,163 / 9,172` pipelines (`0` bad) into the host pipeline library.
- **`M5` Calibration & 9 GiB `BarHeapPool` Cap (`crates/victory-gpu/src/host.rs`, `shadow.rs`, `tests/unit/host/batch.rs`, `tests/unit/shadow/window_tests.rs`)**:
  - Raised `GREEN_COMMIT` `26.5 -> 28.5 GiB`, `RED_COMMIT` `27.5 -> 30.0 GiB` (keeping `GREEN_AVAIL = 4.0 GiB` / `RED_AVAIL = 2.5 GiB` unchanged), and `RED_ZONE_MIN_AGE_MS` `500 -> 1,500 ms`.
  - Scaled `default_wc_bar_window_mb` to `9,216 MiB` on `>= 20 GiB` VRAM cards (`6,144 MiB` on `< 20 GiB`, still hard-capped at 80% VRAM budget inside `alloc_bar_window_placed`).

### 3. Verification (`opt54-bar9216` vs `opt50-prewarm-m5`, 1440p DLAA, HWRT ON, FG OFF)
- **Overall FPS: `34.24`** vs `33.39` (**`+0.85 FPS`**, new all-time record; **`+2.86 FPS`** over `opt53` `31.38` before 9 GiB BAR cap).
- **`1st half = 36.34`** (`+0.77 FPS`), **`2nd half (360° orbit) = 32.26`** (`+0.92 FPS`), **`min = 29.8`** (`+2.4 FPS` over `opt50`, `+11.7 FPS` over `opt53` `18.1`), **`ft_p95 = 47.10 ms`** (new all-time low, `-1.95 ms` vs `opt50`), **`cpu_submit = 20.11 ms`** (`-0.65 ms`), **`ref = 9.26 ms`** (`-0.57 ms`), **`gpu_util = 71.7%`** (HUD `86%` in steady road view).
- **`file_cpu` spillover eliminated**: `dedicated_files = 5 -> 3` across the entire 45s run (`0` `card room for windows` spillover), `map_ms = 0.0–0.9 ms`, `reap_unmap_ms = 0.0–2.2 ms`, `RAM REAL SYS = 16.7 / 31.6 GiB` (`14.9 GiB` free), `VRAM = 16.0 / 22.8 GiB`, `0` `host memory pressure` warnings.
- **Dual Visual QA (`opt54-bar9216`)**: `1,814` unique frames (`38.76 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 1` (`peak1_t16.7s_sc9.9` confirmed benign character hand swing over asphalt); both parent `read_file` inspection and persistent `flash` Visual QA Reviewer (`0606d204`) **PASS** (`0` dropouts, `0` Wave 4C-2 NaNs/blotches, `0` `A1`/`A2` artifacts, exact 1440p DLAA + HWRT ON + FG OFF HUD parity; `opt54-bar9216.mp4` retained off-repo).

---

</details>
