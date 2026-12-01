# Memory-RT Stability and Performance Journal

Engineering log for the `memory-rt` worktree on RTX 4090 D (4K DLSS Performance,
1080p internal render, hardware DXR 1.1 `VICTORY_HW_RT=1`, file-backed physical
pages `VICTORY_FILE_BACKED_PAGES=native`).

All metrics below are steady-state averages after skipping the first 60 seconds
of cold start, measured via `scripts/compare-perf.ps1`.

---

## Milestone 1: Hardware DXR 1.1 Reuse & Graveyard Safety (`bf302564`)

### Problem
Title BLAS in-place reuse and eviction raced with in-flight TLAS submissions,
causing null-pointer / GPU page-fault crashes and unbounded VRAM growth in
acceleration-structure graveyards.

### Fix (`crates/victory-gpu/src/hwrt.rs`, `descriptor.rs`, `descriptor/host.rs`)
- Publish BLAS mappings in submission order (`submitted_blas_map` +
  `pending_blas`).
- Guard in-place BLAS reuse with exclusive leases so a BLAS still referenced by
  an active TLAS is never overwritten before fence completion.
- Prune TLAS graveyards from fence-completed readbacks (`retire_seq`).

### Verification
- Live runs with `VICTORY_HW_RT=1`: 0 crashes, steady live AS footprint
  `461-513 MiB`, graveyard bounded at `3-29 MiB`.

---

## Milestone 2: Phase 0 Telemetry & P0 Sharded View Caches (`b1622ed2`)

### Changes
- Added structured 5-second telemetry lines: `perf summary`, `hwrt perf`,
  `file-backed CPU shadow views`, and `xmem section cache`.
- Added `scripts/compare-perf.ps1` for automated before/after log comparison.
- Replaced single global locks and full-section mapping in `file_cpu.rs` and
  `xmem.rs` with 16-shard `RwLock` + `4 MiB` sub-window virtual view caches
  (`Shadow::card_data_range` / `own_card_data_range`, `FileWindows`).

### Measured Results (`victory-nvidia-20261201-130659.log` -> `victory-nvidia-20261201-134620.log`)
- Frame time P50: `97.4 ms` -> `47.6 ms` (`-51.1%`, ~`10.2` -> `21.0` native FPS)
- Frame time P95: `203.9 ms` -> `66.1 ms` (`-67.6%`)
- Shadow view `oversize_bypasses`: `0`
- System commit peak: `-5.1 GiB`; shared GPU peak: `-6.3 GiB`
- Stability: 6-minute live run, 0 crashes, 0 rendering anomalies.

---

## Milestone 3: Phase P1 Evaluation & P1-Fix

### Measured Results (`victory-nvidia-20261201-134620.log` -> `victory-nvidia-20261201-142826.log`)

| Metric | P0 (`134620`) | P1 (`142826`) | Delta |
|---|---:|---:|---:|
| FPS (avg) | 21.0 | 18.8 | -10.4% |
| Frame time P50 (avg) | 49.9 ms | 50.9 ms | +2.0% |
| Frame time P95 (avg) | 68.9 ms | 99.9 ms | +45.0% |
| Frame time Max (peak) | 6,068.7 ms | 4,970.4 ms | -18.1% |
| CPU submit / frame (avg) | 45.4 ms | 44.2 ms | -2.6% |
| CPU copy-back / frame (avg) | 18.9 ms | 21.9 ms | +15.7% |
| Hardware GPU busy (`cardmeter`) | *(unsplit)* | 32.4 ms | 62.7% util |
| XMem section cache hit rate | 84.0% | 98.0% (99.6% steady) | +14.0 pp |
| XMem section cache misses | 1,363,925 | 118,787 | -91.3% |
| HWRT `VirtualQuery` / 5s | 68.0 ms | 26.5 ms (0.1 ms steady) | -61.1% |
| Committed RAM (peak) | 32,252 MB | 32,558 MB | +0.9% |

### Kept Wins
1. `xmem.rs` `parse_section_cache_bytes` `"auto"` raised to `1024 / 2560 / 4096 MiB`
   (`4 MiB` chunks): cut misses by `91.3%`, steady hit rate `99.6%`, steady
   `map+unmap` dropped to `~40 ms / 5s` with only `+0.9%` RAM commit.
2. `hwrt.rs` unconditional `validated_ibs` + `cached_meshlet_ib` reuse across
   updates and rehydrates: cut `VirtualQuery` overhead by `61.1%`.
3. `cardmeter.rs` + `host.rs`: surfaced hardware `gpu_busy_ms` (`32.4 ms/frame`)
   and `gpu_wait_ms` (`7.5 ms/frame`) in `perf summary`.

### Reverted Regressions & Visual Artifact Fix
1. **Intermittent polygonal self-shadow patch on character cloth mesh (tank-top upper-right back)**:
   - *Root cause*: `hwrt.rs` `flush_refreshes` merged adjacent refresh spans across
     gaps `<= 4096` bytes (`lo <= cur_hi.saturating_add(4096)`). Inside the shared
     174 MiB dynamic constant + skinning ring buffer, CPU-written transforms and
     adjacent spans sit within 4 KiB of GPU-skinned character cloth vertices.
     Bridging the gap issued `Step::Refresh` over GPU-written vertex bytes,
     overwriting skinned vertices with stale CPU shadow bytes prior to BLAS build.
     Camera rotation changed frustum-culled batch neighbours, toggling the shadow
     patch on and off.
   - *Fix*: Removed `pending_refreshes` / `flush_refreshes` gap-bridging and
     restored exact per-span `sh.refresh(list, ...)` calls (already deduplicated
     exactly by `HostList::defer_refresh`). Also removed `cached_quant24_vb`
     (`0.013 ms/frame` savings vs stale-ring risk) and switched
     `VICTORY_HW_RT_TUNE_FLAGS` to opt-in (`asked_for!`, off by default).
2. **`land.rs` 8-thread contention**: Raising `VICTORY_LAND_THREADS` default cap
   `4 -> 8` increased lock wait 7x (`1.09 -> 7.36 ms`) and `cpu_back_ms`
   `18.9 -> 21.9 ms`. Reverted default cap to `4`.
3. **`VICTORY_SUBMIT_SPLIT=1` tail latency**: Defaulting split submission on in
   `scripts/play-memory-rt.ps1` inflated P95 from `68.9 ms` to `99.9 ms`.
   Reverted to off by default (opt-in `-SubmitSplit`).

---

## Milestone 4: Phase P2 Experiment — Renderer Port #1 (Evaluated & Disabled by Default)

### Root Cause of Earlier `Scattered` Failure
Logs showed `victory_gpu::port` failing at startup:
`renderer port 1: title memory not in place, a copy as before start=0x10240000 len=182452224 window=false why="not one native-import-eligible stretch of a section: Scattered"`

Two independent bugs prevented the 185 MB 32-bit graphics reservation (holding
the 174 MiB constant ring + skinning buffer) from opening via
`OpenExistingHeapFromAddress1`:
1. **Cross-crate default switch mismatch**: `victory_gpu::port::on()` defaulted
   to `true` on non-Ampere adapters (RTX 4090 D), while `xmem::port_on()` had
   `.unwrap_or(false)` when `VICTORY_PORT_CONSTANTS` was unset, so `arrange()`
   never ordered the five out-of-order `XMemMapPhysicalPages` calls.
2. **Sparse-file backing exclusion**: Under `VICTORY_FILE_BACKED_PAGES=native`,
   `XMemAllocatePhysicalPages` backed every section with sparse files
   (`native_gpu_importable() == false`).

We unified `xmem::port_on()` with `victory_gpu::port_constants_on()`, exempted
at most one `<= 512 MiB` matching 32-bit graphics section (`185 MB`) on native
Windows, and tested it live (`victory-nvidia-20261201-155308.log`).

### Measured Results (`victory-nvidia-20261201-134620.log` -> `victory-nvidia-20261201-155308.log`)
- Port #1 opened `185 MB` (`1` region, `1` placed buffer), cutting CPU submit
  `45.9 -> 41.8 ms (-8.9%)`, `refreshes` `18.7 -> 14.7 ms (-21.5%)`, copy-back
  `18.5 -> 16.2 ms (-12.5%)`, Shadow `map+unmap` `177.7 -> 66.0 ms (-62.9%)`,
  and XMem misses `-94.3%` (commit peak `-274 MB`).
- **Critical Regression & Crash**:
  - Placing the 174 MiB constant + skinning ring buffer in PCIe `L0` system RAM
    (`~25 GB/s`) instead of GDDR6X VRAM (`1,008 GB/s`) stalled 8,756 draws, 54
    dynamic BLAS updates, and millions of DXR 1.1 rays across PCIe: hardware GPU
    time (`cardmeter`) jumped from `~30.4-32.4 ms` to **`51.9 ms` avg (`49-78 ms`
    peak)**, dropping native FPS **`21.2 -> 16.4 (-22.5%)`**.
  - At frame 4100 (`3m15s`), NVIDIA D3D12 + Streamline DLSS-FG hit
    **`DXGI_ERROR_DEVICE_REMOVED` (`0x887A0005`)** (`VICTORY_LATE_WAIT=2` does
    not track shader writes into placed system-memory heaps, and NVIDIA drivers
    fault/TDR on `ALLOW_CROSS_ADAPTER` custom heaps under concurrent DXR +
    async frame generation).
- **Decision**: Default `VICTORY_PORT_CONSTANTS` to **off (`false`)** in
  `port.rs` (and transitively `xmem.rs`), keeping `VICTORY_PORT_CONSTANTS=1`
  strictly opt-in (`-PortConstants` in `scripts/play-memory-rt.ps1`). Keep the
  174 MiB buffer in GDDR6X VRAM (`DEFAULT` heap) for hardware RT runs.

---

## Milestone 5: Phase P2-VRAM — Safe VRAM-Mode CPU & Submission Optimizations

Keeping the 174 MiB buffer in GDDR6X VRAM (`~31-32 ms` hardware GPU time, 0
crashes), implemented four low-risk CPU & submission optimizations targeting the
measured `142826.log` hotspots:
1. **Uncapped host frame clock (`scripts/play-memory-rt.ps1`)**: Raised default
   `$Fps` from `60` (`VICTORY_FRAME_INTERVAL_MS=16.667`) to `1000`
   (`VICTORY_FRAME_INTERVAL_MS=0`, `VICTORY_TITLE_FPS=59`, matching
   `scripts/play-foxhound.ps1`) to eliminate short-timeout origin-poll sleeps in
   `frame.rs` and avoid the title's `>= 60` half-step scale.
2. **Bulk `1 MiB` reads in `Shadow::take` (`crates/victory-gpu/src/shadow.rs`)**:
   Replaced per-64 KiB `copy_mapped` calls (1,000+ `SOFT_VIEWS` read-lock +
   `read_plain` calls/frame) with up to `1 MiB` bulk `copy_mapped` into the
   thread-local `TITLE` staging buffer followed by 64 KiB AVX2 diff slices.
3. **Larger virtual-view shadow cache (`crates/victory-gpu/src/shadow/file_cpu.rs`)**:
   Raised `VICTORY_SHADOW_VIEW_CACHE_MB="auto"` tiers from `128/256/512 MiB` to
   `512/1536/3072 MiB` (virtual views of sparse files add minimal private commit
   while eliminating `311 ms / 5s` of `MapViewOfFile`/`UnmapViewOfFile` churn).
4. **Coalesced GPU->GPU constant-ring copies (`scripts/play-memory-rt.ps1`)**:
   Enabled `VICTORY_CARD_STEPS_JOIN=4096` by default (opt-out
   `-NoCardStepsJoin`) to merge `~2,483` tiny GPU->GPU `CopyBufferRegion` calls
   per frame into scratch `BETWEEN` memory without modifying `Shadow` contents.

### Measured Results (`victory-nvidia-20261201-134620.log` -> `victory-nvidia-20261201-163323.log`)
- **Port #1 disabled -> GPU time restored**: Hardware GPU busy time
  (`cardmeter`) dropped from `51.9 ms` avg (`155308.log`) back to `33.9 ms` avg
  (`28.1-30.9 ms` in steady windows, `~32-35` native FPS GPU headroom); GPU
  utilisation averaged `58.2%`, leaving CPU submission (`43.0-50.4 ms/frame`,
  steady `43.0 ms`) as the primary limiter (`19.8 FPS` / `49.0 ms` P50 steady,
  `20.5 FPS` avg overall vs P0's `21.2 FPS`).
- **Virtual view caches eliminated kernel mapping thrash with lower memory**:
  - Shadow view cache hit rate: `97.2% -> 99.9%` (`misses 113,111 -> 719`,
    `-99.4%`; `map+unmap 177.7 -> 4.7 ms / 5s`, `-97.4%`).
  - XMem section cache hit rate: `84.8% -> 98.5%` (`misses 1,437,893 -> 62,381`,
    `-95.7%`; `oversize 39 -> 0`; `map+unmap 2,318.6 -> 1,543.6 ms / 5s`, `-33.4%`).
  - Peak committed RAM dropped `32,252 -> 31,448 MB` (`-804 MB`, `-2.5%`),
    dedicated VRAM peak dropped `16,908 -> 16,651 MB` (`-257 MB`, `-1.5%`), and
    peak frame stutter dropped `-25.5%` (`6,068.7 -> 4,522.7 ms`).
- **Why overall P50 avg (`64.6 ms` vs `50.2 ms`) rose during `163323`**:
  Entering a new streaming area caused a transient worker/streaming storm at
  `08:35:44-46` (`VICTORY_THIN` translation spiked to `822.1 ms/frame` across
  threads, `fps` plunged to `2.6-3.5 FPS` with `459.9-519.9 ms` P50,
  indexed-texture pass reached `1,473 ms / 5s`, `hwrt blas_prep` hit `711.7 ms`,
  `idle_evictions` climbed to `4,473`). Outside that streaming burst, steady
  windows ran `49.0 ms` P50 / `19.8 FPS`.

---

## Milestone 5.1: New-Area `0x887A0005` Crash Root Cause & HWRT Cache Safety Fix

### Observed Failure Pattern (`155308.log` & `163323.log`)
- Entering a new area produced a repeatable sequence: sharp FPS drop + stutter
  during streaming (`2.6-4.3 FPS`, `488-1061 ms` peaks), followed shortly after
  by **`GetDeviceRemovedReason() = 0x887A0005`** (`DXGI_ERROR_DEVICE_REMOVED` —
  GPU hardware fault/reset, **not** `0x887A0006` TDR timeout):
  - `155308.log` (Port #1 ON): failed at frame `4101` (`3m15s`), `6.6 ms` after
    first-binding 6 compute pipelines including two `78-79 KiB` shaders
    (`7fb216a0c6dee3a9`, `dbba7e080e26ec20`).
  - `163323.log` (Port #1 OFF): failed at frame `15610` (`2m54s`, after FPS had
    already recovered to `19.8 FPS` / `49.0 ms`), `26.2 ms` after first-binding
    5 compute pipelines including two `72-74 KiB` shaders (`55858df1827ed9d0`,
    `c41429a8461b2032`). None of these four shaders ran in `134620`/`142826`.

### Proven Code Bug & Fix (`crates/victory-gpu/src/hwrt.rs`)
- **Root cause**: Telemetry across all four runs (`134620`, `142826`, `155308`,
  `163323`) showed **`releases_evicting=0`** and **`evictions=0`** — the title
  streams meshes inside persistent sub-allocated arenas and recycles virtual
  addresses in place without freeing resources or triggering `evict_range`.
  Broadening `cached_meshlet_ib` (to `b.is_rehydrate`) and `validated_ibs` (to
  non-update rebuilds and rehydrates, where `validated_ibs` has no idle eviction)
  could therefore return stale decoded indices or stale `max_idx` on recycled
  new-area streaming addresses, risking out-of-bounds vertex reads during DXR
  BLAS builds/traces (`0x887A0005`).
- **Fix**: Restored `b1622ed2` safety boundaries in `hwrt.rs` —
  `cached_meshlet_ib` only caches `!b.is_rehydrate` dynamic BLASes (rehydrates
  decode inline via `decode_rockstar_meshlet_ib` into batch staging), and
  `validated_ibs` lookup/insert is gated strictly to `was_update_req` /
  `!b.is_rehydrate`.
- **Diagnostics Ready**: Rebuilt both `release` (`target\release\victory.exe`)
  and `diag` (`target\diag\victory.exe`, `--features diagnostics`). If the
  new-area crash still reproduces after the `hwrt.rs` fix, running
  `PLAY_MEMORY_RT.cmd -Dred` will capture exact DRED breadcrumbs, faulting GPU
  command/shader, and page-fault VA.

---

## Milestone 5.2: DRED Root-Cause Findings & HWRT TLAS/BLAS Lifetime Fixes

- **Measured post-5.1 runs & DRED triage**:
  - Release run (`2m11s`, steady Window after first `30 s`): FPS `20.5` (`P50 57.9 ms`), Max `5,273.8 ms` (`-13.1%` vs `6,068.7 ms` baseline), `gpu_busy_ms 33.3 ms` (`24.5-31.7 ms` steady), Shadow virtual-view cache hit `99.7%` (`map+unmap 177.7 -> 9.9 ms`, `-94.5%`), XMem virtual-view cache hit `98.5%` (`misses -96.9%`), Commit peak `32,252 -> 31,739 MB` (`-513 MB`), VRAM peak `16,908 -> 16,427 MB` (`-481 MB`). However, entering the same new streaming area still reproduced `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) without any large compute-shader first-bind stall, ruling out the P0/P1/P2 memory-cache changes and the shader-first-bind hypothesis.
  - Diagnostic `-Dred` run (`6m32s`): `0x887A0005` occurred in the same streaming area with `PageFaultVA == 0`, `breadcrumbs (done/count, list) []`, zero Windows System Event Log TDR (`4101`/`nvlddmkm`) events, and `List 5 of 33` executing in-flight RayQuery/compute resolve dispatches — matching pre-P0 evidence of RT-core traversal hitting a retired BLAS through a stale or dangling TLAS VA.
- **Root-cause fixes in `crates/victory-gpu/src/hwrt.rs`**:
  - **Evict stale TLASes cleanly instead of draining their graveyards**: raised `STALE_TLAS_MS` from `10_000` (`10 s`) to `60_000` (`60 s`, updating `check::REASONS`) and updated `HwRtManager::sweep` so TLASes failing `tlas_in_use` are removed from `tlas_map` and retired (`retire(stale)`) with `hold.graveyard` kept attached, preventing a still-registered TLAS from tracing freed BLAS GPU VAs.
  - **Retain BLAS graveyards on recording-time replaced and freed TLASes**: added `pending_replaced_tlases: Mutex<Vec<Weak<HostAs>>>` populated inside `tlas_map.write()` in `alloc_or_reuse_tlas`, `execute_copy` (TLAS overwrite), and `title_memory_freed` (`gone_tlas`). While still held alive by deferred command lists or `host::retire`, these `Weak` TLAS entries continue receiving referenced evicted BLASes via `hold_for_tlas_set_locked` and auto-prune once retired.
  - **Close eviction/graveyard lock gaps without lock-order inversion**: enforced `as_map -> submitted_blas_map -> tlas_map -> pending_replaced_tlases -> HostAs::hold` across `publish_blas_batch`, `execute_copy`, `hold_for_live_tlases_locked`, `hold_for_tlases`, and `sweep`, queried `descriptor::active_tlas_views()` outside all HWRT locks in `sweep` (omitting it from per-eviction paths), bumped `as_map_version` when `sweep` evicts idle BLASes, and deferred dropping upgraded TLAS / retired BLAS handles until all HWRT locks are released.
  - Added regression unit tests `stale_tlas_sweep_evicts_tlas_from_map_instead_of_leaving_dangling_entry` and `recording_time_replaced_tlas_retains_referenced_blas_in_graveyard`.

---

## Milestone 5.3: Root Cause & Fix of `0x887A0005` — DXIL `RayQuery` Opcode Swap & Unchecked `Committed*` Getters

### Elimination Matrix
- `HWRT=0` runs passed cleanly (`204929`, `233038`, with RT resolve on or off).
- `HWRT=1` runs with `VICTORY_HW_RT_EMPTY_TLAS=1`, `VICTORY_INDIRECT_BATCH=0`, `VICTORY_HW_RT_NO_BUILD=1`, and `VICTORY_HW_RT_NO_BUILD=1 + VICTORY_HW_RT_NO_HLE=1` (`001107`) all hit `0x887A0005`, ruling out the HLE BVH builder and GPU acceleration-structure builds/refits.
- Diffing all 2,734 compute shaders between `HWRT=0` and `HWRT=1` narrowed the difference in `001107` to the 14 bound `RayQuery`-lifted compute shaders.

### Root Causes & Fixes (`victory-shader`)
1. **Swapped DXIL `RayQuery` 3x4 matrix opcodes** (`crates/victory-shader/src/emit/shader.rs`):
   - `COMMITTED_OBJ_TO_WORLD_3X4` was misassigned to opcode `187` (`RayQuery_CandidateWorldToObject3x4`) and `CANDIDATE_WORLD_TO_OBJ_3X4` to `188` (`RayQuery_CommittedObjectToWorld3x4`), verified against `dxc.exe` SM 6.6 output.
   - All 6 primary RT trace compute variants were invoking `CandidateWorldToObject3x4` (`187`) after `Proceed()` completed (DXR 1.1 state-machine UB + corrupt inverse transforms). Fixed (`187`/`188`) and added regression unit test `ray_query_matrix_opcodes_match_dxil_spec`.
2. **Unchecked DXR 1.1 `Committed*` state getters** (`crates/victory-shader/src/emit/rayquery.rs`):
   - Callbacks (`committed_*_old`), post-loop `done_blk` readouts (`CommittedBaryU`/`V`, `CommittedFrontFace`), and `Single`/`Merged` attribute loads called hit-only `Committed*` DXIL intrinsics on missed (`CommittedStatus() == 0`) or inactive lanes.
   - Unified active-lane `guard` branching and `CommittedStatus == 1` gating across callbacks, `done_blk`, and `emit_committed_attr_checked`.
   - Offline validation with `dxil.dll`: `19/19` lifted RT compute shaders validated; disassembly showed opcode `187` dropped to `0` across all 6 trace variants (`188` = `54/18/18/54/18/54`), and `150/150` hit-only getters guarded in the primary trace shader.

### Verified Full-HWRT Measurements (4K DLSS Performance, Series X, `FG=0`, `VICTORY_FILE_BACKED_PAGES=native`)
- **`victory-nvidia-20261202-010236.log` (8m19s driving/neighborhood)**: `0` crashes, `0` pipeline failures, `20.6 FPS` (`P50 55.1 ms`, `Max 4,774.2 ms`, `-21.3%` vs P0 `134620`), `gpu_busy_ms 30.5 ms`, `Shadow 99.8%` (`map+unmap 45.6 ms`, `-74.3%`), `XMem 96.7%` (`misses -78.4%`, `oversize 0`), `graveyard peak 20 MB`.
- **`victory-nvidia-20261202-011357.log` (4m05s coastal/water)**: `0` crashes, `0` pipeline failures, `26.7 FPS` (`+25.7%` vs P0 `134620`), `cpu_submit 37.9 ms` (`-17.4%`), `refreshes 13.5 ms` (`-27.7%`), `cpu_back 14.1 ms` (`-23.6%`), `gpu_busy_ms 27.7 ms`, `Shadow 99.9%` (`map+unmap 6.1 ms`, `-96.6%`), `XMem 99.8%` (`misses -99.2%`), `live AS 318 MB`, `graveyard 3 MB`, `Commit peak 27,532 MB` (`-14.6%`), `VRAM peak 14,381 MB` (`-14.9%`).

### Follow-Up Rendering & Integration Items
- Wire `hwrt::requested()` cleanly into `pipeline::builder_runs()`, `host/panel.rs` (`RAY TRACING ON`), and `draw::sky_miss_left_out()` / `ambient.rs` / `mirror.rs` (the F3 panel currently reports `RAY TRACING OFF` and `sky_miss_left_out()` skips the reflections miss pass even under `VICTORY_HW_RT=1`).
- Triage three newly observed rendering artifacts under full HWRT:
  1. Transient rainbow/colored probe tint on distant sunlit light-colored walls (resolves when moving closer or holding camera still).
  2. World-space diagonal diamond grid seams on shallow water near docks (visible at intermediate view angles/distances, changing from dark lines to faint bright lines when panning).
  3. View-angle-dependent reflection stipple/noise patches on water surfaces.

---

## Phase P3 Roadmap (CPU Bottleneck Reduction Toward 30-60 Native FPS)

- With full-HWRT hardware GPU time at `27.7-30.5 ms` (`32-36 FPS` GPU headroom) and stability confirmed, the primary gate to 30+ native FPS is single-thread CPU submission (`37.9-48.8 ms/frame`, `refreshes_ms 13.5-19.8 ms`, `cpu_back_ms 14.1-14.8 ms`, and descriptor heap sync), alongside resolving the follow-up HWRT integration/rendering items above.
- Focus P3 on reducing CPU refresh/copy-back/descriptor sync cost and streaming `VICTORY_THIN` spikes first, then profiling `cardmeter` GPU passes toward 40-60 native FPS.
