# Native 1440p baselines and research methods

[简体中文](../../../journal/performance/first-baselines.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Async faults: submission order and DRED](../stability/async-dred.md) · [Next: Outdoor flicker, character rendering and the launcher](../graphics/early-visuals.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j017"></a>

## J017 · P3 · Profile the submitter first

GPU time was about 27.7–30.5 ms. Investigate serial submission and landing overlap. The 30–60 FPS figure was a target.

12-03 · [中文记录](../../../journal/performance/first-baselines.md#j017)

<a id="source-j017"></a>

<details>
<summary>J017 · Original field notes (historical, not current defaults)</summary>

## Phase P3 Roadmap (CPU Bottleneck Reduction Toward 30-60 Native FPS)

- With full-HWRT hardware GPU time at `27.7-30.5 ms` (`32-36 FPS` GPU headroom) and stability confirmed, the primary gate to 30+ native FPS is single-thread CPU submission (`37.9-48.8 ms/frame`, `refreshes_ms 13.5-19.8 ms`, `cpu_back_ms 14.1-14.8 ms`, and descriptor heap sync), alongside resolving the follow-up HWRT integration/rendering items above.
- Focus P3 on reducing CPU refresh/copy-back/descriptor sync cost and streaming `VICTORY_THIN` spikes first, then profiling `cardmeter` GPU passes toward 40-60 native FPS.

---

</details>

<a id="j018"></a>

## J018 · Research · Record the source of evidence

Research uncertain APIs, repeated failures and performance plateaus. Search by public interfaces and symptoms, then record the specification and local evidence.

12-03 · [中文记录](../../../journal/performance/first-baselines.md#j018)

<a id="source-j018"></a>

<details>
<summary>J018 · Original field notes (historical, not current defaults)</summary>

## Documentation Update: Proactive Online Research & Optimization Lookup Guidance (2026-12-03)

- Added and expanded `## Online Research & External Verification` and updated `## Important Files` in `AGENTS.md` to instruct AI assistants to proactively search primary online specifications, NVIDIA/AMD optimization guides, compiler sources, and public upstream/fork trackers for **both** fault/spec diagnosis and CPU/GPU/memory/shader performance optimization strategies, while strictly enforcing Rule #1 (`docs/asset-policy.md`) query sanitization and matched A/B + spec verification.
- Created `docs/ai-research-guide.md` containing the trigger checklist, subsystem-to-source lookup matrix, dedicated performance-optimization research directions (command recording, descriptor pinning/batching, `GetWriteWatch`/WC memory, DXR 1.1 BLAS/TLAS/Enhanced Barriers, DXIL VGPR/occupancy, residency), sanitized query templates, and verification workflow, and linked it from `docs/architecture.md`.
- Verified LF line endings and ran `cargo xtask policy` (`0` violations across all documentation files).

---

</details>

<a id="j019"></a>

## J019 · M6 · Pin the 1440p comparison

Hold native resolution and HWRT fixed on the dual-CCD host across iterations 0–12A. Separate loading from steady play and follow submission and landing.

12-03 · [中文记录](../../../journal/performance/first-baselines.md#j019)

<a id="source-j019"></a>

<details>
<summary>J019 · Original field notes (historical, not current defaults)</summary>

## Milestone 6: Native 2560x1440 HWRT Self-Verifying Benchmark Campaign (Iterations 0–12A, 2026-12-03)

### Test Rig & Controlled Harness
- **Hardware**: Dual-CCD 12C/24T desktop CPU (3D V-Cache), 24 GiB Ada-class NVIDIA GPU, 32 GiB physical host RAM, Windows 11.
- **Target Profile**: Native `2560x1440` (`VICTORY_NATIVE_1440P=1`, `VICTORY_NATIVE_SIZE=2560x1440`), upscaler & frame generation OFF (`-Dlss off`), hardware ray tracing ON (`VICTORY_HW_RT=1`, `VICTORY_AMBIENT=0`), visible `WinSta0\Default` desktop session, automated menu advance + gameplay load detection (`hwrt: built native DXR TLAS`) + 25 s settle + 30 s seeded randomized `WASD` movement, 3 visual-inspection captures per run, clean `WM_CLOSE` teardown, telemetry parsed from release logs and frame CSVs.

### Progression Summary (Iterations 0 through 12A)

| Iter | Log ID (UTC/Local) | Avg FPS (min / max) | Frame Time p50 / p95 / max (ms) | `cpu_submit` / `refreshes` / `card_copies` / `back` (ms) | `gpu_busy` (ms) / GPU Util% | Peak Commit / Avg VRAM (MiB) | Key Result |
|---|---|---|---|---|---|---|---|
| `0` | `20261203-023921` | `16.76` (`5.7` / `21.4`) | `62.0` / — / — | `52.55` / `16.45` / — / — | `25.4–31.6` / — | `35,427` / `13,419` | Baseline; 1 OOM under 32 GiB RAM |
| `9c` | `20261203-092612` | `22.90` (`17.8` / `31.6`) | `42.43` / `84.62` / `404.1` | `26.47` / `7.78` / `4.55` / — | `23.56` / `56.8%` | `31,893` / `10,567` | `SHARED_REFUSED`, 64-shard `SHARED_TABLES`, Wave M2 lag, 4 KiB `parts_written`, `ListViews=16384`; 0 errs |
| `10b` | `20261203-095233` | `22.69` (`17.1` / `27.9`) | `43.53` / `85.56` / `181.7` | `24.27` / `7.09` / `4.10` / — | `23.26` / `54.1%` | `31,651` / `10,686` | `cpu_submit` cut to `24.27 ms`, max spike cut `404 -> 181.7 ms`; 0 errs |
| `11a` | `20261203-101443` | `24.82` (`18.8` / `27.6`) | `40.32` / `68.91` / `135.4` | `25.26` / `7.90` / `3.86` / `9.91` | `24.03` / `60.14%` | `31,856` / `10,695` | `DynamicPinRing` + `SEEDS_NONEMPTY` + `with_listed_entry`; **visual check caught compute texture UAV bug** |
| `11b` | `20261203-102753` | `22.75`* (`27–31.9` steady, `34–39.4` smooth frames) | `41.63` (`30.7–31.4` steady) / `114.75` / `1011.2`* | `26.41` (`22.8–25.3` steady) / `6.5–7.5` / `4.62` / `14.29` | `24.9` (`21.0–22.0` 256f avg) / `71–77%` | `31,796` / `10,538` | Fixed UAV bug (`buf_copy.is_some()`), TLS `LOOSE` + `LOOSE_CELLS`, `make_twinned_listed`; **100% crisp visuals**, 0 errs (*one 1 s streaming hitch) |
| `11c` | `20261203-103123` | `20.30` (`12.7` / `26.9`) | `42.59` / `113.45` / `467.5` | `26.63` / `8.15` / `5.41` / `15.34` | `24.0` / `57.66%` | `32,435` / `10,489` | **Eliminated**: `VICTORY_THIN_THREADS=12` + `VICTORY_CARD_AWAKE=1` regressed FPS and commit |
| `12a` | `20261203-104349` | `24.45` (`20.5` / `30.4`; `753` frames) | `39.07` / `75.23` / `150.0` | `27.54` / `7.80` / `5.19` / `14.20` | `26.91` (`Sync 0.3->1.9 ms`) / `69.87%` | `31,892` / `10,406` | **Eliminated `VICTORY_SEND_BAR=0`**: regressed GPU Sync `+1.6 ms`, `gpu_busy +2.0 ms`, shared RAM `+578 MiB`; keep `VICTORY_SEND_BAR=1` |

### Key Code Changes Landed in Iterations 11A–11B
- `crates/victory-gpu/src/texture.rs`: Added lock-free `SEEDS_NONEMPTY: AtomicBool` guard in `seed_pending`, removing global `SEEDS` mutex traffic on every texture SRV `readable_uav` across 16 recording threads.
- `crates/victory-gpu/src/descriptor/host.rs`: Added 4-frame deduplicated `DynamicPinRing` + lock-free per-thread `DYNAMIC_PIN_TLS` + `HostHeap::pin_dynamic_ref` for dynamic slots (`index >= count`); added `with_listed_entry`, `view_home_exact` (zero `Arc::clone` on hit), `buffer_srv_copy`/`buffer_uav_copy` (drops redundant `GetDesc()`), `make_twinned_listed` (eliminates duplicate `shadow::find` on buffer cold misses), and `ListView::buf_copy`/`kept_ref`.
- `crates/victory-gpu/src/draw.rs`: Added `readable_listed_uav`, upgraded `key_hit` and `listed` to `with_listed_entry` (`key_hit` dropped `40.3 -> 14.2 thread-ms/f`), and fixed the Iter 11A compute texture UAV corruption bug by taking the buffer-only fast path strictly when `buf_copy.is_some()` (since `is_texture_view` is false for `View::Unordered` textures).
- `crates/victory-gpu/src/shadow.rs`: Added `LOOSE_CHANGED: AtomicU64`, extended TLS `FOUND` to cache both `BUFFERS` and `LOOSE` (including `unsized_ask`), added 512-slot TLS `LOOSE_CELLS` 1 MiB direct-mapped cache, switched `unsized_ask && tails()` from `LOOSE.write()` to `LOOSE.read()`, and invalidated `ListViews` when `let_go_idle()` evicts windows.
- **Verification**: `VICTORY_D3D12_DEBUG=1 cargo test --locked -p victory-gpu --lib -- descriptor::host::tests shadow::tests` (`30/30` passed, 0 Debug Layer errors); `bind_tables` dropped `265 -> 171 thread-ms/f` and `bind_roots` dropped `33.3 -> 16.8 thread-ms/f`.

### Root-Cause Proof & Online Spec Research (Next Bottleneck: `victory-submit` + `victory-land`)
- **GPU Headroom Confirmed**: `iter11b` 256-frame `cardmeter` average is `21.0–22.0 ms` (`45.5–47.6 FPS` GPU capability at native 2K HWRT with zero upscaler/FG; `Sync` only `0.3 ms` under `VICTORY_SEND_BAR=1`). `queue::behind` shows the title finishes `5.0–7.4 ms` early and blocks on `victory-submit`, leaving the GPU idle `8.4–11.8 ms/frame` (`60–71%` GPU utilization).
- **Measured CPU Bottlenecks**:
  1. `victory-submit` (`24.8–26.5 ms/f`): `asking the write watch` (`4.6–5.1 ms` = `1.5 ms` `copy_spans` + `3.3–3.5 ms` idle wait in `first.wait()`; `278` `GetWriteWatch` calls/f), `refreshes` (`6.6–7.5 ms` wall; `take_landed = 6.7 thread-ms`, `WATCH_SUM glock+prot = 3.9 ms`), `card_take` (`3.7–4.7 ms`), `run_deferred` (`2.3 ms`), `card_steps` (`1.5–3.4 ms`).
  2. `victory-land` (`14.3–15.1 ms` wall): lands `467` 64-KiB pieces/f (`2,366` 4-KiB pages = `9.2 MiB`/f into title RAM), spending `11.81 thread-ms` in guard open/close (`VirtualProtect`) and `4.34 ms` in `RELAY_RB(tex)` (`texback.rs` still holds `MAPPING`/`TICKETS` across tiling, always runs `read_into`, always uses `copy_mapped`/`VirtualProtect`, and `relay_land` calls `tex_backs_owned.clear()` instead of `back.recycle()`).
- **External Research Verification (`docs/ai-research-guide.md`)**:
  - Win32 `MEM_WRITE_WATCH` (`GetWriteWatch`) vs. `VirtualProtect` + VEH (Microsoft Learn `GetWriteWatch` / `VirtualAlloc`, multi-core TLB shootdown literature): high-frequency `VirtualProtect` cycles broadcast cross-core IPI TLB shootdowns across all 24 threads; furthermore, eager landing into write-watched title pages immediately dirties `GetWriteWatch` for the next submission. Deferring cold `>= 16 MiB` carded GPU-written buffers once with `PAGE_NOACCESS` (Stage C `VICTORY_LAZY_LAND=1`, steady-state zero `VirtualProtect`/frame) eliminates both the TLB shootdown storm and `take_landed` re-verification.
  - D3D12 `D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT` + synchronous `MakeResident` vs. `D3D12_HEAP_FLAG_NONE` (Microsoft Learn Residency docs): avoiding `CREATE_NOT_RESIDENT + resident() + mapped()` Copy-queue round-trips for pooled BAR send buffers (`mapped_card_buffer_local`) and L0 loose window reuse (`LOOSE_SPARE`) removes synchronous worker/submit stalls.
- **Eliminated Switches (do not re-enable)**: `VICTORY_SEND_BAR=0`, `VICTORY_THIN_THREADS=12` + `VICTORY_CARD_AWAKE=1`, `VICTORY_GUARD_HOT=200`, `VICTORY_SEND_CHANGED=1`, `VICTORY_SLOT_HOLDS=0`, `VICTORY_SUBMIT_FRAMES=2`, `VICTORY_JOIN_PARTS=8`, `VICTORY_OFF_TITLE_CCD=1`, `VICTORY_CBV_ONCE=1`, `VICTORY_NEW_BATCH=1`, `VICTORY_FRONT_SIFT=1`, `VICTORY_FLUSH_SIFT=1`, `VICTORY_LAND_THREADS=8`, parallel `GetWriteWatch(RESET)`, `VICTORY_INDIRECT_MERGE=1`.
- **Two-Stage Execution Plan**:
  - **Iteration 12B**: Port clean non-lazy-land CPU/relay/barrier wins (`texback.rs` `fully_covered` + `views::beside` + `notify_landed_beside` + `back.recycle()`, `mapped_card_buffer_local`, `LOOSE_SPARE`, `victory-check` async worker + per-resource `card_check` UAV barriers, reusable `PRELUDE_WORKER`, overlapped `card_done`, single-stripe `sync_heaps`, touching/contained `Step::Refresh` coalescing) and verify A/B live.
  - **Iteration 13**: Port Stage C `VICTORY_LAZY_LAND=1` (`905f89a` + `6b440b8` + `f2617c2` `NORMAL` Copy queue on `DemandPuller`), verify full unit + D3D12 Debug suite, and benchmark live toward 40–60 FPS sustained.

---

</details>

<a id="j020"></a>

## J020 · Video QA · Catch transient errors

Record outside the repository. After exit, deduplicate, compensate motion and inspect short events against logs rather than relying on sparse snapshots.

12-03 · [中文记录](../../../journal/performance/first-baselines.md#j020)

<a id="source-j020"></a>

<details>
<summary>J020 · Original field notes (historical, not current defaults)</summary>

## Documentation Update: Subagent Video Capture & Visual QA Workflow (2026-12-03)

- Added `## Subagent Video & Visual QA Verification` to `AGENTS.md`, Section 7 (`Subagent Video Capture & Visual QA Workflow`) to `docs/ai-research-guide.md`, and updated cross-references in `AGENTS.md` (`## Important Files`) and `docs/architecture.md`.
- Summarized the 3-phase NVENC `ffmpeg` capture + persistent `flash` `research` subagent triage (`send_message` baseline-vs-candidate A/B visual diffs) + parent `ffmpeg` high-FPS hotspot drill-down loop, explicitly addressing both the ~1-fps `read_file` MP4 sampling blind spot and the read-only tool constraint of `research` subagents while preserving strict off-repo storage (`docs/asset-policy.md`).
- Verified LF line endings and ran `cargo xtask policy` (`0` violations across all documentation files).

---

</details>

<a id="j021"></a>

## J021 · Early waves 1–5A · Memory and visuals

Fix foliage flicker before parallelising deferred summaries and views. A33 averaged about 28.46 FPS; check commit peaks and visual parity as well.

12-03 · [中文记录](../../../journal/performance/first-baselines.md#j021)

<a id="source-j021"></a>

<details>
<summary>J021 · Original field notes (historical, not current defaults)</summary>

## Wave 1–5A Summary: Flicker Fix, 32 GiB Peak Commit (< 30 GB), and CPU Submit / DXR HWRT Tuning (2026-12-03)

### Scope & Platform
- Hardware: Ryzen 9 7900X3D (dual-CCD 12C/24T: CCD0 6C/12T 96 MiB 3D V-Cache + CCD1 6C/12T 32 MiB L3), GeForce RTX 4090 D 24 GB, 32 GiB RAM, Windows 11.
- Standardized 30 s open-world benchmark protocol (native `2560x1440`, `VICTORY_NATIVE_1440P=1`, `-Dlss off`, `VICTORY_HW_RT=1`, `VICTORY_AMBIENT=0`, seeded walking + 360° camera panning, off-repo logs/videos).

### Root Causes Fixed & Code Changes
1. **Wave 1 — Exterior/Window Foliage Flicker Fix, `LOOSE_SPARE`, `HAS_OWNED`, AVX-512 Formats**:
   - `crates/victory-gpu/src/host.rs`: Fixed three interacting `refresh_front` / `flush_one` synchronization races (kept `front_given` submission-wide across joined parts, prevented `refresh_front` from hoisting post-write refreshes past `Step::Copy`/`Step::Placed`/`Step::Run`, and unconditionally cleared `self.ahead` + `self.last_ahead` in `flush_one`). Verified with `host::written_spans_tests` (3/3) and visual QA (0 flicker across outdoor & window views).
   - `crates/victory-gpu/src/shadow.rs`: Removed redundant `invalidate_list_views()` from `let_go_idle()` and ported `LOOSE_SPARE` (64 MiB GPU-rested L0 buffer pool).
   - `crates/victory-gpu/src/watch.rs`: Added lock-free `HAS_OWNED` fast-path guard ahead of `OWNED.read()`.
   - `crates/victory-formats/src/{bcpack.rs, xma.rs}`: Ported Zen 4/5 AVX-512 BCPack and XMA decoders (`victory-formats` 87/87 tests pass).
2. **Wave 2 & 3 — Parallel `DeferredSummary`, Split `LIST_VIEWS_TEX_GEN`, Dual-CCD V-Cache Core Isolation**:
   - `crates/victory-gpu/src/host.rs`: Added `DeferredSummary` built in parallel inside `HostList::close()` and consumed by `Batch::copy_spans` (`find_ask_ms` `1.73 -> 0.9–1.1 ms`).
   - `crates/victory-gpu/src/descriptor/{host.rs, ../descriptor.rs, ../tiles.rs}`: Split `LIST_VIEWS_TEX_GEN` (`invalidate_list_texture_views()`) from `LIST_VIEWS_GEN` and raised `ListViews::SLOTS` `16384 -> 32768`, cutting list translation cost `360 -> 183–228 thread-ms/f`.
   - `crates/victory-gpu/src/cores.rs`: Added `pick_submit_core_alone` in `carve_submit_core_alone` (`VICTORY_SUBMIT_CORE_ALONE=1`) so dual-CCD 3D V-Cache CPUs dedicate the last physical core on CCD0 (96 MiB L3, avoiding Core 0 interrupts) to `victory-submit` while keeping all remaining cores across both CCDs free.
3. **Wave 4–5A — `non_refresh` Indexing, Zero-Clone `refresh_front`, AES-NI `texture::digest`, `take_landed` Bitmask Fast-Path**:
   - `crates/victory-gpu/src/host.rs` + `crates/victory-gpu/src/host/card_steps.rs`: Extended `DeferredSummary` with `has_copy`, `pure_refresh`, and `non_refresh: Vec<u32>` so `card_steps` (`FillsOnly` / `does_of`) and pre-write `run_deferred` skip ~35,000 `Step::Refresh` entries per frame; refactored `Batch::refresh_front` to operate on `(span_idx, from, to)` via reusable `Batch::front_work` (eliminating ~15,000 `Arc<Shadow>` clone/drop pairs/frame).
   - `crates/victory-gpu/src/texture.rs`: Ported 8-lane AES-NI 128-byte `digest_aes` (`_mm_aesenc_si128`, from `dakisback2/VIctory-Nvidia-Linux` `9e23162`).
   - `crates/victory-gpu/src/shadow.rs`: Added 64-bit bitmask fast-skip in `Shadow::take_landed` when no landing bits overlap `[from, to)`.
   - `crates/victory-gpu/src/watch.rs`: Verified via A34–A36 that moving `guard_with_publishable` into `ask_once` creates a Windows kernel `AddressCreationLock`/VAD lock convoy with `GetWriteWatch` and `hwrt` `VirtualQuery` (`vq_ms` spiked 5.7×–47×); reverted `ask_once` pre-guarding while retaining Wave 2's `PROTECTED || VIEW_BLOCKS` skip and fixing parallel test isolation in `watch::tests`.
   - Removed machine-local fallback paths from `apps/victory/src/main.rs` and `scripts/play-memory-rt.ps1`.

### Benchmark Progression (Native `2560x1440`, `-Dlss off`, `VICTORY_HW_RT=1`, 30 s Open-World)

| Run | Key Configuration / Code Wave | Avg FPS (`1st/2nd`) | `ft_p50` / `p95` (ms) | `cpu_submit` / `refreshes` / `card_copies` (ms) | `gpu_busy` (`cardmeter`) (ms) | Peak Commit (MB) | Outcome / Finding |
|---|---|---|---|---|---|---|---|
| A27 | Wave 1 clean baseline | `27.39` (`27.6/27.2`) | `35.65` / — | `29.13` / `10.17` / `3.50` | `22.62` (`21.57`) | `29,926` | Visual QA PASS (0 flicker) |
| A28 | Wave 2 + over-threaded switches | `25.43` (`26.1/25.2`) | `37.58` / — | `30.55` / `10.40` / `4.45` | `22.62` (`21.77`) | `30,560` | Eliminated `WIDE=12`, `LAND=6`, `GPU_DETILE`, `SHARED_TABLES`, `RB_POOL` |
| A29–A32 | `CACHE_CORES=1` / `OFF_TITLE_CCD=vcache` / `LIST_CCD=other` | `13.50–23.06` | `42.39–76.51` | `22.75–55.40` | `22.32–23.10` | `29,432–30,449` | Confirmed dedicated V-Cache submit core cuts submit `-6.66 ms`, but restricting 7-core title to 5 cores starves title; moving `wide`/`relay`/`land` off CCD0 spikes `glock` 10× |
| A33 | Wave 2/3B + `WC_BAR=1` + `WAIT_SPIN=250` + `THIN_COALESCE=1` | **`28.46`** (`28.0/28.9`) | **`34.21`** / `59.64` | `27.94` / `10.31` / `3.22` | `21.62` (`20.6`) | `29,477` | `WC_BAR=1` moved 94 buffers to ReBAR VRAM; GPU headroom confirmed at ~48 FPS |
| A34–A36 | Wave 4A/4.5 `ask_once` pre-guard (serial, overlap=1, overlap=0) | `26.46–27.05` | `36.19–38.06` | `25.73–28.57` / `7.20–7.50` | `21.94–23.38` | `29,268–29,503` | **Eliminated `ask_once` pre-guard**: concentrated `VirtualProtect` collides with `GetWriteWatch` & `hwrt` `VirtualQuery` on Windows VAD lock (`vq_ms` `32 -> 183–1520 ms`) |
| A37 | Wave 5A + `GUARD_HOT=50` + `SUBMIT_CORE_ALONE=1` + `THIN_THREADS=8` | `26.18` (`24.7/27.6`) | `34.16` / `71.12` | `31.50` / `11.18` / `9.26` | `21.25` (`16.7`) | `29,383` | **Eliminated `GUARD_HOT=50`**: leaving hot blocks unguarded 50 ms added `+86 MB/f` re-copy (`card_copies 3.1 -> 9.26 ms`); all other buckets dropped `-6.0 ms` |
| **A38** | **Wave 5A (no `GUARD_HOT`), `SUBMIT_CORE_ALONE=1`, `THIN_THREADS=8`** | `27.94` (`26.8/**29.01**`, peak `32.4`) | `35.68` / `61.51` | **`23.93`** (late `22.8`) / **`8.4–9.07`** / **`2.4–3.06`** | `23.20` (`21.2`) | `29,455` | **Best submit efficiency (`-7.1 ms` vs A33: `30.0 -> 22.9 ms`)**; `hwrt vq_ms` dropped to `14.6 ms`; `0` errors |
| A39 | Wave 5A + `TITLE_AFFINITY=free` + `LATE_WAIT_LISTS=512` + `SUBMIT_FRAMES=2` | `26.47` (`26.3/26.6`) | `38.59` / `69.10` | `25.67` / `10.05` / `2.80` | `22.19` (`21.8`) | `29,841` | **Eliminated `TITLE_AFFINITY=free`**: letting title threads scatter across CCD0/CCD1 regressed `write_watch`, `refreshes`, `cpu_back`, and `hwrt vq_ms` |

### Remaining Open Bottlenecks (Paused for Repository Cleanup & Push)
- Even with `victory-submit` cut to `22.8–23.9 ms` (A38), `the card's clock` still records `~10.2 ms` of GPU idle time behind `victory-submit` while `TitleAffinity::Fast` maps Xbox core 5 onto LP 10 (colliding with `carve_submit_core_alone`). Next optimization steps when resumed: avoid LP collision between `TitleAffinity::Fast` and `SUBMIT_CORE_ALONE`, reduce intra-frame submit/GPU bubble (`land_before_remap` settles + submission batching), and evaluate `victory-shader` DXIL optimizations (`1583113`/`9e23162`/`6b440b8`) to bring native 1440p HWRT GPU time below `16–18 ms` alongside `cpu_submit <= 16 ms` for sustained 40–60 FPS.

---

</details>
