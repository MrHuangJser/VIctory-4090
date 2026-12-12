# CPU 13, compile caches and test layout

[简体中文](../../../journal/engineering/2026-12-06-workspace.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: CPU 12E–12H: scheduling and caches](../performance/cpu-12-13.md) · [Next: Indoor flashes, RT state and floor regressions](../graphics/2026-12-06-interiors.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j041"></a>

## J041 · GPU-6B · Loop bounds and synchronisation

Remove loop counters and LDS clamps only with proven bounds. Review HWRT compute barriers separately and retain rejected alternatives.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j041)

<a id="source-j041"></a>

<details>
<summary>J041 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — `GPU-6B`: Exact Bounded Loop-Counter Elision, LDS Write/Atomic Clamp Removal, HWRT `COMPUTE_SHADING` Barrier Narrowing & NVIDIA WFI Discovery

### 1. Root-Cause Findings & Eliminated Hypothesis (`a154a` vs `a154b`)
- Offline DXIL census + `dxil.dll` validation over the 23 hottest GPU compute/pixel/mesh shaders and full `victory warm --used` verification across all `4,137` active pipelines (`0` failures on RTX 4090 D) isolated four exact, bit-preserving optimizations and eliminated one tempting dead end:
  1. **Exact bounded loop-counter elision (`opt.rs`, `bitcode.rs`)**: Lowering previously emitted a synthetic `Tag::Counter` `phi + add 1 + icmp ult cap` on every loop, even when the loop's own natural exit condition mathematically guaranteed `< cap` header entries (e.g., bitmask-clearing loops `m &= m - 1` / `LShr` / `Shl` / `firstbit` `<= 32` iterations, or monotonic constant-step unsigned/signed counters with proven no-wrap/no-underflow). Always populating `Tag::Counter` (so optimization never depends on `VICTORY_SHADER_CENSUS`) and running `Module::elide_bounded_loop_counters` eliminated 16 loop counters across the top 23 shaders alone (including 100% of counters in two top compute passes and 10 loops in a major compute pass), freeing 1 VGPR/loop and allowing NVVM/PTXAS unrolling/pipelining.
  2. **Dead LDS `select` clamp removal & deeper `max_u32_bound` (`lower.rs`, `opt.rs`)**: `ds_write*`, `ds_write_b8`/`b16`, and `ds_*` atomics previously emitted `select(inside, index, last)` and `gep` *before* `begin_guarded(inside)`, even though the store/atomic only executes when `inside == true`. Deferring `gep(lds, index)` inside `begin_guarded(inside)` plus raising `known_bits`/`max_u32_bound` depth `6 -> 12` (with a 64-node budget to prevent DAG blowup) and supporting non-underflowing `Bin::Sub`, acyclic `Op::Phi`, and non-negative `IMin`/`IMax` cut one top LDS-heavy compute shader from `1,026 -> ~194` selects (`-80%`) and another by `-50%`.
  3. **HWRT Enhanced Barrier narrowing (`hwrt.rs`)**: `victory-shader/src/emit/rayquery.rs` only emits `RayQuery` in `HwStage::Cs` (never vertex/pixel/mesh/amplification). Narrowing `SYNC_AS_READ` from `D3D12_BARRIER_SYNC_ALL_SHADING` to `D3D12_BARRIER_SYNC_COMPUTE_SHADING` remains 100% compliant with the Microsoft DirectX Enhanced Barriers spec for both BLAS and TLAS reads while allowing graphics/rasterization stages to overlap BLAS waves and TLAS builds. Also gated optional `cardmeter::begin_named("hwrt_blas" / "hwrt_tlas")` strictly on `cardmeter::pipelines()` (0 overhead normally).
  4. **Eliminated hypothesis — SM 6.6 bindless `card_mega` (`a154a`, reverted cleanly)**: Prototyping a dedicated shader-visible 8,192-slot `CBV_SRV_UAV` heap with `CARD_COMPARE_MEGA_SM6` (`cs_6_6`, `ResourceDescriptorHeap`) passed RTX 4090 bit-exact `torn::hash` tests and collapsed `464 -> 35` dispatches/frame (`card_sync` `93 -> 18`, `card_check` `371 -> 17`). However, matched A/B (`a154a` vs `a154b` with `VICTORY_CARD_MEGA=0`) proved it regressed GPU time by **`+1.5 ms`** (`21.3 -> 22.8–24.1 ms`): per NVIDIA DX12 Best Practices, calling `SetDescriptorHeaps` with a separate heap inside `card_sync` and `card_check` caused ~70 shader-visible descriptor-heap switches/frame against the title's heap, triggering full GPU Wait-For-Idle (WFI) pipeline flushes. Reverted completely so `card_sync`/`card_check` continue using zero-heap-switch root SRV/UAVs.

### 2. Implemented Changes
- **`crates/victory-shader/src/emit/bitcode.rs`**:
  - Always record `Tag::Counter` in `Module::tag` regardless of `census::enabled()` so loop-counter elision runs identically in production and census modes.
- **`crates/victory-shader/src/emit/bitcode/opt.rs`**:
  - Added node-budgeted (`64`) `known_bits_budget` and `max_u32_bound_impl` (`depth = 12` in `simplify`), adding non-underflowing `Bin::Sub`, acyclic `Op::Phi` (stack-array cycle guard), and non-negative `dx.op.binary.i32` `IMax(37)`/`IMin(38)`.
  - Added `Module::elide_bounded_loop_counters` (bitmask-shrinking + monotonic constant-step unsigned/signed up/down induction variables with strict no-wrap/no-underflow checks) and unit tests (`elides_counter_on_bitmask_and_bounded_counted_loops_only`, `max_u32_bound_handles_safe_sub_acyclic_phi_and_nonneg_imin`).
  - Raised `rebranch_guarded_clusters` split cap from `96` to `256`.
- **`crates/victory-shader/src/emit/lower.rs`**:
  - Split `dword_idx` from `dword` in `Lower::lds` so `ds_write*`, `ds_write_b8`/`b16`, and `ds_*` atomics emit `gep(lds, index)` inside `begin_guarded(inside)` without the dead `select(inside, index, last)`.
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Narrowed `SYNC_AS_READ` from `D3D12_BARRIER_SYNC_ALL_SHADING` to `D3D12_BARRIER_SYNC_COMPUTE_SHADING`.
  - Added optional `cardmeter::begin_named` (`"hwrt_blas"`, `"hwrt_tlas"`) gated strictly on `cardmeter::pipelines()`.

### 3. Visible Recorded Verification (`a154a` vs `a154b`, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99 / max` (ms) | `cpu_submit` | Steady `cardmeter` (lists + sync + chk) | `gpu_busy` / `util` | `mem_peak` / `vram` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a153a` | `CPU-12H` baseline (`b5ca077b`) | `29.39` (`25.4 / 30.9`) | `34.95 / 55.01 / 57.98 / 64.8` | `19.68 ms` | `20.1–20.6 + 1.2 + 0.5 ms` | `21.75` / `62.6%` | `26,703 / 14,923 MB` | PASS |
| `a154a` | `GPU-6B` + `card_mega=1` (WFI regression, reverted) | `~27.8` | `~36 / 54 / 58` | `~20.1 ms` | `21.2–22.8 + 1.2 + 0.6 ms` | `~23.3` / `~66%` | `~26,800 MB` | Visual PASS; +1.5 ms WFI from `SetDescriptorHeaps` |
| **`a154b`** | **`GPU-6B` clean (`card_mega` removed, `PROF=0`)** | **`28.96`** (**`27.1 / 31.7`**) | **`34.99 / 50.23 / 53.39 / 62.4`** (**`-4.8 / -4.6 ms`**) | `19.70 ms` | **`19.7–20.4 + 1.1 + 0.5 ms`** | `22.48` / **`64.3%`** (stat `86%` / `31.8 fps`) | `28,271 / 15,648 MB` | **PASS** (`unique=1037, canopy_ge_10=0, peaks=[]`, `0` errors) |

- **Dual Visual QA (`a154b-gpu6b-nomega`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, 100% textured green shoreline foliage/boats from `t=0.30 s`), walk storyboard (`34.4 s..45.5 s`, `0` character NaN blotches, clean RT shadows/reflections/birds), and stationary flicker strip (`0` dropouts, `0` errors).
- **Next Major Attack (`CPU-12I` + `GPU-6C` Telemetry-Driven Breakthrough)**: Current `~34.5 ms` frames still sit at `gpu_busy ~ 21.5 ms` + `nothing of ours queued ~ 9.5 ms` (`4.5 ms` during `cpu_submit_ms = 19.7 ms` where `refreshes_ms = 9.7 ms` + `5.0 ms` outside submit!). Next: run one combined diagnostic pass (`VICTORY_PROF_REFRESH=1,VICTORY_CARD_METER_PIPELINES=1`) to expose (1) exact `FRONT wide` / `SPLIT[0]` / `SPLIT[1]` CPU submit bottlenecks and (2) exact post-`GPU-6B` per-pipeline + `hwrt_blas`/`hwrt_tlas` GPU ms so we can simultaneously smash `cpu_submit_ms` (`19.7 -> <= 12–14 ms`), eliminate the `9.5 ms` GPU idle gap, and cut `gpu_busy_ms` (`21.5 -> <= 16–18 ms`).

---

</details>

<a id="j042"></a>

## J042 · CPU-13A · Share root views across lists

SharedRootSrvs, 64-byte ListView and persistent cbv_made reduce reconstruction. Cross-list reuse still depends on valid descriptors.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j042)

<a id="source-j042"></a>

<details>
<summary>J042 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — `CPU-13A`: Cross-List `SharedRootSrvs`, 64-Byte `ListView`, Persistent `cbv_made`, `LOOSE_DM=2048` & Sound `VICTORY_TABLE_SAME`

### 1. Root-Cause X-Ray & Eliminated Hypotheses (`a155a`, `a156a/b`, `a157a`)
- **Reverted `CPU-12I` draft (`a156a` / `a156b`)**:
  - Lowering `ahead_gap` from `1024 KiB` to `256 KiB` (`a156a`) doubled `ask_more` (`2.0 -> 5.0/f`) and pushed non-carded buffers out of `ahead_snap`, regressing `SPLIT[1]` (`+0.8 ms`) and `ask` (`+0.4 ms`).
  - Replacing Zen 4 ERMS `rep movsb` in `victory_safe_copy` with plain AVX2 `vmovdqu` regressed `SPLIT[1]` (`2.61 -> 3.00 ms`) due to RFO cache-line traffic on cold CCD1 `CROSS_RING` / `CardCpu::File` DRAM, while 4 MiB stripe-splitting in `refresh_front` only saved `-0.20 ms` because `refresh_front` is serialized on Windows `VirtualProtect` (`pcov = 6.5 ms`, `prot = 2.9 ms`, `hot = 341` aliases/f). Reverted cleanly to `58b717cd`.
- **Full `VICTORY_THIN` + `VICTORY_PROF_TABLES=1` X-ray (`a157a`)**:
  - Exposed `VICTORY_THIN` (`8` `victory-list-*` threads) at `115–151 thread-ms/f`: `bind_tables = 78.3–98.0 ms`, `bind_roots.rsrv = 9.5–19.1 ms` (`find = 2.3–11.7 ms`, `raw = 4.7–5.8 ms`), `tables.direct = 6.6–8.5 ms` (`67K` entries/f with `VICTORY_TABLE_SAME` left off by default), `cbv_other = 5.6–6.2 ms` (`cbv_made` wiped + `PENDING_TABLE_COPIES` flushed on every `recording` change ~210×/f), `ListViews::entries` striding across `~152 B` structs (~40+ MiB across 8 threads, overflowing CCD1's 32 MiB L3), and `shadow::LOOSE_DM = 256` thrashing on `5.35 GiB` (`~1,337`) active 4 MiB loose mesh windows.
- **1-Frame Dropout Caught & Fixed via Dual Visual QA (`a158a` -> `a158b`)**:
  - Initial `a158a` (`fps_avg = 30.00`, `ft_p50 = 33.42 ms`, `VICTORY_THIN = 94–106 ms`) passed marina/storyboard/stationary checks, but mandatory canopy ROI peak inspection (`ABA1=12.75` at `t=39.08 s`) caught a 1-frame foliage+building dropout.
  - Root cause: enabling `VICTORY_TABLE_SAME=1` cached `ResourceType::Uav` entries under `declare_once` (`SAME_ENTRIES`), skipping `shadow.shader_writes` -> `HostList::note_pending_write` on a second UAV write in the same command list when `commit_in_list_writes` had not bumped `list.epoch()`, breaking inline `cross::record_same_list_sync`. The same latent gap existed in `ListView::ready_uav` for `buf_writes == true`, and `SAME_BUF_ENTRIES` gated on `!is_texture_view` rather than strict `is_buffer_srv_view`.
  - Fixing all three (`cache_ok = same_on && u.kind != ResourceType::Uav`, strict `is_buffer_srv_view(view)` for `bseen`, `!bw` guard on `ListView::ready_uav`, plus `bound_psos_gen == list.reset_gen()` for cut lists) eliminated all dropouts in `a158b` (`canopy_max_score = 4.35`, `canopy_ge_5_0 = 0`, `canopy_ge_10_0 = 0`).

### 2. Implemented Changes
- **`crates/victory-gpu/src/shadow.rs`**:
  - Raised `LOOSE_DM` from `256` to `2048` (8 GiB loose-window O(1) direct-mapped coverage) and exposed `generations()` and `note_loose_root_use()` for `SharedRootSrvs`.
- **`crates/victory-gpu/src/descriptor/host.rs`**:
  - Added `HostHeap::shared_root_srvs` (`VICTORY_SHARED_ROOT_SRV`, default on via `toggled!`) + `shared_null_raw`: 16-shard cross-list, cross-frame persistent dynamic slot cache for read-only bounded root SRVs with lock-free `TLS_SHARED_ROOT_SRVS` mirror, `(bgen, lgen)` revalidation, `note_loose_root_use`, synchronous descriptor publication before sharing, and 2-stage draining (`+2` frames) + GPU submission retirement quarantine (`finished >= started`) capped at `32,768` slots.
  - Packed `ListView` with boxed out-of-line `ListViewCold` (only for `< 5%` non-buffer-SRV entries) and `NonZeroU32` slot niche so `size_of::<Option<ListView>>() == 64` (compile-time asserted), shrinking `ListViews::entries` by ~2.4× into CCD1 L3.
  - Kept `ListViews::cbv_made` persistent across command-list recordings (`CBV_SLOTS = 16,384`, tracking `(slot, res_raw, pinned)`), eliminating ~210 per-frame `PENDING_TABLE_COPIES` flushes and redundant `CreateConstantBufferView` calls.
  - Exposed `is_buffer_srv_view` (`pub(crate)`).
- **`crates/victory-gpu/src/draw.rs`**:
  - Wired `State::root_srv_table` to `HostHeap::with_shared_root_srv` + per-list `shared_root_ready` (with tight-heap `prune_shared_root_srvs(force=true)` in `alloc_dynamic_raw`).
  - Enabled `VICTORY_TABLE_SAME` by default (`toggled!`) strictly for non-UAV entries (`u.kind != ResourceType::Uav`) and strict `is_buffer_srv_view` in `SAME_BUF_ENTRIES`; added `!bw` guard on `ListView::ready_uav` so buffer-writing UAVs always invoke `note_pending_write`.
  - Added `reset_gen`-scoped `State::bound_psos` to skip repeat `HostList::bind_pipeline` mutex locks, and replaced 128-bit multiply in `RecordHash::add` with 64-bit FxHash mixing.

### 3. Visible Recorded Verification (`a158a` / `a158b` vs `a154b`, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | `VICTORY_THIN` (thread-ms/f) | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` / `refreshes` | `gpu_busy` / `util` | `mem_peak` / `vram` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a154b` | `GPU-6B` baseline (`58b717cd`) | `111.8–130.9 ms` | `28.96` (`27.1 / 31.7`) | `34.99 / 50.23 / 53.39` | `19.70 / 9.77 ms` | `22.48` / `64.3%` | `28,271 / 15,648 MB` | PASS (`canopy_ge_10=0`) |
| `a158a` | `CPU-13A` draft (UAV cache bug) | `94.0–106.1 ms` | `30.00` (`26.1 / 32.0`) | `33.42 / 55.69 / 59.36` | `19.25 / 8.76 ms` | `21.18` / `63.7%` | `27,655 / 15,967 MB` | FAIL (`t=39.08 s` 1-frame dropout caught by peak #1) |
| **`a158b`** | **`CPU-13A` fixed (`PROF=0`)** | **`99.9–106.4 ms` (`-15%`)** | `28.28` (`25.6 / 29.3`, stat `31.5`; last-sec traffic spike `24.6 ms` GPU) | `37.15 / 57.27 / 61.35` | `19.93 / 9.53 ms` | `22.07` / `59.7%` | **`27,232 / 15,410 MB` (`-1.0 GiB` RAM)** | **PASS** (`unique=1072, canopy_max=4.35, >=5:0, >=10:0`, `0` errors) |

- **Dual Visual QA (`a158b-cpu13a-fix`)**: Parent `read_file` + persistent `flash` Visual QA subagent independently signed off **PASS** across opening marina (`0.30 s..11.50 s`, textured from `t=0.30 s`, `0` white clay), walk storyboard (`34.4 s..45.7 s`, `0` character NaN blotches, CCD1 bars dropped to `~40–45%`), and stationary strip (`canopy_max_score = 4.35`, `canopy_ge_5_0 = 0`, `canopy_ge_10_0 = 0`).
- **Key Architectural Finding from `a158b` HUD + Log**: Cutting CCD1 utilization from `~75%` down to `~42%` exposed that **neither `victory-submit` (`C10 = 58%`) nor CCD1 (`42%`) nor the RTX 4090 D (`61%`) is saturated** — instead, `C8/C9` on CCD0 (`title_ccd = 0x3ff`) is pegged at `85–94%` while `the card's clock` shows `10.6–11.0 ms` idle (`4.4–5.0 ms` during submit, `6.2–6.6 ms` outside submit) and `victory-submit` spends `19.3 ms` (`refreshes = 8.9 ms` with `VirtualProtect` `pcov = 6.5 ms` + `put_under_writes = 3.4 ms` + `ask = 3.3 ms`) while `victory-send` works `7–9 ms`. Next: attack `VirtualProtect` (`pcov` + `put_under_writes` + title VEH write faults on CCD0!) and `GPU-6C` (`gpu_busy_ms 21 -> <= 16–18 ms`).

---

</details>

<a id="j043"></a>

## J043 · CPU-13B · Scheduling and alias merging

Separate priorities across CCDs and coalesce aliases across stripes. Keep topology and thread policy fixed for comparisons.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j043)

<a id="source-j043"></a>

<details>
<summary>J043 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — `CPU-13B`: Full Dual-CCD `vcache_all` Priority Isolation, Cross-Stripe Alias Coalescing, Lock-Free `dirty_free_runs` & 6-Slice `UPLOAD`-Aware Recording Splitting

### 1. Root-Cause Findings & Controlled A/B Isolation (`a159a` / `a159b` / `a159c`)
- **CCD0 contention & priority hierarchy (`cores.rs`, `land.rs`, `host.rs`, `launcher_config.rs`)**:
  - Under `VICTORY_OFF_TITLE_CCD=vcache`, `17` `ABOVE_NORMAL` Rust helper threads (`6` `victory-wide` + `6` `victory-wide-sub` + `4` `victory-land` + `1` `victory-relay`) shared CCD0's `5` physical V-Cache cores (`C0..C9`) with the Xbox title while CCD1 (`C12..C23`) ran at only `~42%` after `CPU-13A`.
  - Moving all Rust helpers onto CCD1 (`VICTORY_OFF_TITLE_CCD=vcache_all`) with an explicit priority hierarchy (`victory-ask` `HIGHEST (+2)` > `victory-wide`/`victory-wide-sub`/`victory-send` `ABOVE_NORMAL (+1)` > `victory-list-*`/`victory-land`/`victory-relay` `NORMAL (0)`), capping `sub_wide_threads` to `2..=4`, and keeping `card.staging` CCD1 L3-local beat `vcache` by `+2.65 FPS` (`29.11` vs `26.46` in matched `a159a` vs `a159b`), cut `victory-send` `card_record` from `6.7–6.9 ms` to `4.4–5.2 ms` (`-2.0 ms`), and cut `put_under_writes` (`SPLIT[1]`) from `3.2–4.5 ms` to `2.3–3.0 ms` (`-1.2 ms`).
- **Eliminated hypothesis (`VP_PROTECT_LOCK` inside `GUARDS[shard]`)**:
  - Adding a global `VP_PROTECT_LOCK` inside `GUARDS[shard]` around `VirtualProtect(..., PAGE_READONLY)` (`a159a`/`a159b`) serialized shard-holding `victory-wide` threads across OS mutex wakeups, regressing `refreshes_ms` by `+1.9 to +3.8 ms` (`a159b` `vcache`: `12.71 ms`, peaks `18.2 ms`; `a159a` `vcache_all`: `10.89 ms`).
  - Turning it off (`a159c`, `VICTORY_VP_SERIAL=0`) immediately restored `refreshes_ms` to `8.98 ms` (`8.6–8.9 ms` steady), dropped `cpu_submit_ms` to `19.21 ms` (`18.7–19.0 ms` steady), and set new best frame-time percentiles (`ft_p50 = 34.46 ms`, `ft_p95 = 51.61 ms`, `ft_p99 = 55.42 ms`, `ft_max = 64.0 ms`). Removed `VP_PROTECT_LOCK` before committing while retaining cross-stripe `finish_deferred_aliases` coalescing.

### 2. Implemented Changes
- **`crates/victory-gpu/src/cores.rs`, `crates/victory-gpu/src/land.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-core/src/launcher_config.rs`**:
  - Added `keep_background_on_fast_cores` and `Priority::background()` so `victory-relay` and `victory-land` stay at `THREAD_PRIORITY_NORMAL` when isolated on the worker CCD, never preempting `victory-wide`, `victory-send`, or `victory-ask`.
  - Defaulted `victory-list-*` to `THREAD_PRIORITY_NORMAL` under `OffTitleCcd::VcacheAll` (unless `VICTORY_LIST_PRIORITY` overrides it) so `victory-wide` (`+1`), `victory-send` (`+1`), and `victory-ask` (`+2`) preempt list translators cleanly.
  - Switched the `submit_split` launcher preset default (`launcher_config.rs`) from `"vcache"` to `"vcache_all"` (giving the title 100% exclusive ownership of `C0..C9` and `victory-submit` dedicated core `C10`).
- **`crates/victory-gpu/src/watch.rs`**:
  - Hoisted `deferred_aliases` out of per-4-MiB-stripe `guard_stripe` into a single cross-stripe `finish_deferred_aliases` pass at the end of `guard_inner`, sorting/deduping remote alias blocks across the full buffer to lock each remote alias shard and parent shard once and coalesce contiguous cross-stripe alias runs.
- **`crates/victory-gpu/src/shadow.rs`**:
  - Capped `sub_wide_threads()` at `wide_threads().clamp(2, 4)` to avoid oversubscribing 6 physical CCD1 cores with 12 `ABOVE_NORMAL` threads.
  - Made `Shadow::dirty_free_runs` lock-free (removing unnecessary `self.copy_lock.lock()`, matching `copy_stale_lockfree` with `Ordering::Acquire` + `ranged_seq` seqlock) and skipped `again_at` vector pushes for guarded shadows (`next != 1`).
- **`crates/victory-gpu/src/list/thin.rs`**:
  - Removed `UPLOAD` from `is_unsplittable_op` (each `Box<Upload>` remains owned by its sub-recording's `HostList::uploads` under the same submission fence) and tuned `split_recording` to `MIN_WORDS = 2_400`, `MIN_WORK_OPS = 240`, `TARGET_OPS_PER_SLICE = 180`, `MAX_SLICES = 6` to split both `248`-op single lists and `1,400+`-op mega-lists.

### 3. Visible Recorded Verification (`a159a` / `a159b` / `a159c` vs `a158b`, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99 / max` (ms) | `cpu_submit` / `refreshes` | `s1` / `send_rec` | `gpu_busy` / `util` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a158b` | `CPU-13A` baseline (`33d19a86`, `vcache`) | `28.28` (`25.6 / 29.3`) | `37.15 / 57.27 / 61.35 / 70.2` | `19.93 / 9.53 ms` | `3.2–4.5 / 6.7–6.9 ms` | `22.07` / `59.7%` | `27,232 MB` | PASS (`canopy_max=4.35 >=5:0`) |
| `a159a` | `CPU-13B` (`vcache_all`, `VP_SERIAL=1`) | `29.11` (`27.1 / 31.8`) | `35.84 / 55.61 / 62.05 / 72.7` | `20.67 / 10.89 ms` | `2.3–2.9 / 4.7–5.9 ms` | `21.71` / `61.1%` | `27,315 MB` | PASS (`peak1`=pole pan, `0` defects) |
| `a159b` | `CPU-13B` A/B (`vcache`, `VP_SERIAL=1`) | `26.46` (`23.5 / 29.3`) | `42.68 / 67.46 / 75.72 / 97.8` | `23.80 / 12.71 ms` | `2.9–3.6 / 5.7–7.5 ms` | `22.15` / `52.7%` | `27,005 MB` | Isolated `+3.8 ms` `VP_SERIAL` convoy (`peak1`=flying gull) |
| **`a159c`** | **`CPU-13B` final (`vcache_all`, `VP_SERIAL=0`)** | **`28.89`** (**`26.9 / 29.8`**, `28.86 / 28.92` steady) | **`34.46 / 51.61 / 55.42 / 64.0`** (**`-5.7 / -5.9 ms` tail**) | **`19.21 / 8.98 ms`** (`18.7 / 8.6` steady) | **`2.5–3.0 / 4.4–5.2 ms`** | `21.80` / **`63.2%`** | `27,471 MB` | **PASS** (`unique=1070, canopy_max=4.47, >=5:0, >=10:0`, `0` errors) |

- **Dual Visual QA (`a159c-vcache-all-novp`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, textured green shoreline trees & boats from `t=0.30 s`), walk storyboard (`32.7 s..43.9 s`, `0` character NaN blotches, clean RT shadows/reflections), and stationary flicker strip (`canopy_max_score = 4.47`, `canopy_ge_5_0 = 0`, `canopy_ge_10_0 = 0`, `0` errors).
- **Next Major Attack (`GPU-6C` — Wave64 DXIL Bloat & Top Compute Hotspots)**: With `gpu_busy_ms = 21.8 ms` sitting squarely in the closed frame latency loop alongside `victory-relay` (`11 ms`) and `victory-submit` (`19 ms`), offline DXIL census of top GPU shaders exposed massive `5.7x–9.7x` DXIL instruction/select bloat on Wave64 compute shaders running on Wave32 RTX 4090 D (`#02 be6ce5d849d51127`: `11,622 -> 72,414` insts with `15,011` `guard_select` & `29,227` `select`; `#18 0a5ecfee6b79e13b`: `5,212 -> 32,248` insts; `#08 b8f3f7979d6bbc50`: `607 -> 5,898` insts & `820` `lds_store`), plus `#01 48426bae580a080c` (`1.11 ms` in only `83` console insts).

---

</details>

<a id="j044"></a>

## J044 · GPU-6C · Revert trial and fix frame generation

Revert GPU-6C and align the requested and effective multiplier. The hardware 2× result validates the launcher fix only.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j044)

<a id="source-j044"></a>

<details>
<summary>J044 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — Reverted `GPU-6C` Trial & Launcher Frame Generation Fix (`2x` Verified on Hardware)

### 1. Eliminated / Reverted Trial: Monolithic `GPU-6C` Bundle (`a160a` / `a160b`)
- **What was tested together**: selective folded EXEC widening (`fold.rs` + `emit/mod.rs`: `#02` widened EXEC branches `361/361 -> 18/361`, `wave_op 572 -> 229`), `rebranch_guarded_clusters` texture heuristic + `hoist_handles` `4 -> 8` (`opt.rs`), zero-WFI 12-slot `CARD_COMPARE_MULTI_SM6` (`host/card.rs`: passed 12-slot bit-exact RTX 4090 D test and cut `card_sync` dispatches `92 -> 13` `-86%` and `card_check` dispatches `373 -> 34` `-91%`), and buffer-scoped legacy barrier narrowing (`list.rs`, `place.rs`).
- **First-ever `VICTORY_BARRIER_STATS=1` X-ray (`a160a`)**:
  - `narrow_detail/f: in[glob=0.0 tex_nonuav_w=258.0 tex_uav_srv=970.0 tex_uav=405.5 buf=1463.5] out[glob=9.0 buf=2343.5 leg_tex_uav=638.0 tex_tr=546.5 tex_same=672.5 sync_all=0.0]`.
  - Legacy `ResourceBarrier`: `662 calls/f` (`global UAV 5`, `per-res UAV 638`, `transition 1,312`, `aliasing 26`).
  - Enhanced `Barrier`: `488 calls/f` (`global 19`, `buffer 2,822`, `texture 0`).
- **Measured result (`a160b`, warm `4,143 / 4,143` pipelines, `0` failures, visible recorded run)**:
  - Visuals: PASS (clean green marina from `t=0.30 s`, `0` character blotches, `canopy_max = 4.99`, `>= 5: 0`).
  - Performance: **REGRESSED** vs `a159c` (`3e670922`): `fps_avg = 24.58` vs `28.89`, `gpu_busy_ms = 22.11` (`title 20.8 + card_sync 1.0 + card_check 0.6`) vs `21.80` (`20.0 + 1.2 + 0.5`), `cpu_submit_ms = 24.02` vs `19.21`, `cpu_back_ms = 14.69` vs `10.5`, `mem_peak = 28,309` vs `27,471 MB`.
- **Action taken**: Cleanly reverted the entire `GPU-6C` bundle back to `3e670922`. Going forward, adopt a strict **small-step** methodology (one isolated change per benchmarked round; e.g., test 12-slot `CARD_COMPARE_MULTI_SM6` alone without shader/barrier changes).

### 2. Launcher Frame Generation Bug Diagnosis & Fix ("打开帧生成没效果")
- **Root Cause #1 (Primary — Series X `dlss_mode = "off"` + Frame Generation enabled)**:
  - In `crates/victory-core/src/launcher_config.rs`, `build_launch_env()` omitted `VICTORY_DLSS=1` whenever the user kept `dlss_mode = "off"` while turning on Frame Generation (`framegen_mult >= 2`).
  - On Series X, `apps/victory/src/run.rs::upscaler_mode` intentionally omits the title's FidelityFX patch when `available.dlss == false` (the title's shipping FSR DLL only carries 1080p Series S tables and aborts on Series X sizes). Without `ffxDispatch`, Streamline never received depth/motion vectors (`0 presents with it on, 0 frames shown`), and `scene_upscaled_lately()` remained `false`, allowing `VICTORY_MOVIE_GATE=1` to hold off `100%` of presents once the intro Bink opened.
- **Root Cause #2 (Foreground Activation & Series S Movie-Gate Parity)**:
  - NVIDIA DLSS-G suppresses frame interpolation (`num_frames_actually_presented == 1`) whenever the game window does not hold Windows foreground focus (confirmed via `victory upscaler-check --validate-framegen --combined`: `window focused for 0/50 measured presents; DLSS-G does not interpolate unfocused`). When the GUI launcher spawned `victory.exe run` and immediately minimised itself, it did not grant foreground permission to the child PID (`AllowSetForegroundWindow`).
  - Additionally, `streamline.rs::scene_upscaled_lately()` only tracked `LAST_UPSCALE` (updated in `record_mode()` when DLSS SR runs), not `note()` (Series S with DLSS off + FG on), which could leave `VICTORY_MOVIE_GATE=1` holding off presents on Series S.
- **Fixes**:
  - `crates/victory-core/src/launcher_config.rs`: added `LauncherConfig::effective_dlss_mode(&self) -> (String, bool)` promoting Series X `dlss_mode = "off"` + `framegen_mult >= 2` to `"dlaa"` (100% native resolution for `<= 1440p` outputs) or `"quality"` (for `4K`, matching `run.rs::for_scene`), and promoting `"off"`/`"dlaa"` to `"quality"` for FSR 3 FG; wired into `compute_resolutions()` and `build_launch_env()`, plus unit test `framegen_with_dlss_off_auto_enables_dlss_on_series_x`.
  - `apps/victory/src/launcher.rs`: updated `refresh_dynamic_views()` (render resolution label, summary bar, HUD preview) to reflect `effective_dlss_mode()` with an explicit auto-enabled indicator, and called `AllowSetForegroundWindow(child.id())` before minimising the launcher on game spawn.
  - `apps/victory/src/run.rs`: surfaced `upscaler_mode` fallback reasons via `victory_hle::start_notice::add`.
  - `crates/victory-gpu/src/streamline.rs`: added `LAST_SCENE_NOTE` updated in `note()` and checked in `scene_upscaled_lately()` so `VICTORY_MOVIE_GATE=1` also stays open during non-DLSS `note()` gameplay (Series S).
- **Hardware Verification (RTX 4090 D, Series X `2560x1440`, exact GUI config `dlss_mode = "off"`, `framegen_mult = 2`, `framegen_type = "dlss"`, `movie_gate = true`, visible foreground focus + 60 fps GPU NVENC recording)**:
  - `DLSS: upscaling recorded in place of the title's FidelityFX render=[2560, 1440] output=[2560, 1440] mode="DLAA"` (`0` failures).
  - `DLSS Frame Generation switched on=true times=2 code=0 result="ok"`, `slDLSSGGetState: status=0x0 presented=2 generate_max=1`.
  - Steady telemetry: exact `2.00x` every second (`27 presents -> 54 frames shown`, `24 -> 48`, `27 -> 54`), `0` rearms, `0` movie-gate hold-offs.
  - Visual HUD + frame inspection: Marina `BASE 28.8 FPS -> FG SHOWN 57.6 FPS (DLSS 2X, DLAA 100%, HWRT ON)` with lush green foliage and zero white models; live character run `BASE 25.7 FPS -> FG SHOWN 51.3 FPS (DLSS 2X)` with zero black blotches.
- **Static & Test Gates**: verified with `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test -p victory-core --locked`, `cargo test -p victory-gpu --lib -- streamline --locked`, and `cargo xtask policy --staged`.

---

</details>

<a id="j045"></a>

## J045 · Move tests out of production

Move roughly 79,524 lines of tests out of production and exclude test paths from build fingerprints. Test edits should not trigger shader translation.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j045)

<a id="source-j045"></a>

<details>
<summary>J045 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — Workspace Hygiene: Inline Test Extraction (`79,524` Lines) & `build.rs` Test-Path Exclusion

### 1. Motivation & Audit
- **Problem**: Large implementation files (`host.rs`, `descriptor/host.rs`, `shadow.rs`, `emit/bitcode/opt.rs`, `draw.rs`, `hwrt.rs`, `watch.rs`, `resource.rs`, `indirect.rs`, `emit/mod.rs`, etc.) mixed `83,989` lines of inline `#[cfg(test)]` modules directly into production source files. In addition, both `crates/victory-shader/build.rs` and `crates/victory-gpu/build.rs` hashed and scanned test files (`*_tests.rs`, `tests.rs`), causing test-only edits to invalidate `VICTORY_TRANSLATOR` / `VICTORY_SHADER_SOURCE_HASH` and pulling `10` test-only `VICTORY_*` names into `VICTORY_SHADER_SWITCHES`.
- **Extraction**: Using an exact Rust-lexer-aware extractor, moved **`232` inline `#[cfg(test)]` modules (`79,524` lines)** out of **`145` implementation files** into idiomatic sibling test files (`<stem>/<mod_name>.rs` or `<dir>/<mod_name>.rs`, preserving every module path, private visibility, and test name; explicit `#[path = "..."]` added only for the `3` modules whose parents are themselves loaded via `#[path]`: `emit/rayquery.rs`, `rangelock.rs`, `native_1440p.rs`).
- **Selected file-size reductions**:
  - `crates/victory-gpu/src/indirect.rs`: `4,618 -> 975` lines (`-78.9%`)
  - `crates/victory-gpu/src/pipeline/host.rs`: `3,059 -> 1,369` lines (`-55.2%`)
  - `crates/victory-shader/src/emit/mod.rs`: `5,011 -> 2,288` lines (`-54.3%`)
  - `crates/victory-shader/src/resource.rs`: `5,489 -> 3,139` lines (`-42.8%`)
  - `crates/victory-shader/src/emit/lds.rs`: `3,533 -> 2,093` lines (`-40.8%`)
  - `crates/victory-shader/src/emit/bitcode/opt.rs`: `10,857 -> 7,279` lines (`-33.0%`)
  - `crates/victory-formats/src/xma.rs`: `6,477 -> 4,367` lines (`-32.6%`)
  - `crates/victory-gpu/src/watch.rs`: `8,736 -> 6,104` lines (`-30.1%`)
  - `crates/victory-gpu/src/resource.rs`: `7,352 -> 5,191` lines (`-29.4%`)
  - `crates/victory-hle/src/modules/xmem.rs`: `6,683 -> 4,736` lines (`-29.1%`)
  - `crates/victory-gpu/src/descriptor/host.rs`: `14,737 -> 11,195` lines (`-24.0%`)
  - `crates/victory-gpu/src/hwrt.rs`: `9,218 -> 6,948` lines (`-24.6%`)
  - `crates/victory-gpu/src/shadow.rs`: `12,861 -> 10,439` lines (`-18.8%`)
  - `crates/victory-gpu/src/host.rs`: `22,597 -> 21,210` lines (`-6.1%`, `12` test mods extracted)
- **`build.rs` test-path exclusion (`crates/victory-shader/build.rs`, `crates/victory-gpu/build.rs`, `crates/victory-gpu/src/shader_cache/tests.rs`)**:
  - Added `is_test_path()` skipping `tests.rs`, `*_tests.rs`, `tests/`, and `*_tests/` in both build scripts, plus per-file `cargo:rerun-if-changed` emission in `victory-shader/build.rs`.
  - Removed the `10` test-only switches (`VICTORY_EMIT_DUMP`, `VICTORY_PC_DXC`, `VICTORY_CONSOLE_DXC`, `VICTORY_DIFF_ONLY`, `VICTORY_PROBE`, `VICTORY_REF_VS`, `VICTORY_REF_PS`, `VICTORY_REQUIRE_HW_GPU`, `VICTORY_KNOWN_SHADERS`, `VICTORY_SHADER_FILTER`) that previously leaked from test files into `VICTORY_SHADER_SWITCHES` (`NOT_TRANSLATION` updated accordingly).
- **Compile-time measurement**:
  - Release incremental touch of `host.rs` remained `~45.5s` (`45.57s` before vs `45.55s` after; `check_inc_host` `4.07s` vs `4.25s`) because Cargo disables incremental compilation by default in `[profile.release]` (`incremental = false`), forcing full LLVM O3 codegen across all CGUs of `victory-gpu`. Separating tests eliminates test parsing & shader-cache churn on test edits; fast tuning iteration additionally benefits from incremental release builds (`CARGO_INCREMENTAL=1`) and future submodule/crate splits.
- **Verification**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test --workspace --locked`: **PASS — `2,147` tests passed, `0` regressions** (`victory` `55`, `victory-core` `28`, `victory-formats` `87`, `victory-game` `43`, `victory-gpu` `896`, `victory-hle` `418`, `victory-loader` `79`, `victory-pe` `36`, `victory-pipeline` `13`, `victory-shader` `486`, `xtask` `6` with only pre-existing untouched `frame_users.rs`).
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `git diff Cargo.lock` empty.

---

</details>

<a id="j046"></a>

## J046 · Switches and cache identity

Move production defaults into code. Hash resolved DXIL options so explicitly requesting a default need not invalidate caches.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j046)

<a id="source-j046"></a>

<details>
<summary>J046 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — `VICTORY_*` Env Consolidation, Built-In Production Defaults & Semantic Shader-Cache Keys

### 1. Root-Cause Findings (Cache Instability & Env Bloat)
- **Env var bloat**: `LauncherConfig::build_launch_env()` emitted `~95` `VICTORY_*` environment variables on every launch, including `38` unconditionally hardcoded runtime flags, `22` `submit_split` sub-switches, `5` `thin_lists` sub-switches, `4` `rebar_direct` sub-switches, and `13` variables already matching crate defaults.
- **Shader/pipeline cache misses between `victory warm` and `victory launch`**:
  - `VICTORY_NAN_SCRUB` appeared in raw `shader_cache::KEYED` (hashing raw `"1"` vs unset string presence) and defaulted to `false`, while `VICTORY_EARLY_DEPTH` defaulted to `false` and `VICTORY_FAST_FLOAT` defaulted to `0`. Running `victory warm --used` without manually duplicating those switches missed `100%` of the cache when launching from the GUI.
  - `victory_shader::emit::translation_fingerprint()` hashed raw env values of all `SWITCHES`, including non-translation diagnostic/host-selection switches (`VICTORY_ADAPTER`, `VICTORY_WAVE_WHY`, `VICTORY_FOLD_DUMP`, `VICTORY_DESC_WHY`, `VICTORY_SHADER_CENSUS`, `VICTORY_HW_RT_WHY`, etc.), causing adapter selection or diagnostic flags to bust `translation_fingerprint()`.

### 2. Implemented Changes
- **Semantic shader defaults & stable fingerprints (`crates/victory-shader/src/emit/mod.rs`, `emit/lower.rs`, `crates/victory-gpu/src/shader_cache.rs`, `shader_cache/tests.rs`)**:
  - Promoted `VICTORY_EARLY_DEPTH`, `VICTORY_NAN_SCRUB`, and `VICTORY_FAST_FLOAT` (`fast_float::DEFAULT_PROD = 188` / `0xbc`) to built-in production defaults (`#[cfg(not(test))]`, preserving strict-IEEE `0`/off defaults in `victory-shader` unit tests; still overridable via `=0` for Safe preset or debugging).
  - Removed `"VICTORY_NAN_SCRUB"` from raw `shader_cache::KEYED` and keyed `shader_cache::build()` semantically on `victory_shader::emit::nan_scrub()`, matching `early_depth()` and `fast_float()`.
  - Updated `translation_fingerprint()` to exclude diagnostic/adapter switches and hash `early_depth()`, `nan_scrub()`, `hw_rt()`, `fast_float()`, `loop_limit()`, `group_sync()`, and `shader_opt()` by resolved semantic value.
  - Added `shader_cache::tests::semantic_defaults_and_diagnostics_do_not_bust_cache_or_fingerprint` verifying in child processes that unset vs explicit `NAN_SCRUB=1` / `EARLY_DEPTH=1` / `FAST_FLOAT=188` / `0xbc` and diagnostic/adapter switches all produce identical shader-cache keys and fingerprints while `=0` overrides produce distinct keys.
- **Built-in production runtime defaults (`crates/victory-gpu/src/switch.rs`, `host.rs`, `shadow.rs`, `descriptor/host.rs`, `descriptor.rs`, `draw.rs`, `hwrt.rs`, `ambient.rs`, `cores.rs`, `host/card_steps.rs`, `texture/ahead.rs`, `texture.rs`, `pool.rs`, `heap_marks.rs`, `pipeline/known.rs`, `pipeline/make.rs`, `resource.rs`, `watch.rs`, `land.rs`, `list/thin.rs`, `crates/victory-hle/src/modules/xmem.rs`)**:
  - Added `prod_default!` in `switch.rs` (`toggled!` in production, `asked_for!` in unit tests) and baked all proven permanent Section 6 and umbrella sub-switches (`RELAY_COPY`, `CARD_REHASH_RUNS`, `JOIN_COPIES`, `CARD_STEPS=2`, `CARD_BUFFERS_MIN_KB=64`, `INDIRECT_WINDOW`, `UPLOAD_AHEAD`, `SHOW_AFTER`, `TEXSPK_PASS_MS=8`, `PASSES_HOT=1`, `HELPER_PRIORITY=1`, `SOFT_VIEWS=1`, `RIPE_BLOCKS=0`, `TEXTURE_STAGE_MS=64`, `PRELUDE_UPLOADS`, `SHOW_NEW_LATER`, `TABLED_REREAD`, `QUEUE_HOST_TEXTURES=0`, `HEAP_SYNC_FIRST`, `SYNC_IN_PLACE`, `SPANS_QUICK`, `SYNC_FINE`, `HEAP_SYNC_AT_SUBMIT`, `PIPELINE_BOOK`, `PIPELINE_LOWEST=0`, `SLOT_EVICT`, `ALLOCATOR_TRIM`, `BUDGET_PACK`, `AMBIENT_SPECULAR=1`, `HW_RT_TUNE_FLAGS`, `THIN_COALESCE`, `JOIN_PARTS/LISTS` auto `24/128` under `THIN=1`, `OFF_LINE`, `ASK_FIRST`, `SUBMIT_CORE_ALONE`, `RYZEN_PREP`, `CLOSE_LEAN=2`, `DUE_INDEX`, `SWEEP_AHEAD`, `QUIET_WAITS`, `WAIT_SPIN=250`, `WAIT_RESIDENT=textures`, `LAND_SKIP`, `WINDOW_TAILS`, `SNAP_BESIDE`, `PLACED_FILLS`, `CARD_STEPS_JOIN=256`, `CARD_CPU_HEAP`, `PIPELINE_WAIT_MS=32`, `WINDOW_KB=1024`/`WINDOWS_BAR_MB=6144` under `WC_BAR`, `INDIRECT_BATCH` `3/2`, `WC_NO_BACK_MIN_KB=1024`) into clean overridable production defaults.
- **Slimmed launcher environment (`crates/victory-core/src/launcher_config.rs`, `launcher_config/tests.rs`)**:
  - Reduced `LauncherConfig::build_launch_env()` from `~95` emitted variables down to `~27` crisp user/preset switches (`-71%`, guarded by `env.len() <= 38` assertion in `launcher_config/tests.rs`), emitting `VICTORY_FAST_FLOAT=0` / `VICTORY_NAN_SCRUB=0` only when explicitly disabled (Safe preset or toggle off).

### 3. Verification
- `cargo test --locked -p victory-core`: **28 passed, 0 failed**.
- `cargo test --locked -p victory-hle --lib -- xmem`: **50 passed, 0 failed**.
- `cargo test --locked -p victory-gpu --lib`: **897 passed, 0 failed** (including `12/12` `shader_cache` tests and new `semantic_defaults_and_diagnostics_do_not_bust_cache_or_fingerprint`).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `git diff Cargo.lock` empty.
- Note: live release binary overwrite (`target\release\victory.exe`) was deferred because the user had the GUI launcher + `preload` actively running; once closed, rebuild `cargo build --release --locked -p victory` to pick up the slimmed defaults and semantic cache keys.

---

</details>

<a id="j047"></a>

## J047 · Preload sample-mask variants

Align masked variants across known.rs, pipeline.rs and warm.rs. A warm primary pipeline alone cannot cover the first masked draw.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j047)

<a id="source-j047"></a>

<details>
<summary>J047 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — Fix Sample-Masked (`-mask`) Pipeline Preload Gap (`known.rs` / `pipeline.rs` / `warm.rs`)

### 1. Root Cause
- Auditing CLI `victory warm --used` vs GUI `victory preload` (`apps/victory/src/main.rs::Command::Preload`) plus live world-entry shader logs revealed two distinct gaps:
  1. `victory warm --used` only ran Step 2 (`warm::run` driver PSO cache), skipping Step 1 (`translate::precompile`) and Step 3 (`warm::into_library` writing `host-pipelines.bin`).
  2. Even full GUI `victory preload` missed all sample-masked (`-mask`) mesh/pixel pipelines: `pipeline::hand_out` and `pipeline::host_pipeline_masked` never called `known::note` for masked `Pending` variants, and `known-pipelines.bin` had no bit to encode `Shader::masked`. As a result, **406** masked keys recorded in `early-pipelines.txt` (backed by **268** `-mask` pixel shaders) were absent from `known-pipelines.bin`, so `preload` skipped them and the title translated them live on world entry (up to `311 ms` per shader).

### 2. Changes
- **`crates/victory-gpu/src/pipeline/known.rs`**:
  - Added backward-compatible `MASKED_BIT = 0x80` on the per-shader `stage` byte inside `known-pipelines.bin` (`known-shaders.bin` keeps the unmasked container stage index `0..7` since raw containers are shared).
  - Updated `parse()` to restore `Shader::masked()` whenever `MASKED_BIT` is set.
  - Added `record_early_masked(dir)` which derives and appends any missing `-mask` records to `known-pipelines.bin` directly from existing unmasked pixel-bearing entries whose masked `Pending` key appears in `early-pipelines.txt` (idempotent, zero re-run needed).
- **`crates/victory-gpu/src/pipeline/make.rs` & `crates/victory-gpu/src/pipeline.rs`**:
  - Exposed `Pending::shaders(&self)` and called `known::note` when creating masked pipelines in both `hand_out` (`make::early_masked`) and `host_pipeline_masked`.
- **`apps/victory/src/warm.rs`**:
  - Invoked `known::record_early_masked(&dir)` at the start of both `warm::run` and `warm::into_library`.
- **`crates/victory-gpu/src/pipeline/known/tests.rs`**:
  - Added `masked_pipelines_round_trip_and_backfill_from_early_list`.

### 3. Verification
- `cargo test -p victory-gpu --lib pipeline::known --locked`: **6 passed, 0 failed**.
- Full 3-stage `victory preload --config <toml> --jobs 16`:
  - Stage 1 (`precompile`): `25,790` shaders cached in `64 s`.
  - Stage 2 (`warm --used`): **`backfilled 406 sample-masked early pipelines into known-pipelines.bin`**, warmed all `2,166` remaining early pipelines in `31 s` (`0` refused, `0` crashes).
  - Stage 3 (`into_library`): `6,864` of `8,517` early+slow pipelines written to `host-pipelines.bin` (`1,014 MB`) in `203 s`.
- `cargo clippy --workspace --all-targets --locked -- -D warnings` & `--all-features`: **PASS (0 warnings)**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

</details>

<a id="j048"></a>

## J048 · Three test tiers

Separate white-box tests, public integration tests and rig-only experiments. Use xtask to enforce the layout.

12-06 · [中文记录](../../../journal/engineering/2026-12-06-workspace.md#j048)

<a id="source-j048"></a>

<details>
<summary>J048 · Original field notes (historical, not current defaults)</summary>

## 2026-12-06 — Unified 3-Tier Workspace Test Layout (`<crate>/tests/unit/`), Docs & `xtask` Static Guardrail

### 1. Problem & Architecture
- Code review found 120 implementation files still containing inline `#[cfg(test)] mod tests { ... }` blocks or bare top-level `#[test]` functions (plus 254 dedicated `tests.rs` / `*_tests.rs` / `abi.rs` files sitting inside `**/src/**`, creating single-file `<mod>/tests.rs` subfolder noise).
- Adopted a clean **3-tier test layout** (`docs/testing-layout.md`) across all 11 workspace crates (`crates/*`, `apps/*`, `xtask`):
  - **Tier 1 (`<crate>/tests/unit/<mirror-of-src>.rs`)**: White-box unit tests mirroring `src/`, linked via a single external `#[cfg(test)] #[path = "..."] mod tests;` declaration (preserving full `super::*` private visibility without leaking `pub`, keeping Release builds & `build.rs` hashes completely isolated from tests, and never auto-compiled as separate Cargo integration binaries — with `tests/unit/main.rs` explicitly forbidden in favor of `tests/unit/app.rs`).
  - **Tier 2 (`<crate>/tests/*.rs`)**: Black-box integration tests.
  - **Tier 3 (`#[ignore = "..."]` / `benches/`)**: Hardware/rig measurements and benchmarks.

### 2. Changes
- **Full workspace migration**:
  - Moved **254** external test-only files out of `**/src/**` into `<crate>/tests/unit/` (including topic suites under `tests/unit/emit/`, `tests/unit/host/`, `tests/unit/modules/`).
  - Extracted **93** remaining top-level inline `#[cfg(test)] mod ... { ... }` blocks plus **8** nested/bare `#[test]` sites (`victory-gpu/src/{host,texture}.rs`, `victory-hle/src/{host,modules/{files,gameinput,xgameui,xsystem}}.rs`, `apps/victory/src/translate.rs`) into `<crate>/tests/unit/`.
  - Removed orphaned dead `crates/victory-hle/src/modules/gameinput/menu_pad/tests.rs` (no live `MenuPad` definition remained).
  - Adjusted two crate-relative `include_str!` paths (`crates/victory-core/tests/unit/config.rs`, `crates/victory-hle/tests/unit/modules/mnk.rs`) and `#[path = "valu_tests/cost_checks.rs"]` in `crates/victory-shader/tests/unit/emit/valu_tests.rs`.
- **Static enforcement (`xtask/src/test_layout.rs`, `xtask/src/policy.rs`, `xtask/tests/unit/test_layout.rs`)**:
  - Added lexical Rust test-layout checker invoked automatically by `cargo xtask policy` (pre-commit hook + CI) forbidding `#[test]`, inline pure-test `mod ... { ... }`, test-named files/dirs inside `**/src/**`, unredirected test modules, and `tests/unit/main.rs`.
- **Documentation**:
  - Created `docs/testing-layout.md` and updated `AGENTS.md`, `docs/architecture.md`, `README.md`, and `README_EN.md` to make test separation a mandatory repository rule.

### 3. Verification
- Zero remaining violations in `**/src/**` (confirmed by both Python audit and `xtask/src/test_layout.rs`).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test --workspace --locked`: **2,156 passed, 0 test-layout/code regressions** (`victory-shader`: 486/486, `victory-gpu`: 898/898, `victory-hle`: 416/416, `victory`: 52/52, `xtask`: 6/6 `test_layout` + 6/6 `policy` unit checks; pre-existing upstream `frame_users.rs` hex-run warning in `repository_passes_policy` untouched).
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

</details>
